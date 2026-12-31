//! Decides whether an agent may take an action. The crate does no I/O and reads no clock.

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

mod decision;
mod engine;
mod error;
mod json;
mod limits;
mod policy_files;
mod presence;
mod trusted;

pub use cedar_policy;
pub use decision::{Decision, DenyReason};
pub use engine::{ActionRequest, Engine};
pub use error::{EngineError, PolicySetName};
pub use json::context_from_json;
pub use limits::{MAX_CONTEXT_BYTES, MAX_CONTEXT_DEPTH, check_context};
pub use policy_files::PolicyFiles;
