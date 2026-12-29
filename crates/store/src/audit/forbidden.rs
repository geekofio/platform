//! The forbidden attempts the steward is shown, charter 3.3.

use std::time::{SystemTime, UNIX_EPOCH};

use geekofio_audit::ReasonCode;
use sqlx::PgPool;

use crate::StoreError;
use crate::time::from_micros;

/// The most attempts one list holds.
pub const MAX_FORBIDDEN: usize = 50;

// The predicate is the one of the `audit_entry_forbidden` index.
macro_rules! since {
    () => {
        "reason operator(pg_catalog.=) any
             (array['forbidden_action', 'forbidden_permitted']::pg_catalog.text[])
         and time_micros operator(pg_catalog.>=) $1"
    };
}

// One statement, so that the count is of the same log as the list.
const FORBIDDEN: &str = concat!(
    "select sequence, time_micros, chain, action, resource, reason,
            (select pg_catalog.count(*) from geekofio.audit_entry where ",
    since!(),
    ") as total
       from geekofio.audit_entry
      where ",
    since!(),
    " order by time_micros desc, sequence desc
      limit $2"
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
    pub resource: String,
    /// [`ReasonCode::ForbiddenPermitted`] means the policies did not refuse it.
    pub reason: ReasonCode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forbidden {
    /// Newest first, at most [`MAX_FORBIDDEN`].
    pub attempts: Vec<Attempt>,
    /// How many older ones the list leaves out.
    pub more: u64,
}

#[derive(sqlx::FromRow)]
struct Found {
    sequence: i64,
    time_micros: i64,
    chain: Vec<String>,
    action: String,
    resource: String,
    reason: String,
    total: i64,
}

/// The forbidden attempts logged at `since` or later, by the database's clock. It does not
/// check the hash chain.
pub async fn forbidden_since(pool: &PgPool, since: SystemTime) -> Result<Forbidden, StoreError> {
    let micros = since
        .duration_since(UNIX_EPOCH)
        .map_or(Ok(0), |since| i64::try_from(since.as_micros()))
        .map_err(|_| StoreError::Time)?;
    let found = sqlx::query_as::<_, Found>(FORBIDDEN)
        .bind(micros)
        .bind(MAX_FORBIDDEN as i64)
        .fetch_all(pool)
        .await?;
    let total = found.first().map_or(0, |first| first.total);
    let attempts = found
        .into_iter()
        .map(Found::attempt)
        .collect::<Result<Vec<_>, _>>()?;
    let more = u64::try_from(total)
        .map_err(|_| StoreError::Row {
            sequence: None,
            column: "total",
        })?
        .saturating_sub(attempts.len() as u64);
    Ok(Forbidden { attempts, more })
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
            resource: self.resource,
            reason: self.reason.parse().map_err(|_| bad("reason"))?,
        })
    }
}
