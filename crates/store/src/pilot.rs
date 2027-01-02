//! The record that the pilot has ended, charter 3.4. A person writes it once, and nothing
//! changes or removes it.
//!
//! The pilot has ended only on [`Pilot::Ended`]. An error means it has not.

use std::time::SystemTime;

use sqlx::{PgExecutor, PgPool};

use crate::time::from_micros;
use crate::{StoreError, Transaction, durable};

/// What the record says.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pilot {
    /// No person has recorded the end.
    Running,
    Ended(Ending),
}

/// The record, which only reading its row makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ending {
    at: SystemTime,
}

impl Ending {
    #[must_use]
    pub fn at(&self) -> SystemTime {
        self.at
    }
}

/// What the person recording the end confirms. The database takes only all four.
#[derive(Debug, Clone, Copy)]
pub struct Confirmations {
    pub legal_entity_exists: bool,
    pub insured: bool,
    /// Directly or through an employer of record, where the workers are.
    pub may_lawfully_employ: bool,
    /// Against the measures in charter 5.7, pass or fail.
    pub results_published: bool,
}

/// Why the end was not recorded. Only `Unknown` can have recorded it all the same.
#[derive(Debug, thiserror::Error)]
pub enum EndError {
    #[error("the end of the pilot is already recorded")]
    AlreadyEnded,
    #[error("all four must be confirmed")]
    Unconfirmed,
    #[error("only the steward records the end of the pilot")]
    NotSteward,
    #[error("this store is a test instance's, which records no end of a pilot")]
    TestInstance,
    #[error("another writer held the record for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
    #[error("the end of the pilot may or may not have been recorded: {0}")]
    Unknown(#[source] sqlx::Error),
}

const END: &str = "
    insert into geekofio.pilot_end
        (legal_entity_exists, insured, may_lawfully_employ, results_published)
    values ($1, $2, $3, $4)
";

// Two rows are enough to show that there is more than one.
const READ: &str = "
    select (pg_catalog.extract('epoch', ended_at)
               operator(pg_catalog.*) 1000000::pg_catalog.numeric)::pg_catalog.int8,
           legal_entity_exists and insured and may_lawfully_employ and results_published
      from geekofio.pilot_end
     limit 2
";

const RECORDED_BY: &str = "select ended_by from geekofio.pilot_end";

/// Records that the pilot has ended. The pool's sessions must be the steward's.
pub async fn end(pool: &PgPool, confirmations: Confirmations) -> Result<(), EndError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE)
        .await
        .map_err(EndError::Database)?;
    sqlx::query(END)
        .bind(confirmations.legal_entity_exists)
        .bind(confirmations.insured)
        .bind(confirmations.may_lawfully_employ)
        .bind(confirmations.results_published)
        .execute(&mut *transaction)
        .await
        .map_err(refusal)?;
    transaction.commit().await.map_err(EndError::Unknown)
}

/// Whether the pilot has ended. An error means it has not: nothing that waits for the end may
/// go ahead on one.
pub async fn ended(pool: &PgPool) -> Result<Pilot, StoreError> {
    read(pool).await
}

/// [`ended`] inside `transaction`, which cannot commit after an error here.
pub async fn ended_in(transaction: &mut Transaction) -> Result<Pilot, StoreError> {
    let doubted = transaction.doubt();
    let pilot = read(&mut **transaction).await;
    transaction.settle(doubted, pilot.is_ok());
    pilot
}

/// The database user whose session recorded the end. The steward and the auditor may read it,
/// and it is an error when there is no record.
pub async fn recorded_by(pool: &PgPool) -> Result<String, StoreError> {
    Ok(sqlx::query_scalar(RECORDED_BY).fetch_one(pool).await?)
}

async fn read(executor: impl PgExecutor<'_>) -> Result<Pilot, StoreError> {
    let rows = sqlx::query_as::<_, (i64, Option<bool>)>(READ)
        .fetch_all(executor)
        .await?;
    match rows.as_slice() {
        [] => Ok(Pilot::Running),
        [(at, Some(true))] => Ok(Pilot::Ended(Ending {
            at: from_micros(*at).ok_or(StoreError::Time)?,
        })),
        _ => Err(StoreError::PilotRecord),
    }
}

fn refusal(error: sqlx::Error) -> EndError {
    if durable::timed_out(&error) {
        return EndError::Busy;
    }
    let constraint = error
        .as_database_error()
        .and_then(|error| error.constraint());
    match constraint {
        Some("pilot_end_once") => EndError::AlreadyEnded,
        Some(
            "pilot_end_entity_exists"
            | "pilot_end_insured"
            | "pilot_end_may_employ"
            | "pilot_end_results_published",
        ) => EndError::Unconfirmed,
        Some("pilot_end_by_the_steward") => EndError::NotSteward,
        Some("pilot_end_not_on_a_test_instance") => EndError::TestInstance,
        _ => EndError::Database(error),
    }
}
