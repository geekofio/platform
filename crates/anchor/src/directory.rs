use std::ffi::OsStr;
use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use geekofio_audit::Head;

use crate::{AnchorStore, StorageError};

// An empty file, there to be locked.
const LOCK: &str = ".lock";
const PENDING: &str = ".pending-";

/// Heads as files in a directory, one each, named by count.
///
/// Mount storage that the database host cannot write, and give the directory to the heads
/// alone: apart from its own `.lock` and the `.pending-` files of dead runs, any other
/// file in it fails every run. The filesystem must have hard links. The calls block.
///
/// The lock is advisory and excludes other runs on the same host only.
///
/// A run that dies part way can leave a `.pending-` file. The next one to take the lock
/// stores the head in it, if it holds a whole one, and removes it.
#[derive(Debug, Clone)]
pub struct Directory {
    path: PathBuf,
}

impl Directory {
    /// The directory is never created. Make it a subdirectory of the mounted volume, so
    /// that it is missing, not empty, when the volume is not mounted.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Deals with what a run that died left behind. Nothing is lost: a whole head is stored
    /// under its name, which only adds to what the log is checked against. Returns the heads
    /// that had no name yet.
    fn recover(&self) -> Result<Vec<Head>, StorageError> {
        let mut recovered = Vec::new();
        for entry in fs::read_dir(&self.path).map_err(at(&self.path))? {
            let entry = entry.map_err(at(&self.path))?;
            let path = entry.path();
            if !(is_pending(&entry.file_name()) && entry.file_type().map_err(at(&path))?.is_file())
            {
                continue;
            }
            if let Err(source) = self.adopt(&path, &mut recovered) {
                return Err(StorageError::Leftover {
                    pending: path,
                    recovered,
                    source: Box::new(source),
                });
            }
        }
        sync(&self.path)?;
        Ok(recovered)
    }

    fn adopt(&self, pending: &Path, recovered: &mut Vec<Head>) -> Result<(), StorageError> {
        let bytes = fs::read(pending).map_err(at(pending))?;
        if let Some(head) = str::from_utf8(&bytes)
            .ok()
            .and_then(|line| Head::from_line(line).ok())
        {
            let path = self.path.join(name(head.count));
            // The dead run may not have synced what it wrote.
            if sync_then_place(pending, &path, &head.to_line(), sync)? {
                recovered.push(head);
            }
        }
        fs::remove_file(pending).map_err(at(pending))
    }

    /// A lock on another directory excludes no run on this one.
    fn holds(&self, lock: &DirectoryLock) -> Result<(), StorageError> {
        if lock.directory != self.path {
            return Err(StorageError::ForeignLock {
                locked: lock.directory.clone(),
                used: self.path.clone(),
            });
        }
        Ok(())
    }

    fn read(&self) -> Result<Vec<Head>, StorageError> {
        let mut heads = Vec::new();
        for entry in fs::read_dir(&self.path).map_err(at(&self.path))? {
            let entry = entry.map_err(at(&self.path))?;
            let path = entry.path();
            // A link could lead back to storage that the database host can write.
            if !entry.file_type().map_err(at(&path))?.is_file() {
                return Err(StorageError::NotAFile { path });
            }
            // Only while empty, so that a head renamed to this is not passed over.
            if entry.file_name() == LOCK && entry.metadata().map_err(at(&path))?.len() == 0 {
                continue;
            }
            let line = fs::read_to_string(&path).map_err(at(&path))?;
            let head = match Head::from_line(&line) {
                Ok(head) => head,
                Err(source) => return Err(StorageError::Content { path, source }),
            };
            if entry.file_name() != *name(head.count) {
                return Err(StorageError::Misnamed {
                    path,
                    count: head.count,
                });
            }
            heads.push(head);
        }
        // One name for each count, so no two heads here share one.
        heads.sort_unstable_by_key(|head| head.count);
        Ok(heads)
    }

    fn write(&self, head: &Head) -> Result<(), StorageError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let pending = self.path.join(format!(
            "{PENDING}{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let line = head.to_line();
        let mut file = File::create_new(&pending).map_err(at(&pending))?;
        let placed = file
            .write_all(line.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(at(&pending))
            .and_then(|()| place(&pending, &self.path.join(name(head.count)), &line));
        let removed = fs::remove_file(&pending).map_err(at(&pending));
        placed?;
        removed?;
        sync(&self.path)
    }
}

/// The hold one run has on a [`Directory`]. Closing the file releases it.
#[derive(Debug)]
pub struct DirectoryLock {
    _file: File,
    directory: PathBuf,
    recovered: Vec<Head>,
}

impl AnchorStore for Directory {
    type Lock = DirectoryLock;

    async fn lock(&self) -> Result<DirectoryLock, StorageError> {
        let path = self.path.join(LOCK);
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(at(&path))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(StorageError::Busy { path }),
            Err(TryLockError::Error(error)) => return Err(at(&path)(error)),
        }
        Ok(DirectoryLock {
            recovered: self.recover()?,
            directory: self.path.clone(),
            _file: file,
        })
    }

    fn recovered<'a>(&self, lock: &'a DirectoryLock) -> &'a [Head] {
        &lock.recovered
    }

    async fn list(&self, lock: &DirectoryLock) -> Result<Vec<Head>, StorageError> {
        self.holds(lock)?;
        self.read()
    }

    async fn add(&self, lock: &DirectoryLock, head: &Head) -> Result<(), StorageError> {
        self.holds(lock)?;
        self.write(head)
    }
}

/// The data is made durable before the name, so that no name is left on an empty file.
fn sync_then_place(
    pending: &Path,
    path: &Path,
    line: &str,
    sync: impl FnOnce(&Path) -> Result<(), StorageError>,
) -> Result<bool, StorageError> {
    sync(pending)?;
    place(pending, path, line)
}

/// Gives the written file its name, and says whether the name is new. A rename would replace
/// a file already there; a hard link refuses.
fn place(pending: &Path, path: &Path, line: &str) -> Result<bool, StorageError> {
    match fs::hard_link(pending, path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read(path).map_err(at(path))? != line.as_bytes() {
                return Err(StorageError::Conflict {
                    path: path.to_owned(),
                });
            }
            // Whoever wrote it may not have synced it yet.
            sync(path)?;
            Ok(false)
        }
        Err(error) => Err(at(path)(error)),
    }
}

/// Syncs a file, or a directory's entries.
fn sync(path: &Path) -> Result<(), StorageError> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(at(path))
}

/// Whether `name` is one that [`Directory`] writes under, `.pending-<digits>-<digits>`.
fn is_pending(name: &OsStr) -> bool {
    let number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    name.to_str()
        .and_then(|name| name.strip_prefix(PENDING))
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(process, sequence)| number(process) && number(sequence))
}

/// Zero-padded to the width of `u64::MAX`, so names sort by count.
fn name(count: u64) -> String {
    format!("{count:020}.head")
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> StorageError {
    let path = path.to_owned();
    move |source| StorageError::Io { path, source }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_that_cannot_be_synced_is_an_error() {
        let missing = std::env::temp_dir().join(format!("geekofio-anchor-sync-{}", process::id()));
        assert!(matches!(sync(&missing), Err(StorageError::Io { .. })));
        sync(&std::env::temp_dir()).unwrap();
    }

    #[test]
    fn a_link_that_fails_for_another_reason_is_an_error() {
        let path = std::env::temp_dir().join(format!("geekofio-anchor-place-{}", process::id()));
        let missing = path.with_extension("missing");
        fs::write(&path, "line").unwrap();
        let refused = place(&missing, &path, "line");
        fs::remove_file(&path).unwrap();
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_leftover_is_synced_before_it_is_named() {
        let pending = std::env::temp_dir().join(format!("geekofio-anchor-order-{}", process::id()));
        let path = pending.with_extension("head");
        fs::write(&pending, "line").unwrap();

        let refused = sync_then_place(&pending, &path, "line", |file| {
            Err(at(file)(io::Error::other("cannot sync")))
        });
        assert!(
            matches!(refused, Err(StorageError::Io { .. })),
            "{refused:?}"
        );
        assert!(!path.exists());

        let placed = sync_then_place(&pending, &path, "line", |file| {
            assert_eq!(file, pending);
            assert!(!path.exists());
            Ok(())
        });
        assert!(placed.unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"line");
        fs::remove_file(&pending).unwrap();
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn only_the_writers_own_names_are_pending() {
        for name in [".pending-1-0", ".pending-4294967295-18446744073709551615"] {
            assert!(is_pending(OsStr::new(name)), "{name}");
        }
        for name in [
            "pending-1-0",
            ".pending-",
            ".pending-notes",
            ".pending-x",
            ".pending-1",
            ".pending-1-",
            ".pending--1",
            ".pending-x-1",
            ".pending-1-x",
            ".pending-+1-0",
            ".pending-1-0-0",
            ".pending-1-0.bak",
        ] {
            assert!(!is_pending(OsStr::new(name)), "{name}");
        }
    }
}
