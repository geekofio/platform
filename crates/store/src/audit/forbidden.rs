//! The forbidden attempts the steward is shown, charter 3.3.
//!
//! Sequences commit in order, since each append holds the log's lock until it commits, and the
//! log's times never go back. Times do not commit in order with queries: an entry stamped just
//! before a query can commit after it. So a time only opens a window, and a reader that has
//! seen a list continues from a sequence.

use std::time::{SystemTime, UNIX_EPOCH};

use geekofio_audit::{ContextValue, ReasonCode};
use geekofio_gateway::MAX_CONTEXT_DEPTH;
use sqlx::PgPool;

use crate::time::from_micros;
use crate::{StoreError, context, durable};

/// The context attribute of an entry logged under another action than the one the agent named,
/// which holds the named one. The service writes it and the steward is shown it.
pub const NAMED_ACTION: &str = "namedAction";

/// The most attempts one page holds, and the most agents one summary names.
pub const MAX_FORBIDDEN: usize = 50;

/// The most attempts past a page that are counted.
pub const MAX_COUNTED: u64 = 1000;

const PAGE: i64 = MAX_FORBIDDEN as i64;
// One more than is reported, to tell "this many" from "more than this many".
const COUNTED: i64 = PAGE + MAX_COUNTED as i64 + 1;

// The predicate of the two partial indexes.
macro_rules! forbidden {
    () => {
        "reason operator(pg_catalog.=) any
             (array['forbidden_action', 'forbidden_permitted']::pg_catalog.text[])"
    };
}

macro_rules! columns {
    () => {
        "sequence, time_micros, chain, action, resource, reason,
         context::pg_catalog.text as context"
    };
}

// From the first attempt at `$1` or later, and below the sequence `$2`.
macro_rules! since {
    () => {
        concat!(
            forbidden!(),
            " and sequence operator(pg_catalog.>=) (
                select sequence from geekofio.audit_entry
                 where ",
            forbidden!(),
            " and time_micros operator(pg_catalog.>=) $1
                 order by time_micros, sequence
                 limit 1)
            and sequence operator(pg_catalog.<) $2"
        )
    };
}

macro_rules! after {
    () => {
        concat!(forbidden!(), " and sequence operator(pg_catalog.>) $1")
    };
}

// One statement each, so that the count is of the same log as the page.
const SINCE: &str = concat!(
    "select ",
    columns!(),
    ", (select pg_catalog.count(*) from (
            select from geekofio.audit_entry where ",
    since!(),
    " limit $3) as counted) as total
       from geekofio.audit_entry
      where ",
    since!(),
    " order by sequence desc
      limit $4"
);

const AFTER: &str = concat!(
    "select ",
    columns!(),
    ", (select pg_catalog.count(*) from (
            select from geekofio.audit_entry where ",
    after!(),
    " limit $2) as counted) as total
       from geekofio.audit_entry
      where ",
    after!(),
    " order by sequence
      limit $3"
);

// Grouped by who asked. It reads every attempt in the window: a cap on the rows read would let
// one agent's attempts push another out of the summary.
const BY_AGENT: &str = concat!(
    "with asked as (
        select pg_catalog.count(*) as attempts, pg_catalog.max(sequence) as newest,
               pg_catalog.count(*) filter (
                   where reason operator(pg_catalog.=) 'forbidden_permitted') as permitted
          from geekofio.audit_entry
         where ",
    forbidden!(),
    " and time_micros operator(pg_catalog.>=) $1
         group by chain[pg_catalog.array_upper(chain, 1)]
    )
    select ",
    columns!(),
    ", shown.attempts as total, shown.permitted,
        (select pg_catalog.count(*) from asked) as agents
       from (select attempts, newest, permitted from asked
              order by newest desc limit $2) as shown
       join geekofio.audit_entry on sequence operator(pg_catalog.=) shown.newest
      order by sequence desc"
);

const PERMITTED: &str = concat!(
    "select ",
    columns!(),
    ", (select pg_catalog.count(*) from geekofio.audit_entry
          where reason operator(pg_catalog.=) 'forbidden_permitted'
            and time_micros operator(pg_catalog.>=) $1) as total
       from geekofio.audit_entry
      where reason operator(pg_catalog.=) 'forbidden_permitted'
        and time_micros operator(pg_catalog.>=) $1
      order by time_micros desc, sequence desc
      limit 1"
);

/// One refused call in the forbidden tier. Agents chose these strings, in the bounded form
/// the log holds: escape control, bidirectional and invisible characters to show one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// The entry's place in the log.
    pub sequence: u64,
    pub time: SystemTime,
    /// The agent that asked, absent if its uid was too long to log.
    pub agent: Option<String>,
    pub action: String,
    /// The action the agent named, where the entry is logged under another.
    pub named_action: Option<String>,
    pub resource: String,
    /// [`ReasonCode::ForbiddenPermitted`] means the policies did not refuse it.
    pub reason: ReasonCode,
}

/// How many attempts lie beyond a page, in the direction it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum More {
    Exactly(u64),
    /// Counting stopped here.
    AtLeast(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forbidden {
    /// At most [`MAX_FORBIDDEN`].
    pub attempts: Vec<Attempt>,
    pub more: More,
}

/// One agent's attempts in a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asker {
    pub attempts: u64,
    /// How many of them the policies did not refuse.
    pub permitted: u64,
    pub newest: Attempt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// At most [`MAX_FORBIDDEN`] agents, the one that asked last first. Attempts whose agent
    /// could not be logged count as one agent.
    pub agents: Vec<Asker>,
    pub more_agents: u64,
    /// How many the policies did not refuse, whoever asked, and the newest of them.
    pub permitted: u64,
    pub newest_permitted: Option<Attempt>,
}

#[derive(sqlx::FromRow)]
struct Found {
    sequence: i64,
    time_micros: i64,
    chain: Vec<String>,
    action: String,
    resource: String,
    reason: String,
    context: String,
    total: i64,
}

#[derive(sqlx::FromRow)]
struct Grouped {
    #[sqlx(flatten)]
    found: Found,
    permitted: i64,
    agents: i64,
}

/// The attempts logged at `since` or later, by the database's clock, newest first. For the
/// older ones, ask again with `before` as the last sequence of the page. For what was logged
/// since, use [`forbidden_after`]. It does not check the hash chain.
pub async fn forbidden_since(
    pool: &PgPool,
    since: SystemTime,
    before: Option<u64>,
) -> Result<Forbidden, StoreError> {
    let found = sqlx::query_as::<_, Found>(SINCE)
        .bind(micros(since)?)
        .bind(before.map_or(i64::MAX, bound))
        .bind(COUNTED)
        .bind(PAGE)
        .fetch_all(pool)
        .await?;
    page(found)
}

/// The attempts after sequence `after`, or from the first, oldest first. Passing the highest
/// sequence shown so far gives everything since, and no entry is committed behind it.
pub async fn forbidden_after(pool: &PgPool, after: Option<u64>) -> Result<Forbidden, StoreError> {
    let found = sqlx::query_as::<_, Found>(AFTER)
        .bind(after.map_or(-1, bound))
        .bind(COUNTED)
        .bind(PAGE)
        .fetch_all(pool)
        .await?;
    page(found)
}

/// Who asked at `since` or later. Its cost grows with the number of attempts in the window.
///
/// An error, a statement timeout included, means the summary is unavailable and never that
/// there were no attempts. Fetch the paged list on its own, which still answers.
pub async fn forbidden_by_agent(pool: &PgPool, since: SystemTime) -> Result<Summary, StoreError> {
    let since = micros(since)?;
    let mut transaction = durable::snapshot(pool).await?;
    let grouped = sqlx::query_as::<_, Grouped>(BY_AGENT)
        .bind(since)
        .bind(PAGE)
        .fetch_all(&mut *transaction)
        .await?;
    let permitted = sqlx::query_as::<_, Found>(PERMITTED)
        .bind(since)
        .fetch_optional(&mut *transaction)
        .await?;
    transaction.commit().await?;

    let total = grouped.first().map_or(0, |first| first.agents);
    let more_agents = count(total)?.saturating_sub(grouped.len() as u64);
    let agents = grouped
        .into_iter()
        .map(
            |Grouped {
                 found, permitted, ..
             }| {
                Ok(Asker {
                    attempts: count(found.total)?,
                    permitted: count(permitted)?,
                    newest: found.attempt()?,
                })
            },
        )
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(Summary {
        agents,
        more_agents,
        permitted: count(permitted.as_ref().map_or(0, |newest| newest.total))?,
        newest_permitted: permitted.map(Found::attempt).transpose()?,
    })
}

fn page(found: Vec<Found>) -> Result<Forbidden, StoreError> {
    let total = count(found.first().map_or(0, |first| first.total))?;
    let beyond = total.saturating_sub(found.len() as u64);
    let more = if beyond > MAX_COUNTED {
        More::AtLeast(MAX_COUNTED)
    } else {
        More::Exactly(beyond)
    };
    let attempts = found
        .into_iter()
        .map(Found::attempt)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Forbidden { attempts, more })
}

fn micros(time: SystemTime) -> Result<i64, StoreError> {
    time.duration_since(UNIX_EPOCH)
        .map_or(Ok(0), |since| i64::try_from(since.as_micros()))
        .map_err(|_| StoreError::Time)
}

/// A sequence past the column's range bounds what the range's end does.
fn bound(sequence: u64) -> i64 {
    i64::try_from(sequence).unwrap_or(i64::MAX)
}

fn count(total: i64) -> Result<u64, StoreError> {
    u64::try_from(total).map_err(|_| StoreError::Row {
        sequence: None,
        column: "total",
    })
}

impl Found {
    fn attempt(mut self) -> Result<Attempt, StoreError> {
        let sequence = Some(self.sequence);
        let bad = |column| StoreError::Row { sequence, column };
        Ok(Attempt {
            sequence: u64::try_from(self.sequence).map_err(|_| bad("sequence"))?,
            time: from_micros(self.time_micros).ok_or_else(|| bad("time_micros"))?,
            agent: self.chain.pop(),
            action: self.action,
            named_action: named_action(&self.context),
            resource: self.resource,
            reason: self.reason.parse().map_err(|_| bad("reason"))?,
        })
    }
}

/// A context that cannot be read gives none, so that the attempt is listed all the same. The
/// log's verification is what finds a row that was altered.
fn named_action(context: &str) -> Option<String> {
    // The context record is one level more than what the engine takes.
    let mut context = context::decode(context, MAX_CONTEXT_DEPTH + 1)?;
    match context.remove(NAMED_ACTION) {
        Some(ContextValue::String(action)) => Some(action),
        _ => None,
    }
}
