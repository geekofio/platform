//! The stop and the resume, charter 3.6.

use geekofio_store::lease::{self, LeaseState};
use geekofio_store::stop::{self, NoteError, Stop, StopId, Written};
use geekofio_store::text;
use sqlx::PgPool;

use crate::connect::ROLE_HOLDER;
use crate::failure::{Failure, confirmed, failed_resume, failed_stop};
use crate::report::Report;
use crate::text::{escape, say, utc};

const CURRENT_ROLE: &str = "select current_user::pg_catalog.text";

const STOPPED_UNTIL: &str = "The engine refuses every decision on a lease read from now on, \
     until a `resume` and a check-in. What was already allowed or approved is not called back.";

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
    let made = stop::stop(pool, note).await.map_err(failed_stop)?;
    out.written();
    if let Some(lost) = made.note_lost {
        let line = lost_note(lost);
        say!(out, "{line}");
        say!(out.notes, "{line}");
    }
    // A role holder reads the stop record, and neither the lease nor what was written.
    let holder = match sqlx::query_scalar::<_, String>(CURRENT_ROLE)
        .fetch_one(pool)
        .await
    {
        Ok(role) => role == ROLE_HOLDER.name,
        Err(error) => return Err(unconfirmed(out, &escape(&error.to_string()))),
    };
    if holder {
        return confirm_from_record(pool, out).await;
    }
    match lease::read(pool).await.state() {
        LeaseState::Stopped => {
            say!(out, "stopped.");
            // The system is stopped whether or not the details can be read.
            if let Ok(Some(latest)) = stop::latest(pool).await {
                let _ = describe(pool, out, &latest).await;
            }
            say!(out, "{STOPPED_UNTIL}");
            Ok(())
        }
        LeaseState::Unreadable(error) => {
            let why = format!("the lease cannot be read: {}", escape(&error.to_string()));
            Err(unconfirmed(out, &why))
        }
        LeaseState::Current | LeaseState::Lapsed | LeaseState::NeverCheckedIn => Err(not_stopped()),
    }
}

async fn confirm_from_record(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    match stop::latest(pool).await {
        Ok(Some(latest)) if latest.resumed.is_none() => {
            say!(out, "stopped.");
            say!(
                out,
                "stop {}: in force since {}",
                latest.id.0,
                utc(latest.stopped_at)
            );
            say!(out, "{STOPPED_UNTIL}");
            Ok(())
        }
        Ok(_) => Err(not_stopped()),
        Err(error) => {
            let why = format!(
                "the stop record cannot be read: {}",
                escape(&error.to_string())
            );
            Err(unconfirmed(out, &why))
        }
    }
}

fn not_stopped() -> Failure {
    Failure::Unconfirmed(
        "THE SYSTEM IS NOT STOPPED. No stop reads as in force.\nRun `stop` again.".to_owned(),
    )
}

fn lost_note(lost: NoteError) -> String {
    match lost {
        NoteError::Unknown(error) => format!(
            "THE NOTE MAY NOT HAVE BEEN KEPT: the commit failed: {}\n\
             A second stop was written without the note. An earlier stop may hold it.",
            escape(&error.to_string())
        ),
        lost => format!("THE NOTE WAS NOT KEPT: {}", escape(&lost.to_string())),
    }
}

/// The stop's number and times, and what was written about it. Fails if a text that may still
/// be there cannot be read.
pub(crate) async fn describe(
    pool: &PgPool,
    out: &mut Report<'_>,
    stop: &Stop,
) -> Result<(), Failure> {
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
    let mut read = Ok(());
    match stop.note {
        Some(note) => read = written(pool, out, "note", note).await,
        None if stop.resumed.is_none() => match stop::unresumed_note_before(pool, stop.id).await {
            Ok(Some((earlier, note))) => {
                say!(out, "  from stop {}, never resumed:", earlier.0);
                read = written(pool, out, "note", note).await;
            }
            Ok(None) => {}
            Err(error) => {
                say!(out, "  the stop before this one CANNOT BE READ");
                read = Err(error.into());
            }
        },
        None => {}
    }
    if let Some(resume) = &stop.resumed {
        read = read.and(written(pool, out, "reason", resume.reason).await);
    }
    read
}

async fn written(
    pool: &PgPool,
    out: &mut Report<'_>,
    label: &str,
    words: Written,
) -> Result<(), Failure> {
    match text::read(pool, words.text).await {
        Ok(Some(body)) => {
            out.field(label, &escape(&body), None);
            Ok(())
        }
        Ok(None) => {
            say!(out, "  {label:<10}[the text has been deleted]");
            Ok(())
        }
        Err(error) => {
            say!(out, "  {label:<10}[CANNOT BE READ]");
            Err(error.into())
        }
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
    describe(pool, out, &latest).await?;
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
