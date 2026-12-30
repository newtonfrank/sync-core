//! Fault injectors: a disk that fills up, dies mid-write and loses power, and
//! the deliberate bugs used to check that the harness can catch one.
//!
//! [`SimDisk`] implements log-store's [`Dir`], so the code under test is the
//! real store, unaware that it is being simulated.
//!
//! What power loss does is modelled on what filesystems promise, which is
//! little. For each file, every write since its last `sync` is independently
//! kept, lost, or cut short, so a later write can survive an earlier one that
//! did not. Creations and removals since the last directory `sync` survive
//! only as a prefix.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

use log_store::{BlockDev, Dir};

/// Deliberate bugs. Each breaks one assumption the design depends on, from
/// outside the code under test. A harness that passes with one of these on is
/// not testing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bug {
    /// The disk acknowledges `sync` without doing it.
    LyingDisk,
    /// Replicas compact as if every peer had acknowledged everything.
    EagerGc,
    /// Replicas never resend what a peer turns out to lack.
    NoResend,
}

impl Bug {
    pub const ALL: [(&'static str, Bug); 3] = [
        ("lying-disk", Bug::LyingDisk),
        ("eager-gc", Bug::EagerGc),
        ("no-resend", Bug::NoResend),
    ];
}

type FileId = u64;

enum Change {
    Write { offset: usize, bytes: Vec<u8> },
    Truncate(usize),
}

impl Change {
    fn apply(&self, to: &mut Vec<u8>) {
        match self {
            Change::Write { offset, bytes } => {
                let end = offset + bytes.len();
                if to.len() < end {
                    to.resize(end, 0);
                }
                to[*offset..end].copy_from_slice(bytes);
            }
            Change::Truncate(len) => to.truncate(*len),
        }
    }
}

#[derive(Default)]
struct SimFile {
    /// As the running process sees it.
    live: Vec<u8>,
    /// As of the last `sync`.
    durable: Vec<u8>,
    unsynced: Vec<Change>,
}

enum NameChange {
    Create(String, FileId),
    Remove(String),
}

impl NameChange {
    fn apply(&self, to: &mut BTreeMap<String, FileId>) {
        match self {
            NameChange::Create(name, id) => to.insert(name.clone(), *id),
            NameChange::Remove(name) => to.remove(name),
        };
    }
}

#[derive(Default)]
struct Inner {
    files: BTreeMap<FileId, SimFile>,
    next_file: FileId,
    names: BTreeMap<String, FileId>,
    durable_names: BTreeMap<String, FileId>,
    unsynced_names: Vec<NameChange>,
    /// Bytes of growth left before writes fail; `None` is unlimited.
    space: Option<usize>,
    /// Operations left before the process dies.
    fuse: Option<u64>,
    dead: bool,
    sync_is_a_lie: bool,
}

impl Inner {
    /// Counts one operation. `Err` once the process has died, which may be
    /// during this very one.
    fn step(&mut self) -> io::Result<()> {
        match &mut self.fuse {
            Some(0) => self.dead = true,
            Some(n) => *n -= 1,
            None => {}
        }
        if self.dead {
            Err(io::Error::other("process killed"))
        } else {
            Ok(())
        }
    }

    fn change(&mut self, id: FileId, change: Change) {
        let file = self.files.get_mut(&id).expect("open files exist");
        change.apply(&mut file.live);
        file.unsynced.push(change);
    }
}

/// One replica's disk. Clones share it.
#[derive(Clone, Default)]
pub struct SimDisk(Rc<RefCell<Inner>>);

impl SimDisk {
    pub fn new() -> Self {
        Self::default()
    }

    /// See [`Bug::LyingDisk`].
    pub fn lie_about_sync(&self) {
        self.0.borrow_mut().sync_is_a_lie = true;
    }

    /// Let the process live through `operations` more disk operations and
    /// die during the one after.
    pub fn kill_after(&self, operations: u64) {
        self.0.borrow_mut().fuse = Some(operations);
    }

    /// Whether the process has died.
    pub fn is_dead(&self) -> bool {
        self.0.borrow().dead
    }

    /// Fail with `ENOSPC` after `bytes` more of growth.
    pub fn fill_after(&self, bytes: usize) {
        self.0.borrow_mut().space = Some(bytes);
    }

    /// Undo [`Self::fill_after`].
    pub fn free_space(&self) {
        self.0.borrow_mut().space = None;
    }

    /// The process is gone and the machine stayed up: everything written
    /// survives, flushed or not.
    pub fn restart_process(&self) {
        let mut d = self.0.borrow_mut();
        d.dead = false;
        d.fuse = None;
    }

    /// The machine lost power. `pick(n)` chooses uniformly from `0..n`.
    pub fn lose_power(&self, mut pick: impl FnMut(u64) -> u64) {
        let d = &mut *self.0.borrow_mut();
        d.dead = false;
        d.fuse = None;

        let keep = pick(d.unsynced_names.len() as u64 + 1) as usize;
        for change in d.unsynced_names.drain(..).take(keep) {
            change.apply(&mut d.durable_names);
        }
        d.names = d.durable_names.clone();

        for file in d.files.values_mut() {
            for mut change in file.unsynced.drain(..) {
                match (pick(3), &mut change) {
                    (0, _) => continue,
                    (1, Change::Write { bytes, .. }) => {
                        let cut = pick(bytes.len() as u64 + 1) as usize;
                        bytes.truncate(cut);
                    }
                    _ => {}
                }
                change.apply(&mut file.durable);
            }
            file.live = file.durable.clone();
        }
        let names = &d.names;
        d.files.retain(|id, _| names.values().any(|n| n == id));
    }

    /// Damage the newest snapshot blob, as bit-rot would. Returns whether
    /// there was one.
    pub fn damage_newest_snapshot(&self) -> bool {
        let d = &mut *self.0.borrow_mut();
        let newest = d.names.iter().rev().find(|(name, _)| name.ends_with(".snap"));
        let Some(file) = newest.and_then(|(_, id)| d.files.get_mut(id)) else {
            return false;
        };
        for bytes in [&mut file.live, &mut file.durable] {
            if let Some(byte) = bytes.last_mut() {
                *byte ^= 0x40;
            }
        }
        true
    }

    /// Total bytes in all files.
    pub fn used(&self) -> usize {
        let d = self.0.borrow();
        d.names.values().map(|id| d.files[id].live.len()).sum()
    }
}

impl Dir for SimDisk {
    type Dev = SimFileDev;

    fn list(&self) -> io::Result<Vec<String>> {
        Ok(self.0.borrow().names.keys().cloned().collect())
    }

    fn open(&self, name: &str) -> io::Result<SimFileDev> {
        let d = &mut *self.0.borrow_mut();
        let id = match d.names.get(name) {
            Some(id) => *id,
            None => {
                d.step()?;
                let id = d.next_file;
                d.next_file += 1;
                d.files.insert(id, SimFile::default());
                d.names.insert(name.to_owned(), id);
                d.unsynced_names.push(NameChange::Create(name.to_owned(), id));
                id
            }
        };
        Ok(SimFileDev { disk: self.clone(), id })
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let d = &mut *self.0.borrow_mut();
        d.step()?;
        d.names.remove(name).ok_or(io::ErrorKind::NotFound)?;
        d.unsynced_names.push(NameChange::Remove(name.to_owned()));
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        let d = &mut *self.0.borrow_mut();
        d.step()?;
        if !d.sync_is_a_lie {
            d.durable_names = d.names.clone();
            d.unsynced_names.clear();
        }
        Ok(())
    }
}

/// An open file on a [`SimDisk`].
pub struct SimFileDev {
    disk: SimDisk,
    id: FileId,
}

impl BlockDev for SimFileDev {
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let d = &mut *self.disk.0.borrow_mut();
        let alive = !d.dead;
        let outcome = d.step();
        if !alive {
            return outcome;
        }
        // A write the process dies in the middle of may still reach the disk.
        let offset = offset as usize;
        let mut bytes = buf.to_vec();
        let growth = (offset + buf.len()).saturating_sub(d.files[&self.id].live.len());
        let mut full = false;
        if let Some(space) = &mut d.space {
            let short = growth.saturating_sub(*space);
            *space -= growth - short;
            full = short > 0;
            bytes.truncate(buf.len().saturating_sub(short));
        }
        d.change(self.id, Change::Write { offset, bytes });
        outcome?;
        if full {
            return Err(io::Error::from_raw_os_error(28)); // ENOSPC
        }
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        let d = &mut *self.disk.0.borrow_mut();
        d.step()?;
        if !d.sync_is_a_lie {
            let file = d.files.get_mut(&self.id).expect("open files exist");
            file.durable = file.live.clone();
            file.unsynced.clear();
        }
        Ok(())
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        let d = &mut *self.disk.0.borrow_mut();
        d.step()?;
        d.change(self.id, Change::Truncate(len as usize));
        Ok(())
    }

    fn len(&mut self) -> io::Result<u64> {
        Ok(self.disk.0.borrow().files[&self.id].live.len() as u64)
    }

    fn read_all(&mut self) -> io::Result<Vec<u8>> {
        Ok(self.disk.0.borrow().files[&self.id].live.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synced_data_survives_power_loss_and_unsynced_data_may_not() {
        for choice in 0..3 {
            let disk = SimDisk::new();
            let mut f = disk.open("f").unwrap();
            f.write_at(0, b"kept").unwrap();
            f.sync().unwrap();
            disk.sync().unwrap();
            f.write_at(4, b"maybe").unwrap();
            disk.lose_power(|n| if n == 3 { choice } else { n / 2 });
            let want: &[u8] = [&b"kept"[..], b"keptmay", b"keptmaybe"][choice as usize];
            assert_eq!(disk.read("f").unwrap(), want);
        }
    }

    #[test]
    fn a_new_file_needs_a_directory_sync_to_survive() {
        let disk = SimDisk::new();
        disk.write("a", b"x").unwrap();
        disk.sync().unwrap();
        disk.write("b", b"x").unwrap();
        disk.lose_power(|_| 0);
        assert_eq!(disk.list().unwrap(), ["a"]);
    }

    #[test]
    fn a_full_disk_takes_what_fits_and_a_killed_process_nothing_more() {
        let disk = SimDisk::new();
        let mut f = disk.open("f").unwrap();
        disk.fill_after(3);
        assert_eq!(f.write_at(0, b"12345").unwrap_err().raw_os_error(), Some(28));
        assert_eq!(f.read_all().unwrap(), b"123");
        f.write_at(0, b"abc").expect("overwriting needs no space");
        disk.free_space();

        disk.kill_after(1);
        f.write_at(3, b"4").unwrap();
        assert!(f.write_at(4, b"5").is_err());
        assert!(disk.is_dead());
        assert!(f.write_at(5, b"6").is_err());
        assert_eq!(f.read_all().unwrap(), b"abc45", "the write it died in went through");
    }
}
