//! The gateway's state in PostgreSQL.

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

pub mod action;
pub mod agents;
pub mod approval;
pub mod audit;
pub mod charter;
mod context;
mod durable;
mod error;
pub mod gate;
pub mod instance;
pub mod kinds;
pub mod lease;
pub mod ledger;
mod migration;
pub mod pilot;
pub mod reservation;
pub mod schema;
pub mod stop;
pub mod text;
mod time;

pub use durable::{Transaction, transaction};
pub use error::StoreError;
pub use migration::migrate;
