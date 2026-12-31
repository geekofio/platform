//! Money held for a model call before it is made, and charged once it is over.
//!
//! An open reservation counts as spent against the month's cap and its agent's balance until
//! it is settled. Nothing releases one by time.

mod close;

use std::time::SystemTime;

use sqlx::PgPool;

use crate::ledger::{LedgerError, Micros};
use crate::{durable, time};

pub use close::{CloseError, Found, MIN_CLOSE_AGE, close, find};

/// Why a reservation was not made or settled. After `Ledger(Database)` or `Ledger(Busy)` it may
/// or may not have been.
#[derive(Debug, thiserror::Error)]
pub enum ReservationError {
    #[error("this token has already made a reservation")]
    Duplicate,
    #[error("the reservation is already settled")]
    AlreadySettled,
    #[error("no such reservation")]
    Unknown,
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

impl From<sqlx::Error> for ReservationError {
    fn from(error: sqlx::Error) -> Self {
        match error.as_database_error().and_then(|e| e.constraint()) {
            Some("model_reservation_token_once") => Self::Duplicate,
            Some("model_settlement_once") => Self::AlreadySettled,
            Some("model_settlement_of_a_reservation") => Self::Unknown,
            _ => Self::Ledger(error.into()),
        }
    }
}

/// Chosen by the caller, and different for every call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token(pub [u8; 16]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservationId(pub i64);

/// The token counts the API reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write_5m: i64,
    pub cache_write_1h: i64,
}

/// What a call was billed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Charge {
    /// Zero for a call that was not billed.
    pub micro_usd: i64,
    /// The model that answered, of at most 100 characters.
    pub model: Option<String>,
    pub tokens: Option<Tokens>,
}

/// What a [`record`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    /// No cost: the ledger already held the charge, or there was none.
    Nothing,
    /// The reservation's settlement.
    Settlement,
    /// What an earlier settlement left out.
    Excess,
}

/// What a settlement found. Each is recorded in full all the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settled {
    /// The charge is above what was reserved.
    pub over_reservation: bool,
    /// The month's spending and open reservations are now above the cap.
    pub over_cap: bool,
    /// The agent now holds less than nothing, counting its open reservations. For a retired
    /// agent this is the first above it that is not retired, and false if there is none.
    pub over_balance: bool,
}

/// A reservation with no settlement: a call in flight, or one whose outcome was never written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub id: ReservationId,
    /// The agent's Cedar uid.
    pub agent: String,
    pub micro_usd: i64,
    /// By the database's clock.
    pub reserved_at: SystemTime,
}

/// Every open reservation in sum, and the oldest of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outstanding {
    pub oldest: Vec<Open>,
    pub count: u64,
    pub micro_usd: i64,
    /// The database's clock when it was read.
    pub as_of: SystemTime,
}

/// The most that one [`open`] or [`outstanding`] lists.
pub const MAX_LISTED: u16 = 500;

const RESERVE: &str = "
    insert into geekofio.model_reservation (account_id, token, amount_micros)
    select a.id, $2, $3 from geekofio.ledger_account a
     where a.agent_uid operator(pg_catalog.=) $1
    returning id
";

const SETTLE: &str = "
    insert into geekofio.model_settlement
        (reservation_id, amount_micros, model, input_tokens, output_tokens,
         cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens)
    values ($1, $2, $3, $4, $5, $6, $7, $8)
";

// The settlement, unless there is one already.
const SETTLE_ONCE: &str = "
    insert into geekofio.model_settlement
        (reservation_id, amount_micros, model, input_tokens, output_tokens,
         cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens)
    values ($1, $2, $3, $4, $5, $6, $7, $8)
    on conflict (reservation_id) do nothing
";

// The database keeps no row when the settlement and earlier excess already cover the charge.
const EXCESS: &str = "
    insert into geekofio.model_excess
        (reservation_id, billed_micros, model, input_tokens, output_tokens,
         cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens)
    values ($1, $2, $3, $4, $5, $6, $7, $8)
";

// A write that added no cost leaves the stored month as it was, so an earlier month's total is
// not counted.
const FOUND: &str = "
    select $2 operator(pg_catalog.>) r.amount_micros,
           (case when s.month operator(pg_catalog.<)
                          pg_catalog.date_trunc('month', pg_catalog.clock_timestamp(), 'UTC')
                 then 0::pg_catalog.numeric else s.total_micros::pg_catalog.numeric end
                operator(pg_catalog.+) s.reserved_micros::pg_catalog.numeric)
               operator(pg_catalog.>) s.cap_micros::pg_catalog.numeric,
           -- A retired agent's shortfall is carried by the first above it that is not.
           coalesce((
               with recursive line as (
                   select g.id, g.uid, g.parent_id from geekofio.agent g
                    where g.uid operator(pg_catalog.=) a.agent_uid
                   union all
                   select p.id, p.uid, p.parent_id from line l
                     join geekofio.agent p on p.id operator(pg_catalog.=) l.parent_id
                    where exists (
                              select from geekofio.agent_retirement t
                               where t.agent_id operator(pg_catalog.=) l.id)
               )
               select pg_catalog.bool_or(
                          x.balance_micros operator(pg_catalog.<) x.reserved_micros)
                 from line l
                 join geekofio.ledger_account x on x.agent_uid operator(pg_catalog.=) l.uid
                where not exists (
                          select from geekofio.agent_retirement t
                           where t.agent_id operator(pg_catalog.=) l.id)), false)
      from geekofio.model_reservation r
      join geekofio.ledger_account a on a.id operator(pg_catalog.=) r.account_id,
           geekofio.spending_total s
     where r.id operator(pg_catalog.=) $1
";

// The count and the sum are of every open one, whatever the limit.
const OPEN: &str = "
    select r.id, a.agent_uid, r.amount_micros,
           (pg_catalog.extract('epoch', r.reserved_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           pg_catalog.count(*) over (),
           (pg_catalog.sum(r.amount_micros) over ())::pg_catalog.int8,
           (pg_catalog.extract('epoch', pg_catalog.statement_timestamp())
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8
      from geekofio.model_reservation r
      join geekofio.ledger_account a on a.id operator(pg_catalog.=) r.account_id
     where not exists (
         select from geekofio.model_settlement s
          where s.reservation_id operator(pg_catalog.=) r.id)
     order by r.reserved_at, r.id
     limit $1
";

/// Holds `amount` of the agent's budget and of the month's cap, or refuses. It is on disk when
/// this returns.
pub async fn reserve(
    pool: &PgPool,
    agent: &str,
    token: Token,
    amount: Micros,
) -> Result<ReservationId, ReservationError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let id: Option<i64> = sqlx::query_scalar(RESERVE)
        .bind(agent)
        .bind(token.0.as_slice())
        .bind(amount.get())
        .fetch_optional(&mut *transaction)
        .await?;
    let id = id.ok_or(LedgerError::UnknownAccount)?;
    transaction.commit().await?;
    Ok(ReservationId(id))
}

/// Replaces a reservation with what the call was billed, once, and refuses a second time. A
/// charge above the reservation, the cap or the balance is recorded in full.
pub async fn settle(
    pool: &PgPool,
    id: ReservationId,
    charge: &Charge,
) -> Result<Settled, ReservationError> {
    let (settled, _) = write(pool, id, charge, &[SETTLE]).await?;
    Ok(settled)
}

/// Makes the ledger hold at least `charge` for a reservation, whoever has settled it, for the
/// caller that knows what the call was billed. It settles an open reservation, and records as
/// excess whatever a settlement left out. Asking again adds nothing.
pub async fn record(
    pool: &PgPool,
    id: ReservationId,
    charge: &Charge,
) -> Result<(Settled, Added), ReservationError> {
    let (settled, rows) = write(pool, id, charge, &[SETTLE_ONCE, EXCESS]).await?;
    let added = match rows.as_slice() {
        [_, 1] => Added::Excess,
        [1, _] if charge.micro_usd > 0 => Added::Settlement,
        _ => Added::Nothing,
    };
    Ok((settled, added))
}

/// Runs each statement with the charge, and gives the rows each one made.
async fn write(
    pool: &PgPool,
    id: ReservationId,
    charge: &Charge,
    statements: &[&'static str],
) -> Result<(Settled, Vec<u64>), ReservationError> {
    let tokens = charge.tokens;
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    let mut rows = Vec::with_capacity(statements.len());
    for statement in statements {
        let done = sqlx::query(*statement)
            .bind(id.0)
            .bind(charge.micro_usd)
            .bind(charge.model.as_deref())
            .bind(tokens.map(|t| t.input))
            .bind(tokens.map(|t| t.output))
            .bind(tokens.map(|t| t.cache_read))
            .bind(tokens.map(|t| t.cache_write_5m))
            .bind(tokens.map(|t| t.cache_write_1h))
            .execute(&mut *transaction)
            .await?;
        rows.push(done.rows_affected());
    }
    let (over_reservation, over_cap, over_balance): (bool, bool, bool) = sqlx::query_as(FOUND)
        .bind(id.0)
        .bind(charge.micro_usd)
        .fetch_one(&mut *transaction)
        .await?;
    transaction.commit().await?;
    let settled = Settled {
        over_reservation,
        over_cap,
        over_balance,
    };
    Ok((settled, rows))
}

/// The oldest open reservations, at most `limit` and [`MAX_LISTED`].
pub async fn open(pool: &PgPool, limit: u16) -> Result<Vec<Open>, ReservationError> {
    let mut oldest = outstanding(pool, limit).await?.oldest;
    oldest.truncate(limit.into());
    Ok(oldest)
}

/// What is open, listing the oldest `limit`, which is at least one and at most [`MAX_LISTED`].
pub async fn outstanding(pool: &PgPool, limit: u16) -> Result<Outstanding, ReservationError> {
    type Columns = (i64, String, i64, i64, i64, i64, i64);
    let rows: Vec<Columns> = sqlx::query_as(OPEN)
        .bind(i64::from(limit.clamp(1, MAX_LISTED)))
        .fetch_all(pool)
        .await?;
    let time = |micros| time::from_micros(micros).ok_or(LedgerError::Time);
    let mut found = Outstanding {
        oldest: Vec::with_capacity(rows.len()),
        count: 0,
        micro_usd: 0,
        as_of: SystemTime::UNIX_EPOCH,
    };
    for (id, agent, micro_usd, at, count, total, as_of) in rows {
        found.count = u64::try_from(count).unwrap_or_default();
        found.micro_usd = total;
        found.as_of = time(as_of)?;
        found.oldest.push(Open {
            id: ReservationId(id),
            agent,
            micro_usd,
            reserved_at: time(at)?,
        });
    }
    Ok(found)
}
