//! Each agent's monthly allowance. The database makes each month's balances from them.

use sqlx::{PgConnection, PgPool};

use super::{LedgerError, Micros, one_row, run};
use crate::{Transaction, durable};

const DUE: &str = "
    select s.redo or s.rolled operator(pg_catalog.<)
           pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC')
      from geekofio.spending_total s
";

const ROLL: &str = "
    select geekofio.month_roll()
";

const LATEST: &str = "
    select w.monthly_micros
      from geekofio.agent_allowance w
      join geekofio.agent a on a.id operator(pg_catalog.=) w.agent_id
     where a.uid operator(pg_catalog.=) $1
     order by w.id desc
     limit 1
";

const SET: &str = "
    insert into geekofio.agent_allowance (agent_id, monthly_micros)
    select a.id, $2 from geekofio.agent a where a.uid operator(pg_catalog.=) $1
";

const RAISE: &str = "
    insert into geekofio.agent_allowance (agent_id, monthly_micros)
    select a.id,
           coalesce((select w.monthly_micros from geekofio.agent_allowance w
                      where w.agent_id operator(pg_catalog.=) a.id
                      order by w.id desc
                      limit 1), 0) operator(pg_catalog.+) $2
      from geekofio.agent a where a.uid operator(pg_catalog.=) $1
    returning monthly_micros
";

/// Makes the month's balances from the allowances, if nothing has yet this month. A balance read
/// before this can still be last month's.
pub async fn roll_month(pool: &PgPool) -> Result<(), LedgerError> {
    // Read first, so that a month already made takes no lock. No row is an error.
    if !sqlx::query_scalar::<_, bool>(DUE).fetch_one(pool).await? {
        return Ok(());
    }
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    sqlx::query(ROLL).execute(&mut *transaction).await?;
    transaction.commit().await?;
    Ok(())
}

/// The agent's monthly allowance in millionths of a US dollar, which is zero if it has none.
pub async fn allowance(pool: &PgPool, agent: &str) -> Result<i64, LedgerError> {
    let latest = sqlx::query_scalar(LATEST)
        .bind(agent)
        .fetch_optional(pool)
        .await?;
    Ok(latest.unwrap_or(0))
}

/// Sets a top-level agent's monthly allowance and makes this month's balances again. Zero
/// withdraws it. A raise that does not fit the cap is refused. The pool must hold the steward's
/// role.
pub async fn set_allowance(pool: &PgPool, agent: &str, micros: i64) -> Result<(), LedgerError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let insert = sqlx::query(SET).bind(agent).bind(micros);
    one_row(&run(&mut transaction, insert).await?)?;
    transaction.commit().await?;
    Ok(())
}

/// Adds to a subordinate's monthly allowance and returns what it then is. It moves no money, so
/// call it after the [`super::delegate_in`] that does, whose locks keep a second addition
/// waiting until this one commits.
pub async fn raise_allowance_in(
    transaction: &mut Transaction,
    agent: &str,
    by: Micros,
) -> Result<i64, LedgerError> {
    let doubted = transaction.doubt();
    let total = raise(transaction, agent, by).await;
    transaction.settle(doubted, total.is_ok());
    total
}

async fn raise(
    transaction: &mut PgConnection,
    agent: &str,
    by: Micros,
) -> Result<i64, LedgerError> {
    let total: Option<i64> = sqlx::query_scalar(RAISE)
        .bind(agent)
        .bind(by.get())
        .fetch_optional(&mut *transaction)
        .await?;
    total.ok_or(LedgerError::UnknownAccount)
}
