//! How the store opens every transaction.

use std::time::Duration;

use sqlx::{PgConnection, PgPool, Postgres, Transaction};

// Under a stricter level the snapshot would be taken here, a round trip before the write, and a
// concurrent ledger write would fail to serialize. The ledger's row locks hold at this level.
const BEGIN: &str = "begin isolation level read committed";

// One state of the database for every statement, and nothing can be written in it.
const BEGIN_SNAPSHOT: &str = "begin isolation level repeatable read read only";

const LOCK_TIMEOUT: &str = "select pg_catalog.set_config('lock_timeout', $1, true)";
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// How long a bounded write waits for a lock, unless it has a reason to wait longer.
pub(crate) const PATIENCE: Duration = Duration::from_secs(5);

// With `synchronous_commit` off, a crash can lose a write that was reported as made. Any other
// value stays, since `remote_apply` waits for more than `on` does. It is set even when nothing
// changes, so that a configuration reload cannot change it before the commit.
macro_rules! durable {
    ($local:literal) => {
        concat!(
            "select pg_catalog.set_config('synchronous_commit',
                case when pg_catalog.current_setting('synchronous_commit')
                          operator(pg_catalog.=) 'off'
                     then 'on' else pg_catalog.current_setting('synchronous_commit') end, ",
            $local,
            ")"
        )
    };
}

/// A transaction whose commit returns only once it is on disk.
pub(crate) async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut transaction = pool.begin_with(BEGIN).await?;
    sqlx::query(durable!("true"))
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

/// [`begin`], where no statement waits longer than `patience` for a lock.
pub(crate) async fn begin_bounded(
    pool: &PgPool,
    patience: Duration,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut transaction = begin(pool).await?;
    sqlx::query(LOCK_TIMEOUT)
        .bind(format!("{}ms", patience.as_millis()))
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

/// Whether a wait for a lock ran out.
pub(crate) fn timed_out(error: &sqlx::Error) -> bool {
    let code = error.as_database_error().and_then(|e| e.code());
    code.as_deref() == Some(LOCK_NOT_AVAILABLE)
}

/// A read-only transaction that sees one state of the database throughout.
pub(crate) async fn snapshot(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    pool.begin_with(BEGIN_SNAPSHOT).await
}

/// Makes every later commit on this connection wait for the disk.
pub(crate) async fn session(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(durable!("false")).execute(connection).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrations = false)]
    async fn a_snapshot_cannot_write(pool: PgPool) {
        let mut transaction = snapshot(&pool).await.unwrap();

        let error = sqlx::query("create table public.written ()")
            .execute(&mut *transaction)
            .await
            .unwrap_err();

        let code = error.as_database_error().and_then(|e| e.code());
        // read_only_sql_transaction
        assert_eq!(code.as_deref(), Some("25006"), "{error}");
    }
}
