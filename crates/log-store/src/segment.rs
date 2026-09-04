//! Length-last CRC'd record format (Task 2.1).
//!
//! On-disk record layout, in bytes:
//!
//! ```text
//! [u32 payload_len][u8 op_type][u64 lamport][u128 tag][payload][u32 crc32c]
//! ```
//!
//! The 29-byte fixed header (`payload_len`, `op_type`, `lamport`, `tag`) is
//! followed by a variable payload and a trailing CRC32C (Castagnoli) that
//! covers every byte preceding it. The **length and CRC are written last** by
//! the writer (Task 2.2): a crash mid-append leaves a record whose declared
//! length or checksum does not match its bytes, which [`try_decode`] reports
//! as [`DecodeError::Torn`] rather than ever surfacing a false-valid record.
//!
//! A checksum mismatch on an otherwise complete record is a different, harder
//! failure — bit-rot or a partial overwrite of committed data — and is
//! reported as the terminal [`DecodeError::Crc`].

use merge_core::{Lamport, Op, ReplicaId, Tag};

/// Fixed header size: `u32` + `u8` + `u64` + `u128`.
const HEADER_LEN: usize = 4 + 1 + 8 + 16;
/// Trailing CRC32C size.
const CRC_LEN: usize = 4;
/// Upper bound on a single record's payload. A declared `payload_len` above
/// this is treated as a torn/garbage tail rather than a real record, so a
/// corrupt length field can never trigger a multi-gigabyte allocation.
const MAX_PAYLOAD: u32 = 1 << 20;

const OP_INS: u8 = 0;
const OP_DEL: u8 = 1;
const OP_SETREG: u8 = 2;

/// A decoded record: an [`Op`] plus the record-level causal metadata the
/// recovery scan (Task 2.3) needs without re-deriving it from the op — the
/// committed Lamport time at which the writer appended it and the op's
/// primary [`Tag`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub lamport: Lamport,
    pub tag: Tag,
    pub op: Op,
}

impl Record {
    /// Build a record, taking `lamport` from the op where the op carries one
    /// (`SetReg::ts`) and `tag` from [`Op::primary_tag`].
    pub fn new(lamport: Lamport, op: Op) -> Self {
        Record {
            lamport,
            tag: op.primary_tag(),
            op,
        }
    }
}

/// Why [`try_decode`] could not produce a [`Record`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The buffer ends before the record does, or its declared length is
    /// impossible. Recovery truncates the log here and keeps everything
    /// before it. Not terminal.
    Torn,
    /// A complete record whose CRC32C does not match its bytes: bit-rot or a
    /// partial overwrite of already-committed data. Terminal — recovery must
    /// not silently discard it.
    Crc,
}

/// Encode one record into its on-disk byte form.
pub fn encode(record: &Record) -> Vec<u8> {
    let payload = encode_payload(&record.op);
    let op_type = op_type_of(&record.op);

    let mut buf = Vec::with_capacity(HEADER_LEN + payload.len() + CRC_LEN);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.push(op_type);
    buf.extend_from_slice(&record.lamport.0.to_le_bytes());
    buf.extend_from_slice(&tag_to_u128(record.tag).to_le_bytes());
    buf.extend_from_slice(&payload);

    let crc = crc32c(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    buf
}

/// Try to decode the record at the front of `buf`.
///
/// On success returns the [`Record`] and the number of bytes it consumed, so
/// the caller can advance and decode the next one. On failure see
/// [`DecodeError`].
pub fn try_decode(buf: &[u8]) -> Result<(Record, usize), DecodeError> {
    if buf.len() < HEADER_LEN {
        return Err(DecodeError::Torn);
    }
    let payload_len = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    if payload_len > MAX_PAYLOAD {
        return Err(DecodeError::Torn);
    }
    let payload_len = payload_len as usize;
    let total = HEADER_LEN + payload_len + CRC_LEN;
    if buf.len() < total {
        return Err(DecodeError::Torn);
    }

    let stored_crc = u32::from_le_bytes(buf[HEADER_LEN + payload_len..total].try_into().unwrap());
    if crc32c(&buf[..HEADER_LEN + payload_len]) != stored_crc {
        return Err(DecodeError::Crc);
    }

    let op_type = buf[4];
    let lamport = Lamport(u64::from_le_bytes(buf[5..13].try_into().unwrap()));
    let tag = u128_to_tag(u128::from_le_bytes(buf[13..29].try_into().unwrap()));
    let payload = &buf[HEADER_LEN..HEADER_LEN + payload_len];

    let op = decode_payload(op_type, tag, lamport, payload).ok_or(DecodeError::Crc)?;

    Ok((Record { lamport, tag, op }, total))
}

fn op_type_of(op: &Op) -> u8 {
    match op {
        Op::Ins { .. } => OP_INS,
        Op::Del { .. } => OP_DEL,
        Op::SetReg { .. } => OP_SETREG,
    }
}

fn encode_payload(op: &Op) -> Vec<u8> {
    let mut p = Vec::new();
    match op {
        Op::Ins { after, val, .. } => {
            match after {
                Some(t) => {
                    p.push(1);
                    p.extend_from_slice(&tag_to_u128(*t).to_le_bytes());
                }
                None => p.push(0),
            }
            p.extend_from_slice(&(*val as u32).to_le_bytes());
        }
        Op::Del { .. } => {}
        Op::SetReg {
            key, val, replica, ..
        } => {
            p.extend_from_slice(&(key.len() as u32).to_le_bytes());
            p.extend_from_slice(key.as_bytes());
            p.extend_from_slice(&(val.len() as u32).to_le_bytes());
            p.extend_from_slice(val.as_bytes());
            p.extend_from_slice(&replica.0.to_le_bytes());
        }
    }
    p
}

fn decode_payload(op_type: u8, tag: Tag, lamport: Lamport, p: &[u8]) -> Option<Op> {
    match op_type {
        OP_INS => {
            let (after, rest) = match p.first()? {
                0 => (None, &p[1..]),
                1 => {
                    let t = u128_to_tag(u128::from_le_bytes(p.get(1..17)?.try_into().ok()?));
                    (Some(t), &p[17..])
                }
                _ => return None,
            };
            let val = char::from_u32(u32::from_le_bytes(rest.get(0..4)?.try_into().ok()?))?;
            Some(Op::Ins { tag, after, val })
        }
        OP_DEL => Some(Op::Del { target: tag }),
        OP_SETREG => {
            let klen = u32::from_le_bytes(p.get(0..4)?.try_into().ok()?) as usize;
            let key = std::str::from_utf8(p.get(4..4 + klen)?).ok()?.to_owned();
            let voff = 4 + klen;
            let vlen = u32::from_le_bytes(p.get(voff..voff + 4)?.try_into().ok()?) as usize;
            let val = std::str::from_utf8(p.get(voff + 4..voff + 4 + vlen)?)
                .ok()?
                .to_owned();
            let roff = voff + 4 + vlen;
            let replica = ReplicaId(u64::from_le_bytes(p.get(roff..roff + 8)?.try_into().ok()?));
            Some(Op::SetReg {
                node: tag,
                key,
                val,
                ts: lamport,
                replica,
            })
        }
        _ => None,
    }
}

fn tag_to_u128(t: Tag) -> u128 {
    ((t.replica.0 as u128) << 64) | (t.counter as u128)
}

fn u128_to_tag(v: u128) -> Tag {
    Tag {
        replica: ReplicaId((v >> 64) as u64),
        counter: v as u64,
    }
}

/// CRC32C (Castagnoli, reflected poly `0x82F63B78`), software bitwise.
pub(crate) fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x82F6_3B78 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(r: u64, c: u64) -> Tag {
        Tag {
            replica: ReplicaId(r),
            counter: c,
        }
    }

    fn sample_records() -> Vec<Record> {
        vec![
            Record::new(
                Lamport(0),
                Op::Ins {
                    tag: tag(1, 1),
                    after: None,
                    val: 'h',
                },
            ),
            Record::new(
                Lamport(0),
                Op::Ins {
                    tag: tag(1, 2),
                    after: Some(tag(1, 1)),
                    val: 'é',
                },
            ),
            Record::new(Lamport(0), Op::Del { target: tag(1, 1) }),
            Record::new(
                Lamport(7),
                Op::SetReg {
                    node: tag(2, 4),
                    key: "color".into(),
                    val: "red".into(),
                    ts: Lamport(7),
                    replica: ReplicaId(2),
                },
            ),
        ]
    }

    #[test]
    fn roundtrip_encode_decode() {
        for rec in sample_records() {
            let bytes = encode(&rec);
            let (decoded, consumed) = try_decode(&bytes).expect("decodes");
            assert_eq!(decoded, rec);
            assert_eq!(consumed, bytes.len());
        }
    }

    #[test]
    fn roundtrip_multiple_records_in_one_buffer() {
        let recs = sample_records();
        let mut buf = Vec::new();
        for r in &recs {
            buf.extend_from_slice(&encode(r));
        }
        let mut off = 0;
        for expected in &recs {
            let (got, n) = try_decode(&buf[off..]).expect("decodes");
            assert_eq!(&got, expected);
            off += n;
        }
        assert_eq!(off, buf.len());
    }

    #[test]
    fn torn_tail_is_detected() {
        // Every truncation strictly inside the last record must report Torn,
        // never a false-valid record and never a spurious Crc error.
        for rec in sample_records() {
            let full = encode(&rec);
            for cut in 0..full.len() {
                match try_decode(&full[..cut]) {
                    Err(DecodeError::Torn) => {}
                    other => panic!(
                        "truncating {} of {} bytes gave {:?}, want Torn",
                        cut,
                        full.len(),
                        other
                    ),
                }
            }
            // The untruncated record still decodes.
            assert!(try_decode(&full).is_ok());
        }
    }

    #[test]
    fn crc_flip_is_terminal() {
        let rec = Record::new(
            Lamport(0),
            Op::Ins {
                tag: tag(1, 1),
                after: None,
                val: 'A',
            },
        );
        let base = encode(&rec);
        // Flip one bit of the payload byte (the encoded char), leaving the
        // length intact: a complete record whose CRC no longer matches.
        for bit in 0..8 {
            let mut corrupt = base.clone();
            let idx = HEADER_LEN; // first payload byte
            corrupt[idx] ^= 1 << bit;
            assert_eq!(
                try_decode(&corrupt),
                Err(DecodeError::Crc),
                "bit {bit} flip should be a terminal CRC error"
            );
        }
    }

    #[test]
    fn garbage_length_field_is_torn_not_a_huge_alloc() {
        let mut buf = vec![0u8; HEADER_LEN + CRC_LEN];
        buf[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(try_decode(&buf), Err(DecodeError::Torn));
    }

    #[test]
    fn crc32c_matches_known_vector() {
        // Standard CRC-32C check value for the ASCII string "123456789".
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }
}
