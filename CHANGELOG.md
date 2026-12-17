# Changelog

## 0.4.0 — Bluetooth RFCOMM spike (Linux)

- **Transport abstraction:** peer sessions are now a boxed byte stream;
  framing/ECDH/AES-GCM/acks/outbox/file chunks are transport-agnostic.
  TCP behaviour unchanged (two-node loopback re-verified, ✓✓).
- **Linux RFCOMM listen + dial** via raw `AF_BLUETOOTH` sockets (no new
  deps): `MSHWISPER_BT=1` listens on channel 22,
  `MSHWISPER_BT_PEER=AA:BB:CC:DD:EE:FF` dials a paired device with
  backoff redial. Same register/dedupe path as LAN — one session per
  peer even if reachable on both.
- **Header BT count is real** (live RFCOMM sessions, LISTENING/off
  states), operators show β for BT peers.
- Honest limits: discovery is manual (SDP browse next), pairing is
  OS-owned, Windows `AF_BTH` + Termux BT not implemented, needs real
  adapter + BlueZ (VM needs USB passthrough). No adapter = fails soft,
  LAN unaffected. Not yet live-tested BT-to-BT (no adapter on dev box).

## 0.3.0 — neon TUI release

Terminal take on the concept art: cyan/violet on near-black, tower-logo
header (WiFi Mesh / BT Mesh / Encrypted / live clock), channels with
message counts, operators with transport icons, mesh stats panel,
commands panel with descriptions, transfers panel, inline file-transfer
cards in the feed, `/cmd broadcast` styling, delivery ticks, keybinding
footer. Responsive: panels drop on narrow terminals.

Honest data only:
- **BT Mesh reads 0 peers / planned** — Bluetooth transport is not
  implemented yet; nothing is faked.
- **Latency (avg) is measured** ping/pong RTT (smoothed), or `—` until
  a peer answers. Old peers never pong, so they show `—`.
- **Mesh Quality** = connected share of seen peers; `—` when searching.
- Transfer speed/ETA are measured from offer time and bytes moved.
- Clock/uptime tick at 1 fps; otherwise redraw-on-change as in 0.2.

All 0.2 no-drop fixes kept. Verified: unit tests, two-node loopback
chat with ✓✓, `/cmd`, 28.6 MB file byte-identical, narrow-terminal
renders (80x24, 56x18).

## 0.2.0 — no-drop release

### Fixed (the drops)
- **Duplicate-connection race killed messages silently.** Both peers used to
  dial *and* accept, so two sessions raced and the cipher map was overwritten
  by whichever handshake landed last; messages under the other key failed
  decryption and vanished. Now exactly one side dials (smaller node id),
  the cipher lives on the connection, and sessions are generation-tagged so
  a dying loop can't evict its live replacement.
- **No reconnect.** A dead TCP session with live UDP Hellos meant "known
  forever, messages vanish forever". Peers are now redialled with jittered
  backoff, with keepalive pings and a read timeout to detect silent death.
- **Delivery ticks lied.** Acks were built then thrown away; ✓✓ could never
  happen. Chat now gets a real encrypted ack on the same session.
- **Offline chat vanished.** Messages sent with nobody connected are queued
  in a bounded outbox and flushed when a session comes up (`·` = queued).
- **File transfer hangs + plaintext + bloat.** Empty files and exact
  64 KiB multiples never terminated; chunks went plaintext as a JSON byte
  array (~4x bloat). Chunks are now encrypted like chat, base64 inside
  (~33% overhead), on a low-priority queue so chat preempts them.
  Peer-supplied filenames are sanitized (no `../../` escapes from Downloads).
- **Head-of-line blocking.** Broadcast held locks across sends and one slow
  peer stalled everyone; sends are now per-peer with bounded waits.
- **Discovery fragility.** Broadcast target was computed once at startup;
  it's recomputed every beacon, sent to directed + limited + loopback,
  answered with a unicast reply, and the listen socket uses SO_REUSEADDR.
- Handshake hardening: timeouts, expected-node check, low-order key
  rejection, nickname exchanged in the handshake, 1 MiB frame cap.

### Faster / cleaner
- TUI redraws only on change (was: full snapshot + redraw every 16 ms
  forever). Idle CPU ≈ 0 — big on Termux.
- Honest status: `● ONLINE · n connected` / `◐ RECONNECTING` / `○ SEARCHING`,
  per-operator connected/reconnecting dots, responsive layout (side columns
  drop on narrow terminals), transient status messages, cleaner help.
- CLI: `mshwisper [nickname]`, `--help`, `--version`, env overrides
  (`MSHWISPER_NICK`, `MSHWISPER_TCP_PORT`, `MSHWISPER_DISCOVERY_PORT`,
  `MSHWISPER_PEER=ip:port` seed dial for VPN/no-broadcast networks).
- Buffered, batched frame writes; unused dependencies removed.

### Verified
- Unit tests: dialer rule, backoff, base64, filename sanitization,
  exact-multiple/empty file termination.
- Two-node loopback: chat both ways with ✓✓, `/cmd`, 128 KiB + empty file
  byte-identical, kill peer → RECONNECTING → restart → queued message
  flushed and acked.
