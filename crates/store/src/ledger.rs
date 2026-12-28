//! The ledger of simulated budgets, costs and pay, in integer cents.
//!
//! The database enforces the rules. Each transaction moves one amount between two accounts.

use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::postgres::PgArguments;
use sqlx::postgres::types::PgInterval;
use sqlx::query::Query;
use sqlx::{PgPool, Postgres};

use crate::durable;

/// Why a call failed. After `Database` a write may or may not have happened: read before a retry.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("the account does not hold enough")]
    WouldOverdraw,
    #[error("no such account")]
    UnknownAccount,
    #[error("the agent is not registered")]
    Unregistered,
    #[error("an amount must be at least one cent")]
    NotPositive,
    #[error("the time is outside the range the ledger can search")]
    Time,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
}

impl From<sqlx::Error> for LedgerError {
    fn from(error: sqlx::Error) -> Self {
        let constraint = error.as_database_error().and_then(|e| e.constraint());
        match constraint {
            Some("ledger_account_balance_not_negative") => Self::WouldOverdraw,
            // Through `open_account`, only a parent with no account breaks this.
            Some("ledger_account_follows_the_registry") => Self::UnknownAccount,
            _ => Self::Database(error),
        }
    }
}

/// An amount of at least one cent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cents(i64);

impl Cents {
    pub fn new(cents: i64) -> Result<Self, LedgerError> {
        if cents > 0 {
            Ok(Self(cents))
        } else {
            Err(LedgerError::NotPositive)
        }
    }

    pub fn get(self) -> i64 {
        self.0
    }
}

/// One account. An agent is named by its Cedar uid.
#[derive(Debug, Clone, Copy)]
pub enum Account<'a> {
    Funding,
    Agent(&'a str),
    Cost,
    SimulatedPay,
}

impl<'a> Account<'a> {
    fn key(self) -> (&'static str, Option<&'a str>) {
        match self {
            Self::Funding => ("funding", None),
            Self::Agent(uid) => ("agent", Some(uid)),
            Self::Cost => ("cost", None),
            Self::SimulatedPay => ("simulated_pay", None),
        }
    }
}

// Every function, operator and type is schema-qualified, so nothing planted on the search path
// stands in for one.
const OPEN: &str = "
    insert into geekofio.ledger_account (agent_uid, parent_id)
    select a.uid, l.id
      from geekofio.agent a
      left join geekofio.agent p on p.id operator(pg_catalog.=) a.parent_id
      left join geekofio.ledger_account l on l.agent_uid operator(pg_catalog.=) p.uid
     where a.uid operator(pg_catalog.=) $1
";

const RECORD: &str = "
    insert into geekofio.ledger_transaction
        (kind, from_account_id, to_account_id, amount_cents, memo)
    select $1, f.id, t.id, $6, $7
      from geekofio.ledger_account f, geekofio.ledger_account t
     where f.kind operator(pg_catalog.=) $2
       and ($3::pg_catalog.text is null or f.agent_uid operator(pg_catalog.=) $3)
       and t.kind operator(pg_catalog.=) $4
       and ($5::pg_catalog.text is null or t.agent_uid operator(pg_catalog.=) $5)
";

const BALANCE: &str = "
    select a.balance from geekofio.ledger_account a
     where a.kind operator(pg_catalog.=) $1
       and ($2::pg_catalog.text is null or a.agent_uid operator(pg_catalog.=) $2)
";

// A missing amount gives null rather than a smaller total, a missing time counts, and a total
// past `bigint` fails the cast.
const SPENT_SINCE: &str = "
    select case when pg_catalog.count(*) operator(pg_catalog.=) pg_catalog.count(t.amount_cents)
                then coalesce(pg_catalog.sum(t.amount_cents), 0)::pg_catalog.int8 end
      from geekofio.ledger_transaction t
     where t.kind operator(pg_catalog.=) 'cost'
       and (t.recorded_at operator(pg_catalog.>=)
               ('1970-01-01 00:00:00+00'::pg_catalog.timestamptz operator(pg_catalog.+) $1))
           is not false
";

/// Opens an empty budget account for a registered agent, under the account of its parent in
/// the registry. The parent's account is opened first.
pub async fn open_account(pool: &PgPool, agent: &str) -> Result<(), LedgerError> {
    let mut transaction = durable::begin(pool).await?;
    let done = sqlx::query(OPEN)
        .bind(agent)
        .execute(&mut *transaction)
        .await?;
    if done.rows_affected() != 1 {
        return Err(LedgerError::Unregistered);
    }
    transaction.commit().await?;
    Ok(())
}

/// Moves the steward's money to a root agent. The pool must hold the steward's role.
pub async fn fund(
    pool: &PgPool,
    agent: &str,
    amount: Cents,
    memo: &str,
) -> Result<(), LedgerError> {
    let to = Account::Agent(agent);
    record(pool, "fund", Account::Funding, to, amount, memo).await
}

/// Moves money from an agent to its own subordinate.
pub async fn delegate(
    pool: &PgPool,
    parent: &str,
    child: &str,
    amount: Cents,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(parent), Account::Agent(child));
    record(pool, "delegate", from, to, amount, memo).await
}

/// Returns money from an agent to its own parent.
pub async fn give_back(
    pool: &PgPool,
    child: &str,
    parent: &str,
    amount: Cents,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(child), Account::Agent(parent));
    record(pool, "return", from, to, amount, memo).await
}

/// Records model or cloud spend against an agent's budget.
pub async fn record_cost(
    pool: &PgPool,
    agent: &str,
    amount: Cents,
    memo: &str,
) -> Result<(), LedgerError> {
    let from = Account::Agent(agent);
    record(pool, "cost", from, Account::Cost, amount, memo).await
}

/// Records simulated pay out of an agent's budget. It is never revenue.
pub async fn record_simulated_pay(
    pool: &PgPool,
    agent: &str,
    amount: Cents,
    memo: &str,
) -> Result<(), LedgerError> {
    let from = Account::Agent(agent);
    record(
        pool,
        "simulated_pay",
        from,
        Account::SimulatedPay,
        amount,
        memo,
    )
    .await
}

/// What an account holds, in cents. The funding source is zero or negative.
pub async fn balance(pool: &PgPool, account: Account<'_>) -> Result<i64, LedgerError> {
    let (kind, uid) = account.key();
    sqlx::query_scalar(BALANCE)
        .bind(kind)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or(LedgerError::UnknownAccount)
}

/// Total cost in cents recorded at or after `since`, by the database's clock.
pub async fn spent_since(pool: &PgPool, since: SystemTime) -> Result<i64, LedgerError> {
    let since = since
        .duration_since(UNIX_EPOCH)
        .map_err(|_| LedgerError::Time)?;
    let since = PgInterval {
        months: 0,
        days: 0,
        microseconds: i64::try_from(since.as_micros()).map_err(|_| LedgerError::Time)?,
    };
    Ok(sqlx::query_scalar(SPENT_SINCE)
        .bind(since)
        .fetch_one(pool)
        .await?)
}

async fn record(
    pool: &PgPool,
    kind: &str,
    from: Account<'_>,
    to: Account<'_>,
    amount: Cents,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from_kind, from_uid) = from.key();
    let (to_kind, to_uid) = to.key();
    let query = sqlx::query(RECORD)
        .bind(kind)
        .bind(from_kind)
        .bind(from_uid)
        .bind(to_kind)
        .bind(to_uid)
        .bind(amount.get())
        .bind(memo);
    write(pool, query).await
}

/// Runs one insert durably. One that selected no account wrote nothing.
async fn write(pool: &PgPool, query: Query<'_, Postgres, PgArguments>) -> Result<(), LedgerError> {
    let mut transaction = durable::begin(pool).await?;
    if query.execute(&mut *transaction).await?.rows_affected() != 1 {
        return Err(LedgerError::UnknownAccount);
    }
    transaction.commit().await?;
    Ok(())
}
