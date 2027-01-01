//! The stop, charter 3.6. Only the steward's resume with a written reason ends one, and it
//! renews no lease. Notes and reasons are kept where they can be deleted, charter 3.7.

use std::time::SystemTime;

use sqlx::{PgConnection, PgPool};

use crate::text::{self, Fingerprint, TextError, TextId};
use crate::time::from_micros;
use crate::{StoreError, durable};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopId(pub i64);

/// What was written with a stop or a resume. [`text::read`] gives it to the steward until it is
/// deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    pub text: TextId,
    pub fingerprint: Fingerprint,
}

/// The latest stop and, if it is over, how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub id: StopId,
    pub stopped_at: SystemTime,
    pub note: Option<Written>,
    /// `None` while the system is stopped.
    pub resumed: Option<Resume>,
    /// How many stops there had been when this was read. A resume names it.
    pub recorded: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    pub resumed_at: SystemTime,
    pub reason: Written,
}

/// A stop that was made.
#[derive(Debug)]
pub struct Stopped {
    pub id: StopId,
    /// Why the stop was recorded without the note it was given. With [`NoteError::Unknown`], an
    /// earlier stop may hold it, which [`in_force`] reads.
    pub note_lost: Option<NoteError>,
}

/// Why a note was not kept with its stop.
#[derive(Debug, thiserror::Error)]
pub enum NoteError {
    #[error("a note must not be blank")]
    Blank,
    #[error("a note cannot be longer than 500 characters")]
    TooLong,
    #[error("a note must be one line with no control or invisible characters")]
    Unprintable,
    #[error("another writer held the stop record or the text for too long")]
    Busy,
    #[error("the text could not be kept: {0}")]
    Text(#[source] TextError),
    #[error(transparent)]
    Store(StoreError),
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
    #[error("the commit failed, so the note may or may not have been kept: {0}")]
    Unknown(#[source] sqlx::Error),
}

/// Why nothing was stopped. Only `Unknown` can have written the stop all the same.
#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error("another writer held the stop record for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
    #[error("the stop may or may not have been written: {0}")]
    Unknown(#[source] sqlx::Error),
}

/// Why nothing was resumed. Only `Unknown` can have written the resume all the same.
#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    #[error("that stop is already over")]
    NotStopped,
    #[error("the stop being resumed is not the latest one")]
    Superseded,
    #[error("stops were recorded that the review did not count: run `status` and review them")]
    Unseen,
    #[error("a resume needs a reason")]
    ReasonMissing,
    #[error("a reason cannot be longer than 1000 characters")]
    ReasonTooLong,
    #[error("a reason must be one line with no control or invisible characters")]
    ReasonUnprintable,
    #[error("another writer held the stop record or the text for too long")]
    Busy,
    #[error("the reason could not be kept: {0}")]
    Text(#[source] TextError),
    #[error(transparent)]
    Store(StoreError),
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
    #[error("the resume may or may not have been written: {0}")]
    Unknown(#[source] sqlx::Error),
}

const STOP: &str = "
    insert into geekofio.steward_stop (text_id, fingerprint) values ($1, $2) returning id
";

const RESUME: &str = "
    insert into geekofio.steward_resume (stop_id, stops_reviewed, text_id, fingerprint)
    values ($1, $2, $3, $4)
";

const LATEST: &str = "
    select s.id,
           (pg_catalog.extract('epoch', s.stopped_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           s.text_id,
           s.fingerprint,
           (pg_catalog.extract('epoch', r.resumed_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           r.text_id,
           r.fingerprint,
           (select pg_catalog.count(*) from geekofio.steward_stop)
      from geekofio.steward_stop s
      left join geekofio.steward_resume r on r.stop_id operator(pg_catalog.=) s.id
     order by s.id desc
     limit 1
";

// The stops no resume covers, since a resume covers every stop up to the one it names. One
// statement, so that the count and the list are of one moment.
const IN_FORCE: &str = "
    select s.id,
           (pg_catalog.extract('epoch', s.stopped_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           s.by_role, s.text_id, s.fingerprint, t.body,
           (select pg_catalog.count(*) from geekofio.steward_stop)
      from geekofio.steward_stop s
      left join geekofio.kept_text t on t.id operator(pg_catalog.=) s.text_id
     where s.id operator(pg_catalog.>) coalesce(
               (select r.stop_id from geekofio.steward_resume r order by r.stop_id desc limit 1),
               0)
     order by s.id
";

// Stops are only added, so a listing that timed out once would time out for good. Past a
// connection's own limit on a statement, and inside the 60 seconds the steward's command takes.
const LISTING: &str = "select pg_catalog.set_config('statement_timeout', '45s', true)";

/// SQLSTATE `character_not_in_repertoire`, which a NUL in a text raises.
const UNSTORABLE_CHARACTER: &str = "22021";

/// Stops the system, or records another stop of a stopped one. From the commit on, every lease
/// reading refuses.
///
/// The note never holds the stop back: if the two cannot be written together, the stop is
/// written alone and [`Stopped::note_lost`] says why.
pub async fn stop(pool: &PgPool, note: Option<&str>) -> Result<Stopped, StopError> {
    let note_lost = match note {
        Some(note) => match stop_with(pool, note).await {
            Ok(id) => {
                return Ok(Stopped {
                    id,
                    note_lost: None,
                });
            }
            Err(lost) => Some(lost),
        },
        None => None,
    };
    match stop_alone(pool).await {
        Ok(id) => Ok(Stopped { id, note_lost }),
        Err(error) => Err(match note_lost {
            // The first try may have been written.
            Some(NoteError::Unknown(first)) => StopError::Unknown(first),
            _ => error,
        }),
    }
}

async fn stop_with(pool: &PgPool, note: &str) -> Result<StopId, NoteError> {
    let mut transaction = crate::transaction(pool).await.map_err(NoteError::Store)?;
    let (text, fingerprint) = text::keep_in(&mut transaction, note)
        .await
        .map_err(|error| match error {
            TextError::TooLong => NoteError::TooLong,
            TextError::Busy => NoteError::Busy,
            TextError::Database(error) => note_refusal(error),
            error @ TextError::Key => NoteError::Text(error),
        })?;
    let written = Written { text, fingerprint };
    let id = insert_stop(&mut transaction, Some(written))
        .await
        .map_err(note_refusal)?;
    transaction.commit().await.map_err(|error| match error {
        StoreError::Database(error) => NoteError::Unknown(error),
        error => NoteError::Store(error),
    })?;
    Ok(id)
}

async fn stop_alone(pool: &PgPool) -> Result<StopId, StopError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE)
        .await
        .map_err(StopError::Database)?;
    let id =
        insert_stop(&mut transaction, None).await.map_err(|error| {
            match durable::timed_out(&error) {
                true => StopError::Busy,
                false => StopError::Database(error),
            }
        })?;
    transaction.commit().await.map_err(StopError::Unknown)?;
    Ok(id)
}

async fn insert_stop(
    transaction: &mut PgConnection,
    note: Option<Written>,
) -> Result<StopId, sqlx::Error> {
    sqlx::query_scalar(STOP)
        .bind(note.map(|note| note.text.0))
        .bind(note.map(|note| note.fingerprint.0.to_vec()))
        .fetch_one(&mut *transaction)
        .await
        .map(StopId)
}

/// Ends `stop`, the latest, and every stop before it. `reviewed` is [`Stop::recorded`] as the
/// steward saw it, and any stop since refuses the resume. The steward still has to check in.
/// Without its reason kept, nothing is resumed.
pub async fn resume(
    pool: &PgPool,
    stop: StopId,
    reviewed: i64,
    reason: &str,
) -> Result<(), ResumeError> {
    let mut transaction = crate::transaction(pool)
        .await
        .map_err(|error| match error {
            StoreError::Database(error) => ResumeError::Database(error),
            error => ResumeError::Store(error),
        })?;
    let (text, fingerprint) = text::keep_in(&mut transaction, reason)
        .await
        .map_err(|error| match error {
            TextError::TooLong => ResumeError::ReasonTooLong,
            TextError::Busy => ResumeError::Busy,
            TextError::Database(error) => resume_refusal(error),
            error @ TextError::Key => ResumeError::Text(error),
        })?;
    sqlx::query(RESUME)
        .bind(stop.0)
        .bind(reviewed)
        .bind(text.0)
        .bind(fingerprint.0.to_vec())
        .execute(&mut *transaction)
        .await
        .map_err(resume_refusal)?;
    transaction.commit().await.map_err(|error| match error {
        StoreError::Database(error) => ResumeError::Unknown(error),
        error => ResumeError::Store(error),
    })
}

/// The latest stop, or `None` if there has never been one.
pub async fn latest(pool: &PgPool) -> Result<Option<Stop>, StoreError> {
    type Columns = (
        i64,
        i64,
        Option<i64>,
        Option<Vec<u8>>,
        Option<i64>,
        Option<i64>,
        Option<Vec<u8>>,
        i64,
    );
    let row = sqlx::query_as::<_, Columns>(LATEST)
        .fetch_optional(pool)
        .await?;
    let Some((id, stopped_at, note, note_print, resumed_at, reason, reason_print, recorded)) = row
    else {
        return Ok(None);
    };
    let time = |micros| from_micros(micros).ok_or(StoreError::Time);
    let resumed = match resumed_at {
        Some(at) => Some(Resume {
            resumed_at: time(at)?,
            reason: written(reason, reason_print)?.ok_or(unreadable("text_id"))?,
        }),
        None => None,
    };
    Ok(Some(Stop {
        id: StopId(id),
        stopped_at: time(stopped_at)?,
        note: written(note, note_print)?,
        resumed,
        recorded,
    }))
}

/// A stop that no resume has ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub id: StopId,
    pub stopped_at: SystemTime,
    /// The database role it was made as, or `None` for a stop from before that was recorded.
    pub by_role: Option<String>,
    pub note: Option<Written>,
    /// The note's words, or `None` where they were deleted or the role may not read them.
    pub body: Option<String>,
}

/// Every stop in force, the oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InForce {
    pub stops: Vec<Standing>,
    /// How many stops there had been, which a resume of these names. Zero where none is in
    /// force.
    pub recorded: i64,
}

/// The stops in force and their notes. The pool must hold the steward's role.
pub async fn in_force(pool: &PgPool) -> Result<InForce, StoreError> {
    type Columns = (
        i64,
        i64,
        Option<String>,
        Option<i64>,
        Option<Vec<u8>>,
        Option<String>,
        i64,
    );
    let mut transaction = durable::snapshot(pool).await?;
    sqlx::query(LISTING).execute(&mut *transaction).await?;
    let rows = sqlx::query_as::<_, Columns>(IN_FORCE)
        .fetch_all(&mut *transaction)
        .await?;
    transaction.rollback().await?;
    let recorded = rows.first().map_or(0, |row| row.6);
    let stops = rows
        .into_iter()
        .map(|(id, stopped_at, by_role, note, print, body, _)| {
            Ok(Standing {
                id: StopId(id),
                stopped_at: from_micros(stopped_at).ok_or(StoreError::Time)?,
                by_role,
                note: written(note, print)?,
                body,
            })
        })
        .collect::<Result<_, StoreError>>()?;
    Ok(InForce { stops, recorded })
}

fn written(text: Option<i64>, fingerprint: Option<Vec<u8>>) -> Result<Option<Written>, StoreError> {
    match (text, fingerprint) {
        (None, None) => Ok(None),
        (Some(text), Some(fingerprint)) => Ok(Some(Written {
            text: TextId(text),
            fingerprint: Fingerprint(
                fingerprint
                    .try_into()
                    .map_err(|_| unreadable("fingerprint"))?,
            ),
        })),
        _ => Err(unreadable("text_id")),
    }
}

fn unreadable(column: &'static str) -> StoreError {
    StoreError::Row {
        sequence: None,
        column,
    }
}

/// The constraint that refused, or the SQLSTATE where there is none.
fn refused_by(error: &sqlx::Error) -> Option<String> {
    let error = error.as_database_error()?;
    match error.constraint() {
        Some(constraint) => Some(constraint.to_owned()),
        None => error.code().map(Into::into),
    }
}

fn note_refusal(error: sqlx::Error) -> NoteError {
    if durable::timed_out(&error) {
        return NoteError::Busy;
    }
    match refused_by(&error).as_deref() {
        Some("steward_stop_note_given") => NoteError::Blank,
        Some("steward_stop_note_length") => NoteError::TooLong,
        Some("steward_stop_note_printable" | UNSTORABLE_CHARACTER) => NoteError::Unprintable,
        _ => NoteError::Database(error),
    }
}

fn resume_refusal(error: sqlx::Error) -> ResumeError {
    if durable::timed_out(&error) {
        return ResumeError::Busy;
    }
    match refused_by(&error).as_deref() {
        Some("steward_resume_pkey") => ResumeError::NotStopped,
        Some("steward_resume_latest_stop") => ResumeError::Superseded,
        Some("steward_resume_all_stops_reviewed") => ResumeError::Unseen,
        Some("steward_resume_reason_given") => ResumeError::ReasonMissing,
        Some("steward_resume_reason_length") => ResumeError::ReasonTooLong,
        Some("steward_resume_reason_printable" | UNSTORABLE_CHARACTER) => {
            ResumeError::ReasonUnprintable
        }
        _ => ResumeError::Database(error),
    }
}
