//! A pretend "emulator" for tests, plus helpers to work out what the
//! correct result should be.
//!
//! `CounterGame` is tiny but strict: every input byte of every frame gets
//! mixed into its state, so if two players ever disagree about even one
//! button on one frame, their fingerprints come out different.

use std::collections::BTreeMap;

use crate::session::Emulator;

#[derive(Clone, Debug, Default)]
pub struct CounterGame {
    /// How many frames this state has been through.
    pub frame: u32,
    /// Everything that ever happened, mixed together.
    pub acc: u64,
    /// Frames shown for real (`replaying == false`). Not part of the state.
    pub shown: u64,
    /// Frames re-run after rollbacks. Not part of the state.
    pub replayed: u64,
    /// Testing desyncs: on this frame, mess up the state a little.
    pub bug_at: Option<u32>,
}

impl Emulator for CounterGame {
    fn save_state(&mut self) -> Vec<u8> {
        let mut v = self.frame.to_le_bytes().to_vec();
        v.extend_from_slice(&self.acc.to_le_bytes());
        v
    }

    fn load_state(&mut self, state: &[u8]) {
        self.frame = u32::from_le_bytes(state[0..4].try_into().unwrap());
        self.acc = u64::from_le_bytes(state[4..12].try_into().unwrap());
    }

    fn run_frame(&mut self, inputs: &[Vec<u8>], replaying: bool) {
        for (slot, input) in inputs.iter().enumerate() {
            for &b in input {
                self.acc = (self.acc ^ (b as u64 | (slot as u64) << 8)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        self.acc = self.acc.rotate_left(7) ^ self.frame as u64;
        self.frame += 1;
        if self.bug_at == Some(self.frame) {
            self.acc ^= 1;
        }
        if replaying {
            self.replayed += 1;
        } else {
            self.shown += 1;
        }
    }
}

/// Made-up button presses for player `slot`'s `n`-th press. They change
/// every few frames, like a real player, so some guesses are right and
/// some are wrong (which is what makes rollbacks happen).
pub fn scripted_input(slot: u8, n: u32, input_size: usize) -> Vec<u8> {
    let hold = 3 + (slot as u32 % 3); // each player changes buttons at their own pace
    let step = n / hold;
    (0..input_size)
        .map(|i| {
            let mut x = (step as u64) << 16 | (slot as u64) << 8 | i as u64;
            x = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            (x >> 56) as u8
        })
        .collect()
}

/// The fingerprints a perfect game (no network at all) would have, for
/// every `interval`-th frame up to `frames`, if each player in `slots`
/// presses `scripted_input(slot, n)` for their n-th press and presses take
/// effect `input_delay` frames later.
pub fn reference_hashes(
    slots: &[u8],
    input_size: usize,
    input_delay: u32,
    frames: u32,
    interval: u32,
) -> BTreeMap<u32, u64> {
    let num_slots = *slots.iter().max().unwrap() as usize + 1;
    let mut emu = CounterGame::default();
    let mut out = BTreeMap::new();
    for f in 0..frames {
        let inputs: Vec<Vec<u8>> = (0..num_slots as u8)
            .map(|s| {
                if slots.contains(&s) && f >= input_delay {
                    scripted_input(s, f - input_delay, input_size)
                } else {
                    vec![0; input_size]
                }
            })
            .collect();
        emu.run_frame(&inputs, false);
        if (f + 1) % interval == 0 {
            out.insert(f + 1, emu.state_hash());
        }
    }
    out
}
