use sqlx::{PgConnection, PgPool, Postgres, Transaction};

// With `synchronous_commit` off, a crash can lose a write that was reported as made. Any other
// setting stays, since `remote_apply` waits for more than `on` does.
const DURABLE: &str = "
    select pg_catalog.set_config('synchronous_commit', 'on', true)
     where pg_catalog.current_setting('synchronous_commit') operator(pg_catalog.=) 'off'
";

const SESSION: &str = "
    select pg_catalog.set_config('synchronous_commit', 'on', false)
     where pg_catalog.current_setting('synchronous_commit') operator(pg_catalog.=) 'off'
";

/// A transaction whose commit returns only once it is on disk.
pub(crate) async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query(DURABLE).execute(&mut *transaction).await?;
    Ok(transaction)
}

/// Makes every later commit on this connection wait for the disk.
pub(crate) async fn session(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(SESSION).execute(connection).await?;
    Ok(())
}
