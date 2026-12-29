//! The ledger of simulated budgets, costs and pay, in integer millionths of a US
//! dollar.
//!
//! The database enforces the rules. Each transaction moves one amount between two accounts.

use std::time::SystemTime;

use sqlx::postgres::PgArguments;
use sqlx::query::Query;
use sqlx::{PgPool, Postgres, Transaction};

use crate::{durable, time};

/// Why a call failed. After `Database` a write may or may not have happened: read before a retry.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("the account does not hold enough")]
    WouldOverdraw,
    #[error("no such account")]
    UnknownAccount,
    #[error("the receiving agent or one above it is retired, expired or not yet activated")]
    Inactive,
    #[error("an amount must be at least one millionth of a dollar")]
    NotPositive,
    #[error("the cost would exceed the month's spending cap")]
    CapExceeded,
    #[error("no spending cap is set")]
    NoCap,
    #[error("the month being spent does not fit the database's clock")]
    Time,
    #[error("another transaction held the ledger or the agent registry for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
}

impl From<sqlx::Error> for LedgerError {
    fn from(error: sqlx::Error) -> Self {
        if durable::timed_out(&error) {
            return Self::Busy;
        }
        match error.as_database_error().and_then(|e| e.constraint()) {
            Some("ledger_account_balance_not_negative") => Self::WouldOverdraw,
            Some("ledger_receiver_may_act") => Self::Inactive,
            Some("spending_cap_not_exceeded") => Self::CapExceeded,
            Some("spending_cap_set") => Self::NoCap,
            Some("spending_month_not_past") => Self::Time,
            _ => Self::Database(error),
        }
    }
}

/// An amount of at least one millionth of a US dollar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Micros(i64);

impl Micros {
    pub fn new(micros: i64) -> Result<Self, LedgerError> {
        if micros > 0 {
            Ok(Self(micros))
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
const RECORD: &str = "
    insert into geekofio.ledger_transaction
        (kind, from_account_id, to_account_id, amount_micros, memo)
    select $1, f.id, t.id, $6, $7
      from geekofio.ledger_account f, geekofio.ledger_account t
     where f.kind operator(pg_catalog.=) $2
       and ($3::pg_catalog.text is null or f.agent_uid operator(pg_catalog.=) $3)
       and t.kind operator(pg_catalog.=) $4
       and ($5::pg_catalog.text is null or t.agent_uid operator(pg_catalog.=) $5)
";

const BALANCE: &str = "
    select a.balance_micros from geekofio.ledger_account a
     where a.kind operator(pg_catalog.=) $1
       and ($2::pg_catalog.text is null or a.agent_uid operator(pg_catalog.=) $2)
";

const SET_CAP: &str = "
    insert into geekofio.spending_cap (micros) values ($1)
";

// The total is null, not zero, when the stored month is ahead of the clock.
const SPENDING: &str = "
    select s.cap_micros,
           (pg_catalog.extract('epoch', m.start) operator(pg_catalog.*) 1000000)::pg_catalog.int8,
           case when s.month operator(pg_catalog.<) m.start then 0::pg_catalog.int8
                when s.month operator(pg_catalog.=) m.start then s.total_micros end
      from geekofio.spending_total s,
           (select pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC') as start) m
";

/// The cap and what has been spent against it in one calendar month, UTC, in millionths
/// of a US dollar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spending {
    pub cap_micros: i64,
    pub spent_micros: i64,
    /// The first instant of the month, by the database's clock.
    pub month: SystemTime,
}

/// Moves the steward's money to a root agent that may act. The pool must hold the steward's
/// role.
pub async fn fund(
    pool: &PgPool,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let to = Account::Agent(agent);
    let query = transfer("fund", Account::Funding, to, amount, memo);
    write_or_give_up(pool, query).await
}

/// Moves money from an agent to its own subordinate, which must be able to act.
pub async fn delegate(
    pool: &PgPool,
    parent: &str,
    child: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(parent), Account::Agent(child));
    write_or_give_up(pool, transfer("delegate", from, to, amount, memo)).await
}

/// Returns money from an agent to its own parent, whatever state either is in.
pub async fn give_back(
    pool: &PgPool,
    child: &str,
    parent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(child), Account::Agent(parent));
    record(pool, "return", from, to, amount, memo).await
}

/// Records model or cloud spend against an agent's budget, within the month's cap.
pub async fn record_cost(
    pool: &PgPool,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let from = Account::Agent(agent);
    let query = transfer("cost", from, Account::Cost, amount, memo);
    write_or_give_up(pool, query).await
}

/// Records simulated pay out of an agent's budget. It is never revenue.
pub async fn record_simulated_pay(
    pool: &PgPool,
    agent: &str,
    amount: Micros,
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

/// What an account holds, in millionths of a US dollar. The funding source is zero or negative.
pub async fn balance(pool: &PgPool, account: Account<'_>) -> Result<i64, LedgerError> {
    let (kind, uid) = account.key();
    sqlx::query_scalar(BALANCE)
        .bind(kind)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or(LedgerError::UnknownAccount)
}

/// Caps each month's cost from now on. The pool must hold the steward's role.
pub async fn set_cap(pool: &PgPool, cap: Micros) -> Result<(), LedgerError> {
    write_or_give_up(pool, sqlx::query(SET_CAP).bind(cap.get())).await
}

/// The cap in force and the current month's cost. It is an error if no cap is set.
pub async fn spending(pool: &PgPool) -> Result<Spending, LedgerError> {
    let row: Option<(Option<i64>, i64, Option<i64>)> =
        sqlx::query_as(SPENDING).fetch_optional(pool).await?;
    let (cap, month, spent) = row.ok_or(LedgerError::NoCap)?;
    Ok(Spending {
        cap_micros: cap.ok_or(LedgerError::NoCap)?,
        spent_micros: spent.ok_or(LedgerError::Time)?,
        month: time::from_micros(month).ok_or(LedgerError::Time)?,
    })
}

async fn record(
    pool: &PgPool,
    kind: &str,
    from: Account<'_>,
    to: Account<'_>,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    write(pool, transfer(kind, from, to, amount, memo)).await
}

fn transfer<'a>(
    kind: &'a str,
    from: Account<'a>,
    to: Account<'a>,
    amount: Micros,
    memo: &'a str,
) -> Query<'a, Postgres, PgArguments> {
    let (from_kind, from_uid) = from.key();
    let (to_kind, to_uid) = to.key();
    sqlx::query(RECORD)
        .bind(kind)
        .bind(from_kind)
        .bind(from_uid)
        .bind(to_kind)
        .bind(to_uid)
        .bind(amount.get())
        .bind(memo)
}

/// Runs one insert durably. One that selected no account wrote nothing.
async fn write(pool: &PgPool, query: Query<'_, Postgres, PgArguments>) -> Result<(), LedgerError> {
    let transaction = durable::begin(pool).await?;
    finish(transaction, query).await
}

/// `write`, with an end to the wait for a lock.
async fn write_or_give_up(
    pool: &PgPool,
    query: Query<'_, Postgres, PgArguments>,
) -> Result<(), LedgerError> {
    // A cost or a cap waits on the month's total, and a fund or a delegation on its accounts,
    // and an open transaction can hold either.
    let transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    finish(transaction, query).await
}

async fn finish(
    mut transaction: Transaction<'_, Postgres>,
    query: Query<'_, Postgres, PgArguments>,
) -> Result<(), LedgerError> {
    if query.execute(&mut *transaction).await?.rows_affected() != 1 {
        return Err(LedgerError::UnknownAccount);
    }
    transaction.commit().await?;
    Ok(())
}
