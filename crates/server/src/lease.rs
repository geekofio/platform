//! The `Lease` a stop is answered with.

use std::time::{SystemTime, UNIX_EPOCH};

use geekofio_store::lease::{self, LeaseState};
use geekofio_store::{StoreError, stop};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::answer::{Refusal, kind_of};

fn store(error: StoreError) -> Refusal {
    Refusal::unavailable(match error {
        StoreError::Database(error) => kind_of(&error),
        _ => "what the database holds cannot be read".to_owned(),
    })
}

fn rfc3339(time: SystemTime) -> Result<String, Refusal> {
    let unreadable = || Refusal::unavailable("a time cannot be written");
    let since = time.duration_since(UNIX_EPOCH).map_err(|_| unreadable())?;
    let nanos = i128::try_from(since.as_nanos()).map_err(|_| unreadable())?;
    let time = OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(|_| unreadable())?;
    time.format(&Rfc3339).map_err(|_| unreadable())
}

/// The lease, read as the gateway's role, if it shows the system stopped by a committed stop
/// no earlier than `written` that no resume has ended. The stop's note is left out.
pub(crate) async fn after_stop(gateway: &PgPool, written: i64) -> Result<Value, Refusal> {
    let reading = lease::read(gateway).await;
    if let LeaseState::Unreadable(_) = reading.state() {
        return Err(Refusal::unavailable("the lease cannot be read"));
    }
    // A stop in flight may yet be rolled back.
    let stopped = matches!(reading.state(), LeaseState::Stopped);
    let expires_at = lease::expiry(gateway).await.map_err(store)?;
    let expires_at = expires_at.map(rfc3339).transpose()?;
    let latest = stop::latest(gateway).await.map_err(store)?;
    // Read apart from the lease, so a resume may have come between the two.
    let latest = latest.filter(|stop| stopped && stop.resumed.is_none() && stop.id.0 >= written);
    let Some(latest) = latest else {
        return Err(Refusal::unavailable(
            "the lease read back does not show the stop",
        ));
    };
    let stop = json!({
        "id": latest.id.0.to_string(),
        "stoppedAt": rfc3339(latest.stopped_at)?,
        "resumedAt": Value::Null,
    });
    Ok(json!({
        "state": "stopped",
        "now": rfc3339(reading.now)?,
        "expiresAt": expires_at,
        "stop": stop,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_failure_is_logged_by_its_kind() {
        let database = store(StoreError::Database(sqlx::Error::PoolTimedOut));
        assert_eq!(database.cause.as_deref(), Some("no connection in time"));
        let other = store(StoreError::Time);
        assert_eq!(
            other.cause.as_deref(),
            Some("what the database holds cannot be read")
        );
    }
}
