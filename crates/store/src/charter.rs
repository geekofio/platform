//! The record of which release of the charter is in force. A person adds to it, nothing changes
//! or removes what is there, and the latest row is the one in force.
//!
//! An error never means that none is recorded.

use sqlx::{PgExecutor, PgPool};

use crate::{StoreError, durable};

/// A release of the charter: its tag, the commit the tag names and the hash of its policy
/// files, as `PolicyFiles::sha256` in `geekofio-gateway` works it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub commit: [u8; 20],
    pub policies: [u8; 32],
}

/// Which record is meant. A later one has a larger number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordId(pub i64);

/// What the record says.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InForce {
    /// No person has recorded one.
    None,
    Recorded {
        version: String,
        commit: [u8; 20],
        policies: [u8; 32],
    },
}

/// The latest record and the database user whose session made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub release: Release,
    pub by: String,
}

/// Why a release was not recorded. Only `Unknown` can have recorded it all the same.
#[derive(Debug, thiserror::Error)]
pub enum AdoptError {
    #[error("the version is not a release tag such as v1.2.3")]
    Version,
    #[error("only the steward records which charter is in force")]
    NotSteward,
    #[error("another writer held the record for too long")]
    Busy,
    #[error("the database refused or could not be reached: {0}")]
    Database(#[source] sqlx::Error),
    #[error("the charter may or may not have been recorded: {0}")]
    Unknown(#[source] sqlx::Error),
}

const ADOPT: &str = "
    insert into geekofio.charter_in_force (charter_version, charter_commit, policies_sha256)
    values ($1, $2, $3)
";

const LATEST: &str = "
    select id, charter_version, charter_commit, policies_sha256
      from geekofio.charter_in_force
     order by id desc
     limit 1
";

// One statement, so that the recorder is the one of the release beside it.
const RECORD: &str = "
    select charter_version, charter_commit, policies_sha256, recorded_by
      from geekofio.charter_in_force
     order by id desc
     limit 1
";

/// Whether `version` is a release tag, `vMAJOR.MINOR.PATCH`.
#[must_use]
pub fn is_release_tag(version: &str) -> bool {
    let Some(numbers) = version.strip_prefix('v') else {
        return false;
    };
    let number = |part: &str| {
        (1..=9).contains(&part.len())
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
    };
    numbers.split('.').count() == 3 && numbers.split('.').all(number)
}

/// Records that `release` is in force from now on. The pool's sessions must be the steward's.
pub async fn adopt(pool: &PgPool, release: &Release) -> Result<(), AdoptError> {
    let mut transaction = durable::begin_bounded(pool, durable::PATIENCE)
        .await
        .map_err(AdoptError::Database)?;
    sqlx::query(ADOPT)
        .bind(&release.version)
        .bind(release.commit.as_slice())
        .bind(release.policies.as_slice())
        .execute(&mut *transaction)
        .await
        .map_err(refusal)?;
    transaction.commit().await.map_err(AdoptError::Unknown)
}

/// The release the latest record names.
pub async fn in_force(executor: impl PgExecutor<'_>) -> Result<InForce, StoreError> {
    Ok(match latest(executor).await? {
        None => InForce::None,
        Some((_, release)) => InForce::Recorded {
            version: release.version,
            commit: release.commit,
            policies: release.policies,
        },
    })
}

/// The release the latest record names, and which record that is.
pub async fn latest(
    executor: impl PgExecutor<'_>,
) -> Result<Option<(RecordId, Release)>, StoreError> {
    type Row = (i64, Option<String>, Option<Vec<u8>>, Option<Vec<u8>>);
    let row = sqlx::query_as::<_, Row>(LATEST)
        .fetch_optional(executor)
        .await?;
    row.map(|(id, version, commit, policies)| Ok((RecordId(id), read(version, commit, policies)?)))
        .transpose()
}

/// The latest record with its recorder, which only the steward and the auditor may read.
pub async fn record(pool: &PgPool) -> Result<Option<Record>, StoreError> {
    type Row = (
        Option<String>,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        Option<String>,
    );
    let row = sqlx::query_as::<_, Row>(RECORD)
        .fetch_optional(pool)
        .await?;
    row.map(|(version, commit, policies, by)| {
        Ok(Record {
            release: read(version, commit, policies)?,
            by: by.ok_or(StoreError::CharterRecord)?,
        })
    })
    .transpose()
}

/// A row's columns as a release, or nothing if any of them is not what the schema holds it to.
pub(crate) fn read(
    version: Option<String>,
    commit: Option<Vec<u8>>,
    policies: Option<Vec<u8>>,
) -> Result<Release, StoreError> {
    let release = || {
        Some(Release {
            version: version.filter(|version| is_release_tag(version))?,
            commit: commit?.try_into().ok()?,
            policies: policies?.try_into().ok()?,
        })
    };
    release().ok_or(StoreError::CharterRecord)
}

fn refusal(error: sqlx::Error) -> AdoptError {
    if durable::timed_out(&error) {
        return AdoptError::Busy;
    }
    let constraint = error
        .as_database_error()
        .and_then(|error| error.constraint());
    match constraint {
        Some("charter_in_force_version") => AdoptError::Version,
        Some("charter_in_force_by_the_steward") => AdoptError::NotSteward,
        _ => AdoptError::Database(error),
    }
}
