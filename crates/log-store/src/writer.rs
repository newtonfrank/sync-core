//! Append-only segment writer with the length-last durability discipline
//! (Task 2.2).
//!
//! [`Writer::append`] commits a record in two fsync'd steps:
//!
//! 1. write the record body (`op_type`, `lamport`, `tag`, `payload`) into the
//!    segment, leaving the 4-byte length slot and the trailing CRC slot
//!    untouched; **fsync**.
//! 2. write the length prefix and the trailing CRC32C; **fsync**.
//!
//! A crash between the two steps leaves a record whose length/CRC slots were
//! never committed. On the next [`Writer::open`] the recovery scan stops at
//! the first record that does not decode cleanly and truncates the segment to
//! the end of the last fully-committed record — so a torn tail never becomes a
//! visible, false-valid record. (Distinguishing a torn tail from mid-log
//! bit-rot is the stricter job of the Task 2.3 `recover` scan; here, anything
//! past the last clean record is assumed torn because nothing validates
//! after it.)
//!
//! I/O is abstracted behind [`BlockDev`] so tests can inject `ENOSPC` at an
//! exact byte offset and assert that a failed `append` leaves no
//! partially-corrupt state.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::segment::{encode, try_decode, Record};

/// Default rotation threshold: [`Writer::append`] reports [`Appended::rotate`]
/// once the segment reaches this size.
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

/// Outcome of a successful [`Writer::append`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appended {
    /// Byte offset of the record just written.
    pub offset: u64,
    /// `true` once the segment has reached its size cap and the caller should
    /// [`Writer::rotate`] to a fresh segment before the next append.
    pub rotate: bool,
}

/// Append-only writer over a single [`BlockDev`] segment.
pub struct Writer<D: BlockDev> {
    dev: D,
    /// End of the last fully-committed record; where the next one starts.
    cursor: u64,
    cap: u64,
}

impl<D: BlockDev> Writer<D> {
    /// Open a writer over `dev`, running the torn-tail recovery scan first:
    /// the segment is truncated to the end of its last cleanly-decodable
    /// record, and the write cursor is set there.
    pub fn open(mut dev: D) -> io::Result<Self> {
        let cursor = recover_cursor(&mut dev)?;
        dev.truncate(cursor)?;
        Ok(Writer {
            dev,
            cursor,
            cap: DEFAULT_SEGMENT_CAP,
        })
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

    /// Append one record, length-last: body + fsync, then length + CRC +
    /// fsync. On an I/O error (e.g. `ENOSPC`) the cursor is left unmoved and
    /// the caller sees an `Err`; any bytes written past the cursor carry no
    /// committed length/CRC and are discarded by the next `open`.
    pub fn append(&mut self, rec: &Record) -> io::Result<Appended> {
        let bytes = encode(rec);
        let start = self.cursor;
        let len_field = &bytes[0..4];
        let body = &bytes[4..bytes.len() - 4];
        let crc_field = &bytes[bytes.len() - 4..];

        // Step 1: record body, leaving length + CRC slots uncommitted.
        self.dev.write_at(start + 4, body)?;
        self.dev.sync()?;

        // Step 2: length prefix and trailing CRC, then fsync.
        self.dev.write_at(start, len_field)?;
        self.dev
            .write_at(start + bytes.len() as u64 - 4, crc_field)?;
        self.dev.sync()?;

        self.cursor = start + bytes.len() as u64;
        Ok(Appended {
            offset: start,
            rotate: self.cursor >= self.cap,
        })
    }

    /// Consume this writer and hand back the underlying device (e.g. to start
    /// a new segment on rotation).
    pub fn into_dev(self) -> D {
        self.dev
    }

    /// Reset onto a fresh (empty) device, for segment rotation.
    pub fn rotate(&mut self, mut fresh: D) -> io::Result<()> {
        fresh.truncate(0)?;
        self.dev = fresh;
        self.cursor = 0;
        Ok(())
    }
}

/// Scan `dev` from the start and return the offset at the end of the last
/// record that decodes cleanly. Anything after that is a torn tail.
fn recover_cursor(dev: &mut impl BlockDev) -> io::Result<u64> {
    let buf = dev.read_all()?;
    let mut off = 0usize;
    while let Ok((_, consumed)) = try_decode(&buf[off..]) {
        off += consumed;
    }
    Ok(off as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_core::{Lamport, Op, ReplicaId, Tag};

    fn tag(r: u64, c: u64) -> Tag {
        Tag {
            replica: ReplicaId(r),
            counter: c,
        }
    }

    fn rec(n: u64) -> Record {
        Record::new(
            Lamport(0),
            Op::Ins {
                tag: tag(1, n),
                after: None,
                val: 'a',
            },
        )
    }

    /// In-memory [`BlockDev`]. `budget` caps total bytes accepted by
    /// `write_at`; once exceeded, further writes fail with `ENOSPC` and the
    /// device is left exactly as far as the budget allowed.
    struct MemDev {
        data: Vec<u8>,
        written: u64,
        budget: u64,
    }

    impl MemDev {
        fn new() -> Self {
            MemDev {
                data: Vec::new(),
                written: 0,
                budget: u64::MAX,
            }
        }
        fn with_budget(budget: u64) -> Self {
            MemDev {
                data: Vec::new(),
                written: 0,
                budget,
            }
        }
    }

    impl BlockDev for MemDev {
        fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
            let end = offset + buf.len() as u64;
            if self.written + buf.len() as u64 > self.budget {
                let allow = (self.budget.saturating_sub(self.written)) as usize;
                let partial_end = offset as usize + allow;
                if partial_end > self.data.len() {
                    self.data.resize(partial_end, 0);
                }
                self.data[offset as usize..partial_end].copy_from_slice(&buf[..allow]);
                self.written += allow as u64;
                return Err(io::Error::from_raw_os_error(28)); // ENOSPC
            }
            if end as usize > self.data.len() {
                self.data.resize(end as usize, 0);
            }
            self.data[offset as usize..end as usize].copy_from_slice(buf);
            self.written += buf.len() as u64;
            Ok(())
        }
        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn truncate(&mut self, len: u64) -> io::Result<()> {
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

    fn decode_all(buf: &[u8]) -> Vec<Record> {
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
        // Write two good records, then simulate a crash after step 1 of the
        // third: its body lands on disk but the length prefix + CRC never do.
        let mut w = Writer::open(MemDev::new()).unwrap();
        w.append(&rec(1)).unwrap();
        w.append(&rec(2)).unwrap();

        let start = w.committed_len();
        let bytes = encode(&rec(3));
        let body = &bytes[4..bytes.len() - 4];
        w.dev.write_at(start + 4, body).unwrap(); // step 1 only
        w.dev.sync().unwrap();

        let dev = w.into_dev();
        let mut w2 = Writer::open(dev).unwrap();
        let buf = w2.dev.read_all().unwrap();
        assert_eq!(decode_all(&buf), vec![rec(1), rec(2)]);
        assert_eq!(w2.committed_len(), start);
        assert_eq!(buf.len() as u64, start, "torn tail truncated on open");
    }

    #[test]
    fn rotate_flag_trips_at_cap() {
        let one = encode(&rec(1)).len() as u64;
        let mut w = Writer::open(MemDev::new()).unwrap().with_cap(one * 2);
        assert!(!w.append(&rec(1)).unwrap().rotate);
        assert!(w.append(&rec(2)).unwrap().rotate);

        w.rotate(MemDev::new()).unwrap();
        assert_eq!(w.committed_len(), 0);
        assert!(!w.append(&rec(3)).unwrap().rotate);
    }
}
