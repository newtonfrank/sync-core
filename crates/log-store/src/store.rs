//! `Store`: a [`Replica`] whose every change is durable before it takes
//! effect.
//!
//! # On disk
//!
//! ```text
//! N.seg                 log segments, numbered from 1, no gaps
//! N.snap, N.manifest    snapshots; see the `snapshot` module
//! ```
//!
//! An op is appended to the last segment and flushed, and only then
//! integrated; so everything the replica has told anyone, it can recover.
//! [`Store::checkpoint`] compacts the replica, starts a new segment, writes a
//! snapshot covering the ones before, and deletes what the *previous*
//! snapshot had already made redundant.

use std::collections::{BTreeMap, BTreeSet};
use std::{fmt, io};

use merge_core::{crc32c, Ack, Envelope, MintError, Offered, Replica, ReplicaId, Tag};

use crate::dir::{file_name, generations, Dir};
use crate::reader::scan;
use crate::segment::{extend_checksum, split_records};
use crate::snapshot::{load_newest_valid, persist, Manifest};
use crate::writer::{BlockDev, Writer, DEFAULT_SEGMENT_CAP};

/// Why a store could not be opened.
#[derive(Debug)]
pub enum OpenError {
    Io(io::Error),
    /// Committed data is damaged or missing. The replica cannot resume: it no
    /// longer knows which of its own sequence numbers it has used. If the
    /// peers never compact, an empty store under a new replica id will be
    /// sent everything again. If they do, they no longer have it all, and the
    /// way back is a copy of the directory.
    Corrupt { file: String, detail: &'static str },
    /// The directory belongs to a different replica.
    WrongReplica(ReplicaId),
}

/// Why a local edit was refused. The document has not changed.
#[derive(Debug)]
pub enum EditError {
    Mint(MintError),
    /// The log could not take it. If the disk is full, trying again later is
    /// fine. If [`Store::must_reopen`] says so, a flush failed, and whether
    /// the edit reached the disk is unknown until the store is reopened: look
    /// at the document then before repeating the edit.
    Io(io::Error),
}

impl From<io::Error> for OpenError {
    fn from(e: io::Error) -> Self {
        OpenError::Io(e)
    }
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Io(e) => write!(f, "cannot open the log: {e}"),
            OpenError::Corrupt { file, detail } => write!(f, "{file} is corrupt: {detail}"),
            OpenError::WrongReplica(id) => write!(f, "the log belongs to replica {}", id.0),
        }
    }
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::Mint(MintError::NotLive(tag)) => {
                write!(f, "element {}:{} does not exist or is deleted", tag.replica.0, tag.counter)
            }
            EditError::Io(e) => write!(f, "cannot write the log: {e}"),
        }
    }
}

impl std::error::Error for OpenError {}
impl std::error::Error for EditError {}

fn corrupt(file: String, detail: &'static str) -> OpenError {
    OpenError::Corrupt { file, detail }
}

/// A snapshot generation known to be good.
#[derive(Debug, Clone, Copy)]
struct Generation {
    id: u64,
    tail_segment: u64,
}

/// A durable replica.
pub struct Store<D: Dir> {
    dir: D,
    replica: Replica,
    writer: Writer<D::Dev>,
    /// Number of the segment `writer` is appending to.
    segment: u64,
    segment_cap: u64,
    /// Checksum of each closed segment that a future snapshot must vouch for.
    closed: BTreeMap<u64, u32>,
    newest: Option<Generation>,
}

impl<D: Dir> Store<D> {
    /// Opens the store in `dir`, recovering whatever is there: the newest
    /// intact snapshot, then every log record after it. `members` is as for
    /// [`Replica::new`].
    pub fn open(
        dir: D,
        id: ReplicaId,
        members: impl IntoIterator<Item = ReplicaId>,
    ) -> Result<Self, OpenError> {
        let members: BTreeSet<ReplicaId> = members.into_iter().collect();
        let (snapshot, skipped) =
            load_newest_valid(&dir, |b| Replica::restore(b, members.iter().copied()).ok())?;
        let (mut replica, newest) = match snapshot {
            Some(s) => {
                let m = s.manifest;
                // As in `Writer::resume`: this may be in the page cache only,
                // and from here on it is relied upon.
                for extension in ["snap", "manifest"] {
                    let mut dev = dir.open(&file_name(m.snapshot_id, extension))?;
                    let bytes = dev.read_all()?;
                    dev.write_at(0, &bytes)?;
                    dev.sync()?;
                }
                (s.value, Some(Generation { id: m.snapshot_id, tail_segment: m.tail_segment }))
            }
            None => (Replica::new(id, members.iter().copied()), None),
        };
        if replica.id() != id {
            return Err(OpenError::WrongReplica(replica.id()));
        }

        // The segments to replay must run without a gap from where the
        // snapshot ends to the furthest point any snapshot says the log had
        // reached. The segment a snapshot ends at existed before it did.
        let first = newest.map_or(1, |g| g.tail_segment);
        let present: Vec<u64> =
            generations(&dir, "seg")?.into_iter().filter(|n| *n >= first).collect();
        let reached = skipped.iter().map(|m| m.tail_segment - 1).max().unwrap_or(0);
        let last = present.last().copied().unwrap_or(first).max(reached);
        if !present.is_empty() || reached >= first || newest.is_some() {
            if let Some(gap) = (first..=last).find(|n| present.binary_search(n).is_err()) {
                return Err(corrupt(file_name(gap, "seg"), "missing"));
            }
        }

        let vouched: BTreeMap<u64, u32> =
            skipped.iter().flat_map(Manifest::covered_segments).collect();
        let mut closed = BTreeMap::new();
        let mut tail = Vec::new();
        for &n in &present {
            let is_last = n == last;
            let mut bytes = dir.read(&file_name(n, "seg"))?;
            let mut in_sequence = true;
            scan(&mut bytes, is_last, |env| in_sequence &= replica.integrate(env).is_some())
                .map_err(|_| corrupt(file_name(n, "seg"), "a committed record is damaged"))?;
            if !in_sequence || (bytes.is_empty() && !is_last) {
                return Err(corrupt(file_name(n, "seg"), "records are missing in or before it"));
            }
            let checksum = split_records(&bytes).fold(0, extend_checksum);
            if vouched.get(&n).is_some_and(|want| *want != checksum) {
                return Err(corrupt(file_name(n, "seg"), "does not match its recorded checksum"));
            }
            if is_last {
                tail = bytes;
            } else {
                closed.insert(n, checksum);
            }
        }

        let segment = last;
        let writer = Writer::resume(dir.open(&file_name(segment, "seg"))?, &tail)?;
        dir.sync()?;
        let store = Store {
            dir,
            replica,
            writer,
            segment,
            segment_cap: DEFAULT_SEGMENT_CAP,
            closed,
            newest,
        };
        Ok(store.with_segment_cap(DEFAULT_SEGMENT_CAP))
    }

    /// Overrides the size at which a new segment is started.
    pub fn with_segment_cap(mut self, cap: u64) -> Self {
        self.segment_cap = cap;
        self.writer = self.writer.with_cap(cap);
        self
    }

    /// Whether a flush has failed, so that the log accepts nothing more until
    /// the store is dropped and opened again.
    pub fn must_reopen(&self) -> bool {
        self.writer.has_failed()
    }

    pub fn replica(&self) -> &Replica {
        &self.replica
    }

    /// Inserts `val` after `after`. The returned envelope is durable and
    /// should be broadcast.
    pub fn insert(&mut self, after: Option<Tag>, val: char) -> Result<Envelope, EditError> {
        self.edit(self.replica.mint_insert(after, val))
    }

    /// Deletes `target`; otherwise as [`Self::insert`].
    pub fn delete(&mut self, target: Tag) -> Result<Envelope, EditError> {
        self.edit(self.replica.mint_delete(target))
    }

    /// Sets attribute `key` on `node`; otherwise as [`Self::insert`].
    pub fn set(&mut self, node: Tag, key: String, val: String) -> Result<Envelope, EditError> {
        self.edit(self.replica.mint_set(node, key, val))
    }

    fn edit(&mut self, minted: Result<Envelope, MintError>) -> Result<Envelope, EditError> {
        let env = minted.map_err(EditError::Mint)?;
        self.commit(env.clone()).map_err(EditError::Io)?;
        Ok(env)
    }

    /// Takes in an envelope from a peer, and commits everything it makes
    /// ready. On an I/O error the rest stays held: a later call, or
    /// [`Self::commit_ready`], picks it up.
    pub fn receive(&mut self, env: Envelope) -> io::Result<Offered> {
        let offered = self.replica.offer(env);
        self.commit_ready()?;
        Ok(offered)
    }

    /// Commits every held envelope whose turn has come.
    pub fn commit_ready(&mut self) -> io::Result<()> {
        while let Some(env) = self.replica.next_ready() {
            self.commit(env)?;
        }
        Ok(())
    }

    /// Takes in a peer's ack. Nothing is written: peers repeat theirs.
    pub fn receive_ack(&mut self, ack: Ack) {
        self.replica.receive_ack(ack);
    }

    fn commit(&mut self, env: Envelope) -> io::Result<()> {
        if self.writer.is_full() {
            self.start_segment()?;
        }
        self.writer.append(&env)?;
        self.replica.integrate(env);
        Ok(())
    }

    /// Closes the current segment and moves to the next. The current one must
    /// be clean before the next exists, because recovery takes any segment
    /// but the last to be. And the next must durably exist before anything in
    /// it can count as committed.
    fn start_segment(&mut self) -> io::Result<()> {
        self.writer.clean()?;
        let next = self.segment + 1;
        let dev = self.dir.open(&file_name(next, "seg"))?;
        let checksum = self.writer.checksum();
        if let Err(e) = self.dir.sync().and_then(|()| self.writer.rotate(dev)) {
            // The next segment may exist, so this one must not grow.
            self.writer.fail();
            return Err(e);
        }
        self.closed.insert(self.segment, checksum);
        self.segment = next;
        Ok(())
    }

    /// Compacts the replica and writes a snapshot, so that recovery no longer
    /// needs the log so far. An error leaves the store as recoverable as it
    /// was, and usable.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        self.replica.compact();
        if self.writer.committed_len() > 0 {
            self.start_segment()?;
        }

        // Above every file there is, so as not to write over half of an
        // earlier attempt.
        let used = [generations(&self.dir, "snap")?, generations(&self.dir, "manifest")?];
        let id = used.iter().flatten().max().map_or(1, |n| n + 1);
        let blob = self.replica.checkpoint();
        let manifest = Manifest {
            snapshot_id: id,
            up_to_lamport: self.replica.doc().frontier(),
            gc_watermark: self.replica.doc().floor(),
            tail_segment: self.segment,
            segment_hashes: self.closed.values().copied().collect(),
            blob_crc: crc32c(&blob),
        };
        if let Err(e) = persist(&self.dir, &manifest, &blob) {
            let _ = self.dir.remove(&file_name(id, "manifest"));
            let _ = self.dir.remove(&file_name(id, "snap"));
            return Err(e);
        }

        let previous = self.newest.replace(Generation { id, tail_segment: self.segment });
        // The snapshot is complete whether or not this succeeds; leftovers
        // are picked up next time.
        let _ = self.prune(previous);
        Ok(())
    }

    /// Deletes what neither the newest snapshot nor `previous`, kept in case
    /// the newest is damaged, needs any more.
    fn prune(&mut self, previous: Option<Generation>) -> io::Result<()> {
        let (Some(newest), Some(previous)) = (self.newest, previous) else {
            return Ok(());
        };
        for extension in ["manifest", "snap"] {
            for id in generations(&self.dir, extension)? {
                if id != newest.id && id != previous.id {
                    self.dir.remove(&file_name(id, extension))?;
                }
            }
        }
        // Oldest first, so that a crash part-way leaves no gap.
        for n in generations(&self.dir, "seg")? {
            if n < previous.tail_segment {
                self.dir.remove(&file_name(n, "seg"))?;
            }
        }
        self.closed = self.closed.split_off(&previous.tail_segment);
        self.dir.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dir::testing::TempDir;
    use crate::dir::FsDir;

    const A: ReplicaId = ReplicaId(1);
    const B: ReplicaId = ReplicaId(2);

    fn open(dir: &TempDir) -> Result<Store<FsDir>, OpenError> {
        Store::open(dir.0.clone(), A, [A]).map(|s| s.with_segment_cap(300))
    }

    fn type_text(store: &mut Store<FsDir>, text: &str) {
        for c in text.chars() {
            let last = store.replica().doc().visible().last().map(|(tag, _)| *tag);
            store.insert(last, c).unwrap();
        }
    }

    fn text(store: &Store<FsDir>) -> String {
        store.replica().doc().visible().into_iter().map(|(_, c)| c).collect()
    }

    fn damage(dir: &TempDir, name: String, edit: impl Fn(&mut Vec<u8>)) {
        let mut bytes = dir.0.read(&name).unwrap();
        edit(&mut bytes);
        dir.0.write(&name, &bytes).unwrap();
    }

    #[test]
    fn reopening_recovers_everything_across_segments() {
        let dir = TempDir::new("reopen");
        let mut store = open(&dir).unwrap();
        type_text(&mut store, "hello, world");
        assert!(store.segment > 1, "the test should span segments");
        let before = store.replica().checkpoint();
        drop(store);

        for _ in 0..2 {
            assert_eq!(open(&dir).unwrap().replica().checkpoint(), before);
        }
        let mut store = open(&dir).unwrap();
        type_text(&mut store, "!");
        assert_eq!(text(&open(&dir).unwrap()), "hello, world!");
    }

    #[test]
    fn recover_after_partial_rotate() {
        // Died after creating the next segment, before anything was in it;
        // and died with its first record half-written.
        let dir = TempDir::new("partial-rotate");
        let mut store = open(&dir).unwrap();
        type_text(&mut store, "abc");
        let next = store.segment + 1;
        drop(store);
        for torn in [&b""[..], &[0, 0, 0, 0, 9, 9, 9]] {
            dir.0.write(&file_name(next, "seg"), torn).unwrap();
            assert_eq!(text(&open(&dir).unwrap()), "abc");
        }
    }

    #[test]
    fn recover_from_snapshot_plus_tail_equals_full_replay() {
        let (with, without) = (TempDir::new("snap-tail"), TempDir::new("no-snap"));
        for (dir, checkpoints) in [(&with, true), (&without, false)] {
            let mut store = open(dir).unwrap();
            for part in ["one ", "two ", "three "] {
                type_text(&mut store, part);
                if checkpoints {
                    store.checkpoint().unwrap();
                }
            }
            type_text(&mut store, "tail");
        }
        assert!(generations(&with.0, "seg").unwrap()[0] > 1, "old segments are pruned");
        assert_eq!(generations(&with.0, "snap").unwrap(), [2, 3]);

        let (mut a, mut b) = (open(&with).unwrap(), open(&without).unwrap());
        assert_eq!(text(&a), "one two three tail");
        a.checkpoint().unwrap();
        b.checkpoint().unwrap();
        assert_eq!(a.replica().checkpoint(), b.replica().checkpoint());
    }

    #[test]
    fn a_damaged_snapshot_falls_back_without_losing_anything() {
        let dir = TempDir::new("fallback");
        let mut store = open(&dir).unwrap();
        for part in ["one ", "two ", "three "] {
            type_text(&mut store, part);
            store.checkpoint().unwrap();
        }
        type_text(&mut store, "tail");
        drop(store);
        damage(&dir, file_name(3, "snap"), |b| b[20] ^= 1);
        let mut store = open(&dir).unwrap();
        assert_eq!(text(&store), "one two three tail");
        // The next checkpoint must keep the generation that actually worked.
        store.checkpoint().unwrap();
        assert_eq!(generations(&dir.0, "snap").unwrap(), [2, 4]);
        assert_eq!(text(&open(&dir).unwrap()), "one two three tail");
    }

    #[test]
    fn lost_committed_data_is_an_error_every_time() {
        let setup = |name| {
            let dir = TempDir::new(name);
            let mut store = open(&dir).unwrap();
            type_text(&mut store, "a first line, ");
            store.checkpoint().unwrap();
            type_text(&mut store, "a second line, ");
            store.checkpoint().unwrap();
            type_text(&mut store, "and more");
            dir
        };
        let assert_corrupt = |dir: &TempDir| {
            for _ in 0..2 {
                assert!(matches!(open(dir), Err(OpenError::Corrupt { .. })));
            }
        };
        let last = |dir: &TempDir| *generations(&dir.0, "seg").unwrap().last().unwrap();

        let dir = setup("rot");
        damage(&dir, file_name(last(&dir) - 1, "seg"), |b| b[40] ^= 1);
        assert_corrupt(&dir);

        let dir = setup("missing");
        dir.0.remove(&file_name(last(&dir) - 1, "seg")).unwrap();
        assert_corrupt(&dir);

        // Whole records gone from a closed segment: every record left is
        // intact, so only the manifest's checksum can tell. That segment is
        // needed only when the snapshot covering it is damaged.
        let dir = setup("short");
        damage(&dir, file_name(2, "snap"), |b| b[20] ^= 1);
        let covered = load_newest_valid(&dir.0, |_| Some(())).unwrap().0.unwrap().manifest;
        let segment = file_name(covered.tail_segment, "seg");
        assert!(open(&dir).is_ok());
        damage(&dir, segment, |b| {
            let (_, first_record) = crate::try_decode(b).unwrap();
            b.truncate(first_record);
        });
        assert_corrupt(&dir);
    }

    #[test]
    fn records_missing_between_intact_ones_are_an_error() {
        for keep_file in [true, false] {
            let dir = TempDir::new("emptied");
            let mut store = open(&dir).unwrap().with_segment_cap(1);
            type_text(&mut store, "abc");
            drop(store);
            if keep_file {
                dir.0.write(&file_name(2, "seg"), b"").unwrap();
            } else {
                dir.0.write(&file_name(2, "seg"), &dir.0.read(&file_name(1, "seg")).unwrap()).unwrap();
            }
            assert!(matches!(open(&dir), Err(OpenError::Corrupt { .. })));
        }
    }

    #[test]
    fn the_segment_a_snapshot_ends_at_must_exist() {
        let dir = TempDir::new("no-tail");
        let mut store = open(&dir).unwrap();
        type_text(&mut store, "abc");
        store.checkpoint().unwrap();
        type_text(&mut store, "d");
        dir.0.remove(&file_name(store.segment, "seg")).unwrap();
        drop(store);
        assert!(matches!(open(&dir), Err(OpenError::Corrupt { .. })));
    }

    #[test]
    fn replaced_records_do_not_pass_for_the_originals() {
        // Both variants are valid records of the same length. Only the
        // manifest can tell which of them it was that got acknowledged.
        let segment_after = |text: &str| {
            let dir = TempDir::new("variant");
            let mut store = open(&dir).unwrap();
            type_text(&mut store, text);
            dir.0.read(&file_name(1, "seg")).unwrap()
        };
        let dir = TempDir::new("replaced");
        let mut store = open(&dir).unwrap();
        type_text(&mut store, "x");
        store.checkpoint().unwrap();
        drop(store);
        damage(&dir, file_name(1, "snap"), |b| b[20] ^= 1);
        assert_eq!(text(&open(&dir).unwrap()), "x");
        dir.0.write(&file_name(1, "seg"), &segment_after("y")).unwrap();
        assert!(matches!(open(&dir), Err(OpenError::Corrupt { .. })));
    }

    #[test]
    fn a_new_snapshot_never_reuses_a_number() {
        let dir = TempDir::new("numbers");
        let mut store = open(&dir).unwrap();
        for part in ["a", "b", "c"] {
            type_text(&mut store, part);
            store.checkpoint().unwrap();
        }
        drop(store);
        dir.0.remove(&file_name(3, "snap")).unwrap();
        open(&dir).unwrap().checkpoint().unwrap();
        assert_eq!(generations(&dir.0, "snap").unwrap(), [2, 4]);
    }

    #[test]
    fn a_store_refuses_to_change_identity() {
        let dir = TempDir::new("identity");
        let mut store = open(&dir).unwrap();
        type_text(&mut store, "x");
        store.checkpoint().unwrap();
        assert!(matches!(Store::open(dir.0.clone(), B, []), Err(OpenError::WrongReplica(A))));
    }
}
