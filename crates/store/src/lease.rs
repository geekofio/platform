//! The steward's lease, charter 3.5.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::PgPool;
use sqlx::postgres::types::PgInterval;

use crate::StoreError;

/// The lease as of one moment. Pass `now` and `expires_at` to the engine together.
#[derive(Debug)]
#[must_use]
pub struct LeaseReading {
    pub now: SystemTime,
    pub expires_at: SystemTime,
    /// Why there is no lease to act on, for the caller to log.
    pub error: Option<StoreError>,
}

impl LeaseReading {
    fn refusing(now: SystemTime, error: StoreError) -> Self {
        Self {
            now,
            expires_at: UNIX_EPOCH,
            error: Some(error),
        }
    }
}

/// Records a check-in that holds the lease for `period` from the database's now.
pub async fn check_in(pool: &PgPool, period: Duration) -> Result<(), StoreError> {
    let period = PgInterval {
        months: 0,
        days: 0,
        microseconds: i64::try_from(period.as_micros()).map_err(|_| StoreError::Period)?,
    };
    sqlx::query(CHECK_IN).bind(period).execute(pool).await?;
    Ok(())
}

// Every function, operator and type is schema-qualified, so nothing planted on the search path
// stands in for one.
const CHECK_IN: &str = "
    insert into geekofio.steward_check_in (expires_at)
    values (pg_catalog.now() operator(pg_catalog.+) $1)
";

// The latest check-in is the last inserted. `checked_in_at` is when its transaction began.
// `now()` is fixed before any wait for a lock, which would make a lapsed lease look current.
// Times travel as microseconds since 1970, and `infinity` fails the cast.
const READ: &str = "
    select
        (pg_catalog.extract('epoch', pg_catalog.clock_timestamp())
            operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
        (select (pg_catalog.extract('epoch', expires_at)
                    operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8
           from geekofio.steward_check_in
          order by id desc
          limit 1)
";

/// Reads the current lease. Anything short of a readable check-in gives a reading the
/// engine refuses.
pub async fn read(pool: &PgPool) -> LeaseReading {
    let (now, expires_at) = match sqlx::query_as::<_, (i64, Option<i64>)>(READ)
        .fetch_one(pool)
        .await
    {
        Ok(row) => row,
        Err(error) => return LeaseReading::refusing(SystemTime::now(), error.into()),
    };
    let Some(now) = from_micros(now) else {
        return LeaseReading::refusing(SystemTime::now(), StoreError::Time);
    };
    let Some(expires_at) = expires_at else {
        return LeaseReading::refusing(now, StoreError::NoCheckIn);
    };
    match from_micros(expires_at) {
        Some(expires_at) => LeaseReading {
            now,
            expires_at,
            error: None,
        },
        None => LeaseReading::refusing(now, StoreError::Time),
    }
}

fn from_micros(micros: i64) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_micros(u64::try_from(micros).ok()?))
}
