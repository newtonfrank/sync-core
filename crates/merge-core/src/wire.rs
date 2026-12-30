//! The peer-to-peer wire contract: CBOR, one message per frame.
//!
//! ```text
//! op  = { v: 1, replica_id, seq, lamport, tag: [replica, counter], op }
//! op.op = {"ins": {after, val}} | {"del": null} | {"set": {key, val}}
//! msg = {"ops": [op…]} | {"ack": {v, from, seen, frontier, complete, digest}}
//! ```
//!
//! The relay never decodes these. Decoding is strict: a frame that does not
//! describe a well-formed message is an error, never a partial result.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::op::Op;
use crate::replica::{Ack, Envelope};
use crate::tag::{Lamport, ReplicaId, Tag};

/// Wire format version. Peers on a different one are refused, not guessed at.
const VERSION: u8 = 1;

/// A decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    Ops(Vec<Envelope>),
    Ack(Ack),
}

/// Why a frame was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// Not CBOR, or not a message this version knows.
    Malformed,
    /// A message from a different protocol version.
    Version(u8),
    /// Bytes remain after a complete message.
    TrailingBytes,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireMsg {
    Ops(Vec<WireOp>),
    Ack(WireAck),
}

#[derive(Serialize, Deserialize)]
struct WireOp {
    v: u8,
    replica_id: u64,
    seq: u64,
    lamport: u64,
    tag: (u64, u64),
    op: WireKind,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireKind {
    Ins { after: Option<(u64, u64)>, val: char },
    Del,
    Set { key: String, val: String },
}

#[derive(Serialize, Deserialize)]
struct WireAck {
    v: u8,
    from: u64,
    seen: BTreeMap<u64, u64>,
    frontier: u64,
    complete: u64,
    digest: Option<u32>,
}

fn pack(t: Tag) -> (u64, u64) {
    (t.replica.0, t.counter)
}

fn unpack((replica, counter): (u64, u64)) -> Tag {
    Tag { replica: ReplicaId(replica), counter }
}

/// Encodes one frame.
pub fn encode(msg: &Msg) -> Vec<u8> {
    let wire = match msg {
        Msg::Ops(ops) => WireMsg::Ops(ops.iter().map(wire_op).collect()),
        Msg::Ack(a) => WireMsg::Ack(WireAck {
            v: VERSION,
            from: a.from.0,
            seen: a.seen.iter().map(|(r, s)| (r.0, *s)).collect(),
            frontier: a.frontier.0,
            complete: a.complete.0,
            digest: a.digest,
        }),
    };
    let mut out = Vec::new();
    ciborium::into_writer(&wire, &mut out).expect("writing to a Vec cannot fail");
    out
}

/// Decodes one frame.
pub fn decode(mut bytes: &[u8]) -> Result<Msg, WireError> {
    let wire: WireMsg = ciborium::from_reader(&mut bytes).map_err(|_| WireError::Malformed)?;
    if !bytes.is_empty() {
        return Err(WireError::TrailingBytes);
    }
    match wire {
        WireMsg::Ops(ops) => ops.into_iter().map(envelope).collect::<Result<_, _>>().map(Msg::Ops),
        WireMsg::Ack(a) => {
            check_version(a.v)?;
            Ok(Msg::Ack(Ack {
                from: ReplicaId(a.from),
                seen: a.seen.into_iter().map(|(r, s)| (ReplicaId(r), s)).collect(),
                frontier: Lamport(a.frontier),
                complete: Lamport(a.complete),
                digest: a.digest,
            }))
        }
    }
}

fn check_version(v: u8) -> Result<(), WireError> {
    if v == VERSION { Ok(()) } else { Err(WireError::Version(v)) }
}

fn wire_op(e: &Envelope) -> WireOp {
    let op = match &e.op {
        Op::Ins { after, val, .. } => WireKind::Ins { after: after.map(pack), val: *val },
        Op::Del { .. } => WireKind::Del,
        Op::SetReg { key, val, .. } => WireKind::Set { key: key.clone(), val: val.clone() },
    };
    WireOp {
        v: VERSION,
        replica_id: e.origin.0,
        seq: e.seq,
        lamport: e.lamport().0,
        tag: pack(e.op.primary_tag()),
        op,
    }
}

fn envelope(w: WireOp) -> Result<Envelope, WireError> {
    check_version(w.v)?;
    let (origin, ts, tag) = (ReplicaId(w.replica_id), Lamport(w.lamport), unpack(w.tag));
    let op = match w.op {
        WireKind::Ins { .. } if tag.counter != ts.0 => return Err(WireError::Malformed),
        WireKind::Ins { after, val } => Op::Ins { tag, after: after.map(unpack), val },
        WireKind::Del => Op::Del { target: tag, ts },
        WireKind::Set { key, val } => Op::SetReg { node: tag, key, val, ts, replica: origin },
    };
    Ok(Envelope { origin, seq: w.seq, op })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Envelope> {
        let (r, t) = (ReplicaId(u64::MAX), |c| Tag { replica: ReplicaId(u64::MAX), counter: c });
        let ops = [
            Op::Ins { tag: t(1), after: None, val: 'é' },
            Op::Ins { tag: t(2), after: Some(t(1)), val: '🦀' },
            Op::Del { target: t(1), ts: Lamport(3) },
            Op::SetReg { node: t(2), key: "k".into(), val: "v".into(), ts: Lamport(4), replica: r },
        ];
        (1..).zip(ops).map(|(seq, op)| Envelope { origin: r, seq, op }).collect()
    }

    #[test]
    fn messages_round_trip() {
        let ack = Ack {
            from: ReplicaId(7),
            seen: [(ReplicaId(1), 5), (ReplicaId(7), 2)].into(),
            frontier: Lamport(9),
            complete: Lamport(4),
            digest: Some(0xDEAD_BEEF),
        };
        for msg in [Msg::Ops(sample()), Msg::Ops(vec![]), Msg::Ack(ack)] {
            assert_eq!(decode(&encode(&msg)), Ok(msg));
        }
    }

    #[test]
    fn damaged_frames_are_refused() {
        let good = encode(&Msg::Ops(sample()));
        for cut in 0..good.len() {
            assert_eq!(decode(&good[..cut]), Err(WireError::Malformed), "cut at {cut}");
        }
        let mut long = good.clone();
        long.push(0);
        assert_eq!(decode(&long), Err(WireError::TrailingBytes));
    }

    #[test]
    fn other_versions_are_refused() {
        let mut op = wire_op(&sample()[0]);
        op.v = 2;
        let mut bytes = Vec::new();
        ciborium::into_writer(&WireMsg::Ops(vec![op]), &mut bytes).unwrap();
        assert_eq!(decode(&bytes), Err(WireError::Version(2)));
    }
}
