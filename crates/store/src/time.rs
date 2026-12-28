use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::postgres::types::PgInterval;

use crate::StoreError;

pub(crate) fn interval(period: Duration) -> Result<PgInterval, StoreError> {
    Ok(PgInterval {
        months: 0,
        days: 0,
        microseconds: i64::try_from(period.as_micros()).map_err(|_| StoreError::Period)?,
    })
}

pub(crate) fn from_micros(micros: i64) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_micros(u64::try_from(micros).ok()?))
}
