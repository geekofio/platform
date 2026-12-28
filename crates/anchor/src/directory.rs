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
/// alone: apart from its own `.lock`, any other file in it fails every run. The filesystem
/// must have hard links. The calls block.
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
    /// under its name, which only adds to what the log is checked against.
    fn recover(&self) -> Result<(), StorageError> {
        for entry in fs::read_dir(&self.path).map_err(at(&self.path))? {
            let entry = entry.map_err(at(&self.path))?;
            let path = entry.path();
            let pending = entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(PENDING.as_bytes());
            if !(pending && entry.file_type().map_err(at(&path))?.is_file()) {
                continue;
            }
            let bytes = fs::read(&path).map_err(at(&path))?;
            if let Some(head) = str::from_utf8(&bytes)
                .ok()
                .and_then(|line| Head::from_line(line).ok())
            {
                place(&path, &self.path.join(name(head.count)), &head.to_line())?;
            }
            fs::remove_file(&path).map_err(at(&path))?;
        }
        sync_directory(&self.path)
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
        sync_directory(&self.path)
    }
}

/// The hold one run has on a [`Directory`]. Closing the file releases it.
#[derive(Debug)]
pub struct DirectoryLock {
    _file: File,
    directory: PathBuf,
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
        self.recover()?;
        Ok(DirectoryLock {
            directory: self.path.clone(),
            _file: file,
        })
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

/// Gives the written file its name. A rename would replace a file already there; a hard
/// link refuses.
fn place(pending: &Path, path: &Path, line: &str) -> Result<(), StorageError> {
    match fs::hard_link(pending, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read(path).map_err(at(path))? != line.as_bytes() {
                return Err(StorageError::Conflict {
                    path: path.to_owned(),
                });
            }
            // Whoever wrote it may not have synced it yet.
            File::open(path)
                .and_then(|file| file.sync_all())
                .map_err(at(path))
        }
        Err(error) => Err(at(path)(error)),
    }
}

fn sync_directory(path: &Path) -> Result<(), StorageError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(at(path))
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
        assert!(matches!(
            sync_directory(&missing),
            Err(StorageError::Io { .. })
        ));
        sync_directory(&std::env::temp_dir()).unwrap();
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
}
