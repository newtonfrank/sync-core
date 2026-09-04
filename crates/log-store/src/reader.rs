//! Recovery scan (Task 2.3).
//!
//! [`recover`] opens a directory of `*.seg` files, replays their records in
//! order into a [`DocState`], and returns the folded state plus the highest
//! committed Lamport time (the *watermark*). The first record that does not
//! decode cleanly ends the replay: that segment is truncated to the end of
//! its last good record and every later segment is left untouched, because
//! nothing after a torn record was durably committed.
//!
//! A mid-log CRC failure (bit-rot in an already-committed record, as opposed
//! to a torn tail) is treated the same way here — replay stops and truncates.
//! Telling the two apart, and refusing to silently drop committed data, is
//! the job of the snapshot/manifest layer in Task 2.4.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use merge_core::{DocState, Lamport};

use crate::segment::{try_decode, DecodeError};

/// Result of a recovery scan.
#[derive(Debug, Clone)]
pub struct Recovered {
    /// The folded document state.
    pub state: DocState,
    /// Highest Lamport time carried by any replayed record.
    pub watermark: Lamport,
    /// `Some((segment_index, byte_offset))` if replay hit a torn/failed
    /// record and truncated a segment there; `None` on a clean scan.
    pub truncated_at: Option<(usize, u64)>,
}

/// Replay an ordered list of segment buffers into a fresh state.
///
/// On hitting a record that will not decode, the offending buffer is
/// truncated in place to its good prefix and replay stops. Pure: no I/O, so
/// the recovery logic is testable without touching a filesystem.
pub fn replay(segments: &mut [Vec<u8>]) -> Recovered {
    replay_from(DocState::new(), Lamport(0), segments)
}

/// Replay `segments` on top of an already-folded `state` (and its
/// `watermark`) — the snapshot-plus-tail recovery path (Task 2.4): load a
/// snapshot, then apply only the segment records written after it. Passing
/// `DocState::new()` / `Lamport(0)` is exactly [`replay`].
pub fn replay_from(
    mut state: DocState,
    mut watermark: Lamport,
    segments: &mut [Vec<u8>],
) -> Recovered {
    let mut truncated_at = None;

    'outer: for (idx, seg) in segments.iter_mut().enumerate() {
        let mut off = 0usize;
        loop {
            match try_decode(&seg[off..]) {
                Ok((rec, consumed)) => {
                    if rec.lamport.0 > watermark.0 {
                        watermark = rec.lamport;
                    }
                    state.apply(rec.op);
                    off += consumed;
                    if off == seg.len() {
                        break;
                    }
                }
                Err(DecodeError::Torn) | Err(DecodeError::Crc) => {
                    seg.truncate(off);
                    truncated_at = Some((idx, off as u64));
                    break 'outer;
                }
            }
        }
    }

    Recovered { state, watermark, truncated_at }
}

/// Segment files in `dir`, ascending by name (zero-padded, so lexical order
/// is chronological).
fn segment_paths(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "seg").unwrap_or(false))
        .collect();
    paths.sort();
    Ok(paths)
}

/// Open `dir`, replay every `*.seg` file in order, and persist any truncation
/// the scan decided on (so a re-run starts from a clean log).
pub fn recover(dir: &Path) -> io::Result<Recovered> {
    let paths = segment_paths(dir)?;
    let mut buffers: Vec<Vec<u8>> =
        paths.iter().map(fs::read).collect::<io::Result<_>>()?;

    let recovered = replay(&mut buffers);

    if let Some((idx, len)) = recovered.truncated_at {
        let f = fs::OpenOptions::new().write(true).open(&paths[idx])?;
        f.set_len(len)?;
    }

    Ok(recovered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{encode, Record};
    use merge_core::{Op, ReplicaId, Tag};

    fn tag(r: u64, c: u64) -> Tag {
        Tag { replica: ReplicaId(r), counter: c }
    }

    fn ins(n: u64, after: Option<Tag>) -> Record {
        Record::new(
            Lamport(0),
            Op::Ins { tag: tag(1, n), after, val: (b'a' + n as u8) as char },
        )
    }

    fn setreg(ts: u64) -> Record {
        Record::new(
            Lamport(ts),
            Op::SetReg {
                node: tag(1, 1),
                key: "k".into(),
                val: format!("v{ts}"),
                ts: Lamport(ts),
                replica: ReplicaId(1),
            },
        )
    }

    fn seg(recs: &[Record]) -> Vec<u8> {
        let mut b = Vec::new();
        for r in recs {
            b.extend_from_slice(&encode(r));
        }
        b
    }

    /// The document state that a clean replay of `recs` produces.
    fn expect_state(recs: &[Record]) -> DocState {
        let mut s = DocState::new();
        for r in recs {
            s.apply(r.op.clone());
        }
        s
    }

    #[test]
    fn recover_ignores_torn_tail() {
        let good = [ins(1, None), ins(2, Some(tag(1, 1))), setreg(5)];
        let mut buf = seg(&good);
        // Append a half-written fourth record: body only, no len/crc slot.
        let torn = encode(&ins(3, Some(tag(1, 2))));
        buf.extend_from_slice(&torn[..torn.len() / 2]);
        let full_len = seg(&good).len();

        let mut segs = vec![buf];
        let r = replay(&mut segs);

        assert_eq!(r.state.snapshot_bytes(), expect_state(&good).snapshot_bytes());
        assert_eq!(r.watermark, Lamport(5));
        assert_eq!(r.truncated_at, Some((0, full_len as u64)));
        assert_eq!(segs[0].len(), full_len, "torn tail trimmed off");
    }

    #[test]
    fn recover_is_deterministic() {
        let recs = [ins(1, None), setreg(2), ins(2, Some(tag(1, 1))), setreg(9)];
        let mut a = vec![seg(&recs)];
        let mut b = vec![seg(&recs)];
        let ra = replay(&mut a);
        let rb = replay(&mut b);
        assert_eq!(ra.state.snapshot_bytes(), rb.state.snapshot_bytes());
        assert_eq!(ra.watermark, rb.watermark);
        assert_eq!(ra.watermark, Lamport(9));
    }

    #[test]
    fn recover_after_partial_rotate() {
        // Segment 0 is whole; segment 1 was just started when the process
        // died — one good record then a torn tail.
        let s0 = [ins(1, None), ins(2, Some(tag(1, 1)))];
        let s1_good = [setreg(7)];
        let mut b1 = seg(&s1_good);
        let torn = encode(&ins(3, Some(tag(1, 2))));
        b1.extend_from_slice(&torn[..3]); // just the length slot, no body

        let mut segs = vec![seg(&s0), b1];
        let r = replay(&mut segs);

        let mut want = expect_state(&s0);
        want.apply(s1_good[0].op.clone());
        assert_eq!(r.state.snapshot_bytes(), want.snapshot_bytes());
        assert_eq!(r.watermark, Lamport(7));
        assert_eq!(r.truncated_at, Some((1, seg(&s1_good).len() as u64)));
    }

    #[test]
    fn recover_reads_a_real_directory_and_persists_truncation() {
        let dir = std::env::temp_dir()
            .join(format!("logstore-recover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let s0 = [ins(1, None), ins(2, Some(tag(1, 1)))];
        fs::write(dir.join("000001.seg"), seg(&s0)).unwrap();

        let s1_good = [setreg(4)];
        let mut b1 = seg(&s1_good);
        b1.extend_from_slice(&[0xAB, 0xCD]); // garbage tail
        fs::write(dir.join("000002.seg"), &b1).unwrap();

        let r = recover(&dir).unwrap();
        let mut want = expect_state(&s0);
        want.apply(s1_good[0].op.clone());
        assert_eq!(r.state.snapshot_bytes(), want.snapshot_bytes());
        assert_eq!(r.watermark, Lamport(4));

        // File on disk was trimmed, so a second recover is clean.
        let r2 = recover(&dir).unwrap();
        assert_eq!(r2.truncated_at, None);
        assert_eq!(r2.state.snapshot_bytes(), want.snapshot_bytes());

        fs::remove_dir_all(&dir).unwrap();
    }
}
