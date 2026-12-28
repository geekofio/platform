use sqlx::{PgConnection, PgPool, Postgres, Transaction};

// Under a stricter level the snapshot would be taken here, a round trip before the write, and a
// concurrent ledger write would fail to serialize. The ledger's row locks hold at this level.
const BEGIN: &str = "begin isolation level read committed";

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

/// Makes every later commit on this connection wait for the disk.
pub(crate) async fn session(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(durable!("false")).execute(connection).await?;
    Ok(())
}
