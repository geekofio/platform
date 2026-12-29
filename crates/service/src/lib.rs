//! The gateway's decision pipeline. Every call an agent makes is decided, logged, and then
//! permitted, held for the steward or refused. Nothing is carried out here.
//!
//! The caller vouches for who the acting agent is. Code that carries an action out must take
//! a [`Permit`] by value, and only [`Gateway::call`] and [`Gateway::claim`] make one.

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

mod call;
mod error;
mod flag;
mod gateway;
mod logged;
mod outcome;
mod recheck;
mod request;

pub use call::{Call, MAX_AGENT_UID_CHARS, MAX_ID_BYTES, Tier};
pub use error::ServiceError;
pub use gateway::{Config, Gateway};
pub use outcome::{ApprovalRefusal, Outcome, Permit, Refusal};
