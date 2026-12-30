//! Recovery scan of one segment.
//!
//! A record that will not decode means one of two very different things:
//!
//! - **A torn tail.** The process died during an append. The record was never
//!   committed, nobody was told it was, and cutting it off loses nothing.
//! - **Corruption.** A record that *was* committed has been damaged. Cutting
//!   the log there would silently drop acknowledged ops, and the replica
//!   would go on to reuse their sequence numbers for different ops, which its
//!   peers would discard as duplicates: permanent divergence. So this is an
//!   error, never a truncation.
//!
//! [`scan`] can tell them apart because of the order in which
//! [`crate::Writer`] puts a record on disk: everything but the length, flush,
//! then the length, flush. So for the last record of the last segment, the
//! only place where an append can have been interrupted:
//!
//! | length   | the rest | what happened                                      |
//! |----------|----------|----------------------------------------------------|
//! | zero     | bad      | torn: the first flush did not complete             |
//! | any      | intact   | the length was cut short, or damaged; both         |
//! |          |          | repairable, since the file's end gives it away     |
//! | non-zero | bad      | corruption: the rest was flushed before the length |
//!
//! Anywhere else, a bad record is corruption. One damaged byte is therefore
//! always noticed, and so is a damaged stretch within a segment.
//!
//! What this cannot notice is damage that leaves no bad record behind: whole
//! records gone without a trace, or the last one with its length zeroed *and*
//! something else wrong. The gap in an author's sequence numbers gives most
//! such cases away in [`crate::Store::open`], but not the loss of the last
//! op an author made. It takes a disk that loses data it has flushed.
//!
//! In the other direction, a torn record whose text contains the bytes of an
//! intact one looks like damage. That errs on the side of refusing to open.

use merge_core::Envelope;

use crate::segment::{try_decode, CRC_LEN, HEADER_LEN};

/// A committed record failed to decode, at this byte offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corruption {
    pub offset: u64,
}

/// Feeds every record in `segment` to `visit`, in order, and leaves exactly
/// the committed records in `segment`. Set `is_last` for the segment that was
/// being appended to; only there is a torn tail legitimate.
pub fn scan(
    segment: &mut Vec<u8>,
    is_last: bool,
    mut visit: impl FnMut(Envelope),
) -> Result<(), Corruption> {
    let mut end = 0;
    while end < segment.len() {
        if let Ok((env, consumed)) = try_decode(&segment[end..]) {
            visit(env);
            end += consumed;
            continue;
        }
        let corruption = Corruption { offset: end as u64 };
        if !is_last {
            return Err(corruption);
        }
        if let Some((env, length)) = with_length_from_file_size(&segment[end..]) {
            segment[end..end + 4].copy_from_slice(&length);
            visit(env);
            return Ok(());
        }
        let length_written = segment[end..].iter().take(4).any(|byte| *byte != 0);
        let record_follows = || (end + 1..segment.len()).any(|at| try_decode(&segment[at..]).is_ok());
        if length_written || record_follows() {
            return Err(corruption);
        }
        segment.truncate(end);
    }
    Ok(())
}

/// Decodes `tail` as a single record that ends where the file does, whatever
/// its length field says. Returns the length it should have said, too.
fn with_length_from_file_size(tail: &[u8]) -> Option<(Envelope, [u8; 4])> {
    let payload_len = tail.len().checked_sub(HEADER_LEN + CRC_LEN)?;
    let length = u32::try_from(payload_len).ok()?.to_le_bytes();
    let mut record = tail.to_vec();
    record[..4].copy_from_slice(&length);
    let (env, _) = try_decode(&record).ok()?;
    Some((env, length))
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

    fn run(segment: &[u8], is_last: bool) -> Result<(Vec<Envelope>, Vec<u8>), Corruption> {
        let (mut out, mut segment) = (Vec::new(), segment.to_vec());
        scan(&mut segment, is_last, |e| out.push(e))?;
        Ok((out, segment))
    }

    fn records(range: std::ops::RangeInclusive<u64>) -> Vec<u8> {
        range.flat_map(|n| encode(&rec(n))).collect()
    }

    #[test]
    fn recover_ignores_torn_tail() {
        let good = records(1..=3);
        let torn = encode(&rec(4));
        for cut in 0..torn.len() {
            // As much of the body as made it, and no length.
            let mut segment = [&good[..], &[0; 4], &torn[4..]].concat();
            segment.truncate(good.len() + cut);
            assert_eq!(run(&segment, true), Ok((vec![rec(1), rec(2), rec(3)], good.clone())));
        }
    }

    #[test]
    fn a_length_cut_short_is_filled_in() {
        let (good, all) = (records(1..=3), records(1..=4));
        for written in 0..4 {
            let mut segment = all.clone();
            segment[good.len() + written..good.len() + 4].fill(0);
            assert_eq!(run(&segment, true), Ok(((1..=4).map(rec).collect(), all.clone())));
        }
    }

    #[test]
    fn no_flipped_bit_anywhere_goes_unnoticed() {
        let good = records(1..=3);
        for bit in 0..good.len() * 8 {
            let mut bad = good.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            let outcome = run(&bad, true);
            let repaired = Ok(((1..=3).map(rec).collect(), good.clone()));
            assert!(outcome.is_err() || outcome == repaired, "bit {bit}: {outcome:?}");
            assert!(run(&bad, false).is_err(), "bit {bit} of a closed segment");
        }
    }

    #[test]
    fn a_zeroed_stretch_before_intact_records_is_not_a_torn_tail() {
        let one = encode(&rec(1)).len();
        let mut bad = records(1..=3);
        bad[one..one + 20].fill(0);
        assert_eq!(run(&bad, true), Err(Corruption { offset: one as u64 }));
    }

    #[test]
    fn a_closed_segment_may_not_have_a_torn_tail() {
        let mut segment = encode(&rec(1));
        let end = segment.len() as u64;
        segment.extend_from_slice(&encode(&rec(2))[..10]);
        assert_eq!(run(&segment, false), Err(Corruption { offset: end }));
    }
}
