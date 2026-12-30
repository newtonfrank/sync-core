//! Recovery scan of one segment.
//!
//! A record that will not decode means one of two very different things, and
//! [`scan`] tells them apart:
//!
//! - **A torn tail.** The process died during an append. The record was never
//!   committed, nobody was told it was, and cutting it off loses nothing.
//! - **Corruption.** A record that *was* committed has been damaged. Cutting
//!   the log there would silently drop acknowledged ops, and the replica
//!   would go on to reuse their sequence numbers for different ops, which its
//!   peers would discard as duplicates: permanent divergence. So this is an
//!   error, never a truncation.
//!
//! Only the last record of the last segment can be torn: appends are
//! sequential, and a segment is closed only after its last append succeeded.
//! So a bad record is corruption if the segment is closed, or if anything
//! after the bad record still decodes. The one case this cannot recognise is
//! damage to the very last committed record, which looks exactly like a torn
//! one.

use merge_core::Envelope;

use crate::segment::try_decode;

/// A committed record failed to decode, at this byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corruption {
    pub offset: u64,
}

/// Feeds every record in `segment` to `visit`, in order, and returns the
/// length of the committed prefix. Set `is_last` for the segment that was
/// being appended to; only there is a torn tail legitimate.
pub fn scan(
    segment: &[u8],
    is_last: bool,
    mut visit: impl FnMut(Envelope),
) -> Result<usize, Corruption> {
    let mut end = 0;
    while end < segment.len() {
        let Ok((env, consumed)) = try_decode(&segment[end..]) else {
            let record_follows =
                || (end + 1..segment.len()).any(|at| try_decode(&segment[at..]).is_ok());
            if !is_last || record_follows() {
                return Err(Corruption { offset: end as u64 });
            }
            break;
        };
        visit(env);
        end += consumed;
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::encode;
    use merge_core::{Op, ReplicaId, Tag};

    fn rec(n: u64) -> Envelope {
        let tag = |counter| Tag { replica: ReplicaId(1), counter };
        let after = (n > 1).then(|| tag(n - 1));
        Envelope { origin: ReplicaId(1), seq: n, op: Op::Ins { tag: tag(n), after, val: 'x' } }
    }

    fn run(segment: &[u8], is_last: bool) -> Result<(Vec<Envelope>, usize), Corruption> {
        let mut out = Vec::new();
        let end = scan(segment, is_last, |e| out.push(e))?;
        Ok((out, end))
    }

    #[test]
    fn recover_ignores_torn_tail() {
        let good: Vec<u8> = (1..=3).flat_map(|n| encode(&rec(n))).collect();
        let torn = encode(&rec(4));
        for cut in 0..torn.len() {
            // A short tail, and one whose length and CRC slots were never
            // filled in.
            let short = [&good[..], &torn[..cut]].concat();
            let mut hollow = [&good[..], &[0; 4], &torn[4..]].concat();
            hollow.truncate(good.len() + 4 + cut);
            for segment in [short, hollow] {
                assert_eq!(run(&segment, true), Ok((vec![rec(1), rec(2), rec(3)], good.len())));
            }
        }
    }

    #[test]
    fn damage_to_a_committed_record_is_reported_not_truncated() {
        let one = encode(&rec(1)).len();
        let good: Vec<u8> = (1..=3).flat_map(|n| encode(&rec(n))).collect();
        for byte in one..2 * one {
            let mut bad = good.clone();
            bad[byte] ^= 0x10;
            let want = Err(Corruption { offset: one as u64 });
            assert_eq!(run(&bad, true), want, "byte {byte}");
        }
    }

    #[test]
    fn a_closed_segment_may_not_have_a_torn_tail() {
        let mut segment = encode(&rec(1));
        let end = segment.len() as u64;
        segment.extend_from_slice(&encode(&rec(2))[..10]);
        assert_eq!(run(&segment, false), Err(Corruption { offset: end }));
    }
}
