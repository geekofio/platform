//! The audit log's entries and their tamper check. The crate does no I/O and reads no clock.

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

mod context;
mod encode;
mod entry;
mod error;
mod line;
mod outcome;
mod verify;

pub use context::{ContextValue, record_context};
pub use encode::encode_request;
pub use entry::Entry;
pub use error::AuditError;
pub use line::HeadLineError;
pub use outcome::{Outcome, ReasonCode};
pub use verify::{Anchor, Head, Verifier, verify, verify_from, verify_from_all};
