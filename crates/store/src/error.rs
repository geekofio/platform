/// Why the store could not do what was asked.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the database refused or could not be reached: {0}")]
    Database(#[from] sqlx::Error),
    #[error("the migrations did not apply: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("the steward has never checked in")]
    NoCheckIn,
    #[error("the lease period does not fit the database's clock")]
    Period,
    #[error("a stored time is outside the range this clock can hold")]
    Time,
}
