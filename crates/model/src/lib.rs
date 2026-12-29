//! Makes one model call to the Claude API with a federated token, and prices the reply.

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

mod account;
mod client;
mod config;
mod cost;
mod error;
mod gate;
mod identity;
mod reply;
mod request;
mod sts;
mod transport;

pub use account::{Abandoned, Recorded, Unrecorded, charge};
pub use anthropic;
pub use client::Client;
pub use config::{Config, ConfigError, LongPrompt, Model, Prices, ServiceTier};
pub use cost::{Cost, EstimateReason, Usage};
pub use error::{ModelError, Refused};
pub use identity::{IdentityError, IdentitySource, IdentityToken};
pub use reply::{Reply, StopReason};
pub use request::{Effort, Message, ReportedOutput, Request, Tool, UserBlock};
pub use sts::StsIdentity;
