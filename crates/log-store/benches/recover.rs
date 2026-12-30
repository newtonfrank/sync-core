//! `make bench-recover`: how long opening a store with a long log takes.
//!
//! Records are written straight into segment files, since committing each one
//! would take hours, and then opened as any store is: every record checked,
//! decoded and integrated. There is no snapshot, so this is the worst case;
//! a store that checkpoints replays only what came after.
//!
//! What a gigabyte means depends on what is in it, so there are two logs. A
//! single-character edit takes 70 bytes. A gigabyte of nothing else would be
//! 15 million edits, more than a document held in memory is meant for. So the
//! gigabyte is mostly one attribute being rewritten, and the cost per edit is
//! measured separately.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use bench::{Gate, Measurement};
use log_store::{encode, Dir, FsDir, Store};
use merge_core::{Envelope, Lamport, Op, ReplicaId, Tag};

const A: ReplicaId = ReplicaId(1);
const SEGMENT: usize = 4 << 20;
const ROUNDS: usize = 3;

struct Log {
    path: PathBuf,
    bytes: u64,
    edits: u64,
}

impl Drop for Log {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Writes a log of at least `bytes` bytes or `edits` edits, whichever comes
/// first. After every `run` typed characters, an attribute of the first one
/// is set to a new `value`.
fn write_log(name: &str, bytes: u64, edits: u64, run: u64, value: usize) -> Log {
    let parent = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let mut log = Log { path: parent.join(format!("recover-{name}")), bytes: 0, edits: 0 };
    let _ = fs::remove_dir_all(&log.path);
    let dir = FsDir::open(&log.path).unwrap();

    let (mut last, mut segment, mut number) = (None, Vec::with_capacity(SEGMENT * 2), 1);
    let value = "v".repeat(value);
    while log.bytes < bytes && log.edits < edits {
        // One author, so its sequence numbers and clock agree.
        let seq = log.edits + 1;
        let op = if log.edits % (run + 1) == run {
            let node = Tag { replica: A, counter: 1 };
            Op::SetReg { node, key: "note".into(), val: value.clone(), ts: Lamport(seq), replica: A }
        } else {
            let tag = Tag { replica: A, counter: seq };
            Op::Ins { tag, after: last.replace(tag), val: 'x' }
        };
        let record = encode(&Envelope { origin: A, seq, op });
        log.bytes += record.len() as u64;
        log.edits += 1;
        segment.extend(record);
        if segment.len() >= SEGMENT {
            dir.write(&format!("{number:020}.seg"), &segment).unwrap();
            segment.clear();
            number += 1;
        }
    }
    dir.write(&format!("{number:020}.seg"), &segment).unwrap();
    log
}

/// The slowest of a few attempts, in seconds.
fn open(log: &Log) -> f64 {
    let times = (0..ROUNDS).map(|_| {
        let start = Instant::now();
        let store = Store::open(FsDir::open(&log.path).unwrap(), A, [A]).unwrap();
        let time = start.elapsed().as_secs_f64();
        assert_eq!(store.replica().seen()[&A], log.edits, "every edit recovered");
        time
    });
    times.fold(0.0, f64::max)
}

fn main() {
    let log = write_log("keystrokes", u64::MAX, 1_000_000, u64::MAX - 1, 0);
    let time = open(&log);
    let harness = format!(
        "{:.0} MB, {} edits by one author, slowest of {ROUNDS}",
        log.bytes as f64 / 1e6,
        log.edits
    );
    Measurement::new("recover_keystrokes", time, "s", Gate::Below, 5.0, harness).record();
    drop(log);

    let log = write_log("1gb", 1_000_000_000, u64::MAX, 3, 4_000);
    let time = open(&log);
    let harness = format!(
        "{} edits by one author: 3 characters, then a new 4 kB value for one attribute, and so on; slowest of {ROUNDS}",
        log.edits
    );
    Measurement::new("recover_1gb", time, "s", Gate::Below, 5.0, harness).record();
}
