//! Snapshots and their manifests.
//!
//! A snapshot is an opaque blob in `N.snap` plus a manifest in `N.manifest`
//! that vouches for it. Recovery loads the newest generation whose manifest
//! and blob both check out, then replays the log from `tail_segment` on.
//!
//! The blob is written and flushed before the manifest, so a crash in between
//! leaves a blob nobody refers to. If a blob is later damaged, its CRC no
//! longer matches and [`load_newest_valid`] falls back to the generation
//! before, which is why [`crate::Store`] always keeps two.

use std::io;

use merge_core::{crc32c, Lamport};

use crate::dir::{file_name, generations, Dir};

const MANIFEST_MAGIC: &[u8] = b"MCMAN\x02";

/// Describes one snapshot generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Generation number, ascending; also the file stem.
    pub snapshot_id: u64,
    /// Highest Lamport time folded into the blob. Informational: remote ops
    /// arrive with lower times than ops already logged, so this cannot say
    /// where in the log the snapshot ends. `tail_segment` does.
    pub up_to_lamport: Lamport,
    /// The watermark the document had been compacted to.
    pub gc_watermark: Lamport,
    /// The first log segment *not* covered by this snapshot.
    pub tail_segment: u64,
    /// Checksum of the covered segments still on disk when the snapshot was
    /// taken, ending with segment `tail_segment - 1`. If this blob turns out
    /// to be damaged, recovery replays those segments instead, and checks
    /// them against these first. Record CRCs alone would miss a closed
    /// segment that had lost whole records from its end.
    pub segment_hashes: Vec<u32>,
    /// CRC32C of the blob.
    pub blob_crc: u32,
}

impl Manifest {
    /// `(segment number, checksum)` for each entry of `segment_hashes`.
    pub fn covered_segments(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        let first = self.tail_segment - self.segment_hashes.len() as u64;
        (first..).zip(self.segment_hashes.iter().copied())
    }
}

/// A validated snapshot.
#[derive(Debug, Clone)]
pub struct Loaded<T> {
    pub value: T,
    pub manifest: Manifest,
}

/// Write `blob` and then `manifest` into `dir`, each flushed, and make both
/// files' existence durable.
pub fn persist(dir: &impl Dir, manifest: &Manifest, blob: &[u8]) -> io::Result<()> {
    dir.write(&file_name(manifest.snapshot_id, "snap"), blob)?;
    dir.write(&file_name(manifest.snapshot_id, "manifest"), &encode_manifest(manifest))?;
    dir.sync()
}

/// Load the newest generation whose manifest and blob both pass their CRCs
/// and whose blob `decode`s. Also returns the manifests of any newer
/// generations that were skipped because only their blob was bad.
pub fn load_newest_valid<T>(
    dir: &impl Dir,
    decode: impl Fn(&[u8]) -> Option<T>,
) -> io::Result<(Option<Loaded<T>>, Vec<Manifest>)> {
    let blobs = generations(dir, "snap")?;
    let mut skipped = Vec::new();
    for id in generations(dir, "manifest")?.into_iter().rev() {
        let Some(manifest) = decode_manifest(&dir.read(&file_name(id, "manifest"))?) else {
            continue; // torn: the snapshot was never completed
        };
        if blobs.contains(&id) {
            let blob = dir.read(&file_name(id, "snap"))?;
            if crc32c(&blob) == manifest.blob_crc {
                if let Some(value) = decode(&blob) {
                    return Ok((Some(Loaded { value, manifest }), skipped));
                }
            }
        }
        skipped.push(manifest);
    }
    Ok((None, skipped))
}

/// Wire layout: magic, `snapshot_id`, `up_to_lamport`, `gc_watermark`,
/// `tail_segment`, `blob_crc`, `segment_hashes` (len-prefixed), then a trailing CRC32C over
/// everything preceding it (detects a torn manifest).
fn encode_manifest(m: &Manifest) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(MANIFEST_MAGIC);
    b.extend_from_slice(&m.snapshot_id.to_le_bytes());
    b.extend_from_slice(&m.up_to_lamport.0.to_le_bytes());
    b.extend_from_slice(&m.gc_watermark.0.to_le_bytes());
    b.extend_from_slice(&m.tail_segment.to_le_bytes());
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
    let (body, self_crc) = b.split_last_chunk::<4>()?;
    if crc32c(body) != u32::from_le_bytes(*self_crc) {
        return None;
    }
    let mut rest = body.strip_prefix(MANIFEST_MAGIC)?;
    let mut u64_field = || {
        let (head, tail) = rest.split_first_chunk::<8>()?;
        rest = tail;
        Some(u64::from_le_bytes(*head))
    };
    let snapshot_id = u64_field()?;
    let up_to_lamport = Lamport(u64_field()?);
    let gc_watermark = Lamport(u64_field()?);
    let tail_segment = u64_field()?;

    let words = rest.chunks_exact(4);
    if !words.remainder().is_empty() {
        return None;
    }
    let mut words = words.map(|w| u32::from_le_bytes(w.try_into().unwrap()));
    let blob_crc = words.next()?;
    let count = words.next()? as usize;
    let segment_hashes: Vec<u32> = words.collect();
    if segment_hashes.len() != count {
        return None;
    }
    Some(Manifest {
        snapshot_id,
        up_to_lamport,
        gc_watermark,
        tail_segment,
        segment_hashes,
        blob_crc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dir::testing::TempDir;

    fn manifest(id: u64, blob: &[u8]) -> Manifest {
        Manifest {
            snapshot_id: id,
            up_to_lamport: Lamport(42),
            gc_watermark: Lamport(9),
            tail_segment: 5,
            segment_hashes: vec![1, 2, 0xDEAD_BEEF],
            blob_crc: crc32c(blob),
        }
    }

    /// Generations 1 and 2, with these blobs, then `damage` done.
    fn newest_after(name: &str, damage: impl Fn(&TempDir)) -> (u64, Vec<u8>, usize) {
        let dir = TempDir::new(name);
        persist(&dir.0, &manifest(1, b"one"), b"one").unwrap();
        persist(&dir.0, &manifest(2, b"two"), b"two").unwrap();
        damage(&dir);
        let (loaded, skipped) = load_newest_valid(&dir.0, |b| Some(b.to_vec())).unwrap();
        let loaded = loaded.unwrap();
        (loaded.manifest.snapshot_id, loaded.value, skipped.len())
    }

    fn rewrite(dir: &TempDir, name: String, edit: impl Fn(&mut Vec<u8>)) {
        let mut bytes = dir.0.read(&name).unwrap();
        edit(&mut bytes);
        dir.0.write(&name, &bytes).unwrap();
    }

    #[test]
    fn manifest_round_trips_and_detects_any_damage() {
        let m = manifest(7, b"");
        let good = encode_manifest(&m);
        assert_eq!(decode_manifest(&good), Some(m.clone()));
        assert_eq!(m.covered_segments().collect::<Vec<_>>(), [(2, 1), (3, 2), (4, 0xDEAD_BEEF)]);
        for i in 0..good.len() {
            assert_eq!(decode_manifest(&good[..i]), None, "cut at {i}");
            let mut bad = good.clone();
            bad[i] ^= 1;
            assert_eq!(decode_manifest(&bad), None, "flip in byte {i}");
        }
    }

    #[test]
    fn load_newest_valid_prefers_latest_intact() {
        assert_eq!(newest_after("latest", |_| {}), (2, b"two".to_vec(), 0));
    }

    #[test]
    fn torn_snapshot_falls_back_to_prior() {
        let flip = |d: &TempDir| rewrite(d, file_name(2, "snap"), |b| b[0] ^= 1);
        assert_eq!(newest_after("torn-blob", flip), (1, b"one".to_vec(), 1));
        let lost = |d: &TempDir| d.0.remove(&file_name(2, "snap")).unwrap();
        assert_eq!(newest_after("lost-blob", lost), (1, b"one".to_vec(), 1));
    }

    #[test]
    fn torn_manifest_falls_back_to_prior() {
        let cut = |d: &TempDir| rewrite(d, file_name(2, "manifest"), |b| b.truncate(b.len() - 3));
        assert_eq!(newest_after("torn-manifest", cut), (1, b"one".to_vec(), 0));
    }

    #[test]
    fn empty_dir_yields_none() {
        let dir = TempDir::new("empty");
        let (loaded, skipped) = load_newest_valid(&dir.0, |b| Some(b.to_vec())).unwrap();
        assert!(loaded.is_none() && skipped.is_empty());
    }
}
