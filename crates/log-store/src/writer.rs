//! Append-only segment writer.
//!
//! [`Writer::append`] commits a record in two flushed steps:
//!
//! 1. everything except the length: header, payload and CRC; **flush**.
//! 2. the length; **flush**.
//!
//! So a non-zero length on disk proves that the rest of the record was there
//! before it, which is what lets [`crate::reader`] tell an append that was
//! interrupted from a record that was damaged later.
//!
//! For that to hold, the bytes after the last record must be clean before an
//! append starts. A failed append may leave some behind; they are cut off,
//! durably, before anything else is written.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use merge_core::Envelope;

use crate::reader::scan;
use crate::segment::{encode, extend_checksum, split_records, MAX_PAYLOAD};

/// Default rotation threshold; see [`Writer::is_full`].
pub const DEFAULT_SEGMENT_CAP: u64 = 4 * 1024 * 1024;

/// A seekable byte sink that can be flushed to stable storage and truncated.
///
/// The real implementation is a file; tests use an in-memory device that can
/// be told to start returning `ENOSPC` after a given number of written bytes.
#[allow(clippy::len_without_is_empty)]
pub trait BlockDev {
    /// Overwrite bytes starting at `offset`, extending the device if needed.
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    /// Flush all previous writes to stable storage.
    fn sync(&mut self) -> io::Result<()>;
    /// Shrink the device to `len` bytes.
    fn truncate(&mut self, len: u64) -> io::Result<()>;
    /// Current length in bytes.
    fn len(&mut self) -> io::Result<u64>;
    /// Read the whole device into a `Vec` (recovery scan / tests).
    fn read_all(&mut self) -> io::Result<Vec<u8>>;
}

/// A [`BlockDev`] backed by a real file.
pub struct FileDev {
    file: File,
}

impl FileDev {
    /// Open (creating if absent) the segment file at `path`.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(FileDev { file })
    }
}

impl BlockDev for FileDev {
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(buf)
    }
    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn len(&mut self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        let mut v = Vec::new();
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_to_end(&mut v)?;
        Ok(v)
    }
}

/// Append-only writer over a single [`BlockDev`] segment.
pub struct Writer<D: BlockDev> {
    dev: D,
    /// End of the last fully-committed record; where the next one starts.
    cursor: u64,
    /// Checksum of the committed records.
    checksum: u32,
    cap: u64,
    /// Set when a failed append may have left bytes past the cursor.
    leftovers: bool,
    /// Set when a flush fails. What reached the disk is then unknown, and a
    /// later flush can succeed without having written it, so nothing more is
    /// accepted until the segment is reopened.
    failed: bool,
}

impl<D: BlockDev> Writer<D> {
    /// Open a writer over `dev`, scanning it first; see [`scan`].
    pub fn open(mut dev: D) -> io::Result<Self> {
        let mut committed = dev.read_all()?;
        scan(&mut committed, true, |_| {}).map_err(|corruption| {
            let detail = format!("committed record damaged at byte {}", corruption.offset);
            io::Error::new(io::ErrorKind::InvalidData, detail)
        })?;
        Self::resume(dev, &committed)
    }

    /// Open a writer over a segment that has already been scanned, whose
    /// committed records are `committed`. Anything after them is cut off.
    ///
    /// Always writes the last record again. The scan may have read it from
    /// the page cache only: the process that wrote it may have died before
    /// flushing it, or have been told that the flush failed, after which
    /// another flush alone would do nothing. Accepting it makes it committed,
    /// so it has to be on disk.
    pub fn resume(mut dev: D, committed: &[u8]) -> io::Result<Self> {
        let cursor = committed.len() as u64;
        if dev.len()? > cursor {
            dev.truncate(cursor)?;
        }
        let mut writer = Writer {
            dev,
            cursor,
            checksum: split_records(committed).fold(0, extend_checksum),
            cap: DEFAULT_SEGMENT_CAP,
            leftovers: false,
            failed: false,
        };
        match split_records(committed).last() {
            Some(last) => writer.write_record(cursor - last.len() as u64, last)?,
            None => writer.flush()?,
        }
        Ok(writer)
    }

    /// Override the rotation size cap (mainly for tests).
    pub fn with_cap(mut self, cap: u64) -> Self {
        self.cap = cap;
        self
    }

    /// Current write cursor: total bytes of committed records.
    pub fn committed_len(&self) -> u64 {
        self.cursor
    }

    /// Checksum of the committed records.
    pub fn checksum(&self) -> u32 {
        self.checksum
    }

    /// Whether the segment has reached its size cap, so that the caller
    /// should [`rotate`](Self::rotate) before the next append.
    pub fn is_full(&self) -> bool {
        self.cursor > 0 && self.cursor >= self.cap
    }

    /// Whether a flush has failed. See [`Self::append`].
    pub fn has_failed(&self) -> bool {
        self.failed
    }

    /// Append one record. On an error the record is not committed and the
    /// cursor has not moved. Running out of space is retryable; a failed
    /// flush is not (see [`Self::has_failed`]), and every later append fails
    /// until the segment is reopened.
    pub fn append(&mut self, env: &Envelope) -> io::Result<()> {
        let bytes = encode(env);
        if bytes.len() > MAX_PAYLOAD as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "op exceeds 1 MiB"));
        }
        self.clean()?;
        if let Err(e) = self.write_record(self.cursor, &bytes) {
            self.leftovers = true;
            // Give the space back now if possible; `clean` insists later.
            let _ = self.dev.truncate(self.cursor);
            return Err(e);
        }
        self.checksum = extend_checksum(self.checksum, &bytes);
        self.cursor += bytes.len() as u64;
        Ok(())
    }

    /// Makes sure that the segment holds whole records and nothing else,
    /// durably.
    pub fn clean(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other("an earlier flush failed; reopen the log"));
        }
        if self.leftovers {
            self.dev.truncate(self.cursor)?;
            self.flush()?;
            self.leftovers = false;
        }
        Ok(())
    }

    fn write_record(&mut self, start: u64, bytes: &[u8]) -> io::Result<()> {
        let (length, rest) = bytes.split_at(4);
        self.dev.write_at(start + 4, rest)?;
        self.flush()?;
        self.dev.write_at(start, length)?;
        self.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.dev.sync().inspect_err(|_| self.failed = true)
    }

    /// Refuse everything from here on, as after a failed flush.
    pub(crate) fn fail(&mut self) {
        self.failed = true;
    }

    /// Consume this writer and hand back the underlying device (e.g. to start
    /// a new segment on rotation).
    pub fn into_dev(self) -> D {
        self.dev
    }

    /// Move on to a fresh device, for segment rotation. Call
    /// [`Self::clean`] first.
    pub fn rotate(&mut self, mut fresh: D) -> io::Result<()> {
        debug_assert!(!self.leftovers);
        fresh.truncate(0)?;
        self.dev = fresh;
        self.cursor = 0;
        self.checksum = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::try_decode;
    use merge_core::{Op, ReplicaId, Tag};

    fn tag(r: u64, c: u64) -> Tag {
        Tag {
            replica: ReplicaId(r),
            counter: c,
        }
    }

    fn rec(n: u64) -> Envelope {
        Envelope {
            origin: ReplicaId(1),
            seq: n,
            op: Op::Ins { tag: tag(1, n), after: None, val: 'a' },
        }
    }

    /// In-memory [`BlockDev`]. Growing past `budget` bytes
    /// fails with `ENOSPC`, after writing as much as fits.
    struct MemDev {
        data: Vec<u8>,
        budget: u64,
        syncs_until_failure: Option<u32>,
        truncate_fails: bool,
    }

    impl MemDev {
        fn new() -> Self {
            MemDev {
                data: Vec::new(),
                budget: u64::MAX,
                syncs_until_failure: None,
                truncate_fails: false,
            }
        }
        fn with_budget(budget: u64) -> Self {
            MemDev {
                data: Vec::new(),
                budget,
                syncs_until_failure: None,
                truncate_fails: false,
            }
        }
    }

    impl BlockDev for MemDev {
        fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
            let end = offset + buf.len() as u64;
            if end > self.budget {
                let allow = self.budget.saturating_sub(offset) as usize;
                self.data.resize(self.budget as usize, 0);
                self.data[offset as usize..][..allow].copy_from_slice(&buf[..allow]);
                return Err(io::Error::from_raw_os_error(28)); // ENOSPC
            }
            if end as usize > self.data.len() {
                self.data.resize(end as usize, 0);
            }
            self.data[offset as usize..end as usize].copy_from_slice(buf);
            Ok(())
        }
        fn sync(&mut self) -> io::Result<()> {
            match &mut self.syncs_until_failure {
                Some(0) => {
                    self.syncs_until_failure = None;
                    Err(io::Error::from_raw_os_error(5)) // EIO
                }
                Some(n) => {
                    *n -= 1;
                    Ok(())
                }
                None => Ok(()),
            }
        }
        fn truncate(&mut self, len: u64) -> io::Result<()> {
            if self.truncate_fails {
                return Err(io::Error::from_raw_os_error(5));
            }
            self.data.truncate(len as usize);
            Ok(())
        }
        fn len(&mut self) -> io::Result<u64> {
            Ok(self.data.len() as u64)
        }
        fn read_all(&mut self) -> io::Result<Vec<u8>> {
            Ok(self.data.clone())
        }
    }

    fn decode_all(buf: &[u8]) -> Vec<Envelope> {
        let mut out = Vec::new();
        let mut off = 0;
        while let Ok((r, n)) = try_decode(&buf[off..]) {
            out.push(r);
            off += n;
        }
        out
    }

    #[test]
    fn append_then_reopen_reads_all() {
        let mut w = Writer::open(MemDev::new()).unwrap();
        for i in 1..=5 {
            w.append(&rec(i)).unwrap();
        }
        let dev = w.into_dev();

        let mut w2 = Writer::open(dev).unwrap();
        let buf = w2.dev.read_all().unwrap();
        let got = decode_all(&buf);
        assert_eq!(got, (1..=5).map(rec).collect::<Vec<_>>());
        // Reopen is a no-op truncation: cursor sits at the true end.
        assert_eq!(w2.committed_len(), buf.len() as u64);
    }

    #[test]
    fn enospc_backpressures() {
        // Room for two whole records plus a few bytes of the third.
        let one = encode(&rec(1)).len() as u64;
        let mut w = Writer::open(MemDev::with_budget(one * 2 + 5)).unwrap();
        assert!(w.append(&rec(1)).is_ok());
        assert!(w.append(&rec(2)).is_ok());

        let err = w.append(&rec(3)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(28));
        // Cursor did not advance past the two committed records.
        assert_eq!(w.committed_len(), one * 2);

        // Reopening discards the half-written third record entirely.
        let dev = w.into_dev();
        let mut w2 = Writer::open(dev).unwrap();
        let buf = w2.dev.read_all().unwrap();
        assert_eq!(decode_all(&buf), vec![rec(1), rec(2)]);
    }

    #[test]
    fn crash_between_payload_and_len_recovers_clean() {
        // Died before the first flush, with half of the third record written.
        let mut w = Writer::open(MemDev::new()).unwrap();
        w.append(&rec(1)).unwrap();
        w.append(&rec(2)).unwrap();
        let (two, third) = (w.dev.data.clone(), encode(&rec(3)));
        w.dev.write_at(two.len() as u64 + 4, &third[4..20]).unwrap();

        let w = Writer::open(w.into_dev()).unwrap();
        assert_eq!(w.dev.data, two, "torn tail truncated on open");

        // Died between the flushes, with all of it written but the length.
        let mut dev = w.into_dev();
        dev.write_at(two.len() as u64 + 4, &third[4..]).unwrap();
        let w = Writer::open(dev).unwrap();
        assert_eq!(w.dev.data, [two, third].concat(), "nothing is missing, so it counts");
    }

    #[test]
    fn leftovers_never_end_up_next_to_a_new_record() {
        // A long record fails half-way and cannot be cut off at once; then a
        // short one succeeds.
        let long = Envelope {
            op: Op::SetReg {
                node: tag(1, 1),
                key: "k".into(),
                val: "x".repeat(200),
                ts: merge_core::Lamport(2),
                replica: ReplicaId(1),
            },
            ..rec(2)
        };
        let mut w = Writer::open(MemDev::new()).unwrap();
        w.append(&rec(1)).unwrap();
        w.dev.budget = w.committed_len() + 150;
        w.dev.truncate_fails = true;
        assert!(w.append(&long).is_err());
        w.dev.budget = u64::MAX;
        assert!(w.append(&rec(2)).is_err(), "still cannot be cut off");
        w.dev.truncate_fails = false;
        w.append(&rec(2)).unwrap();
        assert_eq!(w.dev.data, [encode(&rec(1)), encode(&rec(2))].concat());
    }

    #[test]
    fn failed_flush_blocks_the_log_until_it_is_reopened() {
        let mut w = Writer::open(MemDev::new()).unwrap();
        w.append(&rec(1)).unwrap();
        w.dev.syncs_until_failure = Some(1); // the commit flush of the next append
        assert!(w.append(&rec(2)).is_err());
        assert!(w.append(&rec(2)).is_err(), "the disk works again, but its contents are suspect");

        let mut w = Writer::open(w.into_dev()).unwrap();
        w.append(&rec(2)).unwrap();
        assert_eq!(decode_all(&w.dev.data), vec![rec(1), rec(2)]);
    }

    #[test]
    fn an_op_too_large_to_read_back_is_refused() {
        let op = |len| Op::SetReg {
            node: tag(1, 1),
            key: "k".into(),
            val: "x".repeat(len),
            ts: merge_core::Lamport(2),
            replica: ReplicaId(1),
        };
        let env = |len| Envelope { origin: ReplicaId(1), seq: 1, op: op(len) };
        let mut w = Writer::open(MemDev::new()).unwrap();
        assert!(w.append(&env(1 << 20)).is_err());
        assert_eq!(w.committed_len(), 0);
        w.append(&env((1 << 20) - 100)).unwrap();
        assert_eq!(decode_all(&w.dev.data).len(), 1);
    }

    #[test]
    fn segment_fills_up_and_rotates() {
        let one = encode(&rec(1)).len() as u64;
        let mut w = Writer::open(MemDev::new()).unwrap().with_cap(one * 2);
        w.append(&rec(1)).unwrap();
        assert!(!w.is_full());
        w.append(&rec(2)).unwrap();
        assert!(w.is_full());
        assert_ne!(w.checksum(), 0);

        w.rotate(MemDev::new()).unwrap();
        assert_eq!((w.committed_len(), w.checksum()), (0, 0));
        assert!(!w.is_full());
    }
}
