//! `RegMap`: a last-write-wins register map, keyed by `(node, key)`.
//!
//! This is the piece Task 1.2 deliberately left out of `DocState`'s `SetReg`
//! handling: given two writes to the same `(node, key)`, which one wins?
//! The answer must never depend on wall-clock time (this crate has no
//! wall-clock API at all — see `tag.rs`'s `Lamport`) and must be a pure,
//! deterministic function of information every replica already has once it
//! has received both writes: each write's Lamport timestamp `ts`, and — for
//! the rare case of two different replicas producing the identical `ts`
//! before either has observed the other's clock — the writing replica's
//! `ReplicaId` as a tie-break.
//!
//! `RegMap` is a plain value type, not a wrapper around `DocState`: unlike
//! `Rga` (Task 1.3), which composes `DocState` to get tag-minting and
//! traversal, registers need neither — just map resolution — so `RegMap` is
//! instead used *as* a field's type inside `DocState`.

use std::collections::BTreeMap;

use crate::tag::{Lamport, ReplicaId, Tag};

/// A last-write-wins map from `(node, key)` to the winning `(val, ts,
/// replica)` seen so far.
///
/// Backed by `BTreeMap` (never `HashMap`), per this crate's determinism
/// constraint: iteration order — and therefore this type's derived
/// `PartialEq` — is a pure function of content, never of insertion order or
/// hasher state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RegMap {
    entries: BTreeMap<(Tag, String), (String, Lamport, ReplicaId)>,
}

impl RegMap {
    /// A fresh, empty register map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes `val` to `(node, key)`, timestamped `ts` by `replica`.
    ///
    /// The write wins — and is stored, overwriting whatever was there
    /// before — iff `(ts, replica)` is strictly greater (lexicographically:
    /// `ts` primary, `replica` as tie-break) than the currently-stored
    /// `(ts, replica)` for this `(node, key)`, or if there is no entry yet.
    /// A `(ts, replica)` less than or equal to what's stored does not
    /// overwrite. This covers both re-applying an identical write (a no-op)
    /// and a genuinely older concurrent write arriving late (correctly
    /// ignored) — real last-write-wins semantics, not just idempotency.
    ///
    /// Returns whether this write actually took effect (won).
    pub fn set(&mut self, node: Tag, key: String, val: String, ts: Lamport, replica: ReplicaId) -> bool {
        let map_key = (node, key);
        let candidate = (ts, replica);

        if let Some((_, stored_ts, stored_replica)) = self.entries.get(&map_key) {
            if candidate <= (*stored_ts, *stored_replica) {
                return false;
            }
        }

        self.entries.insert(map_key, (val, ts, replica));
        true
    }

    /// The currently-winning value for `(node, key)`, or `None` if this map
    /// has never seen a write to it.
    pub fn get(&self, node: Tag, key: &str) -> Option<&str> {
        self.entries.get(&(node, key.to_string())).map(|(val, _, _)| val.as_str())
    }

    /// Deterministic iteration over every stored register, ascending by
    /// `(node, key)` (the `BTreeMap` key order). Used by
    /// [`crate::DocState::snapshot_bytes`] to serialize the map canonically.
    pub(crate) fn iter(
        &self,
    ) -> impl Iterator<Item = (&(Tag, String), &(String, Lamport, ReplicaId))> {
        self.entries.iter()
    }

    /// Drops every register for which `keep` returns false. Used by
    /// [`crate::DocState::compact`] when it drops the node they belong to.
    pub(crate) fn retain_nodes(&mut self, keep: impl Fn(Tag) -> bool) {
        self.entries.retain(|(node, _), _| keep(*node));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(replica: u64, counter: u64) -> Tag {
        Tag { replica: ReplicaId(replica), counter }
    }

    #[test]
    fn lww_higher_lamport_wins() {
        let node = tag(1, 1);

        // Apply low-ts then high-ts.
        let mut a = RegMap::new();
        a.set(node, "color".into(), "red".into(), Lamport(1), ReplicaId(1));
        a.set(node, "color".into(), "blue".into(), Lamport(2), ReplicaId(1));
        assert_eq!(a.get(node, "color"), Some("blue"));

        // Apply high-ts then low-ts (reversed order): must converge to the
        // same winner — the higher ts, regardless of application order.
        let mut b = RegMap::new();
        b.set(node, "color".into(), "blue".into(), Lamport(2), ReplicaId(1));
        b.set(node, "color".into(), "red".into(), Lamport(1), ReplicaId(1));
        assert_eq!(b.get(node, "color"), Some("blue"));
    }

    #[test]
    fn lww_equal_lamport_breaks_by_replica_deterministically() {
        let node = tag(1, 1);
        let ts = Lamport(5);

        // Two writes, identical ts, different replicas.
        let mut ab = RegMap::new();
        ab.set(node, "color".into(), "from-a".into(), ts, ReplicaId(1));
        ab.set(node, "color".into(), "from-b".into(), ts, ReplicaId(2));

        let mut ba = RegMap::new();
        ba.set(node, "color".into(), "from-b".into(), ts, ReplicaId(2));
        ba.set(node, "color".into(), "from-a".into(), ts, ReplicaId(1));

        // Whichever replica the tie-break favors, both application orders
        // must converge to the same final value.
        assert_eq!(ab.get(node, "color"), ba.get(node, "color"));
        // And the tie-break rule (higher replica wins) means replica 2's
        // write is the winner here.
        assert_eq!(ab.get(node, "color"), Some("from-b"));
    }

    #[test]
    /// This crate has no wall-clock API at all (see `tag.rs`'s module doc):
    /// `RegMap::set` doesn't take a "when this call happened" parameter, so
    /// there is nothing here that *could* read the wall clock. This test
    /// demonstrates the practical consequence: inserting real, non-trivial
    /// delays between calls (or reordering them) never changes the
    /// resolved outcome — only the `(ts, replica)` arguments matter.
    fn lww_no_wallclock_dependence() {
        let node = tag(1, 1);
        let ts_low = Lamport(10);
        let ts_high = Lamport(20);

        let mut immediate = RegMap::new();
        immediate.set(node, "k".into(), "old".into(), ts_low, ReplicaId(1));
        immediate.set(node, "k".into(), "new".into(), ts_high, ReplicaId(1));

        let mut delayed = RegMap::new();
        delayed.set(node, "k".into(), "old".into(), ts_low, ReplicaId(1));
        std::thread::sleep(std::time::Duration::from_millis(20));
        delayed.set(node, "k".into(), "new".into(), ts_high, ReplicaId(1));

        // Reversed real-time order too: the "new" write happens first in
        // wall-clock time, "old" arrives later. Outcome must be unchanged.
        let mut reversed_wallclock = RegMap::new();
        reversed_wallclock.set(node, "k".into(), "new".into(), ts_high, ReplicaId(1));
        std::thread::sleep(std::time::Duration::from_millis(20));
        reversed_wallclock.set(node, "k".into(), "old".into(), ts_low, ReplicaId(1));

        assert_eq!(immediate.get(node, "k"), Some("new"));
        assert_eq!(delayed.get(node, "k"), Some("new"));
        assert_eq!(reversed_wallclock.get(node, "k"), Some("new"));
    }
}
