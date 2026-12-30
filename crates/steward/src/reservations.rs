//! The open reservations, and the close of a dead one.

use std::time::{Duration, SystemTime};

use geekofio_store::reservation::{self, MIN_CLOSE_AGE, Open, ReservationError, ReservationId};
use sqlx::PgPool;

use crate::failure::{Failure, confirmed, failed_close};
use crate::report::Report;
use crate::text::{escape, money, say, span, utc};

/// The most that one listing shows.
const LISTED: u16 = 50;

fn unread(error: ReservationError) -> Failure {
    match error {
        ReservationError::Ledger(error) => error.into(),
        error => Failure::Database(format!("the reservations could not be read: {error}")),
    }
}

fn age(reservation: &Open, as_of: SystemTime) -> Duration {
    as_of
        .duration_since(reservation.reserved_at)
        .unwrap_or_default()
}

/// The database draws the same line: a reservation exactly the minimum age may be closed.
fn too_young(age: Duration) -> bool {
    age < MIN_CLOSE_AGE
}

fn sum(micros: i64) -> String {
    format!("{} ({micros} millionths)", money(micros))
}

fn print(out: &mut Report<'_>, reservation: &Open, as_of: SystemTime) {
    say!(
        out,
        "reservation {}: {}",
        reservation.id.0,
        sum(reservation.micro_usd)
    );
    out.field("agent", &escape(&reservation.agent), None);
    say!(
        out,
        "  made {}, {} ago",
        utc(reservation.reserved_at),
        span(age(reservation, as_of))
    );
}

/// How many are open and what they hold, on one line.
pub(crate) async fn line(pool: &PgPool) -> Result<String, Failure> {
    let open = reservation::outstanding(pool, 1).await.map_err(unread)?;
    Ok(match open.oldest.first() {
        Some(oldest) => format!(
            "{} holding {}, the oldest made {} ago",
            open.count,
            sum(open.micro_usd),
            span(age(oldest, open.as_of))
        ),
        None => "none".to_owned(),
    })
}

pub(crate) async fn list(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let open = reservation::outstanding(pool, LISTED)
        .await
        .map_err(unread)?;
    if open.oldest.is_empty() {
        say!(out, "no open reservations");
        return Ok(());
    }
    for reservation in &open.oldest {
        print(out, reservation, open.as_of);
    }
    let shown = u64::try_from(open.oldest.len()).unwrap_or(u64::MAX);
    let more = open.count.saturating_sub(shown);
    if more > 0 {
        say!(out, "and {more} more, all newer");
    }
    Ok(())
}

pub(crate) async fn close(
    pool: &PgPool,
    id: ReservationId,
    reason: &str,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let refused = |why: String| Failure::Refused(format!("nothing was written: {why}"));
    let Some(found) = reservation::find(pool, id).await.map_err(unread)? else {
        return Err(refused(format!("there is no reservation {}", id.0)));
    };
    if found.settled {
        return Err(refused(format!("reservation {} is already settled", id.0)));
    }
    let held = found.reservation;
    print(out, &held, found.as_of);
    let old = age(&held, found.as_of);
    if too_young(old) {
        return Err(refused(format!(
            "reservation {} is {} old, and one younger than {} may still be a call in flight",
            id.0,
            span(old),
            span(MIN_CLOSE_AGE)
        )));
    }
    say!(
        out,
        "close: settle reservation {} at no cost and free the {} it holds.",
        id.0,
        money(held.micro_usd)
    );
    say!(
        out,
        "A cost is charged later only if a running process reports it, so a call the provider \
         billed to a process that is gone is never counted."
    );
    say!(
        out,
        "If the call turns out to be alive and the freed room has been spent, the month can end \
         over the cap."
    );
    confirmed(yes)?;
    out.sending();
    reservation::close(pool, id, reason)
        .await
        .map_err(failed_close)?;
    out.written();
    say!(out, "done. reservation {} is closed.", id.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_the_minimum_age_is_old_enough() {
        let just_under = MIN_CLOSE_AGE - Duration::from_micros(1);
        assert!(too_young(just_under));
        assert!(!too_young(MIN_CLOSE_AGE));
    }
}
