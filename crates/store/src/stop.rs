//! The steward's stop, charter 3.6. Only a resume with a written reason ends one, and it renews
//! no lease.

use std::time::SystemTime;

use sqlx::PgPool;

use crate::time::from_micros;
use crate::{StoreError, durable};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopId(pub i64);

/// The latest stop and, if it is over, how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub id: StopId,
    pub stopped_at: SystemTime,
    pub note: Option<String>,
    /// `None` while the system is stopped.
    pub resumed: Option<Resume>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    pub resumed_at: SystemTime,
    pub reason: String,
}

/// Why nothing was stopped. Only `Unknown` can have written the stop all the same.
#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error("the system is already stopped")]
    AlreadyStopped,
    #[error("a note must not be blank")]
    NoteBlank,
    #[error("a note cannot be longer than 500 characters")]
    NoteTooLong,
    #[error("a note must be one line with no control or invisible characters")]
    NoteUnprintable,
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
    #[error("a resume needs a reason")]
    ReasonMissing,
    #[error("a reason cannot be longer than 1000 characters")]
    ReasonTooLong,
    #[error("a reason must be one line with no control or invisible characters")]
    ReasonUnprintable,
    #[error("another writer held the stop record for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
    #[error("the resume may or may not have been written: {0}")]
    Unknown(#[source] sqlx::Error),
}

const STOP: &str = "insert into geekofio.steward_stop (note) values ($1) returning id";

const RESUME: &str = "insert into geekofio.steward_resume (stop_id, reason) values ($1, $2)";

const LATEST: &str = "
    select s.id,
           (pg_catalog.extract('epoch', s.stopped_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           s.note,
           (pg_catalog.extract('epoch', r.resumed_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           r.reason
      from geekofio.steward_stop s
      left join geekofio.steward_resume r on r.stop_id operator(pg_catalog.=) s.id
     order by s.id desc
     limit 1
";

/// SQLSTATE `character_not_in_repertoire`, which a NUL in a text raises.
const UNSTORABLE_CHARACTER: &str = "22021";

/// Stops the system. From the commit on, every lease reading refuses.
pub async fn stop(pool: &PgPool, note: Option<&str>) -> Result<StopId, StopError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE)
        .await
        .map_err(StopError::Database)?;
    let id = sqlx::query_scalar(STOP)
        .bind(note)
        .fetch_one(&mut *transaction)
        .await
        .map_err(stop_refusal)?;
    transaction.commit().await.map_err(StopError::Unknown)?;
    Ok(StopId(id))
}

/// Ends `stop`, the one the steward reviewed. The steward still has to check in.
pub async fn resume(pool: &PgPool, stop: StopId, reason: &str) -> Result<(), ResumeError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE)
        .await
        .map_err(ResumeError::Database)?;
    sqlx::query(RESUME)
        .bind(stop.0)
        .bind(reason)
        .execute(&mut *transaction)
        .await
        .map_err(resume_refusal)?;
    transaction.commit().await.map_err(ResumeError::Unknown)
}

/// The latest stop, or `None` if there has never been one.
pub async fn latest(pool: &PgPool) -> Result<Option<Stop>, StoreError> {
    type Columns = (i64, i64, Option<String>, Option<i64>, Option<String>);
    let row = sqlx::query_as::<_, Columns>(LATEST)
        .fetch_optional(pool)
        .await?;
    let Some((id, stopped_at, note, resumed_at, reason)) = row else {
        return Ok(None);
    };
    let time = |micros| from_micros(micros).ok_or(StoreError::Time);
    let resumed = match resumed_at.zip(reason) {
        Some((at, reason)) => Some(Resume {
            resumed_at: time(at)?,
            reason,
        }),
        None => None,
    };
    Ok(Some(Stop {
        id: StopId(id),
        stopped_at: time(stopped_at)?,
        note,
        resumed,
    }))
}

/// The constraint that refused, or the SQLSTATE where there is none.
fn refused_by(error: &sqlx::Error) -> Option<String> {
    let error = error.as_database_error()?;
    match error.constraint() {
        Some(constraint) => Some(constraint.to_owned()),
        None => error.code().map(Into::into),
    }
}

fn stop_refusal(error: sqlx::Error) -> StopError {
    if durable::timed_out(&error) {
        return StopError::Busy;
    }
    match refused_by(&error).as_deref() {
        Some("steward_stop_not_stopped") => StopError::AlreadyStopped,
        Some("steward_stop_note_given") => StopError::NoteBlank,
        Some("steward_stop_note_length") => StopError::NoteTooLong,
        Some("steward_stop_note_printable" | UNSTORABLE_CHARACTER) => StopError::NoteUnprintable,
        _ => StopError::Database(error),
    }
}

fn resume_refusal(error: sqlx::Error) -> ResumeError {
    if durable::timed_out(&error) {
        return ResumeError::Busy;
    }
    match refused_by(&error).as_deref() {
        Some("steward_resume_pkey") => ResumeError::NotStopped,
        Some("steward_resume_latest_stop") => ResumeError::Superseded,
        Some("steward_resume_reason_given") => ResumeError::ReasonMissing,
        Some("steward_resume_reason_length") => ResumeError::ReasonTooLong,
        Some("steward_resume_reason_printable" | UNSTORABLE_CHARACTER) => {
            ResumeError::ReasonUnprintable
        }
        _ => ResumeError::Database(error),
    }
}
