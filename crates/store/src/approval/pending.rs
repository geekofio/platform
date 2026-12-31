//! What the steward is shown.

use std::collections::BTreeMap;
use std::time::SystemTime;

use geekofio_audit::ContextValue;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

use super::{RequestId, render::render, stored};
use crate::StoreError;
use crate::kinds::{KIND_ACTIONS_HASH, KIND_NAME};
use crate::time::from_micros;

/// A request as the database holds it. The gateway or an agent wrote every string here, and
/// only the context is bounded. Escape control, bidirectional and invisible characters to show one.
#[derive(Debug)]
pub struct Filed {
    pub id: RequestId,
    pub requested_at: SystemTime,
    pub expires_at: SystemTime,
    pub chain: Vec<String>,
    pub action: String,
    pub resource: String,
    /// The context written out to be read, from the values the digest covers. Two contexts
    /// never read the same. It holds printable ASCII only: any other character is `\u{..}`.
    pub context: String,
    /// The context's own whole numbers by name, from the values the digest covers.
    pub numbers: BTreeMap<String, i64>,
    /// The context's own strings by name, likewise.
    pub strings: BTreeMap<String, String>,
    /// A record or set is nested in the context, and somewhere in it a kind is named. What
    /// is nested is not in `strings`, so no kind of this request can be shown as it is.
    pub nested_kind: bool,
    /// What to hand back to `decide`.
    pub digest: [u8; 32],
}

/// A request waiting for the steward.
#[derive(Debug)]
pub enum Pending {
    Intact(Filed),
    /// The fields are not what the digest was taken of, so `decide` refuses it.
    Altered(Filed),
    Unreadable(RequestId, StoreError),
}

// Times travel as text, because one the microsecond count cannot hold would fail the whole
// list as an `int8`.
const PENDING: &str = "
    select
        r.id,
        pg_catalog.trunc(pg_catalog.extract('epoch', r.requested_at)
            operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.text,
        pg_catalog.trunc(pg_catalog.extract('epoch', r.expires_at)
            operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.text,
        r.chain, r.action, r.resource, r.context::pg_catalog.text, r.digest
      from geekofio.approval_request r
     where r.expires_at operator(pg_catalog.>) pg_catalog.clock_timestamp()
       and not exists (
           select from geekofio.approval_decision d
            where d.request_id operator(pg_catalog.=) r.id)
       and not exists (
           select from geekofio.steward_stop s
            where s.id operator(pg_catalog.>) coalesce(r.after_stop_id, 0))
     order by r.id
";

/// The requests that are undecided, not expired and not ended by a stop, oldest first. A row
/// that cannot be read takes its own place in the list.
pub async fn pending(pool: &PgPool) -> Result<Vec<Pending>, StoreError> {
    let rows = sqlx::query(PENDING).fetch_all(pool).await?;
    rows.iter()
        .map(|row| {
            let id = RequestId(row.try_get(0)?);
            Ok(read(id, row).unwrap_or_else(|error| Pending::Unreadable(id, error)))
        })
        .collect()
}

fn read(id: RequestId, row: &PgRow) -> Result<Pending, StoreError> {
    let time = |column| -> Result<SystemTime, StoreError> {
        let micros: String = row.try_get(column)?;
        micros
            .parse()
            .ok()
            .and_then(from_micros)
            .ok_or(StoreError::Time)
    };
    let digest: [u8; 32] = row
        .try_get::<Vec<u8>, _>(7)?
        .try_into()
        .map_err(|_| StoreError::Altered)?;
    let context: String = row.try_get(6)?;
    let request = stored(row.try_get(3)?, row.try_get(4)?, row.try_get(5)?, &context)?;
    let intact = request.digest() == digest;
    let filed = Filed {
        id,
        requested_at: time(1)?,
        expires_at: time(2)?,
        context: render(&request.context),
        numbers: numbers(&request.context),
        strings: strings(&request.context),
        nested_kind: nested_kind(&request.context),
        chain: request.chain,
        action: request.action,
        resource: request.resource,
        digest,
    };
    Ok(if intact {
        Pending::Intact(filed)
    } else {
        Pending::Altered(filed)
    })
}

/// The context's depth is bounded by the decode, so the walk is.
fn nested_kind(context: &BTreeMap<String, ContextValue>) -> bool {
    let nested =
        |value: &ContextValue| matches!(value, ContextValue::Set(_) | ContextValue::Record(_));
    context.values().any(nested) && mentions_kind(context)
}

fn mentions_kind(record: &BTreeMap<String, ContextValue>) -> bool {
    record
        .iter()
        .any(|(name, value)| name == KIND_NAME || name == KIND_ACTIONS_HASH || holds_kind(value))
}

fn holds_kind(value: &ContextValue) -> bool {
    match value {
        ContextValue::Record(members) => mentions_kind(members),
        ContextValue::Set(items) => items.iter().any(holds_kind),
        _ => false,
    }
}

fn strings(context: &BTreeMap<String, ContextValue>) -> BTreeMap<String, String> {
    let string = |(name, value): (&String, &ContextValue)| match value {
        ContextValue::String(text) => Some((name.clone(), text.clone())),
        _ => None,
    };
    context.iter().filter_map(string).collect()
}

fn numbers(context: &BTreeMap<String, ContextValue>) -> BTreeMap<String, i64> {
    let number = |(name, value): (&String, &ContextValue)| match value {
        ContextValue::Long(number) => Some((name.clone(), *number)),
        _ => None,
    };
    context.iter().filter_map(number).collect()
}
