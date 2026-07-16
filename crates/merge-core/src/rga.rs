//! `Rga`: a replica-scoped facade over [`DocState`] that mints ops for
//! local edits and folds in ops (its own or a peer's) via [`DocState::apply`].
//!
//! This is not a second data structure parallel to `DocState` — `Rga` owns
//! exactly one `DocState` and adds nothing but (a) a per-replica counter for
//! minting fresh, never-reused `Tag`s, and (b) [`Rga::to_vec`], a thin
//! wrapper over `DocState`'s resolved-order traversal (see
//! `state.rs::resolved_tags`) that maps each resolved tag to its `char`.
//!
//! All correctness — idempotency, causal buffering, poison quarantine,
//! tombstone-omitting traversal, deterministic sibling tie-break — lives in
//! [`DocState`] (Task 1.2) and its `resolved_tags` addition (Task 1.3). This
//! module only mints ops and exposes the resolved sequence.

use crate::op::Op;
use crate::state::{Applied, DocState};
use crate::tag::{ReplicaId, Tag};

/// A single replica's view of an RGA sequence: an op-minting factory plus
/// the [`DocState`] this replica has folded ops into (its own and any
/// received from peers).
pub struct Rga {
    state: DocState,
    replica: ReplicaId,
    /// The next, not-yet-used counter value this replica will mint. Only
    /// ever incremented — a replica never reuses a counter, so `(replica,
    /// counter)` tags stay globally unique per the `Tag` contract.
    next_counter: u64,
}

impl Rga {
    /// A fresh replica with an empty `DocState` and a counter starting at 0.
    pub fn new(replica: ReplicaId) -> Self {
        Self { state: DocState::new(), replica, next_counter: 0 }
    }

    /// Mints a fresh, locally-unique `Tag` and inserts `val` immediately
    /// after the element tagged `parent` (or at the very start of the
    /// sequence, if `parent` is `None`), applying the resulting op to this
    /// replica's own state before returning it for broadcast to peers.
    ///
    /// `parent` must be a tag this replica has already integrated (its own
    /// prior insert, or one received from a peer) — passing a tag this
    /// replica hasn't seen is a caller error, not a case this method
    /// resolves specially: a locally-minted insert whose parent is already
    /// known always applies cleanly.
    pub fn insert_after(&mut self, parent: Option<Tag>, val: char) -> Op {
        let tag = Tag { replica: self.replica, counter: self.next_counter };
        self.next_counter += 1;

        let op = Op::Ins { tag, after: parent, val };
        let applied = self.state.apply(op.clone());
        debug_assert_eq!(
            applied,
            Applied::Applied,
            "a locally-minted insert whose parent this replica has already \
             integrated must always apply cleanly"
        );
        op
    }

    /// Mints a delete of `target`, applying it to this replica's own state
    /// before returning it for broadcast. Idempotent at the `DocState`
    /// level: deleting an already-deleted target is a no-op there, but this
    /// method always returns the `Op` regardless.
    pub fn delete(&mut self, target: Tag) -> Op {
        let op = Op::Del { target };
        self.state.apply(op.clone());
        op
    }

    /// Folds `op` (this replica's own minted op, or one received from a
    /// peer) into this replica's state. This is how a replica integrates
    /// remote ops — delegates directly to [`DocState::apply`].
    pub fn apply(&mut self, op: Op) -> Applied {
        self.state.apply(op)
    }

    /// The resolved sequence of surviving (non-tombstoned) characters, in
    /// traversal order — see `state.rs::resolved_tags` for the algorithm and
    /// the sibling tie-break convention.
    pub fn to_vec(&self) -> Vec<char> {
        self.state
            .resolved_tags()
            .into_iter()
            .map(|tag| self.state.val(tag).expect("a resolved tag must have a stored value"))
            .collect()
    }

    /// The full underlying `DocState`, for byte-for-byte comparison across
    /// replicas (needed by later tasks' convergence tests and simulation
    /// harness — not just the resolved `char` sequence).
    pub fn state(&self) -> &DocState {
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny, seeded xorshift64 generator — used only to build a
    /// deterministic (not wall-clock-derived, not OS-random) shuffle of a
    /// fixed op list for `interleave_order_independence`. Not a CRDT
    /// concern; local to this test module.
    struct Xorshift64(u64);

    impl Xorshift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    /// Deterministic Fisher-Yates shuffle of `0..len`, seeded by `seed`.
    /// Same `seed` always yields the same permutation.
    fn seeded_permutation(len: usize, seed: u64) -> Vec<usize> {
        let mut indices: Vec<usize> = (0..len).collect();
        let mut rng = Xorshift64(seed.wrapping_mul(2_685_821_657_736_338_717).wrapping_add(1));
        for i in (1..len).rev() {
            let j = (rng.next_u64() % (i as u64 + 1)) as usize;
            indices.swap(i, j);
        }
        indices
    }

    #[test]
    fn concurrent_insert_same_position_converges() {
        let mut a = Rga::new(ReplicaId(1));
        let mut b = Rga::new(ReplicaId(2));

        // Shared ancestor: A inserts the root, B receives it.
        let root_op = a.insert_after(None, 'x');
        assert_eq!(b.apply(root_op.clone()), Applied::Applied);
        let root = root_op.primary_tag();

        // Concurrently, A and B each insert a *different* value right after
        // the same parent, without having seen each other's op yet.
        let op_a = a.insert_after(Some(root), 'a');
        let op_b = b.insert_after(Some(root), 'b');

        // Exchange: each replica receives the other's op.
        assert_eq!(a.apply(op_b.clone()), Applied::Applied);
        assert_eq!(b.apply(op_a.clone()), Applied::Applied);

        // Both replicas must resolve to the identical final sequence,
        // regardless of which op each side minted first or received first.
        assert_eq!(a.to_vec(), b.to_vec());

        // And the tie-break must be genuinely by Tag, descending: whichever
        // of op_a/op_b has the higher Tag lands immediately after the root,
        // the lower one after that.
        let tag_a = op_a.primary_tag();
        let tag_b = op_b.primary_tag();
        assert_ne!(tag_a, tag_b);
        let expected = if tag_a > tag_b {
            vec!['x', 'a', 'b']
        } else {
            vec!['x', 'b', 'a']
        };
        assert_eq!(a.to_vec(), expected);
        assert_eq!(b.to_vec(), expected);
    }

    #[test]
    fn concurrent_delete_then_reinsert_survives() {
        let mut a = Rga::new(ReplicaId(1));
        let mut b = Rga::new(ReplicaId(2));

        // Shared ancestor.
        let root_op = a.insert_after(None, 'r');
        assert_eq!(b.apply(root_op.clone()), Applied::Applied);
        let root = root_op.primary_tag();

        // A inserts `k` after root, then deletes its own `k` — both before
        // B has seen either op.
        let ins_k = a.insert_after(Some(root), 'k');
        let k_tag = ins_k.primary_tag();
        let del_k = a.delete(k_tag);

        // Concurrently, B (unaware of A's insert or delete) inserts a
        // *different*, new element at the same spot (also right after
        // root).
        let ins_new = b.insert_after(Some(root), 'n');
        let new_tag = ins_new.primary_tag();
        assert_ne!(k_tag, new_tag, "the race requires two distinct tags at the same position");

        // Exchange everything both ways.
        assert_eq!(b.apply(ins_k.clone()), Applied::Applied);
        assert_eq!(b.apply(del_k.clone()), Applied::Applied);
        assert_eq!(a.apply(ins_new.clone()), Applied::Applied);

        let seq_a = a.to_vec();
        let seq_b = b.to_vec();

        assert_eq!(seq_a, seq_b, "both replicas must converge on the same sequence");
        assert!(seq_a.contains(&'n'), "B's concurrent insert must survive (add-wins)");
        assert!(
            !seq_a.contains(&'k'),
            "A's own deleted element must not resurface — the delete only \
             tombstones k's own tag, but that's enough to keep it gone"
        );
        assert_eq!(seq_a, vec!['r', 'n']);
    }

    #[test]
    fn interleave_order_independence() {
        // A fixed, deterministic set of ops built from two replicas
        // inserting and deleting, including one out-of-order dependency
        // (op_b depends on tag_a; op_d depends on tag_c) so this test also
        // exercises the buffering path under every shuffle.
        let mut r1 = Rga::new(ReplicaId(1));
        let op_a = r1.insert_after(None, 'a');
        let tag_a = op_a.primary_tag();
        let op_b = r1.insert_after(Some(tag_a), 'b');
        let op_del_a = r1.delete(tag_a);

        let mut r2 = Rga::new(ReplicaId(2));
        assert_eq!(r2.apply(op_a.clone()), Applied::Applied);
        let op_c = r2.insert_after(Some(tag_a), 'c');
        let tag_c = op_c.primary_tag();
        let op_d = r2.insert_after(Some(tag_c), 'd');

        let ops = vec![op_a, op_b, op_del_a, op_c, op_d];

        // Canonical result: apply in the (arbitrary) order above.
        let mut canonical = Rga::new(ReplicaId(99));
        for op in &ops {
            canonical.apply(op.clone());
        }
        let expected = canonical.to_vec();

        // 100 seeded (deterministic) shuffles of the same op set, applied
        // to a fresh replica each time.
        for seed in 0..100u64 {
            let order = seeded_permutation(ops.len(), seed);
            let mut replica = Rga::new(ReplicaId(99));
            for &idx in &order {
                replica.apply(ops[idx].clone());
            }
            assert_eq!(
                replica.to_vec(),
                expected,
                "seed {seed} (order {order:?}) diverged from the canonical result"
            );
        }
    }
}
