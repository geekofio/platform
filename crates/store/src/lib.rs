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

mod error;
pub mod lease;

pub use error::StoreError;

use sqlx::PgPool;

/// Creates the roles, tables and grants. Run it as the database's owner, with the right
/// to create roles.
pub async fn migrate(pool: &PgPool) -> Result<(), StoreError> {
    sqlx::migrate!().run(pool).await?;
    Ok(())
}
