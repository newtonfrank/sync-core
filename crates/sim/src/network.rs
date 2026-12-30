//! Injectable network (Task 3.2).
//!
//! [`Network`] carries opaque payloads between nodes on top of the
//! [`Sim`](crate::Sim) scheduler and injects the four transport faults the
//! merge core must tolerate — all driven by the scheduler's one seeded PRNG,
//! so a run is reproducible from its seed:
//!
//! - **variable latency / reorder** — every message is delivered after a
//!   random delay in [`Faults::latency`], so send order is not delivery
//!   order. The transport promises nothing about ordering.
//! - **duplicate** — with probability [`Faults::dup_permille`] a message is
//!   delivered a second time, at its own independent delay.
//! - **drop** — with probability [`Faults::drop_permille`] a message is
//!   never delivered at all. [`Network::heal`] does *not* resurrect a
//!   dropped message; "eventual delivery of all non-dropped messages" is the
//!   guarantee.
//! - **partition** — [`Network::partition`] holds every message between two
//!   nodes until the window elapses (or [`Network::heal`] is called), then
//!   releases the whole backlog into normal delivery.
//!
//! The network also carries its user's timers ([`Network::set_timer`]), so
//! that deliveries and everything else happen on one virtual clock, in one
//! order.

use std::collections::{BTreeMap, BTreeSet};

use crate::scheduler::{Event, Sim};

/// Node identifier — the sim assigns these; the network only routes by them.
pub type NodeId = u64;

/// Transport fault rates. All "chance" fields are per-mille (out of 1000)
/// and resolved against the seeded PRNG, so the same seed makes the same
/// choices.
#[derive(Debug, Clone)]
pub struct Faults {
    /// Inclusive `(min, max)` delivery delay in virtual-time units. A spread
    /// (`min < max`) is what produces reordering.
    pub latency: (u64, u64),
    /// Per-mille chance a given message is dropped entirely.
    pub drop_permille: u32,
    /// Per-mille chance a delivered message also gets a duplicate copy.
    pub dup_permille: u32,
}

impl Faults {
    /// No faults, no latency spread: messages arrive once, in send order.
    pub fn reliable() -> Self {
        Faults { latency: (0, 0), drop_permille: 0, dup_permille: 0 }
    }
}

/// One delivered message, as seen by the recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery<P> {
    pub from: NodeId,
    pub to: NodeId,
    pub payload: P,
    /// Virtual time the message was delivered.
    pub vtime: u64,
}

/// Scheduler event for the network layer.
enum NetEvent<P> {
    Deliver { from: NodeId, to: NodeId, payload: P },
    LiftPartition { pair: (NodeId, NodeId) },
    Timer { token: u64 },
}

/// Something the network's user has to react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Occurrence<P> {
    Delivered(Delivery<P>),
    /// A timer set with [`Network::set_timer`] went off.
    Timer(u64),
}

impl<P> Event for NetEvent<P> {
    fn label(&self) -> &'static str {
        match self {
            NetEvent::Deliver { .. } => "deliver",
            NetEvent::LiftPartition { .. } => "lift_partition",
            NetEvent::Timer { .. } => "timer",
        }
    }
}

struct HeldMsg<P> {
    from: NodeId,
    to: NodeId,
    payload: P,
}

/// A seed-driven faulty network over the discrete-event scheduler.
pub struct Network<P> {
    sim: Sim<NetEvent<P>>,
    faults: Faults,
    /// Node pairs currently partitioned, keyed normalized (`a <= b`).
    partitioned: BTreeSet<(NodeId, NodeId)>,
    /// Messages caught by an active partition, awaiting its lift.
    held: BTreeMap<(NodeId, NodeId), Vec<HeldMsg<P>>>,
    delivered: Vec<Delivery<P>>,
    sent: u64,
    dropped: u64,
}

fn norm(a: NodeId, b: NodeId) -> (NodeId, NodeId) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

impl<P: Clone> Network<P> {
    /// A network seeded by `seed` with the given fault rates.
    pub fn new(seed: u128, faults: Faults) -> Self {
        Network {
            sim: Sim::new(seed),
            faults,
            partitioned: BTreeSet::new(),
            held: BTreeMap::new(),
            delivered: Vec::new(),
            sent: 0,
            dropped: 0,
        }
    }

    /// Hand a message to the transport. It may be dropped, held (partition),
    /// delayed, reordered, and/or duplicated from here.
    pub fn send(&mut self, from: NodeId, to: NodeId, payload: P) {
        self.sent += 1;

        if self.roll(self.faults.drop_permille) {
            self.dropped += 1;
            return;
        }

        let pair = norm(from, to);
        if self.partitioned.contains(&pair) {
            self.held.entry(pair).or_default().push(HeldMsg { from, to, payload });
            return;
        }

        self.deliver_later(from, to, payload);
    }

    /// Cut the link between `a` and `b`: messages either way are held until
    /// `window` virtual-time units from now, then released as a backlog.
    pub fn partition(&mut self, a: NodeId, b: NodeId, window: u64) {
        let pair = norm(a, b);
        self.partitioned.insert(pair);
        self.sim.schedule(window, NetEvent::LiftPartition { pair });
    }

    /// Lift every active partition immediately, releasing all held backlogs.
    pub fn heal(&mut self) {
        let pairs: Vec<_> = self.partitioned.iter().copied().collect();
        for pair in pairs {
            self.lift(pair);
        }
    }

    /// Replace the fault rates for messages sent from now on.
    pub fn set_faults(&mut self, faults: Faults) {
        self.faults = faults;
    }

    /// Have [`Self::next_occurrence`] return `Timer(token)` after `delay`.
    pub fn set_timer(&mut self, delay: u64, token: u64) {
        self.sim.schedule(delay, NetEvent::Timer { token });
    }

    /// Current virtual time.
    pub fn now(&self) -> u64 {
        self.sim.now()
    }

    /// A uniform random number in `lo..hi`, from the run's one PRNG.
    pub fn gen_range(&mut self, lo: u64, hi: u64) -> u64 {
        self.sim.gen_range(lo, hi)
    }

    /// Advance to the next delivery or timer; `None` when nothing is left.
    pub fn next_occurrence(&mut self) -> Option<Occurrence<P>> {
        loop {
            match self.sim.next_event()? {
                NetEvent::Deliver { from, to, payload } => {
                    let vtime = self.sim.now();
                    return Some(Occurrence::Delivered(Delivery { from, to, payload, vtime }));
                }
                NetEvent::Timer { token } => return Some(Occurrence::Timer(token)),
                NetEvent::LiftPartition { pair } => self.lift(pair),
            }
        }
    }

    /// Drive the scheduler to quiescence, recording every delivery.
    pub fn run(&mut self) {
        while let Some(occurrence) = self.next_occurrence() {
            if let Occurrence::Delivered(delivery) = occurrence {
                self.delivered.push(delivery);
            }
        }
    }

    /// Every message delivered by [`Self::run`], in delivery order.
    pub fn delivered(&self) -> &[Delivery<P>] {
        &self.delivered
    }

    /// `(sent, dropped)` counters.
    pub fn counts(&self) -> (u64, u64) {
        (self.sent, self.dropped)
    }

    fn lift(&mut self, pair: (NodeId, NodeId)) {
        if !self.partitioned.remove(&pair) {
            return; // already lifted (heal beat the scheduled event, or vice versa)
        }
        if let Some(backlog) = self.held.remove(&pair) {
            for m in backlog {
                self.deliver_later(m.from, m.to, m.payload);
            }
        }
    }

    fn deliver_later(&mut self, from: NodeId, to: NodeId, payload: P) {
        let delay = self.rand_latency();
        self.sim.schedule(delay, NetEvent::Deliver { from, to, payload: payload.clone() });

        if self.roll(self.faults.dup_permille) {
            let dup_delay = self.rand_latency();
            self.sim.schedule(dup_delay, NetEvent::Deliver { from, to, payload });
        }
    }

    fn rand_latency(&mut self) -> u64 {
        let (lo, hi) = self.faults.latency;
        self.sim.gen_range(lo, hi + 1)
    }

    fn roll(&mut self, permille: u32) -> bool {
        permille > 0 && self.sim.gen_range(0, 1000) < permille as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: NodeId = 1;
    const B: NodeId = 2;

    fn payloads(deliveries: &[Delivery<u64>]) -> Vec<u64> {
        deliveries.iter().map(|d| d.payload).collect()
    }

    #[test]
    fn reliable_network_delivers_once_in_order() {
        let mut net = Network::new(1, Faults::reliable());
        for i in 0..8 {
            net.send(A, B, i);
        }
        net.run();
        assert_eq!(payloads(net.delivered()), (0..8).collect::<Vec<_>>());
    }

    #[test]
    fn partition_then_heal_delivers_all() {
        const WINDOW: u64 = 1_000_000;
        let mut net = Network::new(
            0xABCD,
            Faults { latency: (1, 20), drop_permille: 0, dup_permille: 0 },
        );
        net.partition(A, B, WINDOW);
        for i in 0..10 {
            net.send(A, B, i);
        }
        for i in 100..110 {
            net.send(B, A, i);
        }
        net.heal();
        net.run();

        let mut got = payloads(net.delivered());
        got.sort_unstable();
        let want: Vec<u64> = (0..10).chain(100..110).collect();
        assert_eq!(got, want, "every non-dropped message delivered after heal");
        // Delivered because of heal(), not because the window expired.
        assert!(
            net.delivered().iter().all(|d| d.vtime < WINDOW),
            "heal released the backlog immediately"
        );
    }

    #[test]
    fn partition_holds_messages_until_its_window_expires() {
        const WINDOW: u64 = 500;
        let mut net = Network::new(
            0xF00D,
            Faults { latency: (1, 10), drop_permille: 0, dup_permille: 0 },
        );
        net.partition(A, B, WINDOW);
        for i in 0..6 {
            net.send(A, B, i);
        }
        // No heal — only the scheduled window expiry can release them.
        net.run();

        let mut got = payloads(net.delivered());
        got.sort_unstable();
        assert_eq!(got, (0..6).collect::<Vec<_>>());
        assert!(
            net.delivered().iter().all(|d| d.vtime >= WINDOW),
            "held for the full partition window"
        );
    }

    #[test]
    fn duplicates_are_delivered_more_than_once() {
        let mut net = Network::new(
            7,
            Faults { latency: (1, 5), drop_permille: 0, dup_permille: 1000 },
        );
        net.send(A, B, 42);
        net.run();
        let copies = net.delivered().iter().filter(|d| d.payload == 42).count();
        assert!(copies >= 2, "dup_permille=1000 must yield a second copy, got {copies}");
    }

    #[test]
    fn drop_permille_1000_delivers_nothing() {
        let mut net = Network::new(
            3,
            Faults { latency: (0, 0), drop_permille: 1000, dup_permille: 0 },
        );
        for i in 0..20 {
            net.send(A, B, i);
        }
        net.run();
        assert!(net.delivered().is_empty());
        assert_eq!(net.counts(), (20, 20));
    }

    #[test]
    fn reorder_respects_no_causal_guarantee() {
        // Wide latency spread: delivery order must not be assumed to match
        // send order. All messages still arrive exactly once.
        let mut net = Network::new(
            0x5EED,
            Faults { latency: (1, 200), drop_permille: 0, dup_permille: 0 },
        );
        for i in 0..25 {
            net.send(A, B, i);
        }
        net.run();

        let order = payloads(net.delivered());
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..25).collect::<Vec<_>>(), "all delivered once");
        assert_ne!(order, (0..25).collect::<Vec<_>>(), "transport reordered them");
    }

    #[test]
    fn same_seed_same_deliveries() {
        let run = |seed| {
            let mut net = Network::new(
                seed,
                Faults { latency: (1, 50), drop_permille: 200, dup_permille: 200 },
            );
            net.partition(A, B, 30);
            for i in 0..40 {
                net.send(A, B, i);
                net.send(B, A, i + 1000);
            }
            net.heal();
            net.run();
            (payloads(net.delivered()), net.counts())
        };
        assert_eq!(run(99), run(99));
        assert_ne!(run(99).0, run(100).0);
    }
}
