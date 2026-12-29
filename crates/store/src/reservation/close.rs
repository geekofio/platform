//! The steward's close of a reservation whose call will never be heard from again. It settles at
//! nothing, and a charge that arrives all the same is recorded as excess.

use std::time::{Duration, SystemTime};

use sqlx::PgPool;

use super::{Open, ReservationError, ReservationId};
use crate::ledger::LedgerError;
use crate::{durable, time};

// At the model client's defaults a live call takes at most 3 attempts and 2 waits of 10 minutes
// each, 50 minutes in all. This is seven times that, and the database holds the same bound.
/// The youngest a reservation may be closed.
pub const MIN_CLOSE_AGE: Duration = Duration::from_secs(6 * 60 * 60);

/// A reservation by its id, open or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub reservation: Open,
    pub settled: bool,
    /// The database's clock when it was read.
    pub as_of: SystemTime,
}

/// Why nothing was closed. Only `Unknown` can have written the close all the same.
#[derive(Debug, thiserror::Error)]
pub enum CloseError {
    #[error("no such reservation")]
    Missing,
    #[error("the reservation is already settled")]
    AlreadySettled,
    #[error("the reservation may still belong to a call in flight")]
    TooYoung,
    #[error("a close needs a reason")]
    ReasonMissing,
    #[error("a reason cannot be longer than 1000 characters")]
    ReasonTooLong,
    #[error("a reason must be one line with no control or invisible characters")]
    ReasonUnprintable,
    #[error("another writer held the month's total for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
    #[error("the close may or may not have been written: {0}")]
    Unknown(#[source] sqlx::Error),
}

const FIND: &str = "
    select a.agent_uid, r.amount_micros,
           (pg_catalog.extract('epoch', r.reserved_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           exists (
               select from geekofio.model_settlement s
                where s.reservation_id operator(pg_catalog.=) r.id),
           (pg_catalog.extract('epoch', pg_catalog.statement_timestamp())
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8
      from geekofio.model_reservation r
      join geekofio.ledger_account a on a.id operator(pg_catalog.=) r.account_id
     where r.id operator(pg_catalog.=) $1
";

const CLOSE: &str = "insert into geekofio.model_close (reservation_id, reason) values ($1, $2)";

/// SQLSTATE `character_not_in_repertoire`, which a NUL in a text raises.
const UNSTORABLE_CHARACTER: &str = "22021";

/// The reservation `id` names, or `None` where there is none.
pub async fn find(pool: &PgPool, id: ReservationId) -> Result<Option<Found>, ReservationError> {
    let row: Option<(String, i64, i64, bool, i64)> =
        sqlx::query_as(FIND).bind(id.0).fetch_optional(pool).await?;
    let Some((agent, micro_usd, reserved_at, settled, as_of)) = row else {
        return Ok(None);
    };
    let time = |micros| time::from_micros(micros).ok_or(LedgerError::Time);
    Ok(Some(Found {
        reservation: Open {
            id,
            agent,
            micro_usd,
            reserved_at: time(reserved_at)?,
        },
        settled,
        as_of: time(as_of)?,
    }))
}

/// Settles an open reservation at nothing, and records who did it, when and why. The database
/// refuses one younger than [`MIN_CLOSE_AGE`].
pub async fn close(pool: &PgPool, id: ReservationId, reason: &str) -> Result<(), CloseError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE)
        .await
        .map_err(CloseError::Database)?;
    sqlx::query(CLOSE)
        .bind(id.0)
        .bind(reason)
        .execute(&mut *transaction)
        .await
        .map_err(refusal)?;
    transaction.commit().await.map_err(CloseError::Unknown)
}

fn refusal(error: sqlx::Error) -> CloseError {
    if durable::timed_out(&error) {
        return CloseError::Busy;
    }
    let refused_by = error.as_database_error().and_then(|error| {
        let code = || error.code().map(Into::into);
        error.constraint().map(str::to_owned).or_else(code)
    });
    match refused_by.as_deref() {
        Some("model_close_of_a_reservation") => CloseError::Missing,
        Some("model_close_of_an_open_reservation") => CloseError::AlreadySettled,
        Some("model_close_age") => CloseError::TooYoung,
        Some("model_close_reason_given") => CloseError::ReasonMissing,
        Some("model_close_reason_length") => CloseError::ReasonTooLong,
        Some("model_close_reason_printable" | UNSTORABLE_CHARACTER) => {
            CloseError::ReasonUnprintable
        }
        _ => CloseError::Database(error),
    }
}
