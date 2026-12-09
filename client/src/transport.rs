//! How packets get from one player to another.
//!
//! The rollback [`Session`](crate::session::Session) doesn't care *how*
//! packets travel. It only needs something that can "send these bytes to
//! player 2" and "give me the next packet that arrived". That something is a
//! [`Transport`]. There are three kinds:
//!
//! * [`sim::SimNet`]: a pretend network inside one program, with a fake
//!   clock, so tests can add lag, lost packets, duplicates and shuffling
//!   and still get the exact same result every run.
//! * [`Lossy`]: wraps a real transport and throws away / delays some of
//!   the packets on purpose (to test bad Wi-Fi on a good network).
//! * [`NetTransport`](crate::lobby::NetTransport): the real thing (UDP,
//!   with the matchmaker relay as a backup).

use std::time::{Duration, Instant};

/// Anything that can carry packets between players.
pub trait Transport {
    /// Send `packet` to player `to`. Fire-and-forget: it may get lost, and
    /// that's fine (the session re-sends everything that matters).
    fn send(&mut self, to: u8, packet: &[u8]);
    /// The next packet that arrived, as (which player it came from, bytes).
    /// `None` = nothing waiting right now. Never blocks.
    fn recv(&mut self) -> Option<(u8, Vec<u8>)>;
}

impl<T: Transport + ?Sized> Transport for Box<T> {
    fn send(&mut self, to: u8, packet: &[u8]) {
        (**self).send(to, packet)
    }
    fn recv(&mut self) -> Option<(u8, Vec<u8>)> {
        (**self).recv()
    }
}

/// A tiny random number generator (xorshift64*). Not for secrets, just for
/// "should this packet get lost?" decisions. Same seed = same numbers.
#[derive(Clone, Debug)]
pub struct XorShift(u64);

impl XorShift {
    pub fn new(seed: u64) -> Self {
        // zero would get stuck at zero forever, so nudge it
        XorShift(seed ^ 0x9E37_79B9_7F4A_7C15 | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// A number from 0.0 up to (not including) 1.0.
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// A number from 0 up to `n` (not including n). n = 0 gives 0.
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

/// Wraps a real transport and makes it worse on purpose: drops some
/// outgoing packets and holds the rest back for a while before sending.
/// Great for checking that rollback copes with a bad connection.
pub struct Lossy<T: Transport> {
    inner: T,
    loss: f64,
    delay: Duration,
    jitter: Duration,
    rng: XorShift,
    queue: Vec<(Instant, u8, Vec<u8>)>,
}

impl<T: Transport> Lossy<T> {
    /// `loss` = chance (0.0-1.0) each packet vanishes; every surviving packet
    /// waits `delay` plus up to `jitter` extra before it's really sent.
    pub fn new(inner: T, loss: f64, delay: Duration, jitter: Duration, seed: u64) -> Self {
        Lossy { inner, loss, delay, jitter, rng: XorShift::new(seed), queue: Vec::new() }
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    fn flush(&mut self) {
        let now = Instant::now();
        let mut i = 0;
        while i < self.queue.len() {
            if self.queue[i].0 <= now {
                let (_, to, bytes) = self.queue.swap_remove(i);
                self.inner.send(to, &bytes);
            } else {
                i += 1;
            }
        }
    }
}

impl<T: Transport> Transport for Lossy<T> {
    fn send(&mut self, to: u8, packet: &[u8]) {
        if self.rng.next_f64() >= self.loss {
            let extra = self.rng.below(self.jitter.as_micros() as u64 + 1);
            let due = Instant::now() + self.delay + Duration::from_micros(extra);
            self.queue.push((due, to, packet.to_vec()));
        }
        self.flush();
    }

    fn recv(&mut self) -> Option<(u8, Vec<u8>)> {
        self.flush();
        self.inner.recv()
    }
}

/// A pretend network for tests. Nothing here touches real sockets.
pub mod sim {
    use super::{Transport, XorShift};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// How bad the pretend network is.
    #[derive(Clone, Copy, Debug)]
    pub struct Conditions {
        /// Chance (0.0-1.0) that a packet just disappears.
        pub loss: f64,
        /// Every packet takes at least this long (milliseconds).
        pub delay_ms: u64,
        /// ...plus a random extra 0..=jitter_ms. Different extra delays
        /// mean packets can arrive in a different order than they were sent.
        pub jitter_ms: u64,
        /// Chance a packet arrives twice.
        pub duplicate: f64,
    }

    impl Conditions {
        /// Instant, never loses anything.
        pub fn perfect() -> Self {
            Conditions { loss: 0.0, delay_ms: 0, jitter_ms: 0, duplicate: 0.0 }
        }
        pub fn new(loss: f64, delay_ms: u64, jitter_ms: u64) -> Self {
            Conditions { loss, delay_ms, jitter_ms, duplicate: 0.0 }
        }
        pub fn with_duplicates(mut self, chance: f64) -> Self {
            self.duplicate = chance;
            self
        }
    }

    struct InFlight {
        due: u64,
        seq: u64,
        from: u8,
        to: u8,
        bytes: Vec<u8>,
    }

    struct Inner {
        now_ms: u64,
        seq: u64,
        rng: XorShift,
        default: Conditions,
        links: HashMap<(u8, u8), Conditions>,
        in_flight: Vec<InFlight>,
        sent: u64,
        lost: u64,
    }

    /// The pretend network. Clone it freely; all clones are the same network.
    #[derive(Clone)]
    pub struct SimNet(Arc<Mutex<Inner>>);

    impl SimNet {
        pub fn new(seed: u64, conditions: Conditions) -> Self {
            SimNet(Arc::new(Mutex::new(Inner {
                now_ms: 0,
                seq: 0,
                rng: XorShift::new(seed),
                default: conditions,
                links: HashMap::new(),
                in_flight: Vec::new(),
                sent: 0,
                lost: 0,
            })))
        }

        /// A plug into the network for player `slot`.
        pub fn endpoint(&self, slot: u8) -> SimEndpoint {
            SimEndpoint { net: self.clone(), slot }
        }

        /// Make one direction (from -> to) behave differently from the rest.
        pub fn set_link(&self, from: u8, to: u8, conditions: Conditions) {
            self.0.lock().unwrap().links.insert((from, to), conditions);
        }

        /// Move the fake clock forward.
        pub fn advance(&self, ms: u64) {
            self.0.lock().unwrap().now_ms += ms;
        }

        pub fn now_ms(&self) -> u64 {
            self.0.lock().unwrap().now_ms
        }

        /// (packets sent, packets lost) so far.
        pub fn counts(&self) -> (u64, u64) {
            let n = self.0.lock().unwrap();
            (n.sent, n.lost)
        }
    }

    /// One player's plug into a [`SimNet`].
    pub struct SimEndpoint {
        net: SimNet,
        slot: u8,
    }

    impl Transport for SimEndpoint {
        fn send(&mut self, to: u8, packet: &[u8]) {
            let mut n = self.net.0.lock().unwrap();
            let c = n.links.get(&(self.slot, to)).copied().unwrap_or(n.default);
            n.sent += 1;
            if n.rng.next_f64() < c.loss {
                n.lost += 1;
                return;
            }
            let copies = if n.rng.next_f64() < c.duplicate { 2 } else { 1 };
            for _ in 0..copies {
                let due = n.now_ms + c.delay_ms + n.rng.below(c.jitter_ms + 1);
                n.seq += 1;
                let seq = n.seq;
                n.in_flight.push(InFlight { due, seq, from: self.slot, to, bytes: packet.to_vec() });
            }
        }

        fn recv(&mut self) -> Option<(u8, Vec<u8>)> {
            let mut n = self.net.0.lock().unwrap();
            let now = n.now_ms;
            // the earliest packet for us that has "arrived" by now
            let best = n
                .in_flight
                .iter()
                .enumerate()
                .filter(|(_, p)| p.to == self.slot && p.due <= now)
                .min_by_key(|(_, p)| (p.due, p.seq))
                .map(|(i, _)| i)?;
            let p = n.in_flight.swap_remove(best);
            Some((p.from, p.bytes))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sim::*;
    use super::*;

    #[test]
    fn sim_delivers_after_delay_in_order_of_arrival() {
        let net = SimNet::new(1, Conditions::new(0.0, 10, 0));
        let mut a = net.endpoint(0);
        let mut b = net.endpoint(1);
        a.send(1, b"one");
        net.advance(5);
        a.send(1, b"two");
        assert!(b.recv().is_none());
        net.advance(5);
        assert_eq!(b.recv(), Some((0, b"one".to_vec())));
        assert!(b.recv().is_none());
        net.advance(5);
        assert_eq!(b.recv(), Some((0, b"two".to_vec())));
        assert!(a.recv().is_none());
    }

    #[test]
    fn sim_loss_is_roughly_right_and_repeatable() {
        let run = || {
            let net = SimNet::new(42, Conditions::new(0.25, 0, 0));
            let mut a = net.endpoint(0);
            let mut b = net.endpoint(1);
            let mut got = 0;
            for _ in 0..4000 {
                a.send(1, b"x");
                while b.recv().is_some() {
                    got += 1;
                }
            }
            got
        };
        let got = run();
        assert!((2800..3200).contains(&got), "got {got}");
        assert_eq!(got, run(), "same seed must give the same result");
    }

    #[test]
    fn lossy_wrapper_delays_then_sends() {
        let net = SimNet::new(3, Conditions::perfect());
        let mut a = Lossy::new(net.endpoint(0), 0.0, Duration::from_millis(30), Duration::ZERO, 9);
        let mut b = net.endpoint(1);
        a.send(1, b"hi");
        assert!(b.recv().is_none());
        std::thread::sleep(Duration::from_millis(40));
        a.recv(); // any call flushes the queue
        assert_eq!(b.recv(), Some((0, b"hi".to_vec())));
    }
}
