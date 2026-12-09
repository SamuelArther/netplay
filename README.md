# netplay

> The shared online multiplayer for **[fROM0](https://github.com/SamuelArther/fROM0)**, Samuel's family of from-scratch emulators. Website: https://samuelarther.github.io/fROM0/ · Status: server live, client library done, being wired into each emulator

Online multiplayer for Samuel's emulators, using **rollback** (the same idea
as GGPO, used by fighting games). Up to 4 players. The emulator only sends
button presses over the internet, never video or sound, so it uses almost
no bandwidth.

Two parts:

| folder    | what                                                                      |
|-----------|---------------------------------------------------------------------------|
| `server/` | The matchmaker, a Cloudflare Worker live at **https://netplay.sambonius.net** |
| `client/` | The Rust crate `netplay` that emulators use                               |

## How a game gets connected

```
 Samuel's emulator                 netplay.sambonius.net              friend's emulator
 -----------------                 ---------------------              -----------------
 ask STUN "what's my address?"                                        (same)
 open WebSocket /create   ----->   makes room OREO-4827
                          <-----   "room OREO-4827"
 hello (emu, version,     ----->
 ROM SHA-1, input size)   <-----   welcome, you're slot 0
                                                           <-----     WebSocket /join/OREO-4827 + hello
                                   checks the ROM matches! ----->     welcome, you're slot 1
 "here are my addresses"  <---->   passes notes along      <---->     "here are mine"
 host presses start       ----->   start (same settings)   ----->
 ============ hole punching: both fire UDP "Punch" packets at each other ============
 got "PunchAck"? -> direct UDP.  No answer after 3 s? -> use the relay (packets go through the server)
 ============ the game: rollback session sends inputs ~60 times a second ============
```

**Hole punching** works because a home router lets replies in once you've
sent something out. When both players send at the same time, both routers
open up. It works for most homes. Some strict networks (some phone hotspots,
school/office networks) block it; then the **relay** takes over
automatically. The relay adds a little lag but always works.

## Rollback in one paragraph

Waiting for your friend's buttons every frame would feel laggy, so the
session **guesses** (they're probably still holding the same buttons) and
keeps going. When their real buttons arrive and the guess was wrong, it
**loads a save state** from just before the mistake, **re-runs** those frames
with the right buttons (no picture, no sound) and carries on, all within one
frame. Every second both sides compare a **fingerprint** (hash) of the whole
emulator state; if they ever differ, the game stops with a "desync" error
instead of quietly turning into two different games.

## Using it from an emulator

The emulator implements one trait. Everything must be **deterministic**:
same state + same inputs = exactly the same result, on every computer.

```rust
impl netplay::Emulator for MyEmu {
    fn save_state(&mut self) -> Vec<u8> { /* whole machine as bytes */ }
    fn load_state(&mut self, state: &[u8]) { /* go back to it */ }
    fn run_frame(&mut self, inputs: &[Vec<u8>], replaying: bool) {
        // inputs[slot] = that player's buttons for this frame.
        // replaying == true: re-running after a rollback, so skip video + audio.
    }
    // optional: fn state_hash(&mut self) -> u64 (default hashes save_state)
}
```

Hosting:

```rust
use netplay::*;
let game = GameInfo::new("psxp", env!("CARGO_PKG_VERSION"), &disc_bytes, 2);
let mut lobby = Lobby::create(LobbyOptions { name: "Samuel".into(), ..Default::default() }, &game)?;
println!("tell your friend: {}", lobby.code());          // e.g. OREO-4827
lobby.wait_for_players(2, Duration::from_secs(300))?;    // or call lobby.poll() every frame in a lobby screen
lobby.start_game(GameConfig::default())?;
let start = lobby.wait_for_start(Duration::from_secs(10))?;
let (transport, cfg) = lobby.connect(&start)?;           // hole punching happens here
let mut session = Session::new(cfg, transport)?;
```

Joining is the same but `Lobby::join(options, &game, "OREO-4827")` and no
`start_game`. Then, once per frame (60 times a second):

```rust
match session.advance(&mut emu, &my_buttons)? {
    Advance::Ran { .. } => { /* show the new frame, play its sound */ }
    Advance::Waiting(_) => { /* show the last frame again */ }
}
```

`advance` returns an error if the game desyncs, someone quits
(`session.quit()`), or a player goes silent for 10 seconds.

### Settings (`GameConfig`, picked by the host)

| setting          | default | meaning |
|------------------|---------|---------|
| `input_delay`    | 2       | your own presses take effect this many frames later; gives them time to travel, so fewer rollbacks |
| `max_prediction` | 8       | most frames to run on guesses before waiting for the others |
| `hash_interval`  | 60      | compare fingerprints every this many frames |

## Files in `client/src`

| file           | what |
|----------------|------|
| `session.rs`   | the rollback brain: guessing, rollbacks, stalling, time sync, desync check |
| `packet.rs`    | the tiny UDP packet format (inputs + acks + fingerprint, re-sent until acknowledged, so lost packets don't matter) |
| `transport.rs` | `Transport` trait, `SimNet` (pretend network with lag/loss for tests), `Lossy` (make a real one worse on purpose) |
| `stun.rs`      | asks a STUN server (Cloudflare's) for our internet address |
| `signaling.rs` | WebSocket to the matchmaker, on a background thread |
| `lobby.rs`     | rooms, address swapping, hole punching, `NetTransport` (UDP direct + relay fallback) |
| `testing.rs`   | `CounterGame`, a strict pretend emulator, plus the "perfect run" reference |

## Tests

```
cd client
cargo test                      # everything
NETPLAY_SKIP_LIVE=1 cargo test  # everything except the live-server test
```

* **Unit tests** (packet format, STUN parsing, server messages, input log...).
* **`tests/sim.rs`**: whole games over the pretend network: lag, jitter
  (packets out of order), 10-35% packet loss, duplicates, one-sided lag,
  4 players, a player missing from the middle slot, a late starter, a player
  running too fast (time sync), a deliberate desync, disconnects, quitting,
  garbage packets. Every fingerprint is compared to a perfect offline run.
  (Checked: switching rollbacks off makes 10 of these fail.)
* **`tests/net.rs`**: a mock matchmaker written in Rust on 127.0.0.1, real
  UDP + WebSockets + threads, packets deliberately lost/delayed: direct, relay
  only, 3 players with mixed paths, and the lobby errors (wrong game, wrong
  version, no such room, not host, already started).
* **`tests/live.rs`**: two players on this PC through the real
  netplay.sambonius.net and Cloudflare STUN: direct and relay. Skips itself
  if offline.

What can't be tested from one computer: punching between two *different*
houses. That needs a real friend.

## Testing between two real networks: netplay-probe

`client/examples/netplay-probe.rs` is a tiny console program for trying
netplay between two real computers (no Rust needed on the other one).
`netplay-probe host` makes a room and shows the code; `netplay-probe join CODE`
joins (or double-click it and type H / the code). Both play `CounterGame`
for about 60 seconds through the real matchmaker, STUN and hole punching,
then print: connection type (DIRECT or RELAY), a router check (two STUN
servers: same outside port = friendly router, different = "symmetric", which
usually needs the relay), ping, packet loss, rollbacks, and IN SYNC / DESYNC.
The result is also appended to `netplay-probe-log.txt` next to the exe.

Build a self-contained exe (only uses DLLs every Windows PC has):

```
cd client
set RUSTFLAGS=-C target-feature=+crt-static
cargo build --release --example netplay-probe
```

Note: the ping is measured at game speed (packets go out once per frame), so
it never reads below about 17 ms even on the same computer.

## The server

`server/index.js`, deployed with `bash server/deploy.sh` (reads the
Cloudflare token from the environment; it's never written to a file).
`node server/test-live.mjs` checks the live server.

**Limits, to keep it free** (Samuel's rule): each person (internet address) can
start **one online game every 15 minutes**, and make at most 10 rooms every 15
minutes. A player who's too soon gets a `too_soon` error saying how many minutes
are left. The limits live in a small `Limits` Durable Object per address that
forgets everything after 15 quiet minutes. The server runs on Cloudflare's free
plan, so it can never cost money; past the free limits it just stops answering.
Test runs skip the 15-minute rule with a secret pass (`NETPLAY_TEST_KEY`, kept
only in Cloudflare and a local environment variable, never in this repo).
`NETPLAY_TEST_LIMIT=1 node server/test-live.mjs` also checks the limit itself
(it uses up your own game for 15 minutes).

Protocol: JSON text messages for control (`hello`, `signal`, `start`, `ping`
from clients; `room`, `welcome`, `joined`, `left`, `signal`, `start`,
`error`, `pong` from the server). Binary messages are relayed game packets:
the first byte is the player slot it's **for** (255 = everyone else); the
server swaps it for the slot it came **from**. Error codes: `no_room`,
`wrong_game`, `wrong_version`, `wrong_emu`, `wrong_input`, `full`, `started`,
`host_left`, `protocol`, `bad_hello`, `not_host`.

**Free plan limit:** relayed packets count against Cloudflare's Durable
Object quota (WebSocket messages count 20 per request, 100k requests a day,
so about 2 million relayed packets a day). A 2-player relayed game sends
about 120 a second, so roughly 4-5 hours of relayed play a day. Direct games
don't use the server at all once connected.

## Next

1. Wire into **PSXP** first (it already has save states on F5/F9): implement
   `Emulator`, add a lobby screen, check it's deterministic (two copies
   running the same inputs must give the same `state_hash`).
2. Then **Mode7**.

## How it's made

**Samuel is the author.** fROM0 and everything in it are his ideas: which consoles to build and in what order, the rules (every accuracy test must pass, a clean-room BIOS, no ROMs in the repo, sharp pixels, own-view netplay), the features, and the design. He reviews the results and catches the bugs.

The code is written with **[Claude Code](https://claude.com/claude-code)** (AI coding agents) working under his rules. A change only lands when the full test suite passes in a clean copy of the code. For the whole mission, see the **[fROM0 README](https://github.com/SamuelArther/fROM0#readme)**.

## License

**GPL-3.0** (see [LICENSE](LICENSE)). You're free to use, study, share and change it. If you share a version built on it, it has to stay under the GPL with its full source code, and it has to keep the "© fROM0, Samuel Arther 2026" copyright. Nobody can turn it into a closed-source product or pass it off as their own.

---

© fROM0, Samuel Arther 2026
