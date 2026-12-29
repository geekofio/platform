//! The ledger of simulated budgets, costs and pay, in integer millionths of a US
//! dollar.
//!
//! The database enforces the rules. Each transaction moves one amount between two accounts.

use std::time::{Duration, SystemTime};

use sqlx::postgres::{PgArguments, PgQueryResult};
use sqlx::query::Query;
use sqlx::{PgConnection, PgPool, Postgres};

use crate::{Transaction, durable, time};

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
    #[error("the ledger or the agent registry was held by another transaction")]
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

// Open reservations count as spent, here and in `SPENDING`.
const BALANCE: &str = "
    select a.balance_micros operator(pg_catalog.-) a.reserved_micros
      from geekofio.ledger_account a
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
           case when s.month operator(pg_catalog.<) m.start then s.reserved_micros
                when s.month operator(pg_catalog.=) m.start then
                    case when (s.total_micros::pg_catalog.numeric
                                  operator(pg_catalog.+) s.reserved_micros::pg_catalog.numeric)
                              operator(pg_catalog.>) 9223372036854775807::pg_catalog.numeric
                         then 9223372036854775807::pg_catalog.int8
                         else (s.total_micros::pg_catalog.numeric
                                  operator(pg_catalog.+) s.reserved_micros::pg_catalog.numeric
                              )::pg_catalog.int8 end end
      from geekofio.spending_total s,
           (select pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC') as start) m
";

/// The cap and what has been spent against it in one calendar month, UTC, in millionths
/// of a US dollar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spending {
    pub cap_micros: i64,
    /// Recorded costs of the month and every open reservation, whenever it was made.
    pub spent_micros: i64,
    /// The first instant of the month, by the database's clock.
    pub month: SystemTime,
}

// A try for the registry never queues behind its writers, so it is made again. That adds at
// most these pauses, 350 ms, and each of the four tries bounds its own waits for a row.
const REGISTRY_PAUSES: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
];

/// Moves the steward's money to a root agent that may act. The pool must hold the steward's
/// role.
pub async fn fund(
    pool: &PgPool,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let to = Account::Agent(agent);
    give(pool, "fund", Account::Funding, to, amount, memo).await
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
    give(pool, "delegate", from, to, amount, memo).await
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

/// [`fund`] inside `transaction`.
pub async fn fund_in(
    transaction: &mut Transaction,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Funding, Account::Agent(agent));
    add(transaction, transfer("fund", from, to, amount, memo)).await
}

/// [`delegate`] inside `transaction`, but with one try: while another session writes the agent
/// registry it is `Busy`, and the whole transaction is to be made again.
pub async fn delegate_in(
    transaction: &mut Transaction,
    parent: &str,
    child: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(parent), Account::Agent(child));
    add(transaction, transfer("delegate", from, to, amount, memo)).await
}

/// [`give_back`] inside `transaction`.
///
/// It holds both accounts until the commit, so write to the agent registry before it, never
/// after. A retirement that follows it can deadlock with an activation and delegation: call
/// [`retire_in`](crate::agents::retire_in) first.
pub async fn give_back_in(
    transaction: &mut Transaction,
    child: &str,
    parent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(child), Account::Agent(parent));
    add(transaction, transfer("return", from, to, amount, memo)).await
}

/// [`record_cost`] inside `transaction`.
pub async fn record_cost_in(
    transaction: &mut Transaction,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(agent), Account::Cost);
    add(transaction, transfer("cost", from, to, amount, memo)).await
}

/// [`record_simulated_pay`] inside `transaction`.
pub async fn record_simulated_pay_in(
    transaction: &mut Transaction,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(agent), Account::SimulatedPay);
    add(
        transaction,
        transfer("simulated_pay", from, to, amount, memo),
    )
    .await
}

async fn add(
    transaction: &mut Transaction,
    query: Query<'_, Postgres, PgArguments>,
) -> Result<(), LedgerError> {
    let doubted = transaction.doubt();
    let added = match run(transaction, query).await {
        Ok(done) => one_row(&done),
        Err(error) => Err(error.into()),
    };
    transaction.settle(doubted, added.is_ok());
    added
}

async fn run(
    transaction: &mut PgConnection,
    query: Query<'_, Postgres, PgArguments>,
) -> Result<PgQueryResult, sqlx::Error> {
    query.execute(&mut *transaction).await
}

/// An insert that selected no account wrote nothing.
fn one_row(done: &PgQueryResult) -> Result<(), LedgerError> {
    if done.rows_affected() == 1 {
        Ok(())
    } else {
        Err(LedgerError::UnknownAccount)
    }
}

/// What an account has free to spend, in millionths of a US dollar: what it holds less its
/// open reservations. The funding source is zero or negative, and so is an agent's after a
/// settlement above what it held.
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

/// Records money given to an agent. A try that meets the registry being written is rolled
/// back, so that no account stays locked through the pause.
async fn give(
    pool: &PgPool,
    kind: &str,
    from: Account<'_>,
    to: Account<'_>,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let mut pauses = REGISTRY_PAUSES.into_iter();
    loop {
        let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
        let query = transfer(kind, from, to, amount, memo);
        match query.execute(&mut *transaction).await {
            Err(error) if met_registry(&error) => {
                let Some(pause) = pauses.next() else {
                    return Err(error.into());
                };
                transaction.rollback().await?;
                tokio::time::sleep(pause).await;
            }
            done => return settle(transaction, done?).await,
        }
    }
}

fn met_registry(error: &sqlx::Error) -> bool {
    let constraint = error.as_database_error().and_then(|e| e.constraint());
    constraint == Some("ledger_registry_free")
}

/// Runs one insert durably.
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
    mut transaction: sqlx::Transaction<'_, Postgres>,
    query: Query<'_, Postgres, PgArguments>,
) -> Result<(), LedgerError> {
    let done = query.execute(&mut *transaction).await?;
    settle(transaction, done).await
}

async fn settle(
    transaction: sqlx::Transaction<'_, Postgres>,
    done: PgQueryResult,
) -> Result<(), LedgerError> {
    one_row(&done)?;
    transaction.commit().await?;
    Ok(())
}
