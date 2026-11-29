//! A map process owns its live sessions. A connection holds a lease on one session.
use std::cmp::Ordering::{Equal, Greater, Less};
use std::collections::{hash_map::Entry, HashMap, HashSet, VecDeque};
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use crate::map_server::START_MAP;
use crate::protocol::v20260219 as wire;
use crate::terrain::{Terrain, Tile, WALK_MILLIS};

const SIGHT: u16 = 14;
const COMMAND_CAPACITY: usize = 128;
const TICK_INTERVAL: Duration = Duration::from_millis(25);

pub struct MapSessions {
    commands: SyncSender<Command>,
}

type PacketSender = SyncSender<Vec<u8>>;

enum Command {
    Admit(Player, SyncSender<bool>),
    Spawn(u32, Option<Tile>, SyncSender<Tile>),
    Loaded(u32, SyncSender<bool>),
    Finish(u32, SyncSender<Option<Tile>>),
    Walk(u32, Tile, SyncSender<Option<Tile>>),
    Face(u32, u16, u8),
    LookupActorName(u32, u32),
    NearbyChat(u32, Vec<u8>),
    Reply(u32, Vec<u8>),
    Disconnect(u32, Option<SyncSender<Option<PacketSender>>>),
}

#[derive(Default)]
struct MapState {
    players: HashMap<u32, Player>,
    // Each sorted pair represents mutual visibility.
    visible: HashSet<(u32, u32)>,
    warp_account: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadState {
    Entering,
    Loaded,
    Reloading,
}

struct Player {
    appearance: wire::PlayerAppearance,
    output: Option<PacketSender>,
    load: LoadState,
    tile: Tile,
    direction: u8,
    head_direction: u16,
    steps: VecDeque<(Instant, Tile)>,
}

impl Player {
    fn is_loaded(&self) -> bool {
        self.load == LoadState::Loaded
    }

    fn advance(&mut self, now: Instant) -> bool {
        let before = self.tile;
        while let Some(&(arrival, tile)) = self.steps.front() {
            if now < arrival {
                break;
            }
            self.steps.pop_front();
            self.direction = match (tile.0.cmp(&self.tile.0), tile.1.cmp(&self.tile.1)) {
                (Equal, Greater) => 0,
                (Less, Greater) => 1,
                (Less, Equal) => 2,
                (Less, Less) => 3,
                (Equal, Less) => 4,
                (Greater, Less) => 5,
                (Greater, Equal) => 6,
                (Greater, Greater) => 7,
                (Equal, Equal) => self.direction,
            };
            self.tile = tile;
        }
        before != self.tile
    }

    fn entry_packet(&self, tick: u32) -> Vec<u8> {
        let walk = self
            .steps
            .back()
            .map(|&(_, destination)| (tick, destination));
        wire::visible_player(
            &self.appearance,
            self.tile,
            self.direction,
            self.head_direction,
            walk,
        )
    }

    fn send(&mut self, packet: Vec<u8>) {
        if let Some(output) = &self.output {
            if output.try_send(packet).is_err() {
                // Closing the queue makes the writer shut down a slow or lost peer.
                self.output = None;
            }
        }
    }
}

impl MapState {
    fn advance(&mut self, now: Instant, tick: u32) {
        let mut changed = false;
        for player in self.players.values_mut() {
            changed |= player.advance(now);
        }
        if changed {
            self.refresh_visibility(tick);
        }
    }

    fn refresh_visibility(&mut self, tick: u32) {
        let active: Vec<_> = self
            .players
            .iter()
            .filter(|(_, player)| player.is_loaded())
            .collect();
        let mut visible = HashSet::new();
        for (index, (&left_id, left)) in active.iter().copied().enumerate() {
            for (&right_id, right) in active[index + 1..].iter().copied() {
                if left
                    .tile
                    .0
                    .abs_diff(right.tile.0)
                    .max(left.tile.1.abs_diff(right.tile.1))
                    <= SIGHT
                {
                    visible.insert((left_id.min(right_id), left_id.max(right_id)));
                }
            }
        }
        let previous = std::mem::replace(&mut self.visible, visible);
        for &(left, right) in self.visible.difference(&previous) {
            let left_entry = self.players[&left].entry_packet(tick);
            let right_entry = self.players[&right].entry_packet(tick);
            self.players.get_mut(&left).unwrap().send(right_entry);
            self.players.get_mut(&right).unwrap().send(left_entry);
        }
        for &(left, right) in previous.difference(&self.visible) {
            if let Some(player) = self.players.get_mut(&left) {
                player.send(wire::player_vanished(right));
            }
            if let Some(player) = self.players.get_mut(&right) {
                player.send(wire::player_vanished(left));
            }
        }
    }
}

impl MapSessions {
    pub fn start(
        started: Instant,
        terrain: Option<Terrain>,
        warp_account: Option<u32>,
    ) -> io::Result<Self> {
        let (commands, receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
        thread::Builder::new()
            .name("map-loop".into())
            .spawn(move || run(receiver, started, terrain, warp_account))?;
        Ok(Self { commands })
    }

    pub fn admit(
        &self,
        appearance: wire::PlayerAppearance,
        spawn: Tile,
        direction: u8,
        output: PacketSender,
    ) -> io::Result<Option<Session<'_>>> {
        let account = appearance.account;
        let player = Player {
            appearance,
            output: Some(output),
            load: LoadState::Entering,
            tile: spawn,
            direction,
            head_direction: 0,
            steps: VecDeque::new(),
        };
        let admitted = self.request(|reply| Command::Admit(player, reply))?;
        Ok(admitted.then(|| Session {
            map: self,
            account,
            active: true,
        }))
    }

    fn request<T>(&self, command: impl FnOnce(SyncSender<T>) -> Command) -> io::Result<T> {
        let (reply, result) = mpsc::sync_channel(1);
        self.send(command(reply))?;
        result.recv().map_err(|_| map_stopped())
    }

    fn send(&self, command: Command) -> io::Result<()> {
        self.commands.send(command).map_err(|_| map_stopped())
    }
}

fn run(
    commands: Receiver<Command>,
    started: Instant,
    terrain: Option<Terrain>,
    warp_account: Option<u32>,
) {
    let tick = |now: Instant| now.duration_since(started).as_millis() as u32;
    let mut state = MapState {
        warp_account,
        ..MapState::default()
    };
    let mut next_tick = Instant::now() + TICK_INTERVAL;
    loop {
        let now = Instant::now();
        if now >= next_tick {
            state.advance(now, tick(now));
            next_tick = now + TICK_INTERVAL;
        }
        let command = match commands.recv_timeout(next_tick.saturating_duration_since(now)) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let now = Instant::now();
        match command {
            Command::Admit(player, reply) => {
                let _ = reply.send(state.admit(player));
            }
            Command::Spawn(account, saved, reply) => {
                let player = state.players.get_mut(&account).unwrap();
                if let Some(tile) = saved.filter(|&tile| valid_spawn(terrain.as_ref(), tile)) {
                    player.tile = tile;
                }
                let _ = reply.send(player.tile);
            }
            Command::Finish(account, reply) => {
                let _ = reply.send(state.finish(account, now, tick(now)));
            }
            Command::Loaded(account, reply) => {
                let _ = reply.send(state.loaded(account, now, tick(now)));
            }
            Command::Walk(account, destination, reply) => {
                let source = terrain.as_ref().and_then(|terrain| {
                    state.begin_walk(account, terrain, now, tick(now), destination)
                });
                let _ = reply.send(source);
            }
            Command::Face(account, head, body) => {
                state.advance(now, tick(now));
                state.face(account, head, body);
            }
            Command::LookupActorName(account, actor) => {
                state.advance(now, tick(now));
                state.lookup_actor_name(account, actor);
            }
            Command::NearbyChat(account, line) => {
                state.advance(now, tick(now));
                state.nearby_chat(account, &line, terrain.as_ref(), tick(now));
            }
            Command::Reply(account, packet) => {
                if let Some(player) = state.players.get_mut(&account) {
                    player.send(packet);
                }
            }
            Command::Disconnect(account, reply) => {
                let player = state.players.remove(&account);
                state.refresh_visibility(tick(now));
                if let Some(reply) = reply {
                    let _ = reply.send(player.and_then(|player| player.output));
                }
            }
        }
    }
}

fn valid_spawn(terrain: Option<&Terrain>, (x, y): Tile) -> bool {
    x < 1024 && y < 1024 && terrain.is_none_or(|terrain| terrain.walkable((x, y)))
}

fn map_stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "map loop stopped")
}

/// A live connection's exclusive lease. Its account ID is also its wire actor ID.
pub struct Session<'a> {
    map: &'a MapSessions,
    account: u32,
    active: bool,
}

impl Session<'_> {
    pub fn send(&self, packet: impl Into<Vec<u8>>) -> io::Result<()> {
        self.map.send(Command::Reply(self.account, packet.into()))
    }

    /// Release the account and hand the writer queue back to the connection.
    pub fn release(mut self) -> io::Result<Option<PacketSender>> {
        self.active = false;
        self.map
            .request(|reply| Command::Disconnect(self.account, Some(reply)))
    }

    pub fn restore_position(&self, saved: Option<Tile>) -> io::Result<Tile> {
        self.map
            .request(|reply| Command::Spawn(self.account, saved, reply))
    }

    /// Remove visibility now, but keep the account reserved until the caller saves.
    pub fn finish(&self) -> io::Result<Option<Tile>> {
        self.map
            .request(|reply| Command::Finish(self.account, reply))
    }

    pub fn loaded(&self) -> io::Result<bool> {
        self.map
            .request(|reply| Command::Loaded(self.account, reply))
    }

    pub fn face(&self, head: u16, body: u8) -> io::Result<()> {
        self.map.send(Command::Face(self.account, head, body))
    }

    pub fn lookup_actor_name(&self, actor: u32) -> io::Result<()> {
        self.map.send(Command::LookupActorName(self.account, actor))
    }

    pub fn nearby_chat(&self, line: Vec<u8>) -> io::Result<()> {
        self.map.send(Command::NearbyChat(self.account, line))
    }

    pub fn begin_walk(&self, target: Tile) -> io::Result<Option<Tile>> {
        self.map
            .request(|reply| Command::Walk(self.account, target, reply))
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.map.send(Command::Disconnect(self.account, None));
        }
    }
}

impl MapState {
    fn admit(&mut self, player: Player) -> bool {
        let Entry::Vacant(entry) = self.players.entry(player.appearance.account) else {
            return false;
        };
        entry.insert(player);
        true
    }

    fn finish(&mut self, account: u32, now: Instant, tick: u32) -> Option<Tile> {
        let player = self.players.get_mut(&account)?;
        if std::mem::replace(&mut player.load, LoadState::Entering) == LoadState::Entering {
            return None;
        }
        player.advance(now);
        player.steps.clear();
        let tile = player.tile;
        self.refresh_visibility(tick);
        Some(tile)
    }

    fn loaded(&mut self, account: u32, now: Instant, tick: u32) -> bool {
        self.advance(now, tick);
        let Some(player) = self.players.get_mut(&account) else {
            return false;
        };
        player.send(wire::MAP_LOAD_CONFIRMED.to_vec());
        if std::mem::replace(&mut player.load, LoadState::Loaded) == LoadState::Loaded {
            return false;
        }
        self.refresh_visibility(tick);
        true
    }

    fn begin_walk(
        &mut self,
        account: u32,
        terrain: &Terrain,
        now: Instant,
        tick: u32,
        target: Tile,
    ) -> Option<Tile> {
        self.advance(now, tick);
        let player = self.players.get_mut(&account)?;
        if !player.is_loaded() || !player.steps.is_empty() {
            return None;
        }
        let source = player.tile;
        let route = terrain.route(source, target)?;
        let mut previous = source;
        let mut arrival = now;
        for tile in route {
            let diagonal = tile.0 != previous.0 && tile.1 != previous.1;
            arrival += Duration::from_millis(if diagonal {
                WALK_MILLIS * 14 / 10
            } else {
                WALK_MILLIS
            });
            player.steps.push_back((arrival, tile));
            previous = tile;
        }
        player.send(wire::player_move(tick, source, target).to_vec());

        let packet = player.entry_packet(tick);
        self.send_to_observers(account, packet);
        Some(source)
    }

    fn face(&mut self, account: u32, head: u16, body: u8) {
        let Some(player) = self.players.get_mut(&account) else {
            return;
        };
        if !player.is_loaded() || head > 2 || body > 7 {
            return;
        }
        player.head_direction = head;
        player.direction = body;
        self.send_to_observers(account, wire::player_facing(account, head, body).to_vec());
    }

    fn lookup_actor_name(&mut self, account: u32, actor: u32) {
        let pair = (account.min(actor), account.max(actor));
        if account != actor && !self.visible.contains(&pair) {
            return;
        }
        let Some(target) = self.players.get(&actor).filter(|player| player.is_loaded()) else {
            return;
        };
        let packet = wire::actor_name_card(&target.appearance);
        if let Some(requester) = self.players.get_mut(&account) {
            requester.send(packet.to_vec());
        }
    }

    fn nearby_chat(&mut self, account: u32, line: &[u8], terrain: Option<&Terrain>, tick: u32) {
        let Some(speaker) = self
            .players
            .get_mut(&account)
            .filter(|player| player.is_loaded())
        else {
            return;
        };
        // The wire line starts with the character name. Verify it against the map session.
        let Some(message) = line
            .strip_prefix(speaker.appearance.name.as_bytes())
            .and_then(|rest| rest.strip_prefix(b" : "))
        else {
            return;
        };
        if message.is_empty() || message.contains(&0) {
            return;
        }
        let message = match message {
            [b'|', high, low, rest @ ..] if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {
                rest
            }
            _ => message,
        };
        if let Some(args) = message
            .strip_prefix(b"@warp")
            .filter(|args| args.first().is_none_or(u8::is_ascii_whitespace))
        {
            if let Err(reason) = self.warp(account, args, terrain, tick) {
                self.players
                    .get_mut(&account)
                    .unwrap()
                    .send(wire::nearby_chat_echo(reason));
            }
            return;
        }
        speaker.send(wire::nearby_chat_echo(line));
        self.send_to_observers(account, wire::nearby_chat(account, line));
    }

    fn warp(
        &mut self,
        account: u32,
        args: &[u8],
        terrain: Option<&Terrain>,
        tick: u32,
    ) -> Result<(), &'static [u8]> {
        if self.warp_account != Some(account) {
            return Err(b"Warp is restricted to the configured operator account.");
        }
        let target = warp_destination(args).ok_or(b"Usage: @warp prontera <x> <y>".as_slice())?;
        if !terrain.is_some_and(|terrain| terrain.walkable(target)) {
            return Err(b"Warp destination is not walkable.");
        }

        let packet =
            wire::map_move(START_MAP.as_bytes(), target).expect("start map fits in wire field");
        let player = self.players.get_mut(&account).unwrap();
        player.load = LoadState::Reloading;
        player.steps.clear();
        player.tile = target;
        self.refresh_visibility(tick);
        self.players
            .get_mut(&account)
            .unwrap()
            .send(packet.to_vec());
        Ok(())
    }

    fn send_to_observers(&mut self, account: u32, packet: Vec<u8>) {
        let MapState {
            visible, players, ..
        } = self;
        for &(left, right) in visible.iter() {
            let viewer = if left == account {
                right
            } else if right == account {
                left
            } else {
                continue;
            };
            players.get_mut(&viewer).unwrap().send(packet.clone());
        }
    }
}

fn warp_destination(args: &[u8]) -> Option<Tile> {
    let mut words = std::str::from_utf8(args).ok()?.split_ascii_whitespace();
    let map = words.next()?;
    if map != START_MAP && Some(map) != START_MAP.strip_suffix(".gat") {
        return None;
    }
    let target = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
    words.next().is_none().then_some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};

    fn open(map: &mut MapState, account: u32, tile: Tile) -> Receiver<Vec<u8>> {
        let (sender, receiver) = mpsc::sync_channel(8);
        assert!(map.admit(Player {
            appearance: wire::PlayerAppearance {
                account,
                character: account + 100,
                name: format!("Player{}", account),
                job: 4218,
                hair: 3,
                hair_color: 2,
                sex: 1
            },
            output: Some(sender),
            load: LoadState::Entering,
            tile,
            direction: 4,
            head_direction: 0,
            steps: VecDeque::new(),
        }));
        receiver
    }

    fn packet(receiver: &Receiver<Vec<u8>>, opcode: u16, account: u32, offset: usize) -> Vec<u8> {
        let packet = receiver.try_recv().unwrap();
        assert_eq!(&packet[..2], &opcode.to_le_bytes());
        assert_eq!(&packet[offset..offset + 4], &account.to_le_bytes());
        packet
    }

    #[test]
    fn warp_replaces_a_walk_and_saves_the_new_tile_during_reload() {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write;

        let mut cells = [0; 32 * 4];
        cells[32] = 1;
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&cells).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut cache = Vec::new();
        cache.extend(((28 + compressed.len()) as u32).to_le_bytes());
        cache.extend([1, 0, 0, 0]);
        cache.extend(b"prontera\0\0\0\0");
        cache.extend([32, 0, 4, 0]);
        cache.extend((compressed.len() as u32).to_le_bytes());
        cache.extend(compressed);
        let terrain = Terrain::from_cache(&cache, "prontera").unwrap();
        let mut map = MapState {
            warp_account: Some(7),
            ..MapState::default()
        };
        let now = Instant::now();
        let mover = open(&mut map, 7, (1, 1));
        let watcher = open(&mut map, 8, (2, 1));
        assert!(map.loaded(7, now, 0));
        assert!(map.loaded(8, now, 0));
        for receiver in [&mover, &watcher] {
            assert_eq!(receiver.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
            receiver.try_recv().unwrap();
        }
        map.nearby_chat(8, b"Player8 : @warp prontera 20 1", Some(&terrain), 0);
        assert_eq!(&watcher.try_recv().unwrap()[..2], &[0x8e, 0]);
        assert!(mover.try_recv().is_err());

        map.nearby_chat(7, b"Player7 : @warp prontera 0 1", Some(&terrain), 0);
        assert_eq!(&mover.try_recv().unwrap()[..2], &[0x8e, 0]);
        assert_eq!(map.players[&7].tile, (1, 1));
        assert_eq!(map.begin_walk(7, &terrain, now, 0, (3, 1)), Some((1, 1)));
        mover.try_recv().unwrap();
        watcher.try_recv().unwrap();

        map.nearby_chat(7, b"Player7 : |80@warp prontera 20 1", Some(&terrain), 0);
        packet(&mover, 0x0080, 8, 2);
        assert_eq!(
            mover.try_recv().unwrap(),
            wire::map_move(b"prontera.gat", (20, 1)).unwrap()
        );
        packet(&watcher, 0x0080, 7, 2);
        assert!(!map.players[&7].is_loaded());
        assert!(map.players[&7].steps.is_empty());
        let later = now + Duration::from_secs(1);
        assert_eq!(map.finish(7, later, 1000), Some((20, 1)));
    }

    #[test]
    fn nearby_chat_echoes_and_reaches_only_visible_loaded_peers() {
        let now = Instant::now();
        let mut map = MapState::default();
        let speaker = open(&mut map, 7, (156, 191));
        let nearby = open(&mut map, 8, (170, 191));
        let unloaded = open(&mut map, 9, (156, 191));
        map.nearby_chat(7, b"Player7 : hello", None, 0);
        assert!(speaker.try_recv().is_err());

        assert!(map.loaded(7, now, 0));
        assert!(map.loaded(8, now, 0));
        assert_eq!(speaker.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        assert_eq!(nearby.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        packet(&speaker, 0x09ff, 8, 5);
        packet(&nearby, 0x09ff, 7, 5);

        for invalid in [
            b"Player8 : spoof".as_slice(),
            b"Player7 : ",
            b"Player7 : hidden\0tail",
        ] {
            map.nearby_chat(7, invalid, None, 0);
        }
        assert!(speaker.try_recv().is_err());
        assert!(nearby.try_recv().is_err());

        let line = b"Player7 : hello";
        map.nearby_chat(7, line, None, 0);
        assert_eq!(speaker.try_recv().unwrap(), wire::nearby_chat_echo(line));
        assert_eq!(nearby.try_recv().unwrap(), wire::nearby_chat(7, line));
        assert!(speaker.try_recv().is_err());
        assert!(nearby.try_recv().is_err());
        assert!(unloaded.try_recv().is_err());

        map.players.get_mut(&8).unwrap().tile = (171, 191);
        map.refresh_visibility(0);
        packet(&speaker, 0x0080, 8, 2);
        packet(&nearby, 0x0080, 7, 2);
        map.nearby_chat(7, line, None, 0);
        assert_eq!(speaker.try_recv().unwrap(), wire::nearby_chat_echo(line));
        assert!(nearby.try_recv().is_err());
    }

    #[test]
    fn name_cards_are_sent_only_to_eligible_requesters() {
        let now = Instant::now();
        let mut map = MapState::default();
        let left = open(&mut map, 7, (156, 191));
        let right = open(&mut map, 8, (170, 191));
        map.lookup_actor_name(7, 7);
        assert!(left.try_recv().is_err());

        assert!(map.loaded(7, now, 0));
        assert_eq!(left.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        map.lookup_actor_name(7, 8);
        assert!(left.try_recv().is_err());

        assert!(map.loaded(8, now, 0));
        assert_eq!(right.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        packet(&left, 0x09ff, 8, 5);
        packet(&right, 0x09ff, 7, 5);

        map.lookup_actor_name(7, 8);
        let card = packet(&left, 0x0a30, 8, 2);
        assert_eq!(card.len(), 106);
        assert_eq!(&card[6..13], b"Player8");
        assert!(card[13..].iter().all(|&byte| byte == 0));
        assert!(right.try_recv().is_err());

        map.lookup_actor_name(7, 7);
        let card = packet(&left, 0x0a30, 7, 2);
        assert_eq!(&card[6..13], b"Player7");

        map.players.get_mut(&8).unwrap().tile = (171, 191);
        map.refresh_visibility(0);
        packet(&left, 0x0080, 8, 2);
        map.lookup_actor_name(7, 8);
        map.lookup_actor_name(7, 108);
        assert!(left.try_recv().is_err());
    }

    #[test]
    fn facing_is_sent_only_to_loaded_visible_peers_and_retained_for_new_ones() {
        let now = Instant::now();
        let mut map = MapState::default();
        let actor = open(&mut map, 7, (156, 191));
        let peer = open(&mut map, 8, (157, 191));
        let far = open(&mut map, 9, (180, 191));
        assert!(map.loaded(8, now, 0));
        assert!(map.loaded(9, now, 0));
        assert_eq!(peer.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        assert_eq!(far.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        map.face(7, 2, 7);
        assert!(peer.try_recv().is_err());
        assert!(map.loaded(7, now, 0));
        assert_eq!(actor.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        packet(&actor, 0x09ff, 8, 5);
        packet(&peer, 0x09ff, 7, 5);
        map.face(7, 3, 0);
        map.face(7, 0, 8);
        assert!(peer.try_recv().is_err());
        map.face(7, 2, 7);
        assert_eq!(packet(&peer, 0x009c, 7, 2)[6..], [2, 0, 7]);
        assert!(actor.try_recv().is_err());
        assert!(far.try_recv().is_err());
        map.players.get_mut(&9).unwrap().tile = (158, 191);
        map.refresh_visibility(1);
        let entry = (0..2)
            .map(|_| far.try_recv().unwrap())
            .find(|packet| packet[5..9] == 7u32.to_le_bytes())
            .unwrap();
        assert_eq!(&entry[0x2d..0x2f], &[2, 0]);
        assert_eq!(entry[0x41] & 15, 7);
    }

    #[test]
    fn finishing_saves_only_reached_tiles_and_retires_visibility() {
        let now = Instant::now();
        let mut map = MapState::default();
        let left = open(&mut map, 7, (156, 191));
        let right = open(&mut map, 8, (156, 191));
        assert_eq!(map.finish(8, now, 0), None);
        assert!(map.loaded(7, now, 0));
        assert!(map.loaded(8, now, 0));
        assert_eq!(left.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        assert_eq!(right.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        packet(&left, 0x09ff, 8, 5);
        packet(&right, 0x09ff, 7, 5);
        let player = map.players.get_mut(&8).unwrap();
        player.steps.extend([
            (now + Duration::from_millis(150), (157, 191)),
            (now + Duration::from_millis(300), (158, 191)),
        ]);
        assert_eq!(
            map.finish(8, now + Duration::from_millis(200), 200),
            Some((157, 191))
        );
        packet(&left, 0x0080, 8, 2);
        assert!(map.players.contains_key(&8));
    }

    #[test]
    fn loaded_players_enter_leave_and_reenter_mutual_visibility() {
        let now = Instant::now();
        let mut map = MapState::default();
        let left_rx = open(&mut map, 7, (156, 191));
        let right_rx = open(&mut map, 8, (170, 191));
        assert!(map.loaded(7, now, 0));
        assert_eq!(left_rx.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        assert!(left_rx.try_recv().is_err());
        assert!(map.loaded(8, now, 0));
        assert_eq!(right_rx.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        let entry = packet(&left_rx, 0x09ff, 8, 5);
        assert_eq!(entry.len(), 108);
        assert_eq!(&entry[2..4], &108u16.to_le_bytes());
        assert_eq!(&entry[9..13], &108u32.to_le_bytes());
        assert_eq!(&entry[0x54..0x5b], b"Player8");
        packet(&right_rx, 0x09ff, 7, 5);

        let arrival = now + Duration::from_millis(WALK_MILLIS);
        map.players
            .get_mut(&8)
            .unwrap()
            .steps
            .push_back((arrival, (171, 191)));
        map.advance(arrival, 150);
        packet(&left_rx, 0x0080, 8, 2);
        packet(&right_rx, 0x0080, 7, 2);

        let returned = arrival + Duration::from_millis(WALK_MILLIS);
        map.players
            .get_mut(&8)
            .unwrap()
            .steps
            .push_back((returned, (170, 191)));
        map.advance(returned, 300);
        packet(&left_rx, 0x09ff, 8, 5);
        packet(&right_rx, 0x09ff, 7, 5);

        map.players.remove(&8);
        map.refresh_visibility(300);
        packet(&left_rx, 0x0080, 8, 2);
        let reconnected_rx = open(&mut map, 8, (156, 191));
        assert!(map.loaded(8, returned, 300));
        assert_eq!(reconnected_rx.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        packet(&left_rx, 0x09ff, 8, 5);
        packet(&reconnected_rx, 0x09ff, 7, 5);
        assert!(left_rx.try_recv().is_err());
        assert!(!map.loaded(8, returned, 300));
    }

    #[test]
    fn duplicate_account_cannot_displace_an_existing_actor() {
        let map = MapSessions::start(Instant::now(), None, None).unwrap();
        let admit = |character| {
            let (sender, receiver) = mpsc::sync_channel(8);
            let session = map
                .admit(
                    wire::PlayerAppearance {
                        account: 7,
                        character,
                        name: "Player".into(),
                        job: 0,
                        hair: 0,
                        hair_color: 0,
                        sex: 1,
                    },
                    (1, 2),
                    4,
                    sender,
                )
                .unwrap();
            (session, receiver)
        };
        let (first, first_rx) = admit(107);
        let first = first.unwrap();
        assert!(admit(109).0.is_none());
        assert!(first.loaded().unwrap());
        assert_eq!(first_rx.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
        assert_eq!(first.finish().unwrap(), Some((1, 2)));
        assert!(
            admit(109).0.is_none(),
            "the finishing lease keeps its reservation during the save"
        );
        drop(first);
        let (next, next_rx) = admit(109);
        let next = next.unwrap();
        assert_eq!(next.restore_position(Some((1024, 3))).unwrap(), (1, 2));
        assert_eq!(next.restore_position(Some((4, 3))).unwrap(), (4, 3));
        assert!(next.loaded().unwrap());
        assert_eq!(next_rx.try_recv().unwrap(), wire::MAP_LOAD_CONFIRMED);
    }
}
