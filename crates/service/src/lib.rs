//! The gateway's decision pipeline. Every call an agent makes is decided and logged, and
//! refused unless the charter recorded as in force has the gateway's own policy files.
//! [`Gateway::act`] then carries it out, holds it for the steward or refuses it, under the
//! caller's key. It carries out the three subordinate actions.
//!
//! The caller vouches for who the acting agent is. [`Gateway::call`] and [`Gateway::claim`]
//! permit and carry nothing out. Code of theirs that does must get the call from
//! [`Permit::redeem`], and only they make a [`Permit`].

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

mod act;
mod admission;
mod call;
mod charter;
mod effect;
mod ending;
mod error;
mod flag;
mod gateway;
mod kind;
mod logged;
mod outcome;
mod recheck;
mod request;

/// Another session writing the agent registry turns funding away at once.
const BUSY_PAUSES: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(50),
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(200),
];

pub use act::Acted;
pub use admission::{MAX_CALLS_PER_AGENT, MIN_KEY_CONNECTIONS, TooFewKeyConnections};
pub use call::{Call, MAX_AGENT_UID_CHARS, MAX_ID_BYTES, Tier};
pub use charter::ConstructionError;
pub use effect::EffectError;
pub use error::ServiceError;
pub use gateway::{Config, Gateway};
pub use geekofio_store::action::Key;
pub use geekofio_store::kinds::Kind;
pub use outcome::{ApprovalRefusal, Outcome, Permit, RedeemRefusal, Refusal};
