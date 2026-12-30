//! wasm-bindings: the merge core for JavaScript.
//!
//! [`Core`] is a [`Replica`] plus the encodings around it. It does no I/O:
//! JavaScript stores the log records it hands out and moves its frames. What
//! the caller must respect is the order: **store the records, then send the
//! frame or an ack.** Peers rely on anything they have been told being
//! durable.
//!
//! Text positions are in Unicode code points, not UTF-16 units.

use log_store::{encode, scan};
use merge_core::wire::{self, Msg};
use merge_core::{Envelope, Replica, ReplicaId, Tag};
use wasm_bindgen::prelude::*;

/// One replica of a document.
#[wasm_bindgen]
pub struct Core {
    replica: Replica,
    /// The elements the user is looking at; see [`Core::show`].
    shown: Vec<Tag>,
}

/// What a local edit produced.
#[wasm_bindgen(getter_with_clone)]
pub struct Change {
    /// Log records to append.
    pub records: Vec<u8>,
    /// The frame to send once they are stored.
    pub frame: Vec<u8>,
}

/// What an incoming frame led to.
#[wasm_bindgen(getter_with_clone)]
#[derive(Default)]
pub struct Received {
    /// Log records to append; empty if the frame held nothing new.
    pub records: Vec<u8>,
    /// The author of each of those records.
    pub authors: Vec<u64>,
    /// If the frame was an ack: who sent it.
    pub peer: Option<u64>,
    /// How many ops the ack's sender lacks.
    pub behind: u32,
    /// Whether the ack's sender has ops that this replica lacks.
    pub ahead: bool,
    /// Whether the ack's sender had exactly this replica's state.
    pub converged: bool,
    /// Ops the sender lacks, to be sent back.
    pub reply: Option<Vec<u8>>,
}

/// Most ops in one reply. The peer's next ack asks for the rest.
const REPLY_LIMIT: usize = 5_000;
/// Most bytes in one reply, unless its first op alone is larger. The relay
/// refuses frames over 16 MiB.
const REPLY_BYTES: usize = 2 << 20;

#[wasm_bindgen]
impl Core {
    /// A replica with an empty document. The id must never have been used
    /// before.
    #[wasm_bindgen(constructor)]
    pub fn new(id: u64) -> Core {
        // No member list: browser tabs come and go, so there is no telling
        // when everyone has seen a delete, and nothing is compacted.
        Core { replica: Replica::new(ReplicaId(id), []), shown: Vec::new() }
    }

    /// Restores a replica from its log. Fails if the log is damaged.
    pub fn recover(id: u64, log: &[u8]) -> Result<Core, JsError> {
        recover(id, log).map_err(|e| JsError::new(&e))
    }

    /// The current text. Until the next call, [`Core::splice`] counts
    /// positions in this text, whatever arrives from peers meanwhile.
    pub fn show(&mut self) -> String {
        let visible = self.replica.doc().visible();
        self.shown = visible.iter().map(|(tag, _)| *tag).collect();
        visible.into_iter().map(|(_, c)| c).collect()
    }

    /// Replaces `remove` characters at `index` with `insert`, in the text
    /// last shown and as changed by splices since.
    pub fn splice(&mut self, index: usize, remove: usize, insert: &str) -> Change {
        let start = index.min(self.shown.len());
        let end = start.saturating_add(remove).min(self.shown.len());
        let mut made = Vec::new();
        let removed: Vec<Tag> = self.shown[start..end].to_vec();
        for tag in removed {
            // A peer may have deleted it already.
            if self.replica.doc().is_live(tag) {
                made.push(self.commit(self.replica.mint_delete(tag)));
            }
        }
        let live = |tag: &&Tag| self.replica.doc().is_live(**tag);
        let mut after = self.shown[..start].iter().rev().find(live).copied();
        let mut inserted = Vec::new();
        for c in insert.chars() {
            let env = self.commit(self.replica.mint_insert(after, c));
            after = Some(env.op.primary_tag());
            inserted.extend(after);
            made.push(env);
        }
        self.shown.splice(start..end, inserted);
        Change { records: records(&made), frame: wire::encode(&Msg::Ops(made)) }
    }

    /// Takes in a frame from a peer.
    #[wasm_bindgen(js_name = applyOps)]
    pub fn apply_ops(&mut self, frame: &[u8]) -> Result<Received, JsError> {
        match wire::decode(frame).map_err(|e| JsError::new(&format!("bad frame: {e:?}")))? {
            Msg::Ops(ops) => Ok(self.take_in(ops)),
            Msg::Ack(ack) => {
                let mut missing: Vec<Envelope> =
                    self.replica.missing_from(&ack).cloned().collect();
                // Oldest first: a peer refuses ops too far ahead of what it
                // has, so the first batch must be one that it can take.
                missing.sort_by_key(Envelope::lamport);
                let ahead = self.replica.lacks_something_in(&ack);
                let received = Received {
                    peer: Some(ack.from.0),
                    behind: missing.len() as u32,
                    ahead,
                    converged: missing.is_empty()
                        && !ahead
                        && ack.digest == Some(self.replica.doc().digest()),
                    reply: (!missing.is_empty()).then(|| {
                        let mut bytes = 0;
                        let fits = |env: &Envelope| {
                            let first = bytes == 0;
                            bytes += encode(env).len();
                            first || bytes <= REPLY_BYTES
                        };
                        let batch =
                            missing.into_iter().take(REPLY_LIMIT).take_while(fits).collect();
                        wire::encode(&Msg::Ops(batch))
                    }),
                    ..Received::default()
                };
                self.replica.receive_ack(ack);
                Ok(received)
            }
        }
    }

    /// Takes in everything another replica had in its log.
    pub fn absorb(&mut self, log: &[u8]) -> Result<Received, JsError> {
        let mut ops = Vec::new();
        scan(&mut log.to_vec(), false, |env| ops.push(env))
            .map_err(|e| JsError::new(&format!("the log is damaged at byte {}", e.offset)))?;
        Ok(self.take_in(ops))
    }

    /// The frame that tells peers what this replica has.
    pub fn ack(&self) -> Vec<u8> {
        let mut ack = self.replica.ack();
        ack.digest = Some(self.replica.doc().digest());
        wire::encode(&Msg::Ack(ack))
    }

    /// The document as a reader sees it, now.
    pub fn text(&self) -> String {
        self.replica.doc().visible().into_iter().map(|(_, c)| c).collect()
    }

    /// The canonical state bytes: equal for any two replicas, on any
    /// platform, that have the same ops.
    #[wasm_bindgen(js_name = exportState)]
    pub fn export_state(&self) -> Vec<u8> {
        self.replica.doc().snapshot_bytes()
    }

    /// Number of ops this replica has.
    #[wasm_bindgen(getter)]
    pub fn size(&self) -> f64 {
        self.replica.seen().values().sum::<u64>() as f64
    }
}

impl Core {
    fn commit(&mut self, minted: Result<Envelope, merge_core::MintError>) -> Envelope {
        let env = minted.expect("only live elements are visible");
        self.replica.integrate(env.clone());
        env
    }

    fn take_in(&mut self, ops: Vec<Envelope>) -> Received {
        let mut taken = Vec::new();
        for env in ops {
            self.replica.offer(env);
            // At once: whether the next op is too far ahead depends on it.
            while let Some(env) = self.replica.next_ready() {
                self.replica.integrate(env.clone());
                taken.push(env);
            }
        }
        Received {
            records: records(&taken),
            authors: taken.iter().map(|e| e.origin.0).collect(),
            ..Received::default()
        }
    }
}

fn recover(id: u64, log: &[u8]) -> Result<Core, String> {
    let mut core = Core::new(id);
    let mut complete = true;
    scan(&mut log.to_vec(), false, |env| complete &= core.replica.integrate(env).is_some())
        .map_err(|e| format!("the log is damaged at byte {}", e.offset))?;
    core.show();
    if complete { Ok(core) } else { Err("the log has records missing".into()) }
}

fn records(ops: &[Envelope]) -> Vec<u8> {
    ops.iter().flat_map(encode).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_core::Op;

    /// Two cores, everything `from` makes going straight to `to`.
    fn send(change: &Change, to: &mut Core) {
        to.apply_ops(&change.frame).ok().unwrap();
    }

    #[test]
    fn edits_travel_and_logs_restore() {
        let (mut a, mut b) = (Core::new(1), Core::new(2));
        let first = a.splice(0, 0, "héllo 🦀");
        send(&first, &mut b);
        b.show();
        let second = b.splice(1, 4, "i");
        send(&second, &mut a);
        assert_eq!(a.text(), "hi 🦀");
        assert_eq!(a.export_state(), b.export_state());

        let log = [first.records, second.records].concat();
        let restored = Core::recover(1, &log).ok().unwrap();
        assert_eq!(restored.export_state(), a.export_state());
        assert_eq!(restored.size(), a.size());
    }

    #[test]
    fn acks_fetch_what_is_missing_and_report_convergence() {
        let (mut a, mut b) = (Core::new(1), Core::new(2));
        a.splice(0, 0, "abc"); // never delivered
        let got = a.apply_ops(&b.ack()).ok().unwrap();
        assert_eq!((got.peer, got.behind, got.ahead, got.converged), (Some(2), 3, false, false));
        assert!(b.apply_ops(&a.ack()).ok().unwrap().ahead);

        let taken = b.apply_ops(&got.reply.unwrap()).ok().unwrap();
        assert_eq!(taken.authors, [1, 1, 1]);
        let got = a.apply_ops(&b.ack()).ok().unwrap();
        assert!(got.converged && got.reply.is_none());
    }

    #[test]
    fn a_log_with_a_record_missing_is_refused() {
        let mut a = Core::new(1);
        a.splice(0, 0, "a");
        let second = a.splice(1, 0, "b").records;
        assert!(recover(1, &second).is_err());
    }

    /// Otherwise a batch could consist of nothing but ops that the peer has
    /// to refuse for being too far ahead, and so would every one after it.
    #[test]
    fn a_reply_starts_with_the_oldest_ops() {
        let (mut early, mut late, reader) = (Core::new(2), Core::new(1), Core::new(3));
        send(&early.splice(0, 0, &"x".repeat(REPLY_LIMIT)), &mut late);
        late.splice(0, 0, "y");
        let reply = late.apply_ops(&reader.ack()).ok().unwrap().reply.unwrap();
        let Ok(Msg::Ops(ops)) = wire::decode(&reply) else { panic!("not ops") };
        assert_eq!(ops.len(), REPLY_LIMIT);
        assert!(ops.iter().all(|e| e.origin == ReplicaId(2)));
        assert!(ops.is_sorted_by_key(|e| e.lamport()));
    }

    /// The relay refuses frames over 16 MiB, and would every time.
    #[test]
    fn a_reply_is_limited_in_bytes_too() {
        let (mut a, mut reader) = (Core::new(1), Core::new(2));
        a.splice(0, 0, "x");
        let node = a.replica.doc().visible()[0].0;
        for _ in 0..5 {
            let env = a.replica.mint_set(node, "note".into(), "v".repeat(1_000_000)).unwrap();
            a.replica.integrate(env);
        }
        for round in 0.. {
            let Some(reply) = a.apply_ops(&reader.ack()).ok().unwrap().reply else { break };
            assert!(reply.len() < 3 << 20 && round < 6, "{} bytes in round {round}", reply.len());
            reader.apply_ops(&reply).ok().unwrap();
        }
        assert_eq!(a.export_state(), reader.export_state());
    }

    /// Each op is close enough to the one before it, but not to an empty
    /// document.
    #[test]
    fn a_log_that_spans_a_long_time_is_absorbed_whole() {
        let op = |seq: u64, time: u64| {
            let tag = Tag { replica: ReplicaId(1), counter: time };
            Envelope { origin: ReplicaId(1), seq, op: Op::Ins { tag, after: None, val: 'x' } }
        };
        let log = records(&[op(1, 900_000), op(2, 1_800_000), op(3, 2_700_000)]);
        let mut b = Core::new(2);
        assert_eq!(b.absorb(&log).ok().unwrap().authors.len(), 3);
        assert_eq!(b.text(), "xxx");
    }

    #[test]
    fn a_splice_means_what_was_shown_not_what_has_arrived_since() {
        let send = |ops: &Change, to: &mut Core| drop(to.apply_ops(&ops.frame).ok().unwrap());
        let (mut a, mut b) = (Core::new(1), Core::new(2));
        send(&a.splice(0, 0, "hello"), &mut b);
        assert_eq!(b.show(), "hello");
        // `a` adds inside, before and after what `b` is about to replace,
        // and deletes part of it.
        for (at, remove, insert) in [(5, 0, ">"), (2, 0, "Z"), (1, 1, ""), (1, 0, "<")] {
            send(&a.splice(at, remove, insert), &mut b);
        }
        assert_eq!(b.text(), "h<Zllo>");
        b.splice(1, 3, "a");
        assert_eq!(b.text().replace('a', ""), "h<Zo>");
        // What `b` shows now is "hao": its own edits count, `a`'s do not yet.
        b.splice(3, 0, "!");
        assert_eq!(b.text().replace('a', ""), "h<Zo!>");
        // An insert next to something that is gone lands beside it.
        send(&a.splice(0, 1, ""), &mut b);
        b.splice(1, 0, "H");
        assert_eq!(b.text().replace('a', ""), "H<Zo!>");
    }

    #[test]
    fn another_replicas_log_can_be_absorbed() {
        let (mut a, mut b) = (Core::new(1), Core::new(2));
        let log = a.splice(0, 0, "abc").records;
        assert_eq!(b.absorb(&log).ok().unwrap().authors.len(), 3);
        assert_eq!(b.absorb(&log).ok().unwrap().authors.len(), 0);
        assert_eq!(b.text(), "abc");
    }

    #[test]
    fn out_of_range_splices_are_clamped() {
        let mut a = Core::new(1);
        a.splice(99, 99, "ab");
        a.splice(1, usize::MAX, "");
        assert_eq!(a.text(), "a");
    }
}
