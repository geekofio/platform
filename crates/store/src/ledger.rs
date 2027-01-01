//! The ledger of simulated budgets, costs and pay, in integer millionths of a US
//! dollar.
//!
//! The database enforces the rules. Each transaction moves one amount between two accounts.

use std::time::{Duration, SystemTime};

use sqlx::postgres::{PgArguments, PgQueryResult};
use sqlx::query::Query;
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres};

use crate::action::ActionId;
use crate::{Transaction, durable, time};

mod allowance;

pub use allowance::{allowance, raise_allowance_in, roll_month, set_allowance};

/// Why a call failed. After `Database` a write may or may not have happened: repeat it under the
/// same action, or read before a retry.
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
    #[error("the top-level allowances would pass the month's spending cap")]
    AllowanceOverCap,
    #[error("the month being spent does not fit the database's clock")]
    Time,
    #[error("the ledger or the agent registry was held by another transaction")]
    Busy,
    #[error("no such action")]
    UnknownAction,
    #[error("the action has already moved other money out of this account")]
    ActionMismatch,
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
            Some("agent_allowance_within_cap") => Self::AllowanceOverCap,
            Some("spending_month_not_past") => Self::Time,
            Some("ledger_transaction_of_an_action") => Self::UnknownAction,
            // Another writer made the action's movement first. Run the transaction again.
            Some("ledger_transaction_action_once") => Self::Busy,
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
        (kind, from_account_id, to_account_id, amount_micros, memo, action_id)
    select $1, f.id, t.id, $6, $7, $8
      from geekofio.ledger_account f, geekofio.ledger_account t
     where f.kind operator(pg_catalog.=) $2
       and ($3::pg_catalog.text is null or f.agent_uid operator(pg_catalog.=) $3)
       and t.kind operator(pg_catalog.=) $4
       and ($5::pg_catalog.text is null or t.agent_uid operator(pg_catalog.=) $5)
";

// Whether what an action moved out of an account is this movement: no row if it moved nothing
// out of it. The kind is compared because a request with the accounts of a `delegate` or a
// `return` can ask for the other.
const WRITTEN: &str = "
    select m.kind operator(pg_catalog.=) $8
           and t.kind operator(pg_catalog.=) $3
           and ($4::pg_catalog.text is null or t.agent_uid operator(pg_catalog.=) $4)
           and m.amount_micros operator(pg_catalog.=) $5
           and m.memo operator(pg_catalog.=) $6
      from geekofio.ledger_transaction m
      join geekofio.ledger_account f on f.id operator(pg_catalog.=) m.from_account_id
      join geekofio.ledger_account t on t.id operator(pg_catalog.=) m.to_account_id
     where m.action_id operator(pg_catalog.=) $7
       and f.kind operator(pg_catalog.=) $1
       and ($2::pg_catalog.text is null or f.agent_uid operator(pg_catalog.=) $2)
";

// Held by a caller's transaction from its look for an action's movement to its commit.
const ACTION_LOCK: &str = "
    select pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('geekofio.action', $1))
";

// Open reservations count as spent, here and in `SPENDING`.
const BALANCE: &str = "
    select a.balance_micros operator(pg_catalog.-) a.reserved_micros
      from geekofio.ledger_account a
     where a.kind operator(pg_catalog.=) $1
       and ($2::pg_catalog.text is null or a.agent_uid operator(pg_catalog.=) $2)
";

const HOLD_RETURN: &str = "
    select geekofio.ledger_hold_return($1)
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

/// `Now` if the call moved the money, `Before` if it found the action's movement recorded.
/// `Before` can answer the caller's own earlier attempt, whose commit reply was lost, so it does
/// not say that someone else handled the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    Now,
    Before,
}

/// Moves money from the funding source to a root agent that may act, until the month ends or an
/// allowance is set. No role may: the pool must be the tables' owner's.
///
/// Here and in [`delegate`], [`give_back`] and [`record_simulated_pay`], a repeat under one
/// `action` moves the money once. Without one, every call moves it.
pub async fn fund(
    pool: &PgPool,
    agent: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let transfer = Transfer {
        kind: "fund",
        from: Account::Funding,
        to: Account::Agent(agent),
        amount,
        memo,
        action,
    };
    transfer.once(pool, give(pool, transfer)).await
}

/// Moves money from an agent to its own subordinate, which must be able to act.
pub async fn delegate(
    pool: &PgPool,
    parent: &str,
    child: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let transfer = Transfer {
        kind: "delegate",
        from: Account::Agent(parent),
        to: Account::Agent(child),
        amount,
        memo,
        action,
    };
    transfer.once(pool, give(pool, transfer)).await
}

/// Returns money from an agent to its own parent, whatever state either is in.
pub async fn give_back(
    pool: &PgPool,
    child: &str,
    parent: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let transfer = Transfer {
        kind: "return",
        from: Account::Agent(child),
        to: Account::Agent(parent),
        amount,
        memo,
        action,
    };
    transfer.once(pool, write(pool, transfer.insert())).await
}

/// Records model or cloud spend against an agent's budget, within the month's cap.
pub async fn record_cost(
    pool: &PgPool,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let from = Account::Agent(agent);
    let movement = transfer("cost", from, Account::Cost, amount, memo);
    write_or_give_up(pool, movement.insert()).await
}

/// Records simulated pay out of an agent's budget. It is never revenue.
pub async fn record_simulated_pay(
    pool: &PgPool,
    agent: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let transfer = Transfer {
        kind: "simulated_pay",
        from: Account::Agent(agent),
        to: Account::SimulatedPay,
        amount,
        memo,
        action,
    };
    transfer
        .once(pool, write_or_give_up(pool, transfer.insert()))
        .await
}

/// [`fund`] inside `transaction`.
///
/// Here and in [`delegate_in`], [`give_back_in`] and [`record_simulated_pay_in`], an `action`
/// is looked up before anything is inserted: a second insert under one action fails in the
/// database, and that would leave the whole transaction failed. A lock on the action, held to
/// the commit, makes a second transaction wait and then find what the first wrote.
pub async fn fund_in(
    transaction: &mut Transaction,
    agent: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let movement = Transfer {
        kind: "fund",
        from: Account::Funding,
        to: Account::Agent(agent),
        amount,
        memo,
        action,
    };
    add(transaction, movement).await
}

/// [`delegate`] inside `transaction`, but with one try: while another session writes the agent
/// registry it is `Busy`, and the whole transaction is to be made again.
pub async fn delegate_in(
    transaction: &mut Transaction,
    parent: &str,
    child: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let movement = Transfer {
        kind: "delegate",
        from: Account::Agent(parent),
        to: Account::Agent(child),
        amount,
        memo,
        action,
    };
    add(transaction, movement).await
}

/// [`give_back`] inside `transaction`.
///
/// It holds both accounts until the commit, so write to the agent registry before it, never
/// after. A retirement that follows it can deadlock with an activation and delegation.
pub async fn give_back_in(
    transaction: &mut Transaction,
    child: &str,
    parent: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let movement = Transfer {
        kind: "return",
        from: Account::Agent(child),
        to: Account::Agent(parent),
        amount,
        memo,
        action,
    };
    add(transaction, movement).await
}

/// [`record_cost`] inside `transaction`.
pub async fn record_cost_in(
    transaction: &mut Transaction,
    agent: &str,
    amount: Micros,
    memo: &str,
) -> Result<(), LedgerError> {
    let (from, to) = (Account::Agent(agent), Account::Cost);
    let movement = transfer("cost", from, to, amount, memo);
    add(transaction, movement).await.map(drop)
}

/// [`record_simulated_pay`] inside `transaction`.
pub async fn record_simulated_pay_in(
    transaction: &mut Transaction,
    agent: &str,
    amount: Micros,
    memo: &str,
    action: Option<ActionId>,
) -> Result<Written, LedgerError> {
    let movement = Transfer {
        kind: "simulated_pay",
        from: Account::Agent(agent),
        to: Account::SimulatedPay,
        amount,
        memo,
        action,
    };
    add(transaction, movement).await
}

async fn add(
    transaction: &mut Transaction,
    movement: Transfer<'_>,
) -> Result<Written, LedgerError> {
    let doubted = transaction.doubt();
    let added = movement.add(transaction).await;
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
/// open reservations. The funding source is zero or negative. So is an agent's after a
/// settlement above what it held, or after it covered what a retired subordinate spent above
/// what that one held.
pub async fn balance(pool: &PgPool, account: Account<'_>) -> Result<i64, LedgerError> {
    let (kind, uid) = account.key();
    sqlx::query_scalar(BALANCE)
        .bind(kind)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or(LedgerError::UnknownAccount)
}

/// What the agent `child` has free to give back, as [`balance`] counts it, with its account and
/// its parent's locked until `transaction` ends, so that nothing can spend it before a
/// [`give_back_in`] there.
pub async fn hold_return_in(
    transaction: &mut Transaction,
    child: &str,
) -> Result<i64, LedgerError> {
    let doubted = transaction.doubt();
    let free = free_under_lock(transaction, child).await;
    transaction.settle(doubted, free.is_ok());
    free
}

async fn free_under_lock(transaction: &mut PgConnection, child: &str) -> Result<i64, LedgerError> {
    let free: Option<i64> = sqlx::query_scalar(HOLD_RETURN)
        .bind(child)
        .fetch_one(&mut *transaction)
        .await?;
    free.ok_or(LedgerError::UnknownAccount)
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

/// One movement of money, as it is asked for.
#[derive(Clone, Copy)]
struct Transfer<'a> {
    kind: &'a str,
    from: Account<'a>,
    to: Account<'a>,
    amount: Micros,
    memo: &'a str,
    action: Option<ActionId>,
}

impl<'a> Transfer<'a> {
    fn insert(self) -> Query<'a, Postgres, PgArguments> {
        let (from_kind, from_uid) = self.from.key();
        let (to_kind, to_uid) = self.to.key();
        sqlx::query(RECORD)
            .bind(self.kind)
            .bind(from_kind)
            .bind(from_uid)
            .bind(to_kind)
            .bind(to_uid)
            .bind(self.amount.get())
            .bind(self.memo)
            .bind(self.action.map(|action| action.0))
    }

    /// Whether the action has made this movement. It is an error if it has moved something
    /// else out of the same account.
    async fn written(self, reader: impl PgExecutor<'_>) -> Result<bool, LedgerError> {
        let Some(action) = self.action else {
            return Ok(false);
        };
        let (from_kind, from_uid) = self.from.key();
        let (to_kind, to_uid) = self.to.key();
        let same: Option<bool> = sqlx::query_scalar(WRITTEN)
            .bind(from_kind)
            .bind(from_uid)
            .bind(to_kind)
            .bind(to_uid)
            .bind(self.amount.get())
            .bind(self.memo)
            .bind(action.0)
            .bind(self.kind)
            .fetch_optional(reader)
            .await?;
        match same {
            None => Ok(false),
            Some(true) => Ok(true),
            Some(false) => Err(LedgerError::ActionMismatch),
        }
    }

    /// Makes the movement on a caller's transaction, unless the action has made it.
    async fn add(self, transaction: &mut PgConnection) -> Result<Written, LedgerError> {
        if let Some(action) = self.action {
            sqlx::query(ACTION_LOCK)
                .bind(action.0)
                .execute(&mut *transaction)
                .await?;
            if self.written(&mut *transaction).await? {
                return Ok(Written::Before);
            }
        }
        one_row(&run(transaction, self.insert()).await?)?;
        Ok(Written::Now)
    }

    /// Runs `write`, and if it fails, asks whether an earlier call under the action, or one
    /// beside this one, has made the movement.
    async fn once(
        self,
        pool: &PgPool,
        write: impl Future<Output = Result<(), LedgerError>>,
    ) -> Result<Written, LedgerError> {
        match write.await {
            Ok(()) => Ok(Written::Now),
            Err(error) => match self.written(pool).await? {
                true => Ok(Written::Before),
                false => Err(error),
            },
        }
    }
}

/// A movement under no action.
fn transfer<'a>(
    kind: &'a str,
    from: Account<'a>,
    to: Account<'a>,
    amount: Micros,
    memo: &'a str,
) -> Transfer<'a> {
    Transfer {
        kind,
        from,
        to,
        amount,
        memo,
        action: None,
    }
}

/// Records money given to an agent. A try that meets the registry being written is rolled
/// back, so that no account stays locked through the pause.
async fn give(pool: &PgPool, transfer: Transfer<'_>) -> Result<(), LedgerError> {
    let mut pauses = REGISTRY_PAUSES.into_iter();
    loop {
        let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
        match transfer.insert().execute(&mut *transaction).await {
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
