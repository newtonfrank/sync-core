//! Identity primitives: replica-scoped element tags and the Lamport clock
//! used to order them causally.
//!
//! Everything here is pure logic over `u64`s — no I/O, no wall-clock. The
//! only notion of "time" in this module (and in the whole `merge-core`
//! crate) is [`Lamport`], a logical counter advanced by [`Lamport::tick`]
//! and folded across replicas by [`Lamport::observe`].

/// Identifies a replica (a single instance of the document, on one device).
///
/// Deliberately just a `u64` newtype: replica ids are assigned once per
/// replica (e.g. a random or counter-assigned value at creation time) and
/// never compared against wall-clock or ambient state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReplicaId(pub u64);

/// A unique, totally-ordered identity for one CRDT element (an RGA node, a
/// register write, ...), assigned by the replica that created it.
///
/// `counter` is the Lamport time at which the replica minted the element:
/// one more than the highest time it had seen. Each replica's clock strictly
/// increases, so `(replica, counter)` is globally unique. Two further
/// properties follow, and both are load-bearing:
///
/// - a child's counter is always greater than its parent's, and
/// - a new insert's tag sorts above every sibling its author could see, so
///   text lands where it was typed rather than after existing siblings.
///
/// Ordering is `(counter, replica)`: primarily by counter, with `replica`
/// only as a tiebreaker when counters are equal (e.g. concurrent inserts
/// from different replicas at the same local sequence position). Field
/// declaration order is `replica` then `counter` (per the brief's shape),
/// but the derived `Ord` is written explicitly below to guarantee the
/// `(counter, replica)` precedence regardless of field order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tag {
    pub replica: ReplicaId,
    pub counter: u64,
}

impl Ord for Tag {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        (self.counter, self.replica).cmp(&(other.counter, other.replica))
    }
}

impl PartialOrd for Tag {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A Lamport logical clock: the only notion of "time" allowed in the merge
/// path. Never derived from `SystemTime` or any wall-clock source — it only
/// ever advances via [`Lamport::tick`] (a local event) or [`Lamport::observe`]
/// (learning of a remote clock value).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lamport(pub u64);

impl Lamport {
    /// Folds in a remote clock reading: the result is never less than
    /// `self`, and never less than `other` — i.e. `max(self, other)`. This
    /// is how a replica catches up to causal information carried by an
    /// incoming op without ever moving its clock backwards.
    pub fn observe(self, other: Lamport) -> Lamport {
        Lamport(self.0.max(other.0))
    }

    /// Advances the clock for a new local event. Strictly greater than
    /// `self`, every time.
    pub fn tick(self) -> Lamport {
        Lamport(self.0 + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_total_order_is_deterministic() {
        let a = Tag { replica: ReplicaId(1), counter: 5 };
        let b = Tag { replica: ReplicaId(2), counter: 5 };
        let c = Tag { replica: ReplicaId(1), counter: 3 };
        let d = Tag { replica: ReplicaId(9), counter: 3 };
        let e = Tag { replica: ReplicaId(0), counter: 7 };

        let expected = {
            let mut v = vec![a, b, c, d, e];
            v.sort();
            v
        };

        // Same elements, several different insertion/shuffle orders: the
        // sorted result must always land on the same sequence, because the
        // order is a pure function of (counter, replica), not of how the
        // values happened to arrive.
        let shuffles: [Vec<Tag>; 3] = [
            vec![e, d, c, b, a],
            vec![c, a, e, b, d],
            vec![b, d, a, e, c],
        ];

        for shuffle in shuffles {
            let mut v = shuffle;
            v.sort();
            assert_eq!(v, expected);
        }

        // And the order itself must be (counter, replica): counter 3 before
        // counter 5 before counter 7, and among equal counters (a vs b,
        // both counter 5), replica breaks the tie (replica 1 before 2).
        assert_eq!(expected, vec![c, d, a, b, e]);
    }

    #[test]
    fn lamport_observe_is_monotone() {
        let local = Lamport(4);

        // observe() never decreases the clock, whether the peer is behind,
        // level, or ahead.
        assert_eq!(local.observe(Lamport(2)), Lamport(4));
        assert_eq!(local.observe(Lamport(4)), Lamport(4));
        assert!(local.observe(Lamport(10)) >= local);
        assert_eq!(local.observe(Lamport(10)), Lamport(10));

        // tick() strictly increases the clock, every time.
        let t0 = Lamport(0);
        let t1 = t0.tick();
        let t2 = t1.tick();
        assert!(t1 > t0);
        assert!(t2 > t1);
        assert_eq!(t1, Lamport(1));
        assert_eq!(t2, Lamport(2));
    }
}
