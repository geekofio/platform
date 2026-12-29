//! The lease, charter 3.5 and 3.6.

use std::time::Duration;

use geekofio_store::StoreError;
use geekofio_store::lease::{self, LeaseReading};
use sqlx::PgPool;

use crate::failure::{Failure, confirmed, failed_stop, unsure};
use crate::report::Report;
use crate::text::{say, span, utc};

/// The shortest period the database can express, which has passed by the time it commits.
const AT_ONCE: Duration = Duration::from_micros(1);

/// One line on the lease, and whether it is current.
pub(crate) fn describe(reading: &LeaseReading) -> Result<(String, bool), Failure> {
    match &reading.error {
        None => {}
        Some(StoreError::NoCheckIn) => {
            return Ok(("lapsed: there has never been a check-in".to_owned(), false));
        }
        Some(error) => {
            return Err(Failure::Database(format!(
                "the lease cannot be read: {}",
                crate::text::escape(&error.to_string())
            )));
        }
    }
    let left = reading
        .expires_at
        .duration_since(reading.now)
        .ok()
        .filter(|left| !left.is_zero());
    Ok(match left {
        Some(left) => (
            format!(
                "current, expires {} (in {})",
                utc(reading.expires_at),
                span(left)
            ),
            true,
        ),
        None => (format!("lapsed at {}", utc(reading.expires_at)), false),
    })
}

/// Whether a check-in for `period` made at this reading would end the lease earlier.
fn shortens(reading: &LeaseReading, period: Duration) -> bool {
    reading
        .now
        .checked_add(period)
        .is_some_and(|expires| expires < reading.expires_at)
}

/// What the steward has said a check-in may do besides holding the lease.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Allowed {
    pub resume: bool,
    pub shorten: bool,
}

pub(crate) async fn check_in(
    pool: &PgPool,
    period: Duration,
    allowed: Allowed,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let before = lease::read(pool).await;
    let (now, current) = describe(&before)?;
    say!(out, "lease: {now}");
    say!(out, "check in for {}", span(period));
    if let Some(expires) = before.now.checked_add(period) {
        say!(out, "the lease will expire about {}", utc(expires));
    }
    let shortens = shortens(&before, period);
    if shortens {
        say!(out, "this SHORTENS the lease");
    }
    if !current {
        say!(
            out,
            "this RESUMES a lapsed system. After a stop, charter 3.6 requires a review first."
        );
    }
    // Judged on this reading, so a stop or check-in that lands before the write goes unseen.
    if !current && !allowed.resume {
        return Err(Failure::Refused(
            "nothing was written: the lease is not current, so add --resume to start the \
             system again"
                .to_owned(),
        ));
    }
    if shortens && !allowed.shorten {
        return Err(Failure::Refused(
            "nothing was written: add --shorten to end the lease sooner".to_owned(),
        ));
    }
    confirmed(yes)?;
    out.sending();
    lease::check_in(pool, period).await.map_err(unsure)?;
    out.written();
    match describe(&lease::read(pool).await) {
        Ok((after, _)) => say!(out, "done. lease: {after}"),
        Err(failure) => {
            say!(out, "done.");
            out.unconfirmed(failure);
        }
    }
    Ok(())
}

/// A stop that was written, with the lease not read back since.
pub(crate) fn unconfirmed(out: &mut Report<'_>, why: &str) -> Failure {
    say!(
        out,
        "the stop was written. The lease could not be confirmed: run `status`."
    );
    Failure::Unconfirmed(format!(
        "not confirmed stopped: {why}\nRunning `stop` again is harmless."
    ))
}

pub(crate) async fn stop(pool: &PgPool, yes: bool, out: &mut Report<'_>) -> Result<(), Failure> {
    // Nothing is read ahead of the write, so that nothing can hold the stop back.
    say!(out, "stop: lapse the lease now");
    say!(
        out,
        "The database keeps no record that this is a stop. `status` will read it as an \
         ordinary lapse."
    );
    confirmed(yes)?;
    out.stopping = true;
    out.sending();
    lease::check_in(pool, AT_ONCE).await.map_err(failed_stop)?;
    out.written();
    let after = lease::read(pool).await;
    // The stop's own row should be there to read.
    if matches!(after.error, Some(StoreError::NoCheckIn)) {
        return Err(unconfirmed(out, "no check-in can be read back"));
    }
    match describe(&after) {
        Ok((after, true)) => {
            return Err(Failure::Unconfirmed(format!(
                "THE SYSTEM IS NOT STOPPED. The lease reads as current: {after}\nRun `stop` again."
            )));
        }
        Ok((after, false)) => {
            say!(out, "stopped. lease: {after}");
            say!(
                out,
                "The engine refuses every decision on a lease read from now on, until the next \
                 check-in. What was already allowed or approved is not called back."
            );
        }
        Err(failure) => return Err(unconfirmed(out, failure.report().1.trim_end())),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn reading(now: u64, expires: u64) -> LeaseReading {
        LeaseReading {
            now: at(now),
            expires_at: at(expires),
            error: None,
        }
    }

    #[test]
    fn a_lease_ends_at_its_expiry_and_not_after() {
        for (now, expires, current) in [(100, 101, true), (100, 100, false), (101, 100, false)] {
            let (line, is) = describe(&reading(now, expires)).unwrap();
            assert_eq!(is, current, "{line}");
        }
    }

    #[test]
    fn only_an_earlier_end_shortens_the_lease() {
        let held = reading(100, 160);
        for (seconds, expected) in [(59, true), (60, false), (61, false)] {
            let period = Duration::from_secs(seconds);
            assert_eq!(shortens(&held, period), expected, "{seconds}");
        }
    }
}
