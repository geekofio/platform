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

/// The lease, read as the gateway's role, if it shows the system stopped since the stop
/// `written`. The stop's note and the resume's reason are left out.
pub(crate) async fn after_stop(gateway: &PgPool, written: i64) -> Result<Value, Refusal> {
    let reading = lease::read(gateway).await;
    let state = match reading.state() {
        LeaseState::Current => "current",
        LeaseState::Lapsed => "lapsed",
        LeaseState::Stopped | LeaseState::StopInFlight => "stopped",
        LeaseState::NeverCheckedIn => "never_checked_in",
        LeaseState::Unreadable(_) => {
            return Err(Refusal::unavailable("the lease cannot be read"));
        }
    };
    let expires_at = lease::expiry(gateway).await.map_err(store)?;
    let expires_at = expires_at.map(rfc3339).transpose()?;
    let latest = stop::latest(gateway).await.map_err(store)?;
    let latest = latest.filter(|stop| state == "stopped" && stop.id.0 >= written);
    let Some(latest) = latest else {
        return Err(Refusal::unavailable(
            "the lease read back does not show the stop",
        ));
    };
    let resumed_at = latest.resumed.map(|resume| rfc3339(resume.resumed_at));
    let stop = json!({
        "id": latest.id.0.to_string(),
        "stoppedAt": rfc3339(latest.stopped_at)?,
        "resumedAt": resumed_at.transpose()?,
    });
    Ok(json!({
        "state": state,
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
