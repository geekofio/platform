/// Why the store could not do what was asked.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the database refused or could not be reached: {0}")]
    Database(#[from] sqlx::Error),
    #[error("the migrations did not apply: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("the migration record cannot be trusted: {0}")]
    MigrationRecord(String),
    #[error("another session held the migration lock for too long")]
    MigrationBusy,
    #[error(
        "schema geekofio exists with no record of its migrations; an earlier build kept the \
         record in public._sqlx_migrations, so recreate the database"
    )]
    MigrationUnrecorded,
    #[error("the steward has never checked in")]
    NoCheckIn,
    #[error("the period does not fit the database's clock")]
    Period,
    #[error("a stored time is outside the range this clock can hold")]
    Time,
    #[error("a request cannot wait longer than 30 days")]
    Wait,
    #[error("the context nests sets and records more than 32 deep")]
    Depth,
    #[error("the context is longer than 1 MiB")]
    Size,
    #[error("a stored request no longer matches its digest")]
    Altered,
    #[error("another writer held the audit log for too long")]
    Busy,
    #[error(transparent)]
    Audit(#[from] geekofio_audit::AuditError),
    #[error("the {column} of the stored entry {sequence:?} cannot be read back")]
    Row {
        sequence: Option<i64>,
        column: &'static str,
    },
    #[error("entry {sequence} does not fit the database's columns")]
    Unstorable { sequence: u64 },
    #[error("the database did not store entry {sequence} as it was written")]
    NotStored { sequence: u64 },
}
