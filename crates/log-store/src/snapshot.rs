//! Snapshot + manifest (Task 2.4).
//!
//! A *snapshot* is [`DocState::snapshot_bytes`] written to `NNN.snap`, paired
//! with a `NNN.manifest` describing it: which snapshot generation it is, the
//! Lamport time it folds up to, a CRC32C of every log segment it covers, and
//! a CRC32C of the snapshot blob itself. Recovery loads the newest snapshot
//! whose manifest *and* blob both check out, then replays only the segment
//! records after `up_to_lamport` — far less work than replaying the whole
//! log (Task 6.2's 1 GB / 5 s budget).
//!
//! "Newest *valid*" is the key phrase: a snapshot written but not yet fully
//! fsync'd when the process died leaves a torn `.snap` or `.manifest`.
//! [`load_newest_valid`] walks generations newest-first and skips any that
//! fail an integrity check, so a torn latest snapshot silently falls back to
//! the prior intact one.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use merge_core::{DocState, Lamport};

use crate::segment::crc32c;

const MANIFEST_MAGIC: &[u8; 6] = b"MCMAN\x01";

/// Describes one snapshot generation. Serialized to `NNN.manifest` next to
/// the `NNN.snap` blob it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Monotonic snapshot generation; also the file stem (`{id:020}`).
    pub snapshot_id: u64,
    /// Highest Lamport time folded into the snapshot blob. Recovery replays
    /// only segment records strictly after this.
    pub up_to_lamport: Lamport,
    /// The GC safety watermark — the Lamport time below which tombstones may
    /// be dropped. Task 4.1 computes it; until then it is carried as-passed
    /// (callers pass `Lamport(0)`, i.e. "nothing is GC-safe yet").
    pub gc_watermark: Lamport,
    /// CRC32C of each log segment this snapshot covers, in segment order.
    /// Lets recovery detect that the tail it is about to replay does not
    /// match the log the snapshot was taken from.
    pub segment_hashes: Vec<u32>,
    /// CRC32C of the snapshot blob. A mismatch means the `.snap` is torn.
    pub blob_crc: u32,
}

/// A validated snapshot: its rehydrated state and the manifest it came from.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub state: DocState,
    pub manifest: Manifest,
}

/// Build a snapshot blob + manifest for `state`. Pure — no I/O; hand the
/// result to [`persist`] to write it.
pub fn snapshot(
    state: &DocState,
    snapshot_id: u64,
    up_to_lamport: Lamport,
    gc_watermark: Lamport,
    segment_hashes: Vec<u32>,
) -> (Vec<u8>, Manifest) {
    let blob = state.snapshot_bytes();
    let manifest = Manifest {
        snapshot_id,
        up_to_lamport,
        gc_watermark,
        segment_hashes,
        blob_crc: crc32c(&blob),
    };
    (blob, manifest)
}

/// Write `blob` and `manifest` into `dir` as `{id:020}.snap` /
/// `{id:020}.manifest`. The blob is written and fsync'd first, then the
/// manifest, so a crash can leave a manifest-less blob (ignored) but never a
/// manifest pointing at an absent or half-written blob that also passes its
/// CRC.
pub fn persist(dir: &Path, manifest: &Manifest, blob: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let stem = format!("{:020}", manifest.snapshot_id);

    let snap_path = dir.join(format!("{stem}.snap"));
    write_synced(&snap_path, blob)?;
    write_synced(&dir.join(format!("{stem}.manifest")), &encode_manifest(manifest))?;
    Ok(())
}

/// Load the newest snapshot generation in `dir` whose manifest and blob both
/// pass their CRC checks and whose blob rehydrates into a [`DocState`].
/// Returns `Ok(None)` if `dir` holds no usable snapshot at all.
pub fn load_newest_valid(dir: &Path) -> io::Result<Option<Loaded>> {
    let mut stems = manifest_stems(dir)?;
    stems.sort_unstable();

    for stem in stems.into_iter().rev() {
        let manifest_bytes = fs::read(dir.join(format!("{stem}.manifest")))?;
        let Some(manifest) = decode_manifest(&manifest_bytes) else {
            continue; // torn / corrupt manifest
        };
        let blob = match fs::read(dir.join(format!("{stem}.snap"))) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if crc32c(&blob) != manifest.blob_crc {
            continue; // torn snapshot blob
        }
        let Ok(state) = DocState::load(&blob) else {
            continue; // blob passed CRC but is not a valid state encoding
        };
        return Ok(Some(Loaded { state, manifest }));
    }
    Ok(None)
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut f = fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Stems (`{id:020}`) of every `*.manifest` file in `dir`.
fn manifest_stems(dir: &Path) -> io::Result<Vec<String>> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in rd {
        let path: PathBuf = entry?.path();
        if path.extension().map(|x| x == "manifest").unwrap_or(false) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                out.push(stem.to_owned());
            }
        }
    }
    Ok(out)
}

/// Wire layout: magic, `snapshot_id`, `up_to_lamport`, `gc_watermark`,
/// `blob_crc`, `segment_hashes` (len-prefixed), then a trailing CRC32C over
/// everything preceding it (detects a torn manifest).
fn encode_manifest(m: &Manifest) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(MANIFEST_MAGIC);
    b.extend_from_slice(&m.snapshot_id.to_le_bytes());
    b.extend_from_slice(&m.up_to_lamport.0.to_le_bytes());
    b.extend_from_slice(&m.gc_watermark.0.to_le_bytes());
    b.extend_from_slice(&m.blob_crc.to_le_bytes());
    b.extend_from_slice(&(m.segment_hashes.len() as u32).to_le_bytes());
    for h in &m.segment_hashes {
        b.extend_from_slice(&h.to_le_bytes());
    }
    let self_crc = crc32c(&b);
    b.extend_from_slice(&self_crc.to_le_bytes());
    b
}

fn decode_manifest(b: &[u8]) -> Option<Manifest> {
    // magic(6) + id(8) + up_to(8) + gc(8) + blob_crc(4) + n(4) + trailing crc(4)
    const FIXED: usize = 6 + 8 + 8 + 8 + 4 + 4;
    if b.len() < FIXED + 4 || &b[..6] != MANIFEST_MAGIC {
        return None;
    }
    let n = u32::from_le_bytes(b[34..38].try_into().ok()?) as usize;
    let total = FIXED + n * 4 + 4;
    if b.len() != total {
        return None;
    }
    let stored_crc = u32::from_le_bytes(b[total - 4..total].try_into().ok()?);
    if crc32c(&b[..total - 4]) != stored_crc {
        return None;
    }

    let snapshot_id = u64::from_le_bytes(b[6..14].try_into().ok()?);
    let up_to_lamport = Lamport(u64::from_le_bytes(b[14..22].try_into().ok()?));
    let gc_watermark = Lamport(u64::from_le_bytes(b[22..30].try_into().ok()?));
    let blob_crc = u32::from_le_bytes(b[30..34].try_into().ok()?);
    let segment_hashes = (0..n)
        .map(|i| {
            let off = FIXED + i * 4;
            u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
        })
        .collect();

    Some(Manifest {
        snapshot_id,
        up_to_lamport,
        gc_watermark,
        segment_hashes,
        blob_crc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::{replay, replay_from};
    use crate::segment::{encode, Record};
    use merge_core::{Op, ReplicaId, Tag};

    fn tag(r: u64, c: u64) -> Tag {
        Tag { replica: ReplicaId(r), counter: c }
    }

    fn ins(n: u64, after: Option<Tag>, lamport: u64) -> Record {
        Record::new(
            Lamport(lamport),
            Op::Ins { tag: tag(1, n), after, val: (b'a' + n as u8) as char },
        )
    }

    fn seg(recs: &[Record]) -> Vec<u8> {
        let mut b = Vec::new();
        for r in recs {
            b.extend_from_slice(&encode(r));
        }
        b
    }

    fn state_of(recs: &[Record]) -> DocState {
        let mut s = DocState::new();
        for r in recs {
            s.apply(r.op.clone());
        }
        s
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .join(format!("logstore-snap-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn manifest_round_trips_through_the_wire_format() {
        let m = Manifest {
            snapshot_id: 7,
            up_to_lamport: Lamport(42),
            gc_watermark: Lamport(9),
            segment_hashes: vec![1, 2, 0xDEAD_BEEF],
            blob_crc: 0x1234_5678,
        };
        assert_eq!(decode_manifest(&encode_manifest(&m)), Some(m));
    }

    #[test]
    fn load_newest_valid_prefers_latest_intact() {
        let dir = tmp("prefers-latest");
        let s1 = [ins(1, None, 1)];
        let s2 = [ins(1, None, 1), ins(2, Some(tag(1, 1)), 2)];

        let (b1, m1) = snapshot(&state_of(&s1), 1, Lamport(1), Lamport(0), vec![]);
        persist(&dir, &m1, &b1).unwrap();
        let (b2, m2) = snapshot(&state_of(&s2), 2, Lamport(2), Lamport(0), vec![]);
        persist(&dir, &m2, &b2).unwrap();

        let loaded = load_newest_valid(&dir).unwrap().expect("a snapshot loads");
        assert_eq!(loaded.manifest.snapshot_id, 2);
        assert_eq!(loaded.state.snapshot_bytes(), state_of(&s2).snapshot_bytes());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn torn_snapshot_falls_back_to_prior() {
        let dir = tmp("fallback");
        let s1 = [ins(1, None, 1)];
        let s2 = [ins(1, None, 1), ins(2, Some(tag(1, 1)), 2)];

        let (b1, m1) = snapshot(&state_of(&s1), 1, Lamport(1), Lamport(0), vec![]);
        persist(&dir, &m1, &b1).unwrap();
        let (b2, m2) = snapshot(&state_of(&s2), 2, Lamport(2), Lamport(0), vec![]);
        persist(&dir, &m2, &b2).unwrap();

        // Corrupt generation 2's blob so its CRC no longer matches.
        let snap2 = dir.join(format!("{:020}.snap", 2));
        let mut bytes = fs::read(&snap2).unwrap();
        *bytes.last_mut().unwrap() ^= 0xFF;
        fs::write(&snap2, &bytes).unwrap();

        let loaded = load_newest_valid(&dir).unwrap().expect("falls back to gen 1");
        assert_eq!(loaded.manifest.snapshot_id, 1);
        assert_eq!(loaded.state.snapshot_bytes(), state_of(&s1).snapshot_bytes());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn torn_manifest_falls_back_to_prior() {
        let dir = tmp("torn-manifest");
        let s1 = [ins(1, None, 1)];
        let (b1, m1) = snapshot(&state_of(&s1), 1, Lamport(1), Lamport(0), vec![]);
        persist(&dir, &m1, &b1).unwrap();

        let s2 = [ins(1, None, 1), ins(2, Some(tag(1, 1)), 2)];
        let (b2, m2) = snapshot(&state_of(&s2), 2, Lamport(2), Lamport(0), vec![]);
        persist(&dir, &m2, &b2).unwrap();
        // Truncate generation 2's manifest mid-record.
        let man2 = dir.join(format!("{:020}.manifest", 2));
        let full = fs::read(&man2).unwrap();
        fs::write(&man2, &full[..full.len() - 3]).unwrap();

        let loaded = load_newest_valid(&dir).unwrap().unwrap();
        assert_eq!(loaded.manifest.snapshot_id, 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bit_rotted_manifest_falls_back_to_prior() {
        let dir = tmp("rotted-manifest");
        let s1 = [ins(1, None, 1)];
        let (b1, m1) = snapshot(&state_of(&s1), 1, Lamport(1), Lamport(0), vec![]);
        persist(&dir, &m1, &b1).unwrap();

        let s2 = [ins(1, None, 1), ins(2, Some(tag(1, 1)), 2)];
        let (b2, m2) = snapshot(&state_of(&s2), 2, Lamport(2), Lamport(0), vec![7, 8]);
        persist(&dir, &m2, &b2).unwrap();

        // Flip a byte in the body — same length, so only the trailing
        // self-CRC can catch it (the length check passes).
        let man2 = dir.join(format!("{:020}.manifest", 2));
        let mut bytes = fs::read(&man2).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x01;
        fs::write(&man2, &bytes).unwrap();

        let loaded = load_newest_valid(&dir).unwrap().unwrap();
        assert_eq!(loaded.manifest.snapshot_id, 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_dir_yields_none() {
        let dir = tmp("empty");
        assert!(load_newest_valid(&dir).unwrap().is_none());
        assert!(load_newest_valid(&dir.join("does-not-exist")).unwrap().is_none());
    }

    #[test]
    fn recover_from_snapshot_plus_tail_equals_full_replay() {
        let dir = tmp("snap-plus-tail");

        // Segments 0 and 1 are covered by the snapshot; segment 2 is the tail
        // written afterwards.
        let s0 = [ins(1, None, 1), ins(2, Some(tag(1, 1)), 2)];
        let s1 = [ins(3, Some(tag(1, 2)), 5)];
        let tail = [ins(4, Some(tag(1, 3)), 9), Record::new(
            Lamport(11),
            Op::Del { target: tag(1, 1) },
        )];

        let covered: Vec<Record> = s0.iter().chain(&s1).cloned().collect();
        let snap_state = state_of(&covered);
        let (blob, manifest) =
            snapshot(&snap_state, 1, Lamport(5), Lamport(0), vec![1, 2]);
        persist(&dir, &manifest, &blob).unwrap();

        // Full replay of every segment, from scratch.
        let mut all = vec![seg(&s0), seg(&s1), seg(&tail)];
        let full = replay(&mut all);

        // Snapshot rehydration + replay of only the tail segment.
        let loaded = load_newest_valid(&dir).unwrap().unwrap();
        let mut tail_only = vec![seg(&tail)];
        let combined =
            replay_from(loaded.state, loaded.manifest.up_to_lamport, &mut tail_only);

        assert_eq!(full.state.snapshot_bytes(), combined.state.snapshot_bytes());
        assert_eq!(full.watermark, combined.watermark);
        assert_eq!(full.watermark, Lamport(11));

        fs::remove_dir_all(&dir).unwrap();
    }
}
