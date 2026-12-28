use std::io;
use std::path::PathBuf;

use geekofio_audit::{AuditError, HeadLineError};
use geekofio_store::StoreError;

/// Why the anchored heads could not be read or added to.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("{path} cannot be read or written: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("another run holds {path}")]
    Busy { path: PathBuf },
    #[error("{path} is not a regular file")]
    NotAFile { path: PathBuf },
    #[error("{path}: {source}")]
    Content {
        path: PathBuf,
        source: HeadLineError,
    },
    #[error("{path} holds the head of {count} entries, which belongs under another name")]
    Misnamed { path: PathBuf, count: u64 },
    #[error("{path} already holds something else")]
    Conflict { path: PathBuf },
    #[error("a lock on {locked} was used on {used}")]
    ForeignLock { locked: PathBuf, used: PathBuf },
}

/// Why nothing was anchored.
#[derive(Debug, thiserror::Error)]
pub enum AnchorError {
    #[error("no head is stored, and this was not declared the first run")]
    NoAnchors,
    #[error("this was declared the first run, and heads are already stored")]
    AlreadyAnchored,
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Audit(#[from] AuditError),
}
