//! `Replica`: the sync protocol around a [`DocState`].
//!
//! `DocState` answers "what does this set of ops mean?". `Replica` answers
//! "which ops do I have, which does a peer lack, and what may I forget?". It
//! is pure: it decides, and its caller does the I/O. The simulator, the
//! native store and the browser all drive this same type.
//!
//! # Applying ops
//!
//! Every op travels in an [`Envelope`] numbered densely per author. Envelopes
//! are integrated in author order, and only once the elements they refer to
//! are present; anything early waits in `held`. So `seen` (the highest
//! sequence number integrated per author) describes exactly what the
//! document contains, with no gaps and nothing buffered on the side.
//!
//! The caller persists an envelope *before* integrating it:
//!
//! ```text
//! offer(envelope) → while let Some(e) = next_ready() { log.append(e)?; integrate(e) }
//! ```
//!
//! which makes `seen`, and therefore every [`Ack`], a statement about durable
//! state. Peers discard data on the strength of it.
//!
//! # When a tombstone may be dropped
//!
//! Replica `j` tells its peers `complete_j`: a Lamport time such that `j` has
//! integrated every op, by anyone, at or below it. (It knows this because an
//! author's times strictly increase: having `o`'s ops up to time `t` means
//! none at or below `t` are outstanding.) The watermark is the lowest
//! `complete_j` over all members, this replica included.
//!
//! Suppose element `p` was deleted at a time at or below the watermark. Every
//! member has integrated that delete, and minting refuses to refer to deleted
//! elements, so no member will mint a new reference to `p`. References minted
//! earlier were sent before the ack that reported the delete, and an ack only
//! counts here once this replica has integrated everything its sender had
//! authored when sending it. So no reference to `p` is still on its way, and
//! nothing can ever ask for `p` again.
//!
//! This needs a fixed member list. A replica created without one never
//! compacts and never forgets an op.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};

use crate::op::Op;
use crate::state::{Applied, DocState, LoadError, POISON_WINDOW};
use crate::tag::{Lamport, ReplicaId, Tag};
use crate::wire;

/// An [`Op`] with its author and the author's sequence number for it (1, 2,
/// 3, … with no gaps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub origin: ReplicaId,
    pub seq: u64,
    pub op: Op,
}

impl Envelope {
    /// The op's Lamport time.
    pub fn lamport(&self) -> Lamport {
        self.op.lamport()
    }

    /// Whether the op's own identity fields agree with the envelope's
    /// author. A mismatch means a forged or corrupted message.
    fn is_consistent(&self) -> bool {
        self.seq > 0
            && match &self.op {
                Op::Ins { tag, after, .. } => {
                    tag.replica == self.origin && after.map_or(true, |a| a.counter < tag.counter)
                }
                Op::Del { target, ts } => target.counter < ts.0,
                Op::SetReg { node, ts, replica, .. } => {
                    *replica == self.origin && node.counter < ts.0
                }
            }
    }
}

/// What one replica tells the others about its durable state. Every field is
/// monotonic, so stale, repeated and reordered acks are harmless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    pub from: ReplicaId,
    /// Highest sequence number integrated, per author.
    pub seen: BTreeMap<ReplicaId, u64>,
    /// Every op `from` mints after this ack has a time above this.
    pub frontier: Lamport,
    /// `from` has integrated every op at or below this time.
    pub complete: Lamport,
    /// [`DocState::digest`], when the sender wants convergence to be visible.
    pub digest: Option<u32>,
}

/// The outcome of [`Replica::offer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offered {
    /// New; now held until it is its turn (which may be immediately).
    Accepted,
    /// Already integrated or already held.
    Duplicate,
    /// Refused: its time is implausibly far ahead, or it contradicts itself.
    Quarantined,
}

/// Why a local edit could not be minted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MintError {
    /// The element does not exist here, or has been deleted.
    NotLive(Tag),
}

/// [`Replica::compact_to`] was asked to go past the safe watermark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsafeWatermark {
    pub requested: Lamport,
    pub safe: Lamport,
}

/// One replica: a document plus everything needed to keep it in sync.
#[derive(Debug, Clone)]
pub struct Replica {
    id: ReplicaId,
    members: BTreeSet<ReplicaId>,
    doc: DocState,
    seen: BTreeMap<ReplicaId, u64>,
    held: BTreeMap<(ReplicaId, u64), Envelope>,
    /// Integrated envelopes some member may still lack.
    history: BTreeMap<(ReplicaId, u64), Envelope>,
    /// Per author: every op of theirs at or below this time is integrated.
    horizon: BTreeMap<ReplicaId, Lamport>,
    /// Per peer: the `complete` time of the latest ack that counts.
    complete: BTreeMap<ReplicaId, Lamport>,
    /// Per peer: the highest `seen` they have reported.
    peer_seen: BTreeMap<ReplicaId, BTreeMap<ReplicaId, u64>>,
    /// Acks waiting for this replica to catch up with their sender.
    early_acks: BTreeMap<ReplicaId, Ack>,
}

impl Replica {
    /// A fresh replica. `members` is the complete, fixed set of replicas that
    /// will ever edit this document (whether or not it lists `id`); leave it
    /// empty if that is not known, which disables compaction.
    pub fn new(id: ReplicaId, members: impl IntoIterator<Item = ReplicaId>) -> Self {
        let mut members: BTreeSet<_> = members.into_iter().collect();
        if !members.is_empty() {
            members.insert(id);
        }
        Replica {
            id,
            members,
            doc: DocState::new(),
            seen: BTreeMap::new(),
            held: BTreeMap::new(),
            history: BTreeMap::new(),
            horizon: BTreeMap::new(),
            complete: BTreeMap::new(),
            peer_seen: BTreeMap::new(),
            early_acks: BTreeMap::new(),
        }
    }

    pub fn id(&self) -> ReplicaId {
        self.id
    }

    pub fn doc(&self) -> &DocState {
        &self.doc
    }

    /// Highest sequence number integrated, per author.
    pub fn seen(&self) -> &BTreeMap<ReplicaId, u64> {
        &self.seen
    }

    /// Number of envelopes retained for peers that may lack them.
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Number of envelopes waiting for a predecessor or a parent.
    pub fn held_len(&self) -> usize {
        self.held.len()
    }

    // --- Local edits -----------------------------------------------------
    //
    // Minting does not change the replica. Persist the envelope, then pass
    // it to `integrate`; if persisting fails, nothing has happened.

    /// Mints an insert of `val` after `after` (`None`: at the start).
    pub fn mint_insert(&self, after: Option<Tag>, val: char) -> Result<Envelope, MintError> {
        after.map_or(Ok(()), |tag| self.require_live(tag))?;
        let tag = Tag { replica: self.id, counter: self.next_time().0 };
        Ok(self.envelope(Op::Ins { tag, after, val }))
    }

    /// Mints a delete of `target`.
    pub fn mint_delete(&self, target: Tag) -> Result<Envelope, MintError> {
        self.require_live(target)?;
        Ok(self.envelope(Op::Del { target, ts: self.next_time() }))
    }

    /// Mints a write of attribute `key` on `node`.
    pub fn mint_set(&self, node: Tag, key: String, val: String) -> Result<Envelope, MintError> {
        self.require_live(node)?;
        Ok(self.envelope(Op::SetReg { node, key, val, ts: self.next_time(), replica: self.id }))
    }

    fn require_live(&self, tag: Tag) -> Result<(), MintError> {
        if self.doc.is_live(tag) { Ok(()) } else { Err(MintError::NotLive(tag)) }
    }

    fn next_time(&self) -> Lamport {
        self.doc.frontier().tick()
    }

    fn envelope(&self, op: Op) -> Envelope {
        Envelope { origin: self.id, seq: self.seen_of(self.id) + 1, op }
    }

    fn seen_of(&self, origin: ReplicaId) -> u64 {
        self.seen.get(&origin).copied().unwrap_or(0)
    }

    // --- Receiving -------------------------------------------------------

    /// Takes in an envelope from the network. It is not applied yet: call
    /// [`Self::next_ready`] until it returns `None`.
    pub fn offer(&mut self, env: Envelope) -> Offered {
        if !env.is_consistent()
            || env.lamport().0 > self.doc.frontier().0.saturating_add(POISON_WINDOW)
        {
            return Offered::Quarantined;
        }
        let key = (env.origin, env.seq);
        if env.seq <= self.seen_of(env.origin) || self.held.contains_key(&key) {
            return Offered::Duplicate;
        }
        self.held.insert(key, env);
        Offered::Accepted
    }

    /// An envelope that can be integrated now, if there is one. It stays held
    /// until [`Self::integrate`] is called with it.
    pub fn next_ready(&self) -> Option<Envelope> {
        // Only each author's next envelope can be ready, so look at one per
        // author rather than scanning a possibly long backlog.
        let mut author = self.held.keys().next().map(|(origin, _)| *origin);
        while let Some(origin) = author {
            let next = self.held.get(&(origin, self.seen_of(origin) + 1));
            if let Some(env) = next.filter(|e| self.has_dependencies(&e.op)) {
                return Some(env.clone());
            }
            author = self
                .held
                .range((Excluded((origin, u64::MAX)), Unbounded))
                .next()
                .map(|((origin, _), _)| *origin);
        }
        None
    }

    fn has_dependencies(&self, op: &Op) -> bool {
        match op {
            Op::Ins { after, .. } => after.map_or(true, |a| self.doc.has_observed(a)),
            Op::Del { target, .. } => self.doc.has_observed(*target),
            Op::SetReg { node, .. } => self.doc.has_observed(*node),
        }
    }

    /// Applies an envelope that has been persisted: one just minted, one from
    /// [`Self::next_ready`], or one read back from the log. Returns `None`,
    /// changing nothing, if it is not the next one from its author.
    pub fn integrate(&mut self, env: Envelope) -> Option<Applied> {
        let key = (env.origin, env.seq);
        self.held.remove(&key);
        if env.seq != self.seen_of(env.origin) + 1 {
            return None;
        }
        let time = env.lamport();
        let applied = self.doc.apply(env.op.clone());
        self.seen.insert(env.origin, env.seq);
        raise(&mut self.horizon, env.origin, time);
        self.history.insert(key, env);
        self.settle_acks();
        Some(applied)
    }

    // --- Anti-entropy ----------------------------------------------------

    /// This replica's current [`Ack`]. Send it periodically: it is how peers
    /// find out what to resend and what they may forget.
    pub fn ack(&self) -> Ack {
        Ack {
            from: self.id,
            seen: self.seen.clone(),
            frontier: self.doc.frontier(),
            complete: self.complete_here(),
            digest: None,
        }
    }

    /// Takes in a peer's ack.
    pub fn receive_ack(&mut self, ack: Ack) {
        if ack.from == self.id {
            return;
        }
        let reported = self.peer_seen.entry(ack.from).or_default();
        for (&origin, &seq) in &ack.seen {
            let known = reported.entry(origin).or_insert(0);
            *known = seq.max(*known);
        }
        self.early_acks.insert(ack.from, ack);
        self.settle_acks();
    }

    /// Envelopes the sender of `ack` lacks and this replica has, in author
    /// order.
    pub fn missing_from<'a>(&'a self, ack: &'a Ack) -> impl Iterator<Item = &'a Envelope> + 'a {
        self.history
            .values()
            .filter(move |e| e.seq > ack.seen.get(&e.origin).copied().unwrap_or(0))
    }

    /// Whether `ack` reports something this replica does not have.
    pub fn lacks_something_in(&self, ack: &Ack) -> bool {
        ack.seen.iter().any(|(&origin, &seq)| seq > self.seen_of(origin))
    }

    /// Lets each waiting ack count once everything its sender had authored
    /// when sending it has been integrated here.
    fn settle_acks(&mut self) {
        let ready: Vec<ReplicaId> = self
            .early_acks
            .values()
            .filter(|a| self.seen_of(a.from) >= a.seen.get(&a.from).copied().unwrap_or(0))
            .map(|a| a.from)
            .collect();
        for from in ready {
            if let Some(ack) = self.early_acks.remove(&from) {
                raise(&mut self.horizon, from, ack.frontier);
                raise(&mut self.complete, from, ack.complete);
            }
        }
    }

    // --- Forgetting ------------------------------------------------------

    /// The time up to which this replica has integrated every member's ops.
    fn complete_here(&self) -> Lamport {
        let horizon = |m: &ReplicaId| {
            if *m == self.id {
                self.doc.frontier()
            } else {
                self.horizon.get(m).copied().unwrap_or_default()
            }
        };
        self.members.iter().map(horizon).min().unwrap_or_default()
    }

    /// The highest watermark it is currently safe to compact to; see the
    /// module docs for why. Zero without a member list.
    pub fn gc_watermark(&self) -> Lamport {
        self.members
            .iter()
            .filter(|m| **m != self.id)
            .map(|m| self.complete.get(m).copied().unwrap_or_default())
            .fold(self.complete_here(), Lamport::min)
    }

    /// Compacts to the safe watermark: folds the document's settled prefix
    /// and drops envelopes every member has. Returns tombstones dropped.
    pub fn compact(&mut self) -> usize {
        self.prune_history();
        self.doc.compact(self.gc_watermark())
    }

    /// Compacts to a caller-chosen watermark, refusing an unsafe one.
    pub fn compact_to(&mut self, watermark: Lamport) -> Result<usize, UnsafeWatermark> {
        let safe = self.gc_watermark();
        if watermark > safe {
            return Err(UnsafeWatermark { requested: watermark, safe });
        }
        Ok(self.doc.compact(watermark))
    }

    fn prune_history(&mut self) {
        if self.members.is_empty() {
            return;
        }
        let (id, members, peer_seen) = (self.id, &self.members, &self.peer_seen);
        self.history.retain(|(origin, seq), _| {
            members.iter().filter(|m| **m != id).any(|m| {
                let has = peer_seen.get(m).and_then(|s| s.get(origin)).copied().unwrap_or(0);
                has < *seq
            })
        });
    }

    // --- Checkpoints -----------------------------------------------------

    /// Serializes everything that must survive a restart: identity, `seen`,
    /// retained history and the document. Held envelopes are left out, since
    /// they were never acknowledged and peers will resend them.
    pub fn checkpoint(&self) -> Vec<u8> {
        let history = wire::encode(&wire::Msg::Ops(self.history.values().cloned().collect()));
        let mut b = MAGIC.to_vec();
        b.extend_from_slice(&self.id.0.to_le_bytes());
        b.extend_from_slice(&(self.seen.len() as u64).to_le_bytes());
        for (origin, seq) in &self.seen {
            b.extend_from_slice(&origin.0.to_le_bytes());
            b.extend_from_slice(&seq.to_le_bytes());
        }
        b.extend_from_slice(&(history.len() as u64).to_le_bytes());
        b.extend_from_slice(&history);
        b.extend_from_slice(&self.doc.snapshot_bytes());
        b
    }

    /// Restores a [`Self::checkpoint`]. What peers have acknowledged is not
    /// stored; it is relearned from their next acks.
    pub fn restore(
        bytes: &[u8],
        members: impl IntoIterator<Item = ReplicaId>,
    ) -> Result<Self, LoadError> {
        let mut rest = bytes.strip_prefix(MAGIC).ok_or(LoadError::BadMagic)?;
        let mut u64_field = || -> Result<u64, LoadError> {
            let (head, tail) = rest.split_first_chunk::<8>().ok_or(LoadError::Truncated)?;
            rest = tail;
            Ok(u64::from_le_bytes(*head))
        };
        let id = ReplicaId(u64_field()?);
        let mut seen = BTreeMap::new();
        for _ in 0..u64_field()? {
            seen.insert(ReplicaId(u64_field()?), u64_field()?);
        }
        let history_len = usize::try_from(u64_field()?).map_err(|_| LoadError::Truncated)?;
        if history_len > rest.len() {
            return Err(LoadError::Truncated);
        }
        let (history, doc) = rest.split_at(history_len);
        let Ok(wire::Msg::Ops(history)) = wire::decode(history) else {
            return Err(LoadError::Malformed);
        };

        let mut replica = Replica::new(id, members);
        replica.doc = DocState::load(doc)?;
        replica.seen = seen;
        for env in history {
            raise(&mut replica.horizon, env.origin, env.lamport());
            replica.history.insert((env.origin, env.seq), env);
        }
        // Everything at or below the floor was complete when it was folded.
        for member in replica.members.clone() {
            raise(&mut replica.horizon, member, replica.doc.floor());
        }
        Ok(replica)
    }
}

const MAGIC: &[u8] = b"MCREPL\x01";

fn raise(map: &mut BTreeMap<ReplicaId, Lamport>, key: ReplicaId, to: Lamport) {
    let entry = map.entry(key).or_default();
    *entry = entry.observe(to);
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ReplicaId = ReplicaId(1);
    const B: ReplicaId = ReplicaId(2);
    const C: ReplicaId = ReplicaId(3);

    fn text(r: &Replica) -> String {
        r.doc().visible().into_iter().map(|(_, c)| c).collect()
    }

    fn edit(r: &mut Replica, env: Result<Envelope, MintError>) -> Envelope {
        let env = env.unwrap();
        assert_eq!(r.integrate(env.clone()), Some(Applied::Applied));
        env
    }

    fn receive(r: &mut Replica, env: &Envelope) -> Offered {
        let offered = r.offer(env.clone());
        while let Some(e) = r.next_ready() {
            r.integrate(e);
        }
        offered
    }

    /// Every replica acks to every other, `rounds` times.
    fn gossip(replicas: &mut [&mut Replica], rounds: usize) {
        for _ in 0..rounds {
            let acks: Vec<Ack> = replicas.iter().map(|r| r.ack()).collect();
            for r in replicas.iter_mut() {
                for ack in &acks {
                    r.receive_ack(ack.clone());
                }
            }
        }
    }

    #[test]
    fn envelopes_wait_for_their_predecessor_and_their_parent() {
        let mut a = Replica::new(A, []);
        let mut b = Replica::new(B, []);
        let mut c = Replica::new(C, []);
        let a1 = edit(&mut a.clone(), a.mint_insert(None, 'a'));
        a.integrate(a1.clone());
        receive(&mut b, &a1);
        let e = b.mint_insert(Some(a1.op.primary_tag()), 'b');
        let b1 = edit(&mut b, e);
        let e = b.mint_insert(Some(b1.op.primary_tag()), 'c');
        let b2 = edit(&mut b, e);

        assert_eq!(receive(&mut c, &b2), Offered::Accepted); // predecessor missing
        assert_eq!(receive(&mut c, &b1), Offered::Accepted); // parent missing
        assert_eq!((text(&c).as_str(), c.held_len()), ("", 2));
        assert!(c.ack().seen.is_empty(), "held envelopes are not acknowledged");
        receive(&mut c, &a1);
        assert_eq!((text(&c).as_str(), c.held_len()), ("abc", 0));
        assert_eq!(receive(&mut c, &b1), Offered::Duplicate);
    }

    #[test]
    fn an_op_refused_as_too_far_ahead_arrives_once_the_gap_closes() {
        let (id, far) = (ReplicaId, POISON_WINDOW + 5);
        let ins = |origin: u64, seq: u64, counter: u64| {
            let tag = Tag { replica: id(origin), counter };
            Envelope { origin: id(origin), seq, op: Op::Ins { tag, after: None, val: 'x' } }
        };
        // C is honestly that far ahead, because it has seen a long history.
        let (mut b, mut c) = (Replica::new(id(2), []), Replica::new(id(3), []));
        let history = [ins(1, 1, 10), ins(1, 2, far - 1)];
        for env in history.iter().chain([&ins(3, 1, far)]) {
            c.integrate(env.clone()).unwrap();
        }
        assert_eq!(b.offer(ins(3, 1, far)), Offered::Quarantined);
        // Nothing is lost: B's ack says that it lacks the op, so C resends.
        let mut rounds = 0;
        while c.missing_from(&b.ack()).next().is_some() {
            for env in c.missing_from(&b.ack()).cloned().collect::<Vec<_>>() {
                b.offer(env);
            }
            while let Some(env) = b.next_ready() {
                b.integrate(env);
            }
            rounds += 1;
            assert!(rounds < 5, "stuck");
        }
        assert_eq!(b.doc().snapshot_bytes(), c.doc().snapshot_bytes());
    }

    #[test]
    fn forged_and_inconsistent_envelopes_are_quarantined() {
        let mut a = Replica::new(A, []);
        let ins = |origin, tag_owner, counter| Envelope {
            origin,
            seq: 1,
            op: Op::Ins { tag: Tag { replica: tag_owner, counter }, after: None, val: 'x' },
        };
        assert_eq!(a.offer(ins(B, B, POISON_WINDOW + 1)), Offered::Quarantined);
        assert_eq!(a.offer(ins(B, C, 1)), Offered::Quarantined);
        assert_eq!(a.next_ready(), None);
        assert_eq!(a.offer(ins(B, B, 1)), Offered::Accepted);
    }

    #[test]
    fn edits_cannot_refer_to_deleted_elements() {
        let mut a = Replica::new(A, []);
        let e = a.mint_insert(None, 'x');
        let tag = edit(&mut a, e).op.primary_tag();
        let e = a.mint_delete(tag);
        edit(&mut a, e);
        assert_eq!(a.mint_insert(Some(tag), 'y'), Err(MintError::NotLive(tag)));
        assert_eq!(a.mint_delete(tag), Err(MintError::NotLive(tag)));
        assert_eq!(a.mint_set(tag, "k".into(), "v".into()), Err(MintError::NotLive(tag)));
    }

    #[test]
    fn gc_above_watermark_is_rejected() {
        let mut a = Replica::new(A, [A, B]);
        let mut b = Replica::new(B, [A, B]);
        let e = a.mint_insert(None, 'x');
        let ins = edit(&mut a, e);
        let e = a.mint_delete(ins.op.primary_tag());
        let del = edit(&mut a, e);

        // B has seen neither op: nothing is safe.
        gossip(&mut [&mut a, &mut b], 3);
        assert_eq!(a.gc_watermark(), Lamport(0));
        assert_eq!(
            a.compact_to(Lamport(2)),
            Err(UnsafeWatermark { requested: Lamport(2), safe: Lamport(0) })
        );
        assert_eq!(a.doc().tombstones(), 1);

        // B has both, and A knows it.
        receive(&mut b, &ins);
        receive(&mut b, &del);
        gossip(&mut [&mut a, &mut b], 3);
        assert_eq!(a.gc_watermark(), Lamport(2));
        assert_eq!(a.compact_to(Lamport(2)), Ok(1));
        assert!(a.compact_to(Lamport(3)).is_err());
    }

    /// The race the watermark exists for: B inserts after an element before
    /// learning that A deleted it, and B's ack overtakes the insert.
    #[test]
    fn an_ack_does_not_count_until_its_senders_ops_have_arrived() {
        let mut a = Replica::new(A, [A, B]);
        let mut b = Replica::new(B, [A, B]);
        let e = a.mint_insert(None, 'x');
        let x = edit(&mut a, e);
        receive(&mut b, &x);
        let e = a.mint_delete(x.op.primary_tag());
        let del = edit(&mut a, e);
        let e = b.mint_insert(Some(x.op.primary_tag()), 'y');
        let y = edit(&mut b, e);
        receive(&mut b, &del);

        // Acks flow both ways; `y` is still in flight.
        gossip(&mut [&mut a, &mut b], 3);
        assert_eq!(a.compact(), 0, "`y` still refers to the deleted element");

        receive(&mut a, &y);
        gossip(&mut [&mut a, &mut b], 3);
        assert_eq!(a.compact(), 1);
        b.compact();
        assert_eq!(text(&a), "y");
        assert_eq!(a.doc().snapshot_bytes(), b.doc().snapshot_bytes());
    }

    #[test]
    fn history_is_kept_until_every_member_has_it() {
        let mut a = Replica::new(A, [A, B, C]);
        let mut b = Replica::new(B, [A, B, C]);
        let mut c = Replica::new(C, [A, B, C]);
        let e = a.mint_insert(None, 'x');
        let x = edit(&mut a, e);
        receive(&mut b, &x);
        gossip(&mut [&mut a, &mut b, &mut c], 2);
        a.compact();
        assert_eq!(a.missing_from(&c.ack()).collect::<Vec<_>>(), [&x]);
        receive(&mut c, &x);
        gossip(&mut [&mut a, &mut b, &mut c], 2);
        a.compact();
        assert_eq!(a.history_len(), 0);
    }

    #[test]
    fn checkpoint_round_trips() {
        let mut a = Replica::new(A, [A, B]);
        let e = a.mint_insert(None, 'é');
        let x = edit(&mut a, e);
        let e = a.mint_set(x.op.primary_tag(), "bold".into(), "yes".into());
        edit(&mut a, e);
        let bytes = a.checkpoint();
        let back = Replica::restore(&bytes, [A, B]).unwrap();
        assert_eq!(back.checkpoint(), bytes);
        assert_eq!(back.doc(), a.doc());
        assert_eq!(back.mint_insert(None, 'z'), a.mint_insert(None, 'z'));
        for cut in 0..bytes.len() {
            assert!(Replica::restore(&bytes[..cut], []).is_err(), "cut at {cut}");
        }
    }
}
