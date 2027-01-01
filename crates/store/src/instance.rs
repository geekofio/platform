//! Whether this store is a test instance's, which is fixed when the store is created.

use sqlx::PgPool;

use crate::{StoreError, durable};

const READ: &str = "select exists (select from geekofio.test_instance)";
const MARK: &str = "insert into geekofio.test_instance default values";

/// Whether the store carries the mark. The pool must hold the gateway's or the steward's role.
pub async fn is_test(pool: &PgPool) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(READ).fetch_one(pool).await?)
}

/// Marks a new store, for good. The pool must be the schema owner's, and the database refuses
/// one that holds anything.
pub async fn mark(pool: &PgPool) -> Result<(), StoreError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    sqlx::query(MARK).execute(&mut *transaction).await?;
    transaction.commit().await?;
    Ok(())
}
