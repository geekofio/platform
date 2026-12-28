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

pub mod approval;
pub mod audit;
mod context;
mod durable;
mod error;
pub mod lease;
pub mod ledger;
mod time;

pub use error::StoreError;

use sqlx::PgPool;

/// Creates the roles, tables and grants. Run it as the database's owner, with the right
/// to create roles.
pub async fn migrate(pool: &PgPool) -> Result<(), StoreError> {
    let mut migrator = sqlx::migrate!();
    // Unqualified, the table follows the search path, which can change once `geekofio` exists.
    migrator.dangerous_set_table_name("public._sqlx_migrations");
    migrator.run(pool).await?;
    Ok(())
}
