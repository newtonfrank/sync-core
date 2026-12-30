//! The directory a store lives in, abstracted so the simulator can supply one
//! that loses power.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::writer::{BlockDev, FileDev};

/// A flat directory of files. As on a real filesystem, creating or removing
/// a file is not durable until [`Dir::sync`], even if the file itself has
/// been synced.
pub trait Dir {
    type Dev: BlockDev;

    /// Names of the files present, in any order.
    fn list(&self) -> io::Result<Vec<String>>;
    /// Opens a file, creating it if absent.
    fn open(&self, name: &str) -> io::Result<Self::Dev>;
    fn remove(&self, name: &str) -> io::Result<()>;
    /// Makes creations and removals durable.
    fn sync(&self) -> io::Result<()>;

    /// Reads a whole file that is known to exist.
    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.open(name)?.read_all()
    }

    /// Creates `name` with these contents, durable but for [`Dir::sync`].
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut dev = self.open(name)?;
        dev.truncate(0)?;
        dev.write_at(0, bytes)?;
        dev.sync()
    }
}

/// A real directory. One process at a time: nothing here locks it.
#[derive(Debug, Clone)]
pub struct FsDir {
    path: PathBuf,
}

impl FsDir {
    /// Opens the directory at `path`, creating it if absent.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        create_durably(path.as_ref())?;
        Ok(FsDir { path: path.as_ref().to_owned() })
    }
}

/// Like [`fs::create_dir_all`], but a directory that exists afterwards still
/// does after a power loss: a new one is only as durable as its entry in its
/// parent.
fn create_durably(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.is_dir() {
        return Ok(());
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    create_durably(parent)?;
    fs::create_dir(path)?;
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    File::open(parent).and_then(|dir| dir.sync_all()).inspect_err(|_| {
        // Otherwise the next attempt would find it and take it for durable.
        let _ = fs::remove_dir(path);
    })
}

impl Dir for FsDir {
    type Dev = FileDev;

    fn list(&self) -> io::Result<Vec<String>> {
        fs::read_dir(&self.path)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    }
    fn open(&self, name: &str) -> io::Result<FileDev> {
        FileDev::open(self.path.join(name))
    }
    fn remove(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.path.join(name))
    }
    fn sync(&self) -> io::Result<()> {
        File::open(&self.path)?.sync_all()
    }
}

/// File name for generation `n`: zero-padded, so listings sort by age.
pub(crate) fn file_name(n: u64, extension: &str) -> String {
    format!("{n:020}.{extension}")
}

/// The generations present with this extension, ascending. Names this crate
/// did not write are ignored (macOS, for one, leaves `._<name>` companions on
/// volumes without native extended attributes).
pub(crate) fn generations(dir: &impl Dir, extension: &str) -> io::Result<Vec<u64>> {
    let mut found: Vec<u64> = dir
        .list()?
        .iter()
        .filter_map(|name| {
            let n = name.strip_suffix(extension)?.strip_suffix('.')?.parse().ok()?;
            (file_name(n, extension) == *name).then_some(n)
        })
        .collect();
    found.sort_unstable();
    Ok(found)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A real directory, removed on drop.
    pub(crate) struct TempDir(pub FsDir);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("log-store-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            TempDir(FsDir::open(path).unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.path);
        }
    }

    #[test]
    fn missing_parents_are_created() {
        let dir = TempDir::new("parents");
        let nested = dir.0.path.join("a/b/c");
        for _ in 0..2 {
            FsDir::open(&nested).unwrap().write("x", b"y").unwrap();
        }
        assert_eq!(fs::read(nested.join("x")).unwrap(), b"y");
        assert!(FsDir::open(nested.join("x")).is_err(), "a file is in the way");
    }

    #[test]
    fn unrelated_files_are_ignored() {
        let dir = TempDir::new("listing");
        for name in [&file_name(2, "seg"), &file_name(1, "seg"), &file_name(1, "snap"), "._00000000000000000003.seg", "4.seg", "notes.txt"] {
            dir.0.write(name, b"").unwrap();
        }
        assert_eq!(generations(&dir.0, "seg").unwrap(), [1, 2]);
    }
}
