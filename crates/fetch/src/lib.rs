//! Reads public pages over HTTPS from an allowlist of hosts, and refuses everything else.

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

// Checks `debug_assertions`, not the profile: a debug build with the feature carries the hooks,
// and release-mode tests of this crate are unsupported.
#[cfg(all(feature = "insecure-test-hooks", not(debug_assertions)))]
compile_error!("insecure-test-hooks must not be built into a release");

mod address;
mod body;
mod cache;
mod config;
mod error;
mod fetcher;
#[cfg(feature = "insecure-test-hooks")]
mod hooks;
mod politeness;
mod robots;
mod target;
mod transport;

pub use address::{AddressPolicy, Range};
pub use config::{
    Config, MAX_BACKOFF, MAX_REDIRECTS, MAX_ROBOTS_BYTES, MAX_URL_BYTES, ROBOTS_TTL, USER_AGENT,
};
pub use error::{ConfigError, FetchError};
pub use fetcher::{Fetcher, Page};
#[cfg(feature = "insecure-test-hooks")]
pub use hooks::{Lookup, Reroute, TestHooks};
pub use transport::roots;

/// Whether this build lets tests replace the resolver, the address policy and the dialling.
pub const TEST_HOOKS: bool = cfg!(feature = "insecure-test-hooks");
