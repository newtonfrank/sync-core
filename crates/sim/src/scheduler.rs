//! Virtual-time scheduler + seeded PRNG (Task 3.1).
//!
//! [`Sim`] is a single-threaded discrete-event loop. Time is virtual: the
//! clock only ever jumps forward to the timestamp of the next event popped
//! from the queue — there is no `std::time`, no sleeping, no threads. Every
//! bit of nondeterminism (which event fires when, and any random choices an
//! event makes) is drawn from one owned [`ChaCha8Rng`] seeded by the 16-byte
//! value handed to [`Sim::new`]. So two runs with the same seed execute the
//! identical event trace, and [`Sim::trace_hash`] collapses that trace to a
//! single number for a cheap equality check — the tripwire that catches
//! nondeterminism leaking into the core (Risk Log: "HashMap/time").
//!
//! The event payload type `E` is the caller's: the scheduler only requires
//! [`Event::label`], a stable short name it writes into the trace as each
//! event dispatches. Milestone 3's network (3.2) and fault (3.3) layers plug
//! their own `E` in here.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// A scheduler event payload. `label` is the stable name recorded in the
/// trace when this event fires.
pub trait Event {
    fn label(&self) -> &'static str;
}

/// One dispatched event, in order. The trace is a pure function of the seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Step {
    /// Virtual time the event fired at.
    pub vtime: u64,
    /// The event's scheduling sequence number (monotonic, assigned at
    /// [`Sim::schedule`] time) — the deterministic tie-break between events
    /// with equal `vtime`.
    pub seq: u64,
    /// [`Event::label`] of the event that fired.
    pub label: &'static str,
}

struct Scheduled<E> {
    at: u64,
    seq: u64,
    event: E,
}

// Ordering is on `(at, seq)` only — `E` need not be `Ord`. `seq` is unique,
// so this is a total order with no ambiguity for the heap to resolve
// nondeterministically.
impl<E> PartialEq for Scheduled<E> {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.seq) == (other.at, other.seq)
    }
}
impl<E> Eq for Scheduled<E> {}
impl<E> PartialOrd for Scheduled<E> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl<E> Ord for Scheduled<E> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.at, self.seq).cmp(&(other.at, other.seq))
    }
}

/// The discrete-event simulator. Generic over the caller's event type `E`.
pub struct Sim<E> {
    now: u64,
    next_seq: u64,
    // `Reverse` turns the max-heap into a min-heap: smallest `(at, seq)`
    // pops first.
    queue: BinaryHeap<Reverse<Scheduled<E>>>,
    rng: ChaCha8Rng,
    trace: Vec<Step>,
}

impl<E: Event> Sim<E> {
    /// A fresh simulator seeded by `seed`. The full 16 bytes feed the PRNG;
    /// the run is a pure function of this value.
    pub fn new(seed: u128) -> Self {
        let mut seed_bytes = [0u8; 32];
        seed_bytes[..16].copy_from_slice(&seed.to_le_bytes());
        Sim {
            now: 0,
            next_seq: 0,
            queue: BinaryHeap::new(),
            rng: ChaCha8Rng::from_seed(seed_bytes),
            trace: Vec::new(),
        }
    }

    /// Current virtual time.
    pub fn now(&self) -> u64 {
        self.now
    }

    /// A uniform random `u64` in `lo..hi`, from the owned seeded PRNG. Panics
    /// if `lo >= hi`. This is the only randomness an event handler should
    /// use — anything else reintroduces nondeterminism.
    pub fn gen_range(&mut self, lo: u64, hi: u64) -> u64 {
        self.rng.gen_range(lo..hi)
    }

    /// Enqueue `event` to fire `delay` virtual-time units from now. A `delay`
    /// of 0 fires it at the current instant, after everything already queued
    /// for now (its `seq` is larger).
    pub fn schedule(&mut self, delay: u64, event: E) {
        let at = self.now + delay;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.queue.push(Reverse(Scheduled { at, seq, event }));
    }

    /// Pop the next event, advancing the clock to its scheduled time and
    /// recording a [`Step`]. `None` once the queue is empty. Lets a caller
    /// that owns state outside the `Sim` (e.g. the network layer's delivery
    /// log) drive the loop itself and still schedule between steps.
    pub fn next_event(&mut self) -> Option<E> {
        let Reverse(Scheduled { at, seq, event }) = self.queue.pop()?;
        debug_assert!(at >= self.now, "virtual clock ran backwards");
        self.now = at;
        self.trace.push(Step { vtime: at, seq, label: event.label() });
        Some(event)
    }

    /// Run until the queue drains. Each popped event advances the clock to
    /// its `at`, appends a [`Step`] to the trace, then calls `step` — which
    /// may [`schedule`](Self::schedule) more events and draw from
    /// [`gen_range`](Self::gen_range).
    pub fn run_until_quiescent(&mut self, mut step: impl FnMut(&mut Sim<E>, E)) {
        while let Some(event) = self.next_event() {
            step(self, event);
        }
    }

    /// The ordered dispatch trace.
    pub fn trace(&self) -> &[Step] {
        &self.trace
    }

    /// FNV-1a hash of the whole trace: equal iff two runs dispatched the
    /// same events, at the same virtual times, in the same order.
    pub fn trace_hash(&self) -> u64 {
        const OFFSET: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x100000001b3;
        let mut h = OFFSET;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= b as u64;
                h = h.wrapping_mul(PRIME);
            }
        };
        for s in &self.trace {
            mix(&s.vtime.to_le_bytes());
            mix(&s.seq.to_le_bytes());
            mix(s.label.as_bytes());
            mix(&[0xff]); // field separator, so ("ab","c") != ("a","bc")
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A self-perpetuating event: firing one may spawn several children at
    /// random future delays, up to `depth`. Exercises queue ordering *and*
    /// the PRNG together — the trace is only reproducible if both are.
    #[derive(Debug)]
    enum Ev {
        Spawn { depth: u32 },
        Leaf,
    }

    impl Event for Ev {
        fn label(&self) -> &'static str {
            match self {
                Ev::Spawn { .. } => "spawn",
                Ev::Leaf => "leaf",
            }
        }
    }

    fn step(sim: &mut Sim<Ev>, ev: Ev) {
        if let Ev::Spawn { depth } = ev {
            if depth == 0 {
                let delay = sim.gen_range(1, 5);
                sim.schedule(delay, Ev::Leaf);
                return;
            }
            let children = sim.gen_range(1, 4);
            for _ in 0..children {
                let delay = sim.gen_range(1, 10);
                sim.schedule(delay, Ev::Spawn { depth: depth - 1 });
            }
        }
    }

    fn run(seed: u128) -> (u64, usize) {
        let mut sim = Sim::new(seed);
        sim.schedule(0, Ev::Spawn { depth: 5 });
        sim.run_until_quiescent(step);
        (sim.trace_hash(), sim.trace().len())
    }

    #[test]
    fn same_seed_same_event_trace() {
        let a = run(0xDEAD_BEEF_1234_5678_9ABC_DEF0_1122_3344);
        let b = run(0xDEAD_BEEF_1234_5678_9ABC_DEF0_1122_3344);
        assert_eq!(a, b);
        assert!(a.1 > 10, "the schedule should actually do some work");
    }

    #[test]
    fn different_seeds_diverge() {
        let a = run(1);
        let b = run(2);
        assert_ne!(a.0, b.0);
    }

    #[test]
    fn full_16_byte_seed_matters() {
        // Two seeds differing only in the high 64 bits must still diverge —
        // proves the whole u128 feeds the PRNG, not just the low word.
        let lo = run(0x0000_0000_0000_0000_FFFF_FFFF_FFFF_FFFF);
        let hi = run(0xFFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF_FFFF);
        assert_ne!(lo.0, hi.0);
    }

    #[test]
    fn events_dispatch_in_nondecreasing_virtual_time() {
        let mut sim = Sim::new(42);
        sim.schedule(0, Ev::Spawn { depth: 4 });
        sim.run_until_quiescent(step);
        let times: Vec<u64> = sim.trace().iter().map(|s| s.vtime).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]), "clock went backwards: {times:?}");
        assert_eq!(sim.now(), *times.last().unwrap());
    }

    #[test]
    fn equal_vtime_events_fire_in_schedule_order() {
        // Three events all at the same instant: they must dispatch in the
        // order they were scheduled (ascending seq), deterministically.
        let mut sim = Sim::new(7);
        sim.schedule(3, Ev::Leaf);
        sim.schedule(3, Ev::Spawn { depth: 0 });
        sim.schedule(3, Ev::Leaf);
        sim.run_until_quiescent(|_, _| {});
        let seqs: Vec<u64> = sim.trace().iter().map(|s| s.seq).collect();
        assert_eq!(seqs, vec![0, 1, 2]);
    }
}
