//! `DocState`: the op-application engine — idempotency, causal buffering,
//! poison quarantine, sequence order, register resolution, and compaction.
//!
//! Everything is backed by ordered collections (never `HashMap`), so
//! iteration order — and therefore the derived `PartialEq` and
//! [`DocState::snapshot_bytes`] — is a pure function of the applied op set,
//! never of arrival order or hasher state.
//!
//! # Representation
//!
//! The sequence is held in two parts, split at a Lamport time `floor`:
//!
//! - `nodes` holds elements minted after `floor`, as a tree: each knows the
//!   element it was inserted `after`.
//! - `base` holds elements minted at or before `floor`, as a flat list in
//!   document order. Their tree structure has been discarded.
//!
//! The split is sound because every tag above `floor` sorts above every tag
//! at or below it, and siblings are visited highest tag first. A new child of
//! a base element therefore always comes directly after that element, before
//! anything else in `base`, which is exactly where a walk of the full tree
//! would have put it. [`DocState::compact`] raises `floor`; until it is
//! called `floor` is 0 and `base` is empty.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::op::Op;
use crate::registers::RegMap;
use crate::tag::{Lamport, Tag};

/// How far past the local frontier an op's time may be before it is
/// quarantined. A forged far-future time would otherwise win every register
/// comparison and drag every honest clock forward with it.
pub const POISON_WINDOW: u64 = 1_000_000;

/// The outcome of [`DocState::apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// A new op, successfully integrated into state.
    Applied,
    /// The op's effect was already present; nothing a reader can see changed.
    NoOp,
    /// An `Ins` whose `after` parent hasn't been seen yet; held pending and
    /// retried automatically once the parent arrives.
    Buffered,
    /// Quarantined: not applied, not buffered. The op is beyond the local
    /// frontier plus [`POISON_WINDOW`], or it is causally impossible (an
    /// insert after an element newer than itself, or after one that
    /// compaction has already dropped).
    Poisoned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    after: Option<Tag>,
    val: char,
}

/// The pure, deterministic state a replica folds ops into.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocState {
    /// Elements at or below `floor`, in document order.
    base: Vec<(Tag, char)>,
    /// The tags in `base`, for membership tests.
    base_tags: BTreeSet<Tag>,
    /// Compaction watermark; see the module docs.
    floor: Lamport,
    /// Elements above `floor`, keyed by their own tag.
    nodes: BTreeMap<Tag, Node>,
    /// Tombstoned tags, each with the lowest Lamport time of any delete seen
    /// for it (concurrent deletes of one element are possible).
    deleted: BTreeMap<Tag, Lamport>,
    /// Last-write-wins node attributes.
    regs: RegMap,
    /// `Ins` ops whose `after` parent hasn't been seen, keyed by that parent.
    pending: BTreeMap<Tag, Vec<Op>>,
    /// Highest Lamport time among ops actually applied (never buffered or
    /// quarantined ones).
    frontier: Lamport,
}

impl DocState {
    /// A fresh, empty state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether an element with this tag has been integrated and is still
    /// held, tombstoned or not.
    pub fn contains(&self, tag: Tag) -> bool {
        self.nodes.contains_key(&tag) || self.base_tags.contains(&tag)
    }

    /// Whether the element is held and not deleted.
    pub fn is_live(&self, tag: Tag) -> bool {
        self.contains(tag) && !self.deleted.contains_key(&tag)
    }

    /// Whether the element was integrated at some point: either still held,
    /// or old enough that compaction must have dropped it.
    pub fn has_observed(&self, tag: Tag) -> bool {
        tag.counter <= self.floor.0 || self.contains(tag)
    }

    /// Highest Lamport time applied so far. The next local op is minted at
    /// `frontier().tick()`.
    pub fn frontier(&self) -> Lamport {
        self.frontier
    }

    /// The compaction watermark last passed to [`Self::compact`].
    pub fn floor(&self) -> Lamport {
        self.floor
    }

    /// Number of tombstones currently held in memory.
    pub fn tombstones(&self) -> usize {
        self.deleted.len()
    }

    /// The winning value of attribute `key` on `node`, if any.
    pub fn reg(&self, node: Tag, key: &str) -> Option<&str> {
        self.regs.get(node, key)
    }

    /// Applies `op`, folding it into state.
    ///
    /// Idempotent, and tolerant of children arriving before their parents:
    /// such an insert is buffered and integrated by the call that delivers
    /// the parent. See [`Applied`] for what is quarantined.
    pub fn apply(&mut self, op: Op) -> Applied {
        let time = op.lamport().0.max(op.primary_tag().counter);
        if time > self.frontier.0.saturating_add(POISON_WINDOW) {
            return Applied::Poisoned;
        }

        let mut unblocked = VecDeque::new();
        let outcome = self.apply_one(op, &mut unblocked);
        while let Some(next) = unblocked.pop_front() {
            self.apply_one(next, &mut unblocked);
        }
        outcome
    }

    /// Applies one op; anything it unblocks is appended to `unblocked`
    /// rather than recursed into, so chain length never costs stack.
    fn apply_one(&mut self, op: Op, unblocked: &mut VecDeque<Op>) -> Applied {
        let time = op.lamport();
        let outcome = match op {
            Op::Ins { tag, after, val } => {
                if self.has_observed(tag) {
                    return Applied::NoOp;
                }
                if let Some(parent) = after {
                    if parent.counter >= tag.counter {
                        return Applied::Poisoned;
                    }
                    if !self.contains(parent) {
                        if self.has_observed(parent) {
                            return Applied::Poisoned;
                        }
                        self.pending.entry(parent).or_default().push(Op::Ins { tag, after, val });
                        return Applied::Buffered;
                    }
                }
                self.nodes.insert(tag, Node { after, val });
                unblocked.extend(self.pending.remove(&tag).into_iter().flatten());
                Applied::Applied
            }
            Op::Del { target, ts } => {
                if self.has_observed(target) && !self.contains(target) {
                    Applied::NoOp
                } else {
                    let repeat = self.deleted.contains_key(&target);
                    let earliest = self.deleted.entry(target).or_insert(ts);
                    *earliest = ts.min(*earliest);
                    if repeat { Applied::NoOp } else { Applied::Applied }
                }
            }
            Op::SetReg { node, key, val, ts, replica } => {
                let dropped = self.has_observed(node) && !self.contains(node);
                if !dropped && self.regs.set(node, key, val, ts, replica) {
                    Applied::Applied
                } else {
                    Applied::NoOp
                }
            }
        };
        // Losing writes and repeated deletes count too: the frontier must
        // depend on which ops arrived, not on the order they arrived in.
        self.frontier = self.frontier.observe(time);
        outcome
    }

    /// Every held element in document order, tombstoned ones included.
    ///
    /// Siblings (elements inserted after the same parent) are visited
    /// highest tag first. Iterative: a run of typed text is a tree as deep
    /// as the run is long.
    fn walk(&self) -> Vec<(Tag, char)> {
        // Ascending within each parent because `nodes` iterates ascending;
        // popping from the end of the stack then yields descending order.
        let mut children: BTreeMap<Option<Tag>, Vec<Tag>> = BTreeMap::new();
        for (tag, node) in &self.nodes {
            children.entry(node.after).or_default().push(*tag);
        }

        let mut out = Vec::with_capacity(self.base.len() + self.nodes.len());
        let mut stack: Vec<Tag> = Vec::new();
        let mut emit_subtrees = |anchor: Option<Tag>, out: &mut Vec<(Tag, char)>| {
            stack.extend(children.get(&anchor).into_iter().flatten());
            while let Some(tag) = stack.pop() {
                out.push((tag, self.nodes[&tag].val));
                stack.extend(children.get(&Some(tag)).into_iter().flatten());
            }
        };

        emit_subtrees(None, &mut out);
        for &(tag, val) in &self.base {
            out.push((tag, val));
            emit_subtrees(Some(tag), &mut out);
        }
        out
    }

    /// The document as a reader sees it: surviving elements in order.
    pub fn visible(&self) -> Vec<(Tag, char)> {
        let mut out = self.walk();
        out.retain(|(tag, _)| !self.deleted.contains_key(tag));
        out
    }

    /// Folds everything at or below `watermark` into `base`, dropping
    /// tombstones deleted at or below it. Returns how many were dropped.
    /// A `watermark` at or below the current floor does nothing.
    ///
    /// The visible document never changes. What the caller must guarantee is
    /// that this replica already holds every op with time `<= watermark`, and
    /// that no op it has yet to receive refers to an element whose delete is
    /// at or below it. [`crate::Replica::compact`] derives a watermark for
    /// which both hold; call that instead unless you are testing this.
    ///
    /// A deleted element stays while a node above the watermark is still
    /// anchored to it, since that node's position depends on it. It goes in
    /// a later pass, once the node itself has been folded in.
    pub fn compact(&mut self, watermark: Lamport) -> usize {
        if watermark <= self.floor {
            return 0;
        }
        let order = self.walk();
        self.nodes.retain(|tag, _| tag.counter > watermark.0);
        let anchors: BTreeSet<Tag> = self.nodes.values().filter_map(|n| n.after).collect();

        let before = self.deleted.len();
        self.base.clear();
        self.base_tags.clear();
        for (tag, val) in order {
            if tag.counter > watermark.0 {
                continue;
            }
            let expired = self.deleted.get(&tag).is_some_and(|ts| *ts <= watermark);
            if expired && !anchors.contains(&tag) {
                self.deleted.remove(&tag);
            } else {
                self.base.push((tag, val));
                self.base_tags.insert(tag);
            }
        }
        self.floor = watermark;

        let (base_tags, floor) = (&self.base_tags, self.floor);
        self.regs.retain_nodes(|node| node.counter > floor.0 || base_tags.contains(&node));
        before - self.deleted.len()
    }

    /// A canonical byte serialization of the folded state.
    ///
    /// Two `DocState`s that are `==` produce identical bytes. This is what
    /// convergence checks, snapshots and the native/WASM parity gate compare.
    /// `pending` is excluded: buffered ops are not part of the folded state.
    pub fn snapshot_bytes(&self) -> Vec<u8> {
        fn put_tag(buf: &mut Vec<u8>, t: Tag) {
            let v = ((t.replica.0 as u128) << 64) | (t.counter as u128);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        fn put_len(buf: &mut Vec<u8>, n: usize) {
            buf.extend_from_slice(&(n as u32).to_le_bytes());
        }
        fn put_str(buf: &mut Vec<u8>, s: &str) {
            put_len(buf, s.len());
            buf.extend_from_slice(s.as_bytes());
        }

        let mut buf = Vec::new();
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&self.floor.0.to_le_bytes());
        buf.extend_from_slice(&self.frontier.0.to_le_bytes());

        put_len(&mut buf, self.base.len());
        for (tag, val) in &self.base {
            put_tag(&mut buf, *tag);
            buf.extend_from_slice(&(*val as u32).to_le_bytes());
        }

        put_len(&mut buf, self.nodes.len());
        for (tag, node) in &self.nodes {
            put_tag(&mut buf, *tag);
            match node.after {
                None => buf.push(0),
                Some(a) => {
                    buf.push(1);
                    put_tag(&mut buf, a);
                }
            }
            buf.extend_from_slice(&(node.val as u32).to_le_bytes());
        }

        put_len(&mut buf, self.deleted.len());
        for (tag, ts) in &self.deleted {
            put_tag(&mut buf, *tag);
            buf.extend_from_slice(&ts.0.to_le_bytes());
        }

        put_len(&mut buf, self.regs.iter().count());
        for ((node, key), (val, ts, replica)) in self.regs.iter() {
            put_tag(&mut buf, *node);
            put_str(&mut buf, key);
            put_str(&mut buf, val);
            buf.extend_from_slice(&ts.0.to_le_bytes());
            buf.extend_from_slice(&replica.0.to_le_bytes());
        }
        buf
    }

    /// CRC32C of [`Self::snapshot_bytes`]: a cheap way for two replicas to
    /// compare states without exchanging them.
    pub fn digest(&self) -> u32 {
        crate::crc32c(&self.snapshot_bytes())
    }

    /// Reconstruct a `DocState` from the bytes [`Self::snapshot_bytes`]
    /// produced. Exact inverse for any state with nothing buffered.
    ///
    /// Errors on anything `snapshot_bytes` could not have written: a wrong
    /// magic, a buffer that ends mid-field, an invalid `char` or UTF-8
    /// sequence, or trailing bytes.
    pub fn load(bytes: &[u8]) -> Result<Self, LoadError> {
        let mut r = Cursor { buf: bytes, pos: 0 };
        if r.take(MAGIC.len())? != MAGIC {
            return Err(LoadError::BadMagic);
        }
        let mut state = DocState::new();
        state.floor = Lamport(r.u64()?);
        state.frontier = Lamport(r.u64()?);

        for _ in 0..r.u32()? {
            let tag = r.tag()?;
            state.base.push((tag, r.char()?));
            state.base_tags.insert(tag);
        }
        for _ in 0..r.u32()? {
            let tag = r.tag()?;
            let after = match r.u8()? {
                0 => None,
                1 => Some(r.tag()?),
                _ => return Err(LoadError::Malformed),
            };
            let val = r.char()?;
            state.nodes.insert(tag, Node { after, val });
        }
        for _ in 0..r.u32()? {
            let tag = r.tag()?;
            state.deleted.insert(tag, Lamport(r.u64()?));
        }
        for _ in 0..r.u32()? {
            let node = r.tag()?;
            let key = r.string()?;
            let val = r.string()?;
            let ts = Lamport(r.u64()?);
            let replica = crate::tag::ReplicaId(r.u64()?);
            state.regs.set(node, key, val, ts, replica);
        }

        if r.pos != r.buf.len() {
            return Err(LoadError::TrailingBytes);
        }
        Ok(state)
    }
}

const MAGIC: &[u8] = b"MCSNAP\x02";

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
    fn char(&mut self) -> Result<char, LoadError> {
        char::from_u32(self.u32()?).ok_or(LoadError::BadChar)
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
            Op::Del { target: a, ts: Lamport(3) },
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
        s.apply(Op::Del { target: a, ts: Lamport(3) });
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
        assert_eq!(state.frontier(), Lamport(0));

        // A tag just inside the window (relative to the current, still-0
        // frontier) is not poisoned.
        let near = tag(1, POISON_WINDOW);
        let result = state.apply(Op::Ins { tag: near, after: None, val: 'y' });
        assert_eq!(result, Applied::Applied);
    }

    #[test]
    fn set_reg_with_far_future_ts_is_poison_even_when_node_is_known() {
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
        let poisoned_ts = Lamport(state.frontier().0 + POISON_WINDOW + 10);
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

    fn ins(t: Tag, after: Option<Tag>, val: char) -> Op {
        Op::Ins { tag: t, after, val }
    }

    fn text(s: &DocState) -> String {
        s.visible().into_iter().map(|(_, c)| c).collect()
    }

    #[test]
    fn insert_after_a_newer_element_is_poison() {
        let mut s = DocState::new();
        s.apply(ins(tag(1, 5), None, 'a'));
        assert_eq!(s.apply(ins(tag(2, 5), Some(tag(1, 5)), 'b')), Applied::Poisoned);
        assert_eq!(s.apply(ins(tag(2, 4), Some(tag(2, 4)), 'b')), Applied::Poisoned);
    }

    #[test]
    fn repeated_deletes_are_order_independent() {
        let ops = [
            ins(tag(1, 1), None, 'a'),
            Op::Del { target: tag(1, 1), ts: Lamport(4) },
            Op::Del { target: tag(1, 1), ts: Lamport(9) },
        ];
        let mut fwd = DocState::new();
        let mut rev = DocState::new();
        for op in ops.iter() { fwd.apply(op.clone()); }
        for op in ops.iter().rev() { rev.apply(op.clone()); }
        assert_eq!(fwd.snapshot_bytes(), rev.snapshot_bytes());
        assert_eq!(fwd.frontier(), Lamport(9));
    }

    #[test]
    fn gc_below_watermark_preserves_converged_state() {
        // a - b - c typed as a chain, `d` a sibling of `b`; `b` deleted. `b`
        // is interior, so dropping it must not disturb where `c` sits.
        let (a, b, c, d) = (tag(1, 1), tag(1, 2), tag(1, 3), tag(2, 4));
        let mut s = DocState::new();
        for op in [ins(a, None, 'a'), ins(b, Some(a), 'b'), ins(c, Some(b), 'c'), ins(d, Some(a), 'd')] {
            s.apply(op);
        }
        s.apply(Op::SetReg { node: b, key: "k".into(), val: "v".into(), ts: Lamport(5), replica: ReplicaId(1) });
        s.apply(Op::Del { target: b, ts: Lamport(6) });
        let full = s.clone();

        assert_eq!(s.compact(Lamport(6)), 1);
        assert_eq!(s.tombstones(), 0);
        assert!(!s.contains(b));
        assert_eq!(s.reg(b, "k"), None);
        assert_eq!(text(&s), text(&full));
        assert_eq!(text(&s), "adc");

        // Later edits land in the same place with or without compaction.
        let mut full = full;
        for op in [ins(tag(2, 7), Some(a), 'x'), ins(tag(1, 8), Some(c), 'y'), ins(tag(1, 9), None, 'z')] {
            assert_eq!(s.apply(op.clone()), Applied::Applied);
            full.apply(op);
        }
        assert_eq!(text(&s), "zaxdcy");
        assert_eq!(text(&s), text(&full));

        // Compacting in steps or all at once gives the same bytes.
        s.compact(Lamport(9));
        full.compact(Lamport(9));
        assert_eq!(s.snapshot_bytes(), full.snapshot_bytes());
        assert_eq!(DocState::load(&s.snapshot_bytes()).unwrap(), s);
    }

    #[test]
    fn gc_keeps_a_tombstone_that_a_newer_node_hangs_from() {
        let (a, b) = (tag(1, 1), tag(1, 2));
        let late = tag(2, 7); // concurrent with the delete, minted at a later time
        let mut s = DocState::new();
        for op in [ins(a, None, 'a'), ins(b, Some(a), 'b'), Op::Del { target: a, ts: Lamport(3) }, ins(late, Some(a), 'L')] {
            s.apply(op);
        }
        assert_eq!(text(&s), "Lb");
        assert_eq!(s.compact(Lamport(3)), 0, "`late` is still anchored to `a`");
        assert_eq!(text(&s), "Lb");
        assert_eq!(s.compact(Lamport(7)), 1);
        assert_eq!(text(&s), "Lb");
    }

    #[test]
    fn duplicates_of_compacted_ops_do_not_resurrect() {
        let ops = [ins(tag(1, 1), None, 'a'), Op::Del { target: tag(1, 1), ts: Lamport(2) }];
        let mut s = DocState::new();
        for op in ops.iter().cloned() { s.apply(op); }
        s.compact(Lamport(2));
        let before = s.clone();
        for op in ops { assert_eq!(s.apply(op), Applied::NoOp); }
        assert_eq!(s, before);
        assert_eq!(s.apply(ins(tag(2, 3), Some(tag(1, 1)), 'b')), Applied::Poisoned);
    }
}
