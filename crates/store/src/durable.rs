//! How the store opens every transaction.

use std::mem;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

use sqlx::pool::PoolConnection;
use sqlx::{PgConnection, PgPool, Postgres};

use crate::StoreError;

// Under a stricter level the snapshot would be taken here, a round trip before the write, and a
// concurrent ledger write would fail to serialize. The ledger's row locks hold at this level.
const BEGIN: &str = "begin isolation level read committed";

// One state of the database for every statement, and nothing can be written in it.
const BEGIN_SNAPSHOT: &str = "begin isolation level repeatable read read only";

const BOUNDS: &str = "
    select pg_catalog.set_config('lock_timeout', $1, true),
           pg_catalog.set_config('idle_in_transaction_session_timeout', $2, true)
";
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// How long a bounded write waits for a lock, unless it has a reason to wait longer.
pub(crate) const PATIENCE: Duration = Duration::from_secs(5);

// Shorter than `PATIENCE`, so that a write kept waiting by an abandoned one gets through.
const IDLE: Duration = Duration::from_secs(3);

// Below `on`, a crash or a failover can lose a write that was reported as made. `remote_apply`
// stays, since it waits for more than `on` does. The value is set even when it does not
// change, so that a configuration reload cannot change it before the commit.
macro_rules! durable {
    ($local:literal) => {
        concat!(
            "select pg_catalog.set_config('synchronous_commit',
                case when pg_catalog.current_setting('synchronous_commit')
                          operator(pg_catalog.=) 'remote_apply'
                     then 'remote_apply' else 'on' end, ",
            $local,
            ")"
        )
    };
}

// Every writer of the log waits while one of these holds its lock. What one holds is a handful of
// statements, so this is room for one full wait of `PATIENCE`, to end in `Busy`, and as long again.
const WHOLE: Duration = Duration::from_secs(10);

const WHOLE_BOUND: &str = "select pg_catalog.set_config('transaction_timeout', $1, true)";

/// Several writes that commit together or not at all, made by the store's `*_in` functions and
/// by any statement run on the connection it derefs to.
///
/// [`transaction`] begins it at read committed, set to commit durably, to wait five seconds at
/// most for a lock, and to be ended by the server after three seconds idle or ten in all. The
/// `*_in` functions keep those settings. A caller's own statement on the connection can change
/// them, or send its own `commit` or `rollback`, and nothing here guards against that.
///
/// Every wait for a lock is made with other locks held, so write in this order: the approval
/// being claimed, then the agent registry, then the ledger's costs and simulated pay, then its
/// other money, then the audit log. A retirement is a registry write that also moves money, and holds the
/// accounts it moves it through, so a transaction that retires records no cost. The first ledger `*_in` call given an action also takes that action's lock,
/// ahead of the movement's row locks, and holds it to the end of the transaction. A
/// transaction uses one action.
pub struct Transaction {
    inner: sqlx::Transaction<'static, Postgres>,
    spoiled: bool,
}

/// Begins a [`Transaction`].
pub async fn transaction(pool: &PgPool) -> Result<Transaction, StoreError> {
    let mut transaction = patient(pool, PATIENCE).await?;
    sqlx::query(WHOLE_BOUND)
        .bind(format!("{}ms", WHOLE.as_millis()))
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

/// A [`Transaction`] that waits `patience` for a lock and has no bound on the whole.
pub(crate) async fn patient(pool: &PgPool, patience: Duration) -> Result<Transaction, StoreError> {
    Ok(Transaction {
        inner: begin_bounded(pool, patience).await?,
        spoiled: false,
    })
}

impl Transaction {
    /// Commits, unless a write made by an `*_in` function failed, was refused or was abandoned
    /// part way, or a statement has left the transaction failed. An error means nothing may be
    /// acted on. A connection lost during the commit can leave the writes made all the same.
    pub async fn commit(mut self) -> Result<(), StoreError> {
        if self.spoiled {
            return Err(StoreError::Spoiled);
        }
        // PostgreSQL answers `commit` in a failed transaction by rolling back, with no error.
        sqlx::query("select 1").execute(&mut *self.inner).await?;
        self.inner.commit().await?;
        Ok(())
    }

    pub async fn rollback(self) -> Result<(), StoreError> {
        self.inner.rollback().await?;
        Ok(())
    }

    /// Spoils the transaction until [`Transaction::settle`] hears that a write succeeded, so
    /// that one dropped part way leaves it spoiled. Returns whether it already was.
    pub(crate) fn doubt(&mut self) -> bool {
        mem::replace(&mut self.spoiled, true)
    }

    pub(crate) fn settle(&mut self, doubted: bool, succeeded: bool) {
        if succeeded {
            self.spoiled = doubted;
        }
    }
}

impl Deref for Transaction {
    type Target = PgConnection;

    fn deref(&self) -> &PgConnection {
        &self.inner
    }
}

impl DerefMut for Transaction {
    fn deref_mut(&mut self) -> &mut PgConnection {
        &mut self.inner
    }
}

/// Where reads that must follow one another on one connection take theirs: a pool, or one
/// already held.
pub enum Source<'a> {
    Pool(&'a PgPool),
    Held(&'a mut PgConnection),
}

impl<'a> From<&'a PgPool> for Source<'a> {
    fn from(pool: &'a PgPool) -> Self {
        Self::Pool(pool)
    }
}

impl<'a> From<&'a mut PgConnection> for Source<'a> {
    fn from(connection: &'a mut PgConnection) -> Self {
        Self::Held(connection)
    }
}

pub(crate) enum Reader<'a> {
    Pooled(PoolConnection<Postgres>),
    Held(&'a mut PgConnection),
}

impl Deref for Reader<'_> {
    type Target = PgConnection;

    fn deref(&self) -> &PgConnection {
        match self {
            Self::Pooled(connection) => connection,
            Self::Held(connection) => connection,
        }
    }
}

impl DerefMut for Reader<'_> {
    fn deref_mut(&mut self) -> &mut PgConnection {
        match self {
            Self::Pooled(connection) => connection,
            Self::Held(connection) => connection,
        }
    }
}

pub(crate) async fn reader(from: Source<'_>) -> Result<Reader<'_>, sqlx::Error> {
    Ok(match from {
        Source::Pool(pool) => Reader::Pooled(pool.acquire().await?),
        Source::Held(connection) => Reader::Held(connection),
    })
}

/// A transaction whose commit returns only once it is on disk.
pub(crate) async fn begin(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'static, Postgres>, sqlx::Error> {
    let mut transaction = pool.begin_with(BEGIN).await?;
    sqlx::query(durable!("true"))
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

/// [`begin`], where no single wait for a lock lasts longer than `patience`, and the server ends
/// a session that leaves the transaction idle.
pub(crate) async fn begin_bounded(
    pool: &PgPool,
    patience: Duration,
) -> Result<sqlx::Transaction<'static, Postgres>, sqlx::Error> {
    let mut transaction = begin(pool).await?;
    sqlx::query(BOUNDS)
        .bind(format!("{}ms", patience.as_millis()))
        .bind(format!("{}ms", IDLE.as_millis()))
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
pub(crate) async fn snapshot(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'static, Postgres>, sqlx::Error> {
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
    async fn an_abandoned_bounded_write_is_dropped(pool: PgPool) {
        let mut transaction = begin_bounded(&pool, PATIENCE).await.unwrap();

        let bounds: (String, String) = sqlx::query_as(
            "select pg_catalog.current_setting('lock_timeout'),
                    pg_catalog.current_setting('idle_in_transaction_session_timeout')",
        )
        .fetch_one(&mut *transaction)
        .await
        .unwrap();

        assert_eq!(bounds, ("5s".to_owned(), "3s".to_owned()));
    }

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
