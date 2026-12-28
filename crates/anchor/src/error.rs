use std::io;
use std::path::PathBuf;

use geekofio_audit::{AuditError, Head, HeadLineError};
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
    #[error(
        "{pending}, left by a dead run, could not be recovered, after heads of {}: {source}",
        counts(recovered)
    )]
    Leftover {
        pending: PathBuf,
        /// The heads stored from other leftovers before this one failed.
        recovered: Vec<Head>,
        source: Box<StorageError>,
    },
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
    /// The run failed with heads in the store that a dead run had not finished adding.
    #[error(
        "failed after storing a dead run's heads of {} entries: {source}",
        counts(recovered)
    )]
    AfterRecovery {
        recovered: Vec<Head>,
        source: Box<AnchorError>,
    },
}

fn counts(heads: &[Head]) -> String {
    let counts: Vec<String> = heads.iter().map(|head| head.count.to_string()).collect();
    format!("[{}]", counts.join(", "))
}
