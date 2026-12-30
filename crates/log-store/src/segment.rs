//! The record format.
//!
//! On-disk record layout, in bytes:
//!
//! ```text
//! [u32 payload_len][u8 op_type][u64 lamport][u128 tag][payload][u32 crc32c]
//! ```
//!
//! One record is one [`Envelope`]. The 29-byte fixed header (`payload_len`,
//! `op_type`, `lamport`, `tag`) is followed by a payload — the author and
//! their sequence number, then whatever the op type needs — and a trailing
//! CRC32C (Castagnoli) that covers every byte before it, length included. The
//! writer puts the **length on disk last**, after everything else has been
//! flushed; [`crate::reader`] explains what that makes possible.

use merge_core::{crc32c, crc32c_append, Envelope, Lamport, Op, ReplicaId, Tag};

/// Fixed header size: `u32` + `u8` + `u64` + `u128`.
pub(crate) const HEADER_LEN: usize = 4 + 1 + 8 + 16;
/// Trailing CRC32C size.
pub(crate) const CRC_LEN: usize = 4;
/// Upper bound on a single record's payload. A declared `payload_len` above
/// this is treated as a torn/garbage tail rather than a real record, so a
/// corrupt length field can never trigger a multi-gigabyte allocation. The
/// writer refuses larger ops, which would be unreadable afterwards.
pub(crate) const MAX_PAYLOAD: u32 = 1 << 20;

const OP_INS: u8 = 0;
const OP_DEL: u8 = 1;
const OP_SETREG: u8 = 2;

/// Why [`try_decode`] could not produce an [`Envelope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The buffer ends before the record does, or its declared length is
    /// impossible.
    Torn,
    /// A complete record whose CRC32C does not match its bytes.
    Crc,
}

/// Encode one record into its on-disk byte form.
pub fn encode(env: &Envelope) -> Vec<u8> {
    let payload = encode_payload(env);

    let mut buf = Vec::with_capacity(HEADER_LEN + payload.len() + CRC_LEN);
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.push(op_type_of(&env.op));
    buf.extend_from_slice(&env.lamport().0.to_le_bytes());
    buf.extend_from_slice(&tag_to_u128(env.op.primary_tag()).to_le_bytes());
    buf.extend_from_slice(&payload);

    let crc = crc32c(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    buf
}

/// Splits a run of valid records into the bytes of each.
pub(crate) fn split_records(mut valid: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let payload_len = u32::from_le_bytes(*valid.first_chunk()?) as usize;
        let (record, rest) = valid.split_at(HEADER_LEN + payload_len + CRC_LEN);
        valid = rest;
        Some(record)
    })
}

/// Extends a checksum of a run of records by one more. The record's own CRC
/// is left out: the CRC of data followed by its CRC is a constant, so with
/// them in, the checksum would depend only on the records' lengths.
pub(crate) fn extend_checksum(checksum: u32, record: &[u8]) -> u32 {
    crc32c_append(checksum, &record[..record.len() - CRC_LEN])
}

/// Try to decode the record at the front of `buf`.
///
/// On success returns the [`Envelope`] and the number of bytes it consumed, so
/// the caller can advance and decode the next one. On failure see
/// [`DecodeError`].
pub fn try_decode(buf: &[u8]) -> Result<(Envelope, usize), DecodeError> {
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

    let env = decode_payload(op_type, tag, lamport, payload).ok_or(DecodeError::Crc)?;

    Ok((env, total))
}

fn op_type_of(op: &Op) -> u8 {
    match op {
        Op::Ins { .. } => OP_INS,
        Op::Del { .. } => OP_DEL,
        Op::SetReg { .. } => OP_SETREG,
    }
}

fn encode_payload(env: &Envelope) -> Vec<u8> {
    let mut p = Vec::with_capacity(37);
    p.extend_from_slice(&env.origin.0.to_le_bytes());
    p.extend_from_slice(&env.seq.to_le_bytes());
    match &env.op {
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
        Op::SetReg { key, val, .. } => {
            p.extend_from_slice(&(key.len() as u32).to_le_bytes());
            p.extend_from_slice(key.as_bytes());
            p.extend_from_slice(val.as_bytes());
        }
    }
    p
}

fn decode_payload(op_type: u8, tag: Tag, lamport: Lamport, p: &[u8]) -> Option<Envelope> {
    let (origin, p) = p.split_first_chunk::<8>()?;
    let (seq, p) = p.split_first_chunk::<8>()?;
    let origin = ReplicaId(u64::from_le_bytes(*origin));

    let op = match op_type {
        OP_INS => {
            let (after, val) = match *p.first()? {
                0 => (None, &p[1..]),
                1 => {
                    let (after, val) = p[1..].split_first_chunk::<16>()?;
                    (Some(u128_to_tag(u128::from_le_bytes(*after))), val)
                }
                _ => return None,
            };
            let val = char::from_u32(u32::from_le_bytes(val.try_into().ok()?))?;
            if tag.counter != lamport.0 {
                return None;
            }
            Op::Ins { tag, after, val }
        }
        OP_DEL if p.is_empty() => Op::Del { target: tag, ts: lamport },
        OP_SETREG => {
            let (key_len, p) = p.split_first_chunk::<4>()?;
            let (key, val) = p.split_at_checked(u32::from_le_bytes(*key_len) as usize)?;
            Op::SetReg {
                node: tag,
                key: std::str::from_utf8(key).ok()?.to_owned(),
                val: std::str::from_utf8(val).ok()?.to_owned(),
                ts: lamport,
                replica: origin,
            }
        }
        _ => return None,
    };
    Some(Envelope { origin, seq: u64::from_le_bytes(*seq), op })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(r: u64, c: u64) -> Tag {
        Tag {
            replica: ReplicaId(r),
            counter: c,
        }
    }

    fn sample_records() -> Vec<Envelope> {
        let (one, two) = (ReplicaId(1), ReplicaId(2));
        vec![
            Envelope { origin: one, seq: 1, op: Op::Ins { tag: tag(1, 1), after: None, val: 'h' } },
            Envelope {
                origin: one,
                seq: 2,
                op: Op::Ins { tag: tag(1, 2), after: Some(tag(1, 1)), val: 'é' },
            },
            Envelope { origin: two, seq: 1, op: Op::Del { target: tag(1, 1), ts: Lamport(3) } },
            Envelope {
                origin: two,
                seq: 2,
                op: Op::SetReg {
                    node: tag(1, 2),
                    key: "color".into(),
                    val: "red".into(),
                    ts: Lamport(7),
                    replica: two,
                },
            },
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
        let rec = sample_records().remove(0);
        let base = encode(&rec);
        // Flip one bit of the first payload byte, leaving the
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
}
