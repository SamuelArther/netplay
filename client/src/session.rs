//! The rollback session: the brain of netplay.
//!
//! ## The big idea (rollback, like GGPO)
//!
//! Waiting for your friend's buttons every single frame would make the game
//! feel laggy. So instead we **guess**: if we don't have their input for a
//! frame yet, we pretend they're still holding whatever they held last time,
//! and keep playing. Most of the time the guess is right (people hold
//! buttons for many frames).
//!
//! When their real input finally arrives and it's *different* from our
//! guess, we **roll back**: load the save state from just before the wrong
//! guess, and quickly re-run the frames with the right input (without
//! showing them or playing their sound). Then carry on. It all happens
//! inside one frame, so you just see the other player "snap" a tiny bit.
//!
//! ## Other jobs this file does
//!
//! * **Input delay**: your own button press is used a couple of frames
//!   later (default 2). That gives it time to reach the other player so
//!   fewer guesses are needed.
//! * **Stalling**: we never guess more than `max_prediction` frames ahead.
//!   If the other player is that far behind, we wait for them.
//! * **Time sync**: if we keep being ahead of the other player, we pause for
//!   a frame or two now and then so both run at the same spot.
//! * **Desync check**: every `hash_interval` frames both sides take a
//!   fingerprint (hash) of the whole emulator state. Once all inputs up to
//!   that frame are known for sure, the fingerprints must match. If not, the
//!   games drifted apart (a "desync") and we stop with an error instead of
//!   letting two different games continue.
//!
//! ## Frame numbers
//!
//! "Frame f" means the f-th call to `run_frame` (starting at 0). "The state
//! at frame f" means the emulator after running frames 0..f-1, right before
//! running frame f.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use crate::packet::{InputPacket, MAX_FRAMES_PER_PACKET, Packet};
use crate::transport::Transport;

/// What an emulator has to offer for netplay. All four must be
/// **deterministic**: the same state + same inputs must always produce
/// exactly the same next state, on every computer.
pub trait Emulator {
    /// Take a save state (the whole machine, as bytes).
    fn save_state(&mut self) -> Vec<u8>;
    /// Go back to a save state made by `save_state`.
    fn load_state(&mut self, state: &[u8]);
    /// Run one frame. `inputs[slot]` = the buttons for player `slot`
    /// (every entry has the same length; empty slots are all zeros).
    /// `replaying` = true while re-running frames after a rollback: skip
    /// drawing the screen and playing sound for those.
    fn run_frame(&mut self, inputs: &[Vec<u8>], replaying: bool);
    /// A fingerprint of the current state, used to catch desyncs. The
    /// default hashes the save state, which is always correct but a bit
    /// slow; an emulator can override it to hash just RAM, for example.
    fn state_hash(&mut self) -> u64 {
        fnv1a64(&self.save_state())
    }
}

/// FNV-1a: a simple, fast hash. Same bytes = same number, everywhere.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Settings for a session. Every player must use the same values (the host
/// picks them and the lobby hands them out), except `local_slot`.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// Which player slots are in the game, e.g. [0, 1]. Slots that aren't
    /// listed get all-zero input.
    pub slots: Vec<u8>,
    /// Which of those is us.
    pub local_slot: u8,
    /// Bytes of input per player per frame (1 for NES, 2 for SNES...).
    pub input_size: usize,
    /// How many frames later our own presses take effect.
    pub input_delay: u32,
    /// The most frames we'll run on guessed input before waiting.
    pub max_prediction: u32,
    /// Compare state fingerprints every this many frames.
    pub hash_interval: u32,
    /// Give up on a player after this many `advance` calls without hearing
    /// from them (600 = 10 seconds at 60 fps).
    pub disconnect_ticks: u32,
    /// Pause now and then to stay level with the other players.
    pub time_sync: bool,
}

impl SessionConfig {
    /// Sensible defaults: 2 frames delay, guess up to 8 ahead,
    /// check for desyncs once a second.
    pub fn new(slots: &[u8], local_slot: u8, input_size: usize) -> Self {
        SessionConfig {
            slots: slots.to_vec(),
            local_slot,
            input_size,
            input_delay: 2,
            max_prediction: 8,
            hash_interval: 60,
            disconnect_ticks: 600,
            time_sync: true,
        }
    }

    fn check(&self) -> Result<(), SessionError> {
        let bad = |m: &str| Err(SessionError::BadConfig(m.to_string()));
        let mut sorted = self.slots.clone();
        sorted.sort();
        sorted.dedup();
        if sorted.len() != self.slots.len() {
            return bad("a slot is listed twice");
        }
        if self.slots.iter().any(|&s| s >= 255) {
            return bad("slot 255 is reserved");
        }
        if !self.slots.contains(&self.local_slot) {
            return bad("local_slot is not in slots");
        }
        if self.input_size == 0 || self.input_size > 64 {
            return bad("input_size must be 1..=64");
        }
        if self.hash_interval == 0 {
            return bad("hash_interval must be at least 1");
        }
        if self.input_delay + self.max_prediction == 0 {
            return bad("input_delay and max_prediction can't both be 0");
        }
        Ok(())
    }
}

/// What happened during one `advance` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Advance {
    /// We ran frame `frame` (show its picture and play its sound).
    /// `rolled_back` = how many older frames were re-run first (0 = none).
    Ran { frame: u32, rolled_back: u32 },
    /// We didn't run a frame this time. Show the last picture again.
    Waiting(WaitReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    /// Too far ahead of another player's known inputs; waiting for them.
    Peers,
    /// Pausing a moment to stay level with the others (time sync).
    TimeSync,
}

/// Why a session stopped for good.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// The games drifted apart: at `frame` our fingerprint was `local` but
    /// player `slot` had `remote`.
    Desync { frame: u32, local: u64, remote: u64, slot: u8 },
    /// Haven't heard from player `slot` for too long.
    Disconnected { slot: u8 },
    /// Player `slot` left on purpose.
    PeerQuit { slot: u8 },
    /// The settings don't make sense.
    BadConfig(String),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Desync { frame, local, remote, slot } => write!(
                f,
                "desync at frame {frame}: our state {local:016x}, player {} has {remote:016x}",
                slot + 1
            ),
            SessionError::Disconnected { slot } => write!(f, "lost connection to player {}", slot + 1),
            SessionError::PeerQuit { slot } => write!(f, "player {} left the game", slot + 1),
            SessionError::BadConfig(m) => write!(f, "bad netplay settings: {m}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Counters, handy for a debug overlay and for tests.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    /// Frames run for real (not counting replays).
    pub frames: u32,
    /// How many times we rolled back.
    pub rollbacks: u32,
    /// Total frames re-run because of rollbacks.
    pub replayed_frames: u64,
    /// The biggest single rollback, in frames.
    pub max_rollback: u32,
    /// `advance` calls that waited for other players.
    pub peer_waits: u32,
    /// `advance` calls that paused for time sync.
    pub sync_waits: u32,
    pub packets_sent: u64,
    pub packets_received: u64,
    /// Packets we couldn't use (garbage, wrong sender...).
    pub bad_packets: u64,
    /// Desync checks that passed.
    pub hashes_checked: u32,
}

/// One player's inputs we know for sure, for frames base, base+1, ...
/// (no gaps: everything before `next()` is known).
struct InputLog {
    base: u32,
    frames: VecDeque<Vec<u8>>,
}

impl InputLog {
    fn next(&self) -> u32 {
        self.base + self.frames.len() as u32
    }
    fn get(&self, f: u32) -> Option<&Vec<u8>> {
        if f < self.base { None } else { self.frames.get((f - self.base) as usize) }
    }
    fn last(&self) -> Option<&Vec<u8>> {
        self.frames.back()
    }
    fn push(&mut self, input: Vec<u8>) {
        self.frames.push_back(input);
    }
    /// Forget frames before `f`, but always keep the newest one (it's what
    /// we guess with).
    fn prune_before(&mut self, f: u32) {
        while self.base < f && self.frames.len() > 1 {
            self.frames.pop_front();
            self.base += 1;
        }
    }
}

/// What we know about one other player.
struct Peer {
    slot: u8,
    /// They have all OUR inputs for frames before this.
    acked: u32,
    /// The newest frame number they told us they were on.
    last_frame: Option<u32>,
    /// How far ahead of us they think they are.
    remote_adv: i32,
    /// `advance` calls since we last heard from them.
    silent: u32,
    /// Fingerprints they sent that we can't check yet.
    hashes: BTreeMap<u32, u64>,
    /// The newest of their fingerprints we've already checked. They repeat
    /// it in every packet until a newer one is ready; count it only once.
    last_checked: u32,
    // time sync running totals
    sum_local: i64,
    sum_remote: i64,
}

/// Saved before running a frame that used at least one guessed input.
struct Record {
    state: Vec<u8>,
    used: Vec<Vec<u8>>,
}

/// A rollback netplay session. Call [`Session::advance`] once per frame
/// tick (60 times a second for most consoles).
pub struct Session<T: Transport> {
    cfg: SessionConfig,
    transport: T,
    num_slots: usize,
    logs: Vec<Option<InputLog>>,
    peers: Vec<Peer>,
    /// The next frame to run.
    current: u32,
    records: BTreeMap<u32, Record>,
    rollback_to: Option<u32>,
    pending_hashes: BTreeMap<u32, u64>,
    final_hashes: BTreeMap<u32, u64>,
    failed: Option<SessionError>,
    stats: Stats,
    sync_samples: u32,
    skip_ticks: u32,
    zero: Vec<u8>,
}

const KEEP_HASHES: usize = 64;
const SYNC_WINDOW: u32 = 60;
const MAX_SYNC_SKIP: u32 = 8;
/// Keep packets under the relay's 1400-byte limit even for big inputs.
const MAX_INPUT_BYTES_PER_PACKET: usize = 1150;

impl<T: Transport> Session<T> {
    pub fn new(cfg: SessionConfig, transport: T) -> Result<Self, SessionError> {
        cfg.check()?;
        let num_slots = *cfg.slots.iter().max().unwrap() as usize + 1;
        let zero = vec![0u8; cfg.input_size];
        let mut logs: Vec<Option<InputLog>> = (0..num_slots).map(|_| None).collect();
        for &s in &cfg.slots {
            // Frames before the input delay have no real presses yet: they're
            // all zeros, and everyone knows that already.
            let frames = (0..cfg.input_delay).map(|_| zero.clone()).collect();
            logs[s as usize] = Some(InputLog { base: 0, frames });
        }
        let peers = cfg
            .slots
            .iter()
            .filter(|&&s| s != cfg.local_slot)
            .map(|&slot| Peer {
                slot,
                acked: cfg.input_delay,
                last_frame: None,
                remote_adv: 0,
                silent: 0,
                hashes: BTreeMap::new(),
                last_checked: 0,
                sum_local: 0,
                sum_remote: 0,
            })
            .collect();
        Ok(Session {
            cfg,
            transport,
            num_slots,
            logs,
            peers,
            current: 0,
            records: BTreeMap::new(),
            rollback_to: None,
            pending_hashes: BTreeMap::new(),
            final_hashes: BTreeMap::new(),
            failed: None,
            stats: Stats::default(),
            sync_samples: 0,
            skip_ticks: 0,
            zero,
        })
    }

    /// The next frame that will run. Also: how many frames have run.
    pub fn current_frame(&self) -> u32 {
        self.current
    }

    /// Every frame before this one has 100% known inputs from everybody.
    pub fn confirmed_frame(&self) -> u32 {
        self.min_all()
    }

    pub fn local_slot(&self) -> u8 {
        self.cfg.local_slot
    }

    pub fn config(&self) -> &SessionConfig {
        &self.cfg
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Recent checked-for-sure fingerprints: frame -> hash.
    pub fn final_hashes(&self) -> &BTreeMap<u32, u64> {
        &self.final_hashes
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// The error that stopped the session, if it stopped.
    pub fn error(&self) -> Option<&SessionError> {
        self.failed.as_ref()
    }

    /// Say goodbye to everyone (sent a few times in case some get lost).
    pub fn quit(&mut self) {
        let bytes = Packet::Quit.encode(self.cfg.local_slot);
        for _ in 0..3 {
            for p in &self.peers {
                self.transport.send(p.slot, &bytes);
            }
        }
    }

    /// Do one frame tick: read packets, roll back if needed, run the next
    /// frame (if allowed), send our inputs. `local_input` = our buttons
    /// right now (`input_size` bytes).
    pub fn advance<E: Emulator>(&mut self, emu: &mut E, local_input: &[u8]) -> Result<Advance, SessionError> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        if local_input.len() != self.cfg.input_size {
            return Err(SessionError::BadConfig(format!(
                "local input is {} bytes, expected {}",
                local_input.len(),
                self.cfg.input_size
            )));
        }

        self.poll();
        for i in 0..self.peers.len() {
            self.peers[i].silent += 1;
            if self.peers[i].silent > self.cfg.disconnect_ticks {
                let slot = self.peers[i].slot;
                self.fail(SessionError::Disconnected { slot });
            }
        }
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }

        // 1. Fix up the past if a guess turned out wrong.
        let mut rolled_back = 0;
        if let Some(from) = self.rollback_to.take() {
            rolled_back = self.replay(emu, from);
        }

        // 2. Run the next frame, unless we must wait.
        let result = if self.skip_ticks > 0 {
            self.skip_ticks -= 1;
            self.stats.sync_waits += 1;
            Advance::Waiting(WaitReason::TimeSync)
        } else if self.current >= self.min_remote().saturating_add(self.cfg.max_prediction) {
            self.stats.peer_waits += 1;
            Advance::Waiting(WaitReason::Peers)
        } else {
            let f = self.current;
            let local = self.cfg.local_slot as usize;
            let log = self.logs[local].as_mut().unwrap();
            debug_assert_eq!(log.next(), f + self.cfg.input_delay);
            log.push(local_input.to_vec());

            let (inputs, guessed) = self.inputs_for(f);
            if guessed {
                self.records.insert(f, Record { state: emu.save_state(), used: inputs.clone() });
            }
            emu.run_frame(&inputs, false);
            self.current += 1;
            self.stats.frames += 1;
            self.maybe_hash(emu, self.current);
            self.time_sync();
            Advance::Ran { frame: f, rolled_back }
        };

        // 3. Check fingerprints, tell everyone our inputs, tidy up.
        self.finalize_hashes();
        self.send_all();
        self.prune();
        match &self.failed {
            Some(e) => Err(e.clone()),
            None => Ok(result),
        }
    }

    // ---- receiving ----------------------------------------------------------

    fn poll(&mut self) {
        while let Some((from, bytes)) = self.transport.recv() {
            let Ok((header_from, packet)) = Packet::decode(&bytes) else {
                self.stats.bad_packets += 1;
                continue;
            };
            let Some(pi) = self.peers.iter().position(|p| p.slot == from) else {
                self.stats.bad_packets += 1;
                continue;
            };
            if header_from != from {
                self.stats.bad_packets += 1;
                continue;
            }
            self.stats.packets_received += 1;
            self.peers[pi].silent = 0;
            match packet {
                Packet::Input(p) => self.on_input(pi, p),
                Packet::Quit => self.fail(SessionError::PeerQuit { slot: from }),
                // hole punching is the transport's business
                Packet::Punch { .. } | Packet::PunchAck { .. } => {}
            }
        }
    }

    fn on_input(&mut self, pi: usize, p: InputPacket) {
        if p.input_size as usize != self.cfg.input_size {
            self.stats.bad_packets += 1;
            return;
        }
        let slot = self.peers[pi].slot as usize;
        {
            let peer = &mut self.peers[pi];
            peer.acked = peer.acked.max(p.ack);
            peer.last_frame = Some(peer.last_frame.map_or(p.frame, |f| f.max(p.frame)));
            peer.remote_adv = p.advantage as i32;
        }
        for i in 0..p.count() {
            let f = p.start.wrapping_add(i as u32);
            let next = self.logs[slot].as_ref().unwrap().next();
            if f != next {
                continue; // already have it (or a gap; it'll be re-sent)
            }
            let input = p.frame_input(i).to_vec();
            if f < self.current {
                // We already ran this frame with a guess. Was the guess right?
                let guess_ok = self.records.get(&f).is_some_and(|r| r.used[slot] == input);
                if !guess_ok {
                    self.rollback_to = Some(self.rollback_to.map_or(f, |r| r.min(f)));
                }
            }
            self.logs[slot].as_mut().unwrap().push(input);
        }
        if p.hash_frame != 0 {
            self.on_remote_hash(pi, p.hash_frame, p.hash);
        }
    }

    fn on_remote_hash(&mut self, pi: usize, frame: u32, hash: u64) {
        if let Some(&mine) = self.final_hashes.get(&frame) {
            if mine == hash {
                self.count_check(pi, frame);
            } else {
                let slot = self.peers[pi].slot;
                self.fail(SessionError::Desync { frame, local: mine, remote: hash, slot });
            }
        } else if self.final_hashes.last_key_value().is_none_or(|(&k, _)| frame > k) {
            self.peers[pi].hashes.insert(frame, hash);
        }
    }

    fn count_check(&mut self, pi: usize, frame: u32) {
        if frame > self.peers[pi].last_checked {
            self.peers[pi].last_checked = frame;
            self.stats.hashes_checked += 1;
        }
    }

    // ---- running frames -----------------------------------------------------

    /// The inputs for frame `f` (known or guessed) and whether any were guessed.
    fn inputs_for(&self, f: u32) -> (Vec<Vec<u8>>, bool) {
        let mut guessed = false;
        let mut out = Vec::with_capacity(self.num_slots);
        for log in &self.logs {
            match log {
                None => out.push(self.zero.clone()),
                Some(log) => match log.get(f) {
                    Some(v) => out.push(v.clone()),
                    None => {
                        guessed = true;
                        // guess: they're still holding what they held last
                        out.push(log.last().cloned().unwrap_or_else(|| self.zero.clone()));
                    }
                },
            }
        }
        (out, guessed)
    }

    /// Load the state from before frame `from` and re-run up to now.
    /// Returns how many frames were re-run.
    fn replay<E: Emulator>(&mut self, emu: &mut E, from: u32) -> u32 {
        let rec = self.records.remove(&from).expect("rollback target has no save state (bug)");
        emu.load_state(&rec.state);
        let mut first_state = Some(rec.state);
        for f in from..self.current {
            let (inputs, guessed) = self.inputs_for(f);
            if guessed {
                let state = match first_state.take() {
                    Some(s) => s, // f == from: the state we just loaded
                    None => emu.save_state(),
                };
                self.records.insert(f, Record { state, used: inputs.clone() });
            } else {
                first_state = None;
                self.records.remove(&f);
            }
            emu.run_frame(&inputs, true);
            self.maybe_hash(emu, f + 1);
        }
        let n = self.current - from;
        self.stats.rollbacks += 1;
        self.stats.replayed_frames += n as u64;
        self.stats.max_rollback = self.stats.max_rollback.max(n);
        n
    }

    /// The emulator is now at the start of `frame`. Take a fingerprint if
    /// it's a checking frame.
    fn maybe_hash<E: Emulator>(&mut self, emu: &mut E, frame: u32) {
        if frame % self.cfg.hash_interval == 0 {
            self.pending_hashes.insert(frame, emu.state_hash());
        }
    }

    /// Fingerprints become final once every input before them is known.
    fn finalize_hashes(&mut self) {
        let limit = self.min_all();
        while let Some((&frame, &hash)) = self.pending_hashes.first_key_value() {
            if frame > limit {
                break;
            }
            self.pending_hashes.remove(&frame);
            self.final_hashes.insert(frame, hash);
            for pi in 0..self.peers.len() {
                if let Some(theirs) = self.peers[pi].hashes.remove(&frame) {
                    if theirs == hash {
                        self.count_check(pi, frame);
                    } else {
                        let slot = self.peers[pi].slot;
                        self.fail(SessionError::Desync { frame, local: hash, remote: theirs, slot });
                    }
                }
            }
        }
    }

    // ---- time sync ----------------------------------------------------------

    /// GGPO-style: if I'm ahead of you by more than you're ahead of me
    /// (both measured the same laggy way, so the lag cancels out), the
    /// difference / 2 is how many frames I should pause.
    fn time_sync(&mut self) {
        if !self.cfg.time_sync || self.peers.is_empty() || self.peers.iter().any(|p| p.last_frame.is_none()) {
            return;
        }
        let current = self.current;
        for p in &mut self.peers {
            let local_adv = (current as i64 - p.last_frame.unwrap() as i64).clamp(-127, 127);
            p.sum_local += local_adv;
            p.sum_remote += p.remote_adv as i64;
        }
        self.sync_samples += 1;
        if self.sync_samples < SYNC_WINDOW {
            return;
        }
        let n = self.sync_samples as f64;
        let mut wait = 0.0f64;
        for p in &mut self.peers {
            let diff = (p.sum_local - p.sum_remote) as f64 / n / 2.0;
            wait = wait.max(diff);
            p.sum_local = 0;
            p.sum_remote = 0;
        }
        self.sync_samples = 0;
        if wait >= 1.0 {
            self.skip_ticks = (wait.round() as u32).min(MAX_SYNC_SKIP);
        }
    }

    // ---- sending ------------------------------------------------------------

    fn send_all(&mut self) {
        let local = self.cfg.local_slot;
        let log = self.logs[local as usize].as_ref().unwrap();
        let per_packet = MAX_FRAMES_PER_PACKET.min(MAX_INPUT_BYTES_PER_PACKET / self.cfg.input_size).max(1);
        let (hash_frame, hash) = self.final_hashes.last_key_value().map_or((0, 0), |(&f, &h)| (f, h));
        for p in &self.peers {
            let start = p.acked.max(log.base);
            let end = log.next().min(start.saturating_add(per_packet as u32)).max(start);
            let mut inputs = Vec::with_capacity((end - start) as usize * self.cfg.input_size);
            for f in start..end {
                inputs.extend_from_slice(log.get(f).unwrap());
            }
            let advantage = p.last_frame.map_or(0, |lf| (self.current as i64 - lf as i64).clamp(-127, 127)) as i8;
            let packet = Packet::Input(InputPacket {
                ack: self.logs[p.slot as usize].as_ref().unwrap().next(),
                frame: self.current,
                advantage,
                hash_frame,
                hash,
                start,
                input_size: self.cfg.input_size as u8,
                inputs,
            });
            self.transport.send(p.slot, &packet.encode(local));
            self.stats.packets_sent += 1;
        }
    }

    // ---- bookkeeping --------------------------------------------------------

    fn min_remote(&self) -> u32 {
        self.peers
            .iter()
            .map(|p| self.logs[p.slot as usize].as_ref().unwrap().next())
            .min()
            .unwrap_or(u32::MAX)
    }

    fn min_all(&self) -> u32 {
        let local = self.logs[self.cfg.local_slot as usize].as_ref().unwrap().next();
        self.min_remote().min(local)
    }

    fn fail(&mut self, e: SessionError) {
        if self.failed.is_none() {
            self.failed = Some(e);
        }
    }

    /// Forget things nobody can need any more.
    fn prune(&mut self) {
        let min_all = self.min_all();
        let mut floor = min_all.min(self.current);
        for p in &self.peers {
            floor = floor.min(p.acked);
        }
        for log in self.logs.iter_mut().flatten() {
            log.prune_before(floor);
        }
        // Frames before min_all can never be rolled back to again.
        self.records = self.records.split_off(&min_all);
        while self.final_hashes.len() > KEEP_HASHES {
            self.final_hashes.pop_first();
        }
        for p in &mut self.peers {
            while p.hashes.len() > KEEP_HASHES {
                p.hashes.pop_first();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{CounterGame, scripted_input};
    use crate::transport::sim::{Conditions, SimNet};

    #[test]
    fn input_log_keeps_the_newest_entry() {
        let mut log = InputLog { base: 0, frames: VecDeque::new() };
        for i in 0..5u8 {
            log.push(vec![i]);
        }
        log.prune_before(100);
        assert_eq!(log.next(), 5);
        assert_eq!(log.get(4), Some(&vec![4]));
        assert_eq!(log.get(3), None);
        assert_eq!(log.last(), Some(&vec![4]));
    }

    #[test]
    fn bad_configs_are_refused() {
        let net = SimNet::new(1, Conditions::perfect());
        let mut c = SessionConfig::new(&[0, 1], 2, 1);
        assert!(Session::new(c.clone(), net.endpoint(0)).is_err());
        c.local_slot = 0;
        c.input_size = 0;
        assert!(Session::new(c.clone(), net.endpoint(0)).is_err());
        c.input_size = 2;
        c.slots = vec![0, 0];
        assert!(Session::new(c.clone(), net.endpoint(0)).is_err());
        c.slots = vec![0, 1];
        assert!(Session::new(c, net.endpoint(0)).is_ok());
    }

    #[test]
    fn solo_session_just_runs() {
        let net = SimNet::new(1, Conditions::perfect());
        let mut s = Session::new(SessionConfig::new(&[0], 0, 1), net.endpoint(0)).unwrap();
        let mut emu = CounterGame::default();
        for i in 0..100 {
            let r = s.advance(&mut emu, &scripted_input(0, s.current_frame(), 1)).unwrap();
            assert_eq!(r, Advance::Ran { frame: i, rolled_back: 0 });
        }
        assert_eq!(s.final_hashes().len(), 1); // frame 60
        assert_eq!(emu.frame, 100);
    }

    #[test]
    fn wrong_input_size_is_an_error() {
        let net = SimNet::new(1, Conditions::perfect());
        let mut s = Session::new(SessionConfig::new(&[0], 0, 2), net.endpoint(0)).unwrap();
        assert!(matches!(s.advance(&mut CounterGame::default(), &[1]), Err(SessionError::BadConfig(_))));
    }

    #[test]
    fn stalls_after_max_prediction_when_nothing_arrives() {
        let net = SimNet::new(1, Conditions::new(1.0, 0, 0)); // everything lost
        let mut s = Session::new(SessionConfig::new(&[0, 1], 0, 1), net.endpoint(0)).unwrap();
        let mut emu = CounterGame::default();
        let mut ran = 0;
        for _ in 0..50 {
            if let Advance::Ran { .. } = s.advance(&mut emu, &[0]).unwrap() {
                ran += 1;
            }
        }
        // 2 frames of zero input are known, plus 8 guessed frames
        assert_eq!(ran, 10);
        assert_eq!(s.current_frame(), 10);
    }
}
