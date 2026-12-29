//! The stop and the resume, charter 3.6.

use geekofio_store::lease::{self, LeaseState};
use geekofio_store::stop::{self, Stop, StopError, StopId};
use sqlx::PgPool;

use crate::failure::{Failure, confirmed, failed_resume, failed_stop};
use crate::report::Report;
use crate::text::{escape, say, utc};

/// A stop that was written, with the system not read back since.
pub(crate) fn unconfirmed(out: &mut Report<'_>, why: &str) -> Failure {
    say!(
        out,
        "the stop was written. It could not be read back: run `status`."
    );
    Failure::Unconfirmed(format!(
        "not confirmed stopped: {why}\nRunning `stop` again is harmless."
    ))
}

pub(crate) async fn stop(
    pool: &PgPool,
    note: Option<&str>,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    // Nothing is read ahead of the write, so that nothing can hold the stop back.
    say!(out, "stop: stop the system now, until a `resume`");
    confirmed(yes)?;
    out.stopping = true;
    out.sending();
    match stop::stop(pool, note).await {
        Ok(_) => {}
        Err(StopError::AlreadyStopped) => {
            say!(
                out,
                "a stop was already in force, so nothing new was written"
            );
        }
        Err(error) => return Err(failed_stop(error)),
    }
    out.written();
    match lease::read(pool).await.state() {
        LeaseState::Stopped => {
            say!(out, "stopped.");
            // The system is stopped whether or not the details can be read.
            if let Ok(Some(latest)) = stop::latest(pool).await {
                describe(out, &latest);
            }
            say!(
                out,
                "The engine refuses every decision on a lease read from now on, until a \
                 `resume` and a check-in. What was already allowed or approved is not called back."
            );
            Ok(())
        }
        LeaseState::Unreadable(error) => {
            let why = format!("the lease cannot be read: {}", escape(&error.to_string()));
            Err(unconfirmed(out, &why))
        }
        LeaseState::Current | LeaseState::Lapsed | LeaseState::NeverCheckedIn => {
            Err(Failure::Unconfirmed(
                "THE SYSTEM IS NOT STOPPED. No stop reads as in force.\nRun `stop` again."
                    .to_owned(),
            ))
        }
    }
}

/// The stop's number and times, and what was written about it.
pub(crate) fn describe(out: &mut Report<'_>, stop: &Stop) {
    let since = utc(stop.stopped_at);
    match &stop.resumed {
        None => say!(out, "stop {}: in force since {since}", stop.id.0),
        Some(resume) => say!(
            out,
            "stop {}: made {since}, resumed {}",
            stop.id.0,
            utc(resume.resumed_at)
        ),
    }
    if let Some(note) = &stop.note {
        out.field("note", &escape(note), None);
    }
    if let Some(resume) = &stop.resumed {
        out.field("reason", &escape(&resume.reason), None);
    }
}

pub(crate) async fn resume(
    pool: &PgPool,
    id: StopId,
    reason: &str,
    yes: bool,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    let latest = stop::latest(pool).await?;
    let Some(latest) = latest.filter(|latest| latest.resumed.is_none()) else {
        return Err(Failure::Refused(
            "nothing was written: the system is not stopped".to_owned(),
        ));
    };
    describe(out, &latest);
    if latest.id != id {
        return Err(Failure::Refused(format!(
            "nothing was written: the stop in force is {}, not {}. Review it first.",
            latest.id.0, id.0
        )));
    }
    say!(
        out,
        "resume: end stop {}. Charter 3.6 wants a review first. The lease stays lapsed until \
         a check-in.",
        id.0
    );
    confirmed(yes)?;
    out.sending();
    stop::resume(pool, id, reason)
        .await
        .map_err(failed_resume)?;
    out.written();
    match crate::lease::describe(&lease::read(pool).await) {
        Ok((after, _)) => say!(out, "done. lease: {after}"),
        Err(failure) => {
            say!(out, "done.");
            out.unconfirmed(failure);
        }
    }
    Ok(())
}
