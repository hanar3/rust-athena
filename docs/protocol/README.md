# PACKETVER=20260219 packet inventory

The [Rodecomp index](rodecomp-20260219.csv) is a discovery inventory. It covers the union of the client's named packet IDs and frame registrations, including legacy names and 106 unnamed entries. The pinned union has 1,820 unique opcodes. A row establishes that an ID appears in reference data. To establish a supported exchange, trace a sender or receiver for the target client build, match the server's packet layout and state transitions, and verify the result.

## Reproduce the index

Run this from the Rust Athena root with Python 3, Git, and a Rodecomp checkout containing the pinned commit. The script reads Git objects, so uncommitted changes in Rodecomp do not affect the output.

```sh
python3 tools/inventory_rodecomp.py /path/to/rodecomp > /tmp/rodecomp-20260219.csv
diff -u docs/protocol/rodecomp-20260219.csv /tmp/rodecomp-20260219.csv
```

- `aliases` preserves all names associated with an opcode. `prefix_hints` records the likely direction and connection role where the prefix has a clear meaning. Inspect send sites and receive dispatch before treating a hint as confirmed.
- `first_registration_framing` follows Rodecomp's first-insertion lookup. A variable registration's value is Rodecomp's raw variable parameter. It is neither the observed wire length nor a substitute for checking the packet structure.
- `registrations_record_variable_length` preserves each raw tuple in source order. Names without a registration and registrations without a name remain in the inventory. IDs shared across revisions or connection phases need separate exchange records during reconciliation.

Rodecomp revision `ce6d40783aa3a98043a232c28678ae32f9368dd5`. [Packet IDs](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Network/Packets/PacketId.h) · [Registrations](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Network/Packets/PacketRegistrations.inc) · [Lookup implementation](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Network/Packets/PacketLengths.cpp)

rAthena comparison revision `226bd83d39584bc91b6bf133f40bce95aa1f178c`. Apply compile-time conditions and packet-table overrides when reconciling a flow. A textual match in a legacy version block does not establish behavior for this date. [Shared layouts](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/common/packets.hpp) · [Login dispatcher](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/login/loginclif.cpp) · [Map packet table](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif_packetdb.hpp) · [Map layouts](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/packets_struct.hpp)

## Rust Athena coverage baseline

Directions are relative to the server. Multiple opcodes on one line belong to the same exchange. Wire sizes describe the current Rust Athena implementation. See the [codec](../../core/src/protocol/v20260219.rs) and [architecture evidence](../architecture.md) for existing tests and client observations.

| Connection and flow | Inbound | Outbound | Status and persistence |
| --- | --- | --- | --- |
| Login credentials | `0064` (55) | `0ac4` (variable, 224 for one endpoint), `083e` (26) | Client-confirmed success. Local TCP tested wrong-password response. Account lookup and expiring login handoff persist in MariaDB. The catalog contains other login variants to reconcile. |
| Login digest before credentials | `0204` (18) | — | Partial. Consumed when present, without digest validation. |
| Character admission and initial roster | `0065` (17) | Raw 4-byte account ID then `082d` (29), `006b` (variable), `09a0` (6), `020d` (variable), `08b9` (12), or `006c` (3) after the account ID on refusal | Client-confirmed roster and local TCP admission and replay checks. Redeems the login handoff and loads persisted characters. Block list and PIN currently represent empty/disabled states. |
| Character page and keepalive | `09a1` (2), `0187` (6) | `0b72` (variable) for the page | Client-confirmed roster. Fixture checks one character. Special three-record terminal page behavior has a unit test. |
| Character creation | `0a39` (36) | `0b6f` (177), `006e` (3) | Client-confirmed creation and reload. Saved character row. Current creation rules cover selected jobs and validated appearance fields. |
| Character selection | `0066` (3) | `0ac5` (156), `02ca` (3) | Client-confirmed Prontera route. Issues a durable, expiring transfer. Other destinations are missing. |
| Map admission and load | `0436` (23), `007d` (2), `0447` (2) | `0283` (6), `02eb` (13), `0b1b` (2), `0074` (3) | Client-confirmed entry and load. Redeems transfer and uses persisted position when available. Confirm the target framing from Rodecomp before relying on rAthena's historical `0436` entries, which include a 19-byte variant. |
| Map connection maintenance | `0360` (6), `0b1c` (2) | `007f` (6), `0b1d` (2) | Local TCP verified. Uses the process clock. |
| Map startup requests | `01c0` (2), `08c9` (2) | — | Consumed. The pinned rAthena table specifies two bytes for both. Rust Athena currently has an empty catalog. |
| Map movement and actor visibility | `035f` (5) | `0087` (12), `09ff` and `09fd` (variable), `0080` (7) | Client-confirmed self movement. Two-client TCP tested appearance and visibility. Map state is in memory. Position writes on disconnect. |

## Packet codec

The versioned codec uses Deku for multi-field packet bodies and fixed-size replies, including character records and both actor entry variants. Struct fields follow wire order and declare endianness, padding, and sub-byte widths. The read functions still dispatch by opcode and read exactly one body before decoding. The roster functions concatenate each framed reply and its records in arrival order. Opcode-only frames and single scalar reads use standard byte operations.

The migration compared complete encoded packets directly with the previous codec, including rosters of zero through fifteen characters and both actor entry variants. The check also compared login and handoff decoders, truncated input, and bytes left for the next frame. A disposable MariaDB run verified login, map entry, walking, and the return to character select over TCP.

## Movement packet layout

`NotifyPlayerMove` encodes the `0087` opcode and the walk-start tick as little-endian fields, followed by a six-byte `WalkRoute`. The route encodes source X/Y and destination X/Y as four 10-bit values, most-significant bit first, followed by two four-bit sub-tile offsets set to 8. Moving actor entry (`09fd`) shares the route encoder. Fixtures check both packet paths, including coordinates above 511.

Deku derives the wire encoding for both types. The field attributes declare byte order and bit widths, and a shared writer sends the result into the existing fixed-size buffers. The map supplies coordinates within 0–1023 and the fixtures exercise the same write paths used during play.

[Issue #15](https://github.com/hanar3/rust-athena/issues/15) · [rAthena movement encoder](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif.cpp#L2052) · [Rodecomp movement decoder](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameModePackets.cpp#L23653) · [Deku attributes](https://docs.rs/deku/0.20.3/deku/attributes/index.html)

## Map facing

Rodecomp sends `0361` (5) to update head and body direction. The map owner validates both values and sends `009c` (9) to visible observers. Actor entry packets include the current direction for newcomers. Facing is transient state. Codec, visibility, and two-client TCP checks passed. Live Rodecomp verification is pending.

[Issue #11](https://github.com/hanar3/rust-athena/issues/11) · [rAthena direction handler](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif.cpp#L11581) · [Rodecomp direction decoder](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameModePackets.cpp#L23842)

## Player name lookup

Rodecomp sends `CZ_REQNAME2` (`0368`, six bytes) when it needs a name card for an actor, such as when hovering over a nearby player. The request carries the same four-byte actor ID used in map entry packets. The active rAthena table for clients newer than 2018-03-07 registers this opcode for actor-name lookup, overriding historical entries. The player reply is `ZC_ACK_REQNAMEALL2` (`0a30`, 106 bytes). It contains the actor ID, four 24-byte fields for character, party, guild, and position names, and a four-byte title ID. Rust Athena fills the character name and leaves the other metadata zero.

The map owner answers a loaded requester for itself or a visible loaded player. Requests for unknown, unloaded, or out-of-range actors receive no reply. Codec and two-client TCP checks passed, including lookups after range exit and disconnect. Live Rodecomp verification is pending. With two characters in view, hover over each peer and confirm its character name appears.

[Issue #17](https://github.com/hanar3/rust-athena/issues/17) · [rAthena active packet table](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif_shuffle.hpp#L4742) · [rAthena player reply](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif.cpp#L9928) · [Rodecomp name-card handler](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameModeHandlers.cpp#L1861)

## Nearby chat

Rodecomp’s ordinary chat send path uses `00f3`, registered as variable-length under the legacy name `ID_CZ_MOVE_ITEM_FROM_BODY_TO_STORE`. The request carries a little-endian length that includes the four-byte header, then the unterminated byte string `name : message`. The pinned rAthena table also registers `00f3` for chat after earlier registrations for other uses. Match the active client send path when choosing the request opcode.

The server accepts up to 360 line bytes, matching Rodecomp’s receive limit of 361 bytes including the terminating NUL. It validates the name prefix against the loaded character and preserves text bytes, including any inline charset prefix. A valid line is echoed to the speaker with `008e` and sent to visible peers with `008d` and the speaker’s four-byte actor ID. Well-framed lines with an empty message, an embedded NUL, or a mismatched name are ignored. An invalid frame length ends the connection.

Codec and two-client TCP checks passed, including pre-load chat, spoof refusal, and a peer walking out of view. Live Rodecomp verification is pending. In Prontera, send a line while a second player is in view and check that each sees it once. Move the peer out of view and send a second line. Only the speaker should see it.

[Issue #19](https://github.com/hanar3/rust-athena/issues/19) · [Rodecomp send path](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameMode.cpp#L2658) · [rAthena packet table](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif_packetdb.hpp#L497) · [rAthena chat replies](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif.cpp#L11511)

## Same-map warp

Rodecomp handles `ZC_NPCACK_MAPMOVE` (`0091`, 22 bytes) on the current map socket. The reply contains a 16-byte NUL-padded extended map name and two little-endian 16-bit tile coordinates. Sending `prontera.gat` for the current map invokes Rodecomp’s scene reload. Its initialization sends `007d` again, which the map owner uses to publish visibility from the new tile.

An operator enables `@warp prontera <x> <y>` by setting `characters.is_gm` for the intended character. The flag defaults to false and is loaded on map admission. The map owner checks the loaded speaker’s GM flag and destination walkability. A successful warp clears pending steps and removes the actor from view during reload. The final tile is saved by the existing exit path even if the client disconnects before sending `007d`. This flow uses the existing map socket. Apply the character GM migration before running the updated character and map processes. Codec and two-client TCP checks passed. Live Rodecomp verification is pending.

[Issue #21](https://github.com/hanar3/rust-athena/issues/21) · [rAthena map move encoder](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif.cpp#L2155) · [Rodecomp map move handler](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameModePackets.cpp#L12527) · [Rodecomp reload confirmation](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameMode.cpp#L8078)

## Map quit

| Exchange | Client request | Server reply | Behavior and evidence |
| --- | --- | --- | --- |
| Quit from the map | `018a` (4) | `018b` (4), result 0 allows quit and result 1 denies it | Rodecomp sends the request from its Quit action and closes after a successful reply. Rust Athena accepts quit after map load, saves the last reached tile before sending success, and denies the request before load. Codec and local TCP/MariaDB checks passed. A live Rodecomp check is pending. |

[Issue #9](https://github.com/hanar3/rust-athena/issues/9) · [rAthena quit handling](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif.cpp#L11435) · [Rodecomp quit request](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameMode.cpp#L1831) · [Rodecomp acknowledgement handling](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameModePackets.cpp#L26628)

## Return to character select

Rodecomp sends `CZ_RESTART` (`00b2`, three bytes) with type 1. On `ZC_RESTART_ACK` (`00b3`, three bytes) with type 1, it closes the map socket and reconnects to the advertised character endpoint using the original account ID, both login IDs, and account sex. Rust Athena saves the last reached tile, creates a 60-second, single-use character handoff, and releases the map session before the writer sends success. The server waits for the client to close. Rodecomp processes transport EOF before dispatching buffered packets, so closing immediately after the acknowledgement can cause a disconnect. A type 1 request before map load or from a legacy transfer receives `018b` with result 1. Other request types are consumed. Type 0 is the respawn path and still needs an implementation.

The codec and local TCP/MariaDB checks covered switching between two characters, returning to the saved tile, replay refusal, old transfer rows, and a competing login. Live Rodecomp verification is pending. Apply the map return credentials migration, start the three roles with Prontera walkability enabled, walk to a new tile, and choose Character Select from the Esc menu. Select a second character, repeat the return, and select the first character to verify its saved position.

[Issue #13](https://github.com/hanar3/rust-athena/issues/13) · [rAthena restart handling](https://github.com/rathena/rathena/blob/226bd83d39584bc91b6bf133f40bce95aa1f178c/src/map/clif.cpp#L11832) · [Rodecomp acknowledgement](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/GameModePackets.cpp#L24491) · [Rodecomp character reconnect](https://github.com/rodecomp/rodecomp/blob/ce6d40783aa3a98043a232c28678ae32f9368dd5/Source/Client/Mode/LoginMode.cpp#L3656)

## Reconciliation workflow

Start with one exchange, then trace its client send and receive paths, rAthena's active packet registration and handler, and our implementation. Record framing, state transitions, refusal behavior, and which values must survive restarts. File a contributor-ready issue for behavior that is missing or partial, and link the implementing PR and verification result back to the inventory notes. Preserve reference disagreements until they are resolved by target-version behavior. An opcode with no reviewed exchange is unresolved, even when both references name it.
