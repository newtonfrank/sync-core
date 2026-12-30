//! What must be true, whatever the schedule.
//!
//! Agreement among the replicas would not notice them all losing the same
//! edit, or all misunderstanding the same one. So they are also compared with
//! two references, each given every op that was ever committed, in one sorted
//! pass, knowing nothing of networks, disks or acks:
//!
//! - [`Model`], a second implementation of what the ops mean, which shares no
//!   code with the first. It checks the text and attributes a reader sees.
//! - A plain [`DocState`], which checks every remaining byte.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use merge_core::{converge, DocState, Envelope, Lamport, Op, Replica, ReplicaId, Tag};

/// A property that did not hold. Values are included so that a replay can be
/// compared with the original byte for byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    /// A replica came back from a crash without something it had committed,
    /// or with something nobody wrote.
    Recovery { replica: u64, committed: String, recovered: String },
    /// A store refused to open although nothing irreplaceable was damaged.
    Unrecoverable { replica: u64, error: String },
    /// One sequence number, two different ops.
    Equivocation { replica: u64, seq: u64 },
    /// An honest op was quarantined, or could not be placed.
    Rejected { replica: u64, origin: u64, seq: u64 },
    /// A refused edit left a trace.
    RefusedEditChangedState { replica: u64 },
    /// With the network healed, a replica still lacks ops.
    NotDelivered { replica: u64, has: u64, exist: u64 },
    /// A replica does not show what the ops say it should.
    WrongDocument { replica: u64, expected: String, actual: String },
    /// A replica's final state differs from the reference.
    Diverged { replica: u64, expected: String, actual: String },
    /// Replicas agree on content but not on bytes.
    BytesDiffer { digests: Vec<u32> },
    /// Everyone has acknowledged everything, yet memory was not reclaimed.
    NotReclaimed { replica: u64, tombstones: u64, history: u64 },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::Recovery { replica, committed, recovered } => write!(
                f,
                "replica {replica} did not recover what it had committed\n  committed: {committed}\n  recovered: {recovered}"
            ),
            Violation::WrongDocument { replica, expected, actual }
            | Violation::Diverged { replica, expected, actual } => write!(
                f,
                "replica {replica} diverged\n  expected: {expected}\n  actual:   {actual}"
            ),
            other => write!(f, "{other:?}"),
        }
    }
}

/// A state in a form a person can read and a test can compare: the visible
/// text, and a digest of everything.
pub fn describe(doc: &DocState) -> String {
    let text: String = doc.visible().into_iter().map(|(_, c)| c).collect();
    format!("{text:?} (digest {:08x})", doc.digest())
}

/// The same content folded to the same watermark, so that two states can be
/// compared whatever each has compacted so far.
fn at_floor(doc: &DocState, floor: Lamport) -> DocState {
    let mut doc = doc.clone();
    doc.compact(floor);
    doc
}

/// `recovered_state == pre_crash_committed_state`, except that the one op
/// being appended when the process died may have made it to disk. Returns
/// that op, if so.
pub fn check_recovery(before: &Replica, recovered: &Replica) -> Result<Option<Envelope>, Violation> {
    let mut expected = before.clone();
    let extra: Vec<Envelope> = recovered.missing_from(&before.ack()).cloned().collect();
    if let [env] = &extra[..] {
        expected.integrate(env.clone());
    }
    let floor = expected.doc().floor().max(recovered.doc().floor());
    let same = expected.seen() == recovered.seen()
        && at_floor(expected.doc(), floor) == at_floor(recovered.doc(), floor);
    if !same {
        return Err(Violation::Recovery {
            replica: before.id().0,
            committed: describe(before.doc()),
            recovered: describe(recovered.doc()),
        });
    }
    Ok(extra.into_iter().next())
}

/// What the document means, defined as simply as possible.
///
/// Ops are taken in `(time, author)` order, so by the time an insert comes up,
/// everything inserted after the same element so far is older. The newest goes
/// first, so its place is always directly after its parent: no tree, no
/// sibling comparison, no compaction.
#[derive(Default)]
pub struct Model {
    text: Vec<(Tag, char)>,
    deleted: BTreeSet<Tag>,
    attributes: BTreeMap<(Tag, String), String>,
}

impl Model {
    pub fn of(ops_in_order: &[&Envelope]) -> Self {
        let mut m = Model::default();
        for env in ops_in_order {
            match &env.op {
                Op::Ins { tag, after, val } => {
                    let place = after.map_or(0, |parent| {
                        1 + m.text.iter().position(|(t, _)| *t == parent).expect("parents are older")
                    });
                    m.text.insert(place, (*tag, *val));
                }
                Op::Del { target, .. } => {
                    m.deleted.insert(*target);
                }
                Op::SetReg { node, key, val, .. } => {
                    m.attributes.insert((*node, key.clone()), val.clone());
                }
            }
        }
        m.text.retain(|(tag, _)| !m.deleted.contains(tag));
        m
    }

    fn check(&self, r: &Replica) -> Result<(), Violation> {
        let visible = r.doc().visible();
        let attributes_match = self
            .attributes
            .iter()
            .filter(|((node, _), _)| r.doc().is_live(*node))
            .all(|((node, key), val)| r.doc().reg(*node, key) == Some(val));
        if visible == self.text && attributes_match {
            return Ok(());
        }
        let text: String = self.text.iter().map(|(_, c)| c).collect();
        let expected = format!("{text:?} {:?}", self.attributes);
        Err(Violation::WrongDocument { replica: r.id().0, expected, actual: describe(r.doc()) })
    }
}

/// Every op ever committed, by whom and in what order.
pub type Committed = BTreeMap<(ReplicaId, u64), Envelope>;

/// `∀ i, j: state_i == state_j`, and all equal to the reference.
pub fn check_convergence(committed: &Committed, replicas: &[&Replica]) -> Result<(), Violation> {
    for r in replicas {
        let has = r.seen().values().sum::<u64>();
        if has != committed.len() as u64 || r.held_len() > 0 {
            let exist = committed.len() as u64;
            return Err(Violation::NotDelivered { replica: r.id().0, has, exist });
        }
    }

    let mut ops: Vec<&Envelope> = committed.values().collect();
    ops.sort_by_key(|e| (e.lamport(), e.origin));
    let model = Model::of(&ops);
    for r in replicas {
        model.check(r)?;
    }

    let mut reference = DocState::new();
    for env in ops {
        reference.apply(env.op.clone());
    }

    let floor = replicas.iter().map(|r| r.doc().floor()).max().unwrap_or_default();
    reference.compact(floor);
    let docs: Vec<DocState> = replicas.iter().map(|r| at_floor(r.doc(), floor)).collect();
    for (r, doc) in replicas.iter().zip(&docs) {
        if *doc != reference {
            return Err(Violation::Diverged {
                replica: r.id().0,
                expected: describe(&reference),
                actual: describe(doc),
            });
        }
    }

    let bytes: Vec<Vec<u8>> = docs.iter().map(DocState::snapshot_bytes).collect();
    if !converge(&docs.iter().collect::<Vec<_>>()) || bytes.windows(2).any(|w| w[0] != w[1]) {
        return Err(Violation::BytesDiffer { digests: docs.iter().map(DocState::digest).collect() });
    }
    Ok(())
}

/// Once every op is acknowledged by everyone, nothing dead is kept.
pub fn check_reclaimed(replicas: &[&Replica]) -> Result<(), Violation> {
    for r in replicas {
        let (tombstones, history) = (r.doc().tombstones() as u64, r.history_len() as u64);
        if tombstones + history > 0 {
            return Err(Violation::NotReclaimed { replica: r.id().0, tombstones, history });
        }
    }
    Ok(())
}
