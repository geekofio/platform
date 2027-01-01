//! The lease, charter 3.5 and 3.6.

use std::time::{Duration, UNIX_EPOCH};

use geekofio_store::lease::{self, LeaseReading, LeaseState};
use sqlx::PgPool;

use crate::failure::{Failure, busy, confirmed, stopped, unsure};
use crate::report::Report;
use crate::text::{say, span, utc};

/// One line on the lease, and whether it is current.
pub(crate) fn describe(reading: &LeaseReading) -> Result<(String, bool), Failure> {
    match reading.state() {
        LeaseState::Stopped => return Ok(("stopped by the steward".to_owned(), false)),
        LeaseState::StopInFlight => {
            return Ok(("stopped: a stop is not committed".to_owned(), false));
        }
        LeaseState::NeverCheckedIn => {
            return Ok(("lapsed: there has never been a check-in".to_owned(), false));
        }
        LeaseState::Unreadable(error) => {
            return Err(Failure::Database(format!(
                "the lease cannot be read: {}",
                crate::text::escape(&error.to_string())
            )));
        }
        // A check-in from before a stop reads as no time at all.
        LeaseState::Lapsed if reading.expires_at == UNIX_EPOCH => {
            return Ok(("lapsed: no check-in since the last stop".to_owned(), false));
        }
        LeaseState::Current | LeaseState::Lapsed => {}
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
    // Nothing can be judged on it, and the write would wait for the same stop.
    if matches!(before.state(), LeaseState::StopInFlight) {
        return Err(busy());
    }
    let (now, current) = describe(&before)?;
    say!(out, "lease: {now}");
    if matches!(before.state(), LeaseState::Stopped) {
        return Err(stopped());
    }
    say!(out, "check in for {}", span(period));
    if let Some(expires) = before.now.checked_add(period) {
        say!(out, "the lease will expire about {}", utc(expires));
    }
    let shortens = shortens(&before, period);
    if shortens {
        say!(out, "this SHORTENS the lease");
    }
    if !current {
        say!(out, "this RESUMES a lapsed system");
    }
    // Judged on this reading, so a lapse or check-in that lands before the write goes unseen.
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

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn reading(now: u64, expires: u64) -> LeaseReading {
        LeaseReading {
            now: at(now),
            expires_at: at(expires),
            stop: None,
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
    fn a_lapse_names_a_stop_only_where_the_reading_holds_no_time() {
        let (lapsed, _) = describe(&reading(101, 100)).unwrap();
        assert_eq!(lapsed, "lapsed at 1970-01-01 00:01:40 UTC");
        let (stopped, _) = describe(&reading(101, 0)).unwrap();
        assert_eq!(stopped, "lapsed: no check-in since the last stop");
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
