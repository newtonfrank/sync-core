//! `DocState`: the op-application engine — idempotency, causal buffering,
//! and poison quarantine — that Tasks 1.3 (RGA) and 1.4 (LWW register map)
//! will extend.
//!
//! This task intentionally does not implement sequence (RGA) ordering or
//! last-write-wins register resolution; it proves the three properties an
//! `Op`-based sync engine must have before either of those can be built on
//! top: applying the same op twice is a no-op the second time, an `Ins`
//! that arrives before its causal parent is held (not dropped) until the
//! parent shows up, and a tag absurdly far beyond anything locally observed
//! is quarantined rather than silently accepted.
//!
//! State is backed entirely by `BTreeMap`/`BTreeSet` (never `HashMap`), so
//! iteration order — and therefore `DocState`'s derived `PartialEq` — is a
//! pure function of content, never of insertion order or hasher state.
//! Byte-identical-state comparison (needed by Task 1.5's convergence
//! proptest) is `DocState`'s derived `==`.

use std::collections::{BTreeMap, BTreeSet};

use crate::op::Op;
use crate::registers::RegMap;
use crate::tag::Tag;

/// Placeholder threshold for the "far future tag" poison check (Failure
/// Atlas: "Lamport ceiling check ... reject ops beyond `local+window`").
/// Not yet tuned against real workloads — Task 1.2 just needs a fixed,
/// documented number so the behavior is testable and deterministic.
const POISON_WINDOW: u64 = 1_000_000;

/// The outcome of [`DocState::apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// A new op, successfully integrated into state.
    Applied,
    /// The op's tag had already been applied; state is unchanged.
    NoOp,
    /// An `Ins` whose `after` parent hasn't been seen yet; held pending and
    /// will be retried automatically once the parent arrives.
    Buffered,
    /// The op's tag is beyond the local causal frontier plus
    /// [`POISON_WINDOW`]; quarantined, not applied, not buffered.
    Poisoned,
}

/// A materialized RGA element, as inserted by an `Op::Ins`.
///
/// Deliberately minimal for this task: just enough to prove buffering and
/// idempotency work. Task 1.3 will replace/extend this with real sequence
/// (traversal order) bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    after: Option<Tag>,
    val: char,
}

/// The pure, deterministic state a replica folds ops into.
///
/// All fields are `BTreeMap`/`BTreeSet`, so two `DocState`s that have
/// applied the same set of ops (in any order) compare `==` regardless of
/// application order — this is the representation Task 1.5's convergence
/// property will rely on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocState {
    /// Inserted elements, keyed by their own tag.
    nodes: BTreeMap<Tag, Node>,
    /// Tombstoned target tags (from `Op::Del`). A target may be tombstoned
    /// before its `Ins` arrives; both orders converge to the same result.
    deleted: BTreeSet<Tag>,
    /// Last-write-wins register map (Task 1.4): resolves concurrent
    /// `SetReg` writes to the same `(node, key)` by comparing `(ts,
    /// replica)`, never wall-clock time.
    regs: RegMap,
    /// `Ins` ops buffered because their `after` parent hasn't been seen
    /// yet, keyed by the missing parent's tag.
    pending: BTreeMap<Tag, Vec<Op>>,
    /// Highest `Tag.counter` observed across any replica, among ops that
    /// have actually been applied (never among buffered or poisoned ops).
    /// Used as the causal frontier for the poison-window ceiling check.
    local_frontier: u64,
}

impl DocState {
    /// A fresh, empty state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether an element with this tag has been inserted (and integrated —
    /// not merely buffered).
    pub fn contains(&self, tag: Tag) -> bool {
        self.nodes.contains_key(&tag)
    }

    /// The highest `Tag.counter` this state has applied so far, across all
    /// replicas. Exposed for tests and for downstream tasks that need to
    /// reason about the causal frontier.
    pub fn local_frontier(&self) -> u64 {
        self.local_frontier
    }

    /// Applies `op`, folding it into state.
    ///
    /// Idempotent: applying the same op twice yields `NoOp` the second
    /// time, and leaves state byte-identical to having applied it once.
    /// Causally ordered: an `Ins` whose `after` parent is unseen is held in
    /// a pending buffer (keyed by the missing parent's tag) and retried —
    /// recursively draining any further chained buffered ops — as soon as
    /// that parent is applied. Poison-quarantined: an op whose tag is
    /// beyond `local_frontier + POISON_WINDOW` is rejected outright,
    /// without mutating state and without buffering it for later.
    pub fn apply(&mut self, op: Op) -> Applied {
        let tag = op.primary_tag();

        if tag.counter > self.local_frontier.saturating_add(POISON_WINDOW) {
            return Applied::Poisoned;
        }

        self.apply_checked(op, tag)
    }

    /// Applies an op already known to be within the poison window. Shared
    /// by `apply` (fresh ops) and by the buffer-drain path (ops that were
    /// already checked when they were first buffered).
    fn apply_checked(&mut self, op: Op, tag: Tag) -> Applied {
        match op {
            Op::Ins { tag, after, val } => {
                if self.nodes.contains_key(&tag) {
                    return Applied::NoOp;
                }
                if let Some(parent) = after {
                    if !self.nodes.contains_key(&parent) {
                        self.pending
                            .entry(parent)
                            .or_default()
                            .push(Op::Ins { tag, after, val });
                        return Applied::Buffered;
                    }
                }
                self.nodes.insert(tag, Node { after, val });
                self.observe_frontier(tag);
                self.drain_pending(tag);
                Applied::Applied
            }
            Op::Del { target } => {
                if self.deleted.contains(&target) {
                    return Applied::NoOp;
                }
                self.deleted.insert(target);
                self.observe_frontier(tag);
                self.drain_pending(tag);
                Applied::Applied
            }
            Op::SetReg { node, key, val, ts, replica } => {
                // `primary_tag()` for `SetReg` is `node` — the identity of
                // an already-existing element, already checked against the
                // frontier by `apply`. But the write's actual logical time
                // is `ts`, which is never covered by that check. A `ts` far
                // beyond the frontier must independently be quarantined
                // here, or an unguarded poisoned timestamp would silently
                // persist in `regs` and could permanently win every future
                // comparison for that register.
                if ts.0 > self.local_frontier.saturating_add(POISON_WINDOW) {
                    return Applied::Poisoned;
                }
                // `RegMap::set` itself implements LWW resolution: it wins
                // (mutates, returns `true`) iff `(ts, replica)` is strictly
                // greater than whatever's currently stored, which covers
                // both "genuinely new/concurrent write" and "re-applying
                // the same op" (loses to itself, since `<=` doesn't win) in
                // one comparison — no separate idempotency check needed.
                if !self.regs.set(node, key.clone(), val, ts, replica) {
                    return Applied::NoOp;
                }
                self.observe_frontier(tag);
                self.drain_pending(tag);
                Applied::Applied
            }
        }
    }

    /// Advances the causal frontier to account for a tag that was just
    /// actually applied (never called for buffered or poisoned ops).
    fn observe_frontier(&mut self, tag: Tag) {
        self.local_frontier = self.local_frontier.max(tag.counter);
    }

    /// After integrating an element tagged `parent`, retries any ops that
    /// were held because they were waiting on it — recursively, so a chain
    /// of buffered inserts (each waiting on the previous) fully drains in
    /// one `apply` call.
    fn drain_pending(&mut self, parent: Tag) {
        let Some(waiting) = self.pending.remove(&parent) else {
            return;
        };
        for op in waiting {
            let tag = op.primary_tag();
            self.apply_checked(op, tag);
        }
    }

    /// The character stored at `tag`, or `None` if no such element has been
    /// integrated. Used by [`crate::Rga::to_vec`] to map resolved tags back
    /// to their values without exposing `Node` outside the crate.
    pub(crate) fn val(&self, tag: Tag) -> Option<char> {
        self.nodes.get(&tag).map(|node| node.val)
    }

    /// Resolved traversal order (Task 1.3): a pre-order walk of the forest
    /// formed by `after` pointers, with tombstoned tags omitted entirely (no
    /// gaps, no placeholders — a deleted element simply isn't yielded, but
    /// its children still are, anchored to it as ever).
    ///
    /// Roots are elements with `after: None`; among any set of siblings that
    /// share the same `after` parent (including the roots themselves), ties
    /// are broken by `Tag`, **descending** — a newer/higher-tag concurrent
    /// insert at a position lands closer to its parent than an older one.
    /// This is an arbitrary but fixed convention (ascending would be an
    /// equally valid choice); descending is what this crate uses, and it is
    /// the only thing that matters for cross-replica agreement, since the
    /// order is then a pure function of the (immutable) `Tag`s themselves,
    /// never of the order ops happened to be applied in.
    pub(crate) fn resolved_tags(&self) -> Vec<Tag> {
        // Group every inserted element by its `after` parent. `BTreeMap` /
        // `BTreeSet` keep iteration a pure function of content, never of
        // insertion order — required for determinism across replicas.
        let mut children: BTreeMap<Option<Tag>, BTreeSet<Tag>> = BTreeMap::new();
        for (tag, node) in &self.nodes {
            children.entry(node.after).or_default().insert(*tag);
        }

        let mut out = Vec::with_capacity(self.nodes.len());
        self.walk_children(None, &children, &mut out);
        out
    }

    /// A canonical, deterministic byte serialization of the folded state.
    ///
    /// Two `DocState`s that are `==` produce byte-identical output, and the
    /// encoding walks only `BTreeMap`/`BTreeSet`s in key order, so the bytes
    /// are a pure function of applied-op content — never application order.
    /// This is the representation the log-store snapshot (Milestone 2) and
    /// the native/WASM parity check (Milestone 5) compare. `pending` is
    /// deliberately excluded: buffered-but-unintegrated ops are not part of
    /// the converged state.
    pub fn snapshot_bytes(&self) -> Vec<u8> {
        fn tag_u128(t: Tag) -> u128 {
            ((t.replica.0 as u128) << 64) | (t.counter as u128)
        }
        fn put_str(buf: &mut Vec<u8>, s: &str) {
            buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }

        let mut buf = Vec::new();
        buf.extend_from_slice(b"MCSNAP\x01");

        buf.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for (tag, node) in &self.nodes {
            buf.extend_from_slice(&tag_u128(*tag).to_le_bytes());
            match node.after {
                None => buf.push(0),
                Some(a) => {
                    buf.push(1);
                    buf.extend_from_slice(&tag_u128(a).to_le_bytes());
                }
            }
            buf.extend_from_slice(&(node.val as u32).to_le_bytes());
        }

        buf.extend_from_slice(&(self.deleted.len() as u32).to_le_bytes());
        for tag in &self.deleted {
            buf.extend_from_slice(&tag_u128(*tag).to_le_bytes());
        }

        let regs: Vec<_> = self.regs.iter().collect();
        buf.extend_from_slice(&(regs.len() as u32).to_le_bytes());
        for ((node, key), (val, ts, replica)) in regs {
            buf.extend_from_slice(&tag_u128(*node).to_le_bytes());
            put_str(&mut buf, key);
            put_str(&mut buf, val);
            buf.extend_from_slice(&ts.0.to_le_bytes());
            buf.extend_from_slice(&replica.0.to_le_bytes());
        }

        buf.extend_from_slice(&self.local_frontier.to_le_bytes());
        buf
    }

    /// Reconstruct a `DocState` from the bytes [`Self::snapshot_bytes`]
    /// produced. Exact inverse: `load(&s.snapshot_bytes()) == Ok(s)` for any
    /// `s` with no buffered `pending` ops (a snapshot is taken of converged
    /// state, which by definition has none). `pending` comes back empty.
    ///
    /// Errors on a wrong magic, a buffer that ends mid-field, a `char` code
    /// point that is not valid, non-UTF-8 register text, or trailing bytes
    /// after a complete state — anything that means the blob is not exactly
    /// what `snapshot_bytes` writes.
    pub fn load(bytes: &[u8]) -> Result<Self, LoadError> {
        let mut r = Cursor { buf: bytes, pos: 0 };
        if r.take(7)? != b"MCSNAP\x01" {
            return Err(LoadError::BadMagic);
        }

        let mut state = DocState::new();

        for _ in 0..r.u32()? {
            let tag = r.tag()?;
            let after = match r.u8()? {
                0 => None,
                1 => Some(r.tag()?),
                _ => return Err(LoadError::Malformed),
            };
            let val = char::from_u32(r.u32()?).ok_or(LoadError::BadChar)?;
            state.nodes.insert(tag, Node { after, val });
        }

        for _ in 0..r.u32()? {
            let tag = r.tag()?;
            state.deleted.insert(tag);
        }

        for _ in 0..r.u32()? {
            let node = r.tag()?;
            let key = r.string()?;
            let val = r.string()?;
            let ts = crate::tag::Lamport(r.u64()?);
            let replica = crate::tag::ReplicaId(r.u64()?);
            state.regs.set(node, key, val, ts, replica);
        }

        state.local_frontier = r.u64()?;

        if r.pos != r.buf.len() {
            return Err(LoadError::TrailingBytes);
        }
        Ok(state)
    }

    /// Appends `parent`'s children (and their descendants) to `out`, in
    /// descending-`Tag` sibling order. Recursive pre-order walk; see
    /// [`Self::resolved_tags`] for the tie-break rationale.
    fn walk_children(
        &self,
        parent: Option<Tag>,
        children: &BTreeMap<Option<Tag>, BTreeSet<Tag>>,
        out: &mut Vec<Tag>,
    ) {
        let Some(siblings) = children.get(&parent) else {
            return;
        };
        // `BTreeSet` iterates ascending; `.rev()` gives the descending
        // sibling order this module's tie-break convention calls for.
        for &tag in siblings.iter().rev() {
            if !self.deleted.contains(&tag) {
                out.push(tag);
            }
            self.walk_children(Some(tag), children, out);
        }
    }
}

/// Why [`DocState::load`] could not reconstruct a state from a byte blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadError {
    /// The blob does not start with the `snapshot_bytes` magic.
    BadMagic,
    /// The blob ends partway through a field.
    Truncated,
    /// A field held a value the format does not allow (e.g. an `after` flag
    /// byte that is neither 0 nor 1).
    Malformed,
    /// A stored `char` code point is not a valid Unicode scalar value.
    BadChar,
    /// Register key/value bytes are not valid UTF-8.
    BadUtf8,
    /// A complete state decoded, but bytes remain after it.
    TrailingBytes,
}

/// A forward-only reader over a snapshot blob. Every accessor returns
/// [`LoadError::Truncated`] rather than panicking when the buffer runs out.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], LoadError> {
        let end = self.pos.checked_add(n).ok_or(LoadError::Truncated)?;
        let slice = self.buf.get(self.pos..end).ok_or(LoadError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8, LoadError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, LoadError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, LoadError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn tag(&mut self) -> Result<Tag, LoadError> {
        let v = u128::from_le_bytes(self.take(16)?.try_into().unwrap());
        Ok(Tag {
            replica: crate::tag::ReplicaId((v >> 64) as u64),
            counter: v as u64,
        })
    }
    fn string(&mut self) -> Result<String, LoadError> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| LoadError::BadUtf8)
    }
}

/// Byte-identical convergence check across N replicas' folded state: `true`
/// iff every state in `states` equals every other (`DocState`'s derived,
/// structural `==` — `BTreeMap`/`BTreeSet`-backed, so this is a pure
/// function of applied-op content, never of application order). Reused by
/// Task 1.5's convergence property and, from Milestone 3 on, by `sim`'s
/// per-schedule assertion. Vacuously `true` for 0 or 1 states.
pub fn converge(states: &[&DocState]) -> bool {
    states.windows(2).all(|pair| pair[0] == pair[1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tag::{Lamport, ReplicaId};

    fn tag(replica: u64, counter: u64) -> Tag {
        Tag { replica: ReplicaId(replica), counter }
    }

    #[test]
    fn apply_is_idempotent() {
        let mut state = DocState::new();
        let op = Op::Ins { tag: tag(1, 1), after: None, val: 'a' };

        let first = state.apply(op.clone());
        assert_eq!(first, Applied::Applied);
        let after_first = state.clone();

        let second = state.apply(op);
        assert_eq!(second, Applied::NoOp);

        // Re-applying the same op must leave state byte-identical to
        // having applied it exactly once — not just "still contains the
        // element", but full structural equality.
        assert_eq!(state, after_first);
    }

    #[test]
    fn snapshot_bytes_is_order_independent_and_excludes_pending() {
        let a = tag(1, 1);
        let b = tag(2, 2);
        let ops = [
            Op::Ins { tag: a, after: None, val: 'x' },
            Op::Ins { tag: b, after: Some(a), val: 'y' },
            Op::Del { target: a },
            Op::SetReg {
                node: b,
                key: "k".into(),
                val: "v".into(),
                ts: Lamport(3),
                replica: ReplicaId(2),
            },
        ];

        let mut s1 = DocState::new();
        for op in ops.iter().cloned() {
            s1.apply(op);
        }
        // Same ops, reversed: buffering makes the intermediate path differ,
        // the converged bytes must not.
        let mut s2 = DocState::new();
        for op in ops.iter().rev().cloned() {
            s2.apply(op);
        }
        assert_eq!(s1.snapshot_bytes(), s2.snapshot_bytes());

        // A dangling buffered Ins changes nothing in the snapshot.
        let mut s3 = s1.clone();
        s3.apply(Op::Ins { tag: tag(9, 5), after: Some(tag(9, 4)), val: 'z' });
        assert_eq!(s3.snapshot_bytes(), s1.snapshot_bytes());
    }

    #[test]
    fn load_is_the_inverse_of_snapshot_bytes() {
        let a = tag(1, 1);
        let b = tag(2, 2);
        let mut s = DocState::new();
        s.apply(Op::Ins { tag: a, after: None, val: 'x' });
        s.apply(Op::Ins { tag: b, after: Some(a), val: 'é' });
        s.apply(Op::Del { target: a });
        s.apply(Op::SetReg {
            node: b,
            key: "k颜色".into(),
            val: "v".into(),
            ts: Lamport(3),
            replica: ReplicaId(2),
        });

        let bytes = s.snapshot_bytes();
        let loaded = DocState::load(&bytes).expect("valid snapshot loads");

        // Full structural equality: nodes, tombstones, registers, frontier.
        assert_eq!(loaded, s);
        // And re-serializing the loaded state is byte-identical.
        assert_eq!(loaded.snapshot_bytes(), bytes);
    }

    #[test]
    fn load_rejects_bad_magic_and_trailing_bytes() {
        let mut ok = DocState::new();
        ok.apply(Op::Ins { tag: tag(1, 1), after: None, val: 'q' });
        let good = ok.snapshot_bytes();

        assert!(DocState::load(&good[..good.len() - 1]).is_err(), "truncated");
        let mut extra = good.clone();
        extra.push(0);
        assert!(DocState::load(&extra).is_err(), "trailing bytes");
        let mut bad_magic = good.clone();
        bad_magic[0] = b'Z';
        assert!(DocState::load(&bad_magic).is_err(), "bad magic");
    }

    #[test]
    fn apply_out_of_causal_order_buffers() {
        let mut state = DocState::new();
        let parent = tag(1, 1);
        let child = tag(1, 2);

        // Child arrives before its parent: it must be held, not dropped.
        let result = state.apply(Op::Ins { tag: child, after: Some(parent), val: 'b' });
        assert_eq!(result, Applied::Buffered);
        assert!(!state.contains(child));
        assert!(!state.contains(parent));

        // A second, unrelated op applies normally in the meantime — the
        // buffer doesn't block unrelated progress.
        let unrelated = tag(2, 1);
        let result = state.apply(Op::Ins { tag: unrelated, after: None, val: 'z' });
        assert_eq!(result, Applied::Applied);

        // Now the parent arrives: applying it must drain the buffered
        // child automatically.
        let result = state.apply(Op::Ins { tag: parent, after: None, val: 'a' });
        assert_eq!(result, Applied::Applied);
        assert!(state.contains(parent));
        assert!(state.contains(child), "buffered child must integrate once its parent arrives");

        // A chained grandchild, buffered on the (now-integrated) child,
        // must also drain in the same call that integrates the child —
        // recursive drain, not one-level.
        let mut state2 = DocState::new();
        let grandchild = tag(1, 3);
        assert_eq!(
            state2.apply(Op::Ins { tag: grandchild, after: Some(child), val: 'c' }),
            Applied::Buffered
        );
        assert_eq!(
            state2.apply(Op::Ins { tag: child, after: Some(parent), val: 'b' }),
            Applied::Buffered,
            "child itself is still waiting on parent"
        );
        assert_eq!(state2.apply(Op::Ins { tag: parent, after: None, val: 'a' }), Applied::Applied);
        assert!(state2.contains(parent));
        assert!(state2.contains(child), "chain must drain: parent -> child");
        assert!(state2.contains(grandchild), "chain must drain: child -> grandchild");
    }

    #[test]
    fn unknown_far_future_tag_is_poison() {
        let mut state = DocState::new();
        let empty = state.clone();

        let far = tag(1, POISON_WINDOW + 10);
        let result = state.apply(Op::Ins { tag: far, after: None, val: 'z' });

        assert_eq!(result, Applied::Poisoned);
        assert!(!state.contains(far));
        // Poisoning must not mutate state at all.
        assert_eq!(state, empty);
        assert_eq!(state.local_frontier(), 0);

        // A tag just inside the window (relative to the current, still-0
        // frontier) is not poisoned.
        let near = tag(1, POISON_WINDOW);
        let result = state.apply(Op::Ins { tag: near, after: None, val: 'y' });
        assert_eq!(result, Applied::Applied);
    }

    #[test]
    fn set_reg_with_far_future_ts_is_poison_even_when_node_is_known() {
        use crate::tag::Lamport;

        let mut state = DocState::new();
        let node = tag(1, 1);

        // The node itself is normal and already integrated — well within
        // the causal frontier.
        let result = state.apply(Op::Ins { tag: node, after: None, val: 'a' });
        assert_eq!(result, Applied::Applied);
        let before = state.clone();

        // But the write's Lamport `ts` — not the `node` tag — is absurdly
        // far beyond the frontier. `primary_tag()` for `SetReg` is `node`,
        // so the top-level `apply` ceiling check alone would let this
        // through; the `ts` must independently be checked against the same
        // poison window inside the `SetReg` arm.
        let poisoned_ts = Lamport(state.local_frontier() + POISON_WINDOW + 10);
        let op = Op::SetReg {
            node,
            key: "color".into(),
            val: "red".into(),
            ts: poisoned_ts,
            replica: ReplicaId(1),
        };

        let result = state.apply(op);
        assert_eq!(result, Applied::Poisoned);

        // Poisoning must not mutate state at all — in particular, it must
        // not insert into the `regs` map.
        assert_eq!(state, before);
    }
}
