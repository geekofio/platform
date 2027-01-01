//! The stop and the resume, charter 3.6.

use geekofio_store::gate::{self, Session};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::stop::{self, NoteError, Stop, StopId, Written};
use geekofio_store::text;
use sqlx::PgPool;

use crate::failure::{Failure, confirmed, failed_resume, failed_stop};
use crate::report::Report;
use crate::text::{escape, say, span, utc};

const STOPPED_UNTIL: &str = "The engine refuses every decision on a lease read from now on, \
     until a `resume` and a check-in. What was already allowed or approved is not called back.";

/// A stop that was written, with the system not read back since.
pub(crate) fn unconfirmed(out: &mut Report<'_>, why: &str) -> Failure {
    let next = if out.holder {
        "ask the steward to run `status`"
    } else {
        "run `status`"
    };
    say!(
        out,
        "the stop was written. It could not be read back: {next}."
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
    // After the write, so that nothing stands ahead of it.
    if let Ok(sessions) = gate::sessions(pool).await {
        held(out, &sessions);
    }
    if let Some(lost) = made.note_lost {
        let line = lost_note(lost);
        say!(out, "{line}");
        say!(out.notes, "{line}");
    }
    // A role holder reads the stop record, and neither the lease nor what was written.
    if out.holder {
        say!(
            out,
            "written as geekofio_role_holder: this login cannot become geekofio_steward."
        );
        return confirm_from_record(pool, out).await;
    }
    match lease::read(pool).await.state() {
        LeaseState::Stopped => {
            say!(out, "stopped.");
            // On the screen before the listing, which can take long.
            out.show();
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
        // Another's stop in flight does not make this one.
        LeaseState::Current
        | LeaseState::Lapsed
        | LeaseState::NeverCheckedIn
        | LeaseState::StopInFlight => Err(not_stopped()),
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

/// One line for each other session on the locks, and what ends one that stays.
pub(crate) fn held(out: &mut Report<'_>, sessions: &[Session]) {
    for session in sessions {
        let lock = if session.stop_lock {
            "the stop lock"
        } else {
            "the lock of check-ins and resumes"
        };
        let process = session
            .process
            .map_or_else(|| "unknown".to_owned(), |process| process.to_string());
        match session.waiting {
            Some(waited) => say!(
                out,
                "waiting on {lock}: process {process}, for {}",
                span(waited)
            ),
            None => say!(
                out,
                "HOLDS {lock}: process {process}. If it stays, a superuser can end it: \
                 select pg_terminate_backend({process})"
            ),
        }
        // A role's name is stored text, and one that wraps must not pass for the tool's words.
        let login = session.login.as_deref().unwrap_or("unknown");
        out.field("login", &escape(login), None);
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

/// What was written about the latest stop: every stop in force and its note, or how the last
/// one was resumed. Fails if a text that may still be there cannot be read.
pub(crate) async fn describe(
    pool: &PgPool,
    out: &mut Report<'_>,
    stop: &Stop,
) -> Result<(), Failure> {
    let Some(resume) = &stop.resumed else {
        return in_force(pool, out).await;
    };
    say!(
        out,
        "stop {}: made {}, resumed {}",
        stop.id.0,
        utc(stop.stopped_at),
        utc(resume.resumed_at)
    );
    let mut read = Ok(());
    if let Some(note) = stop.note {
        read = written(pool, out, "note", note).await;
    }
    read.and(written(pool, out, "reason", resume.reason).await)
}

/// Every stop a resume would end, oldest first, and what that resume is to name. None is left
/// out, since a resume ends them all.
async fn in_force(pool: &PgPool, out: &mut Report<'_>) -> Result<(), Failure> {
    let standing = match stop::in_force(pool).await {
        Ok(standing) => standing,
        Err(error) => {
            say!(out, "  the stops in force and their notes [CANNOT BE READ]");
            return Err(error.into());
        }
    };
    for stop in &standing.stops {
        let by = match stop.by_role.as_deref() {
            Some("geekofio_steward") => ", by the steward",
            Some("geekofio_role_holder") => ", by a role holder",
            Some(_) => ", by another writer",
            None => "",
        };
        say!(
            out,
            "stop {}: in force since {}{by}",
            stop.id.0,
            utc(stop.stopped_at)
        );
        match (&stop.note, &stop.body) {
            (Some(_), Some(body)) => {
                out.field("note", &escape(body), None);
            }
            (Some(_), None) => {
                say!(out, "  {:<10}[the text has been deleted]", "note");
            }
            (None, _) => {
                say!(out, "  {:<10}none", "note");
            }
        }
    }
    if let Some(latest) = standing.stops.last() {
        say!(
            out,
            "  stops recorded: {}. After reviewing them: resume {} --seen {}",
            standing.recorded,
            latest.id.0,
            standing.recorded
        );
    }
    Ok(())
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
    seen: i64,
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
    // `seen` is what the steward read, never a count taken here.
    stop::resume(pool, id, seen, reason)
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
