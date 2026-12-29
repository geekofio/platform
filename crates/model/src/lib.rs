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

// A debug build with the feature carries the hooks, so release-mode tests are unsupported.
#[cfg(all(feature = "insecure-test-hooks", not(debug_assertions)))]
compile_error!("insecure-test-hooks must not be built into a release");

mod config;
mod cost;
mod transport;

pub use config::{Config, ConfigError, LongPrompt, Model, Prices, ServiceTier};
pub use cost::{Cost, EstimateReason, Usage};
