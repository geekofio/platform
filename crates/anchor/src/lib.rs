//! Keeps the audit log's head where the database cannot reach it, and checks the log
//! against every head kept so far.
//!
//! The database's owner can rewrite the log so that it verifies against its own head. Only
//! a head stored elsewhere shows it, so an [`AnchorStore`] must be out of reach of the
//! database host and of whoever writes the log.
//!
//! [`anchor_once`] only reads the database. Connect it as `geekofio_steward`, which can
//! select from the audit table and cannot write to it.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing
    )
)]

mod directory;
mod error;
mod job;
mod storage;

pub use directory::Directory;
pub use error::{AnchorError, StorageError};
pub use job::{Mode, Outcome, anchor_once};
pub use storage::AnchorStore;
