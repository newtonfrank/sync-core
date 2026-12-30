//! `Op`: the unit of change replicas exchange and apply to a [`crate::DocState`].
//!
//! An `Op` is a small, self-contained fact about the document — "insert this
//! character after that tag", "delete that tag", "set this key on that node's
//! attribute map" — carrying enough identity (`Tag`s) and causal metadata
//! (`after`, `ts`) for a remote replica to apply it independently of when it
//! arrives, and to apply it more than once without corrupting state.
//!
//! This task (1.2) fixes the concrete value types used by later tasks:
//! `Ins::val` is a `char` (the RGA built in Task 1.3 is a sequence of
//! characters), and `SetReg`'s `key`/`val` are `String` (the register map
//! built in Task 1.4 holds arbitrary named string attributes). `Op` is not
//! generic over a value type — a fixed shape keeps this task and the next
//! two simple.

use crate::tag::{Lamport, ReplicaId, Tag};

/// A single, replayable unit of change.
///
/// Every variant carries the `Tag`(s) needed to identify what it acts on:
/// `Ins` carries its own new element's `tag` plus the `after` tag it's
/// causally anchored to (`None` means "insert at the very start"); `Del`
/// carries the `target` tag of the element being tombstoned; `SetReg`
/// carries the `node` tag whose attribute map is being written, alongside
/// the Lamport timestamp `ts` of the write and the `replica` that performed
/// it — together, `(ts, replica)` is what Task 1.4's `RegMap` compares to
/// resolve concurrent writes to the same `(node, key)`, `replica` acting as
/// the tie-break when two different replicas write the same `ts` before
/// either has observed the other's clock.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Op {
    /// Insert `val` immediately after the element tagged `after` (or at the
    /// very start of the sequence, if `after` is `None`), giving the new
    /// element the identity `tag`.
    Ins {
        tag: Tag,
        after: Option<Tag>,
        val: char,
    },
    /// Tombstone the element tagged `target`, as of Lamport time `ts`.
    /// Idempotent: deleting an already-deleted target changes nothing the
    /// reader can see. `ts` never decides whether the delete wins (it always
    /// does); it exists so compaction can tell when every replica has
    /// observed the delete.
    Del { target: Tag, ts: Lamport },
    /// Set the attribute named `key` to `val` on the node tagged `node`, as
    /// of Lamport time `ts`.
    SetReg {
        node: Tag,
        key: String,
        val: String,
        ts: Lamport,
        replica: ReplicaId,
    },
}

impl Op {
    /// The `Tag` this op is primarily anchored to: the new element's own
    /// identity for `Ins`, the tombstoned element's identity for `Del`, and
    /// the written-to node's identity for `SetReg`.
    ///
    /// Used by [`crate::DocState::apply`] for the poison-window ceiling
    /// check (§ Task 1.2 design resolution 3) — every op, regardless of
    /// variant, is checked against the same causal frontier before it is
    /// allowed to mutate state.
    pub fn primary_tag(&self) -> Tag {
        match self {
            Op::Ins { tag, .. } => *tag,
            Op::Del { target, .. } => *target,
            Op::SetReg { node, .. } => *node,
        }
    }

    /// The Lamport time this op was minted at. All three variants draw from
    /// the same per-replica clock, so for one replica these are strictly
    /// increasing, and an op always has a greater time than anything its
    /// author had seen.
    pub fn lamport(&self) -> Lamport {
        match self {
            Op::Ins { tag, .. } => Lamport(tag.counter),
            Op::Del { ts, .. } | Op::SetReg { ts, .. } => *ts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReplicaId;

    #[test]
    fn primary_tag_selects_the_right_field_per_variant() {
        let t1 = Tag { replica: ReplicaId(1), counter: 1 };
        let t2 = Tag { replica: ReplicaId(1), counter: 2 };

        let ins = Op::Ins { tag: t1, after: Some(t2), val: 'x' };
        assert_eq!(ins.primary_tag(), t1);

        let del = Op::Del { target: t2, ts: Lamport(3) };
        assert_eq!(del.primary_tag(), t2);

        let set = Op::SetReg {
            node: t1,
            key: "color".into(),
            val: "red".into(),
            ts: Lamport(3),
            replica: ReplicaId(1),
        };
        assert_eq!(set.primary_tag(), t1);
    }
}
