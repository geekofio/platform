//! The steward's lease, charter 3.5.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::{PgConnection, PgPool};

pub use crate::durable::Source;
use crate::stop::StopId;
use crate::time::{from_micros, interval};
use crate::{StoreError, durable};

/// The lease as of one moment. Pass `now` and `expires_at` to the engine together.
#[derive(Debug)]
#[must_use]
pub struct LeaseReading {
    pub now: SystemTime,
    pub expires_at: SystemTime,
    /// The latest stop there has been. Whatever was permitted under another is dead.
    pub stop: Option<StopId>,
    /// Why there is no lease to act on, for the caller to log.
    pub error: Option<StoreError>,
}

/// Why a reading holds the lease, or does not.
#[derive(Debug, Clone, Copy)]
pub enum LeaseState<'a> {
    Current,
    /// The last check-in has run out, or was made before a stop.
    Lapsed,
    /// The steward has stopped the system, whatever the last check-in says.
    Stopped,
    /// A stop has been begun and not committed, so the system is taken for stopped.
    StopInFlight,
    NeverCheckedIn,
    /// The lease or the stop record could not be read.
    Unreadable(&'a StoreError),
}

impl LeaseReading {
    pub fn state(&self) -> LeaseState<'_> {
        match &self.error {
            Some(StoreError::Stopped) => LeaseState::Stopped,
            Some(StoreError::StopInFlight) => LeaseState::StopInFlight,
            Some(StoreError::NoCheckIn) => LeaseState::NeverCheckedIn,
            Some(error) => LeaseState::Unreadable(error),
            None if self.now < self.expires_at => LeaseState::Current,
            None => LeaseState::Lapsed,
        }
    }

    fn refusing(now: SystemTime, error: StoreError) -> Self {
        Self {
            now,
            expires_at: UNIX_EPOCH,
            stop: None,
            error: Some(error),
        }
    }
}

/// Records a check-in that holds the lease for `period` from the database's now. It is refused
/// while the system is stopped.
pub async fn check_in(pool: &PgPool, period: Duration) -> Result<(), StoreError> {
    // The database's own times would accept a check-in of no time, a moment after its start.
    if period.as_micros() == 0 {
        return Err(StoreError::Period);
    }
    let period = interval(period)?;
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE).await?;
    sqlx::query(CHECK_IN)
        .bind(period)
        .execute(&mut *transaction)
        .await
        .map_err(refusal)?;
    transaction.commit().await?;
    Ok(())
}

// Every function, operator and type is schema-qualified, so nothing planted on the search path
// stands in for one.
const CHECK_IN: &str = "
    insert into geekofio.steward_check_in (expires_at)
    values (pg_catalog.clock_timestamp() operator(pg_catalog.+) $1)
";

fn refusal(error: sqlx::Error) -> StoreError {
    if durable::timed_out(&error) {
        return StoreError::LeaseBusy;
    }
    match error.as_database_error().and_then(|e| e.constraint()) {
        Some("steward_check_in_not_stopped") => StoreError::Stopped,
        _ => error.into(),
    }
}

// One statement, so that the stop record and the check-in are seen as of one moment.
// The latest check-in is the last inserted. `checked_in_at` is when its transaction began.
// `now()` is fixed before any wait for a lock, which would make a lapsed lease look current.
// Times travel as microseconds since 1970, and `infinity` fails the cast.
const READ: &str = "
    select
        (pg_catalog.extract('epoch', pg_catalog.clock_timestamp())
            operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
        stop.id,
        stop.id is not null and resume.stop_id is null,
        check_in.expires_at is not null,
        coalesce(
            check_in.after_stop_id operator(pg_catalog.=) stop.id,
            check_in.after_stop_id is null and stop.id is null),
        (pg_catalog.extract('epoch', check_in.expires_at)
            operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8
      from (select) as one
      left join lateral (
               select s.id from geekofio.steward_stop s order by s.id desc limit 1
           ) as stop on true
      left join geekofio.steward_resume resume
             on resume.stop_id operator(pg_catalog.=) stop.id
      left join lateral (
               select c.expires_at, c.after_stop_id from geekofio.steward_check_in c
                order by c.id desc limit 1
           ) as check_in on true
";

// Its own statement, ahead of the read: a stop that commits after it is in the read's snapshot,
// and one in flight before it is found by it.
const STOP_STATE: &str = "select geekofio.steward_stop_state()";

type Columns = (i64, Option<i64>, bool, bool, bool, Option<i64>);

/// Reads the current lease. A stop in force, a stop that has not committed, a server that can
/// prepare a transaction, or anything short of a readable check-in and stop record, gives a
/// reading the engine refuses.
pub async fn read<'a>(from: impl Into<Source<'a>>) -> LeaseReading {
    let from = from.into();
    let row = async {
        let mut connection = durable::reader(from).await?;
        look(&mut connection).await
    };
    let (state, row) = match row.await {
        Ok(found) => found,
        Err(error) => return LeaseReading::refusing(SystemTime::now(), error.into()),
    };
    let (now, stop, stopped, checked_in, since_the_stop, expires_at) = row;
    let Some(now) = from_micros(now) else {
        return LeaseReading::refusing(SystemTime::now(), StoreError::Time);
    };
    if stopped {
        return LeaseReading::refusing(now, StoreError::Stopped);
    }
    match state {
        0 => {}
        1 => return LeaseReading::refusing(now, StoreError::StopInFlight),
        _ => return LeaseReading::refusing(now, StoreError::PreparedTransactions),
    }
    if !checked_in {
        return LeaseReading::refusing(now, StoreError::NoCheckIn);
    }
    let stop = stop.map(StopId);
    // A resume renews nothing.
    if !since_the_stop {
        return LeaseReading {
            now,
            expires_at: UNIX_EPOCH,
            stop,
            error: None,
        };
    }
    match expires_at.and_then(from_micros) {
        Some(expires_at) => LeaseReading {
            now,
            expires_at,
            stop,
            error: None,
        },
        None => LeaseReading::refusing(now, StoreError::Time),
    }
}

async fn look(connection: &mut PgConnection) -> Result<(i32, Columns), sqlx::Error> {
    let state = sqlx::query_scalar(STOP_STATE)
        .fetch_one(&mut *connection)
        .await?;
    let row = sqlx::query_as(READ).fetch_one(connection).await?;
    Ok((state, row))
}

const LAST_CHECK_IN: &str = "
    select (pg_catalog.extract('epoch', checked_in_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8
      from geekofio.steward_check_in
     order by id desc
     limit 1
";

/// When the latest check-in was made, by the database's clock, or none if there has been none.
/// A stop or a resume since does not move it.
pub async fn last_check_in(pool: &PgPool) -> Result<Option<SystemTime>, StoreError> {
    let micros: Option<i64> = sqlx::query_scalar(LAST_CHECK_IN)
        .fetch_optional(pool)
        .await?;
    micros
        .map(|micros| from_micros(micros).ok_or(StoreError::Time))
        .transpose()
}

const EXPIRY: &str = "
    select (pg_catalog.extract('epoch', expires_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8
      from geekofio.steward_check_in
     order by id desc
     limit 1
";

/// Until when the latest check-in held the lease, or none if there has been none. Unlike
/// [`read`], it gives the time whether or not a stop or a resume has ended that check-in since,
/// so it says nothing of whether the lease is current.
pub async fn expiry(pool: &PgPool) -> Result<Option<SystemTime>, StoreError> {
    let micros: Option<i64> = sqlx::query_scalar(EXPIRY).fetch_optional(pool).await?;
    micros
        .map(|micros| from_micros(micros).ok_or(StoreError::Time))
        .transpose()
}
