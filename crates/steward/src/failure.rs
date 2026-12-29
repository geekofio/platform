//! Why a command did not finish.

use geekofio_store::StoreError;
use geekofio_store::ledger::LedgerError;
use sqlx::postgres::{PgDatabaseError, PgSeverity};

use crate::text::escape;
use crate::{REFUSED, UNCONFIRMED, UNTRUSTED, USAGE};

/// Text in a variant that came from the database is escaped already.
#[derive(Debug)]
pub(crate) enum Failure {
    Refused(String),
    Usage(String),
    Database(String),
    /// A `stop` that may not have stopped anything.
    Unconfirmed(String),
}

impl Failure {
    pub(crate) fn report(self) -> (u8, String) {
        let (code, message) = match self {
            Self::Refused(message) => (REFUSED, message),
            Self::Usage(message) => (USAGE, message),
            Self::Database(message) => (UNTRUSTED, message),
            Self::Unconfirmed(message) => (UNCONFIRMED, message),
        };
        (code, format!("{message}\n"))
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        let Some(server) = error.as_database_error() else {
            return Self::Database(format!(
                "the database could not be reached: {}",
                escape(&error.to_string())
            ));
        };
        let message = escape(server.message());
        // Class 23 is a rule of the schema turning a write down.
        match server.code() {
            Some(code) if code.starts_with("23") => {
                Self::Refused(format!("the database refused: {message}"))
            }
            _ => Self::Database(format!("the database failed: {message}")),
        }
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Database(error) => error.into(),
            StoreError::ApprovalBusy | StoreError::AgentBusy => busy(),
            error @ (StoreError::Audit(_) | StoreError::Row { .. } | StoreError::Time) => {
                Self::Database(escape(&error.to_string()))
            }
            error => Self::Refused(escape(&error.to_string())),
        }
    }
}

impl From<LedgerError> for Failure {
    fn from(error: LedgerError) -> Self {
        match error {
            LedgerError::Database(error) => error.into(),
            LedgerError::Busy => busy(),
            error => Self::Refused(error.to_string()),
        }
    }
}

/// For a write that gave up waiting for a lock and was rolled back. A read says its own.
fn busy() -> Failure {
    Failure::Refused("the database is busy: nothing was written, run it again".to_owned())
}

/// A command that writes stops here without `--yes`.
pub(crate) fn confirmed(yes: bool) -> Result<(), Failure> {
    if yes {
        Ok(())
    } else {
        Err(Failure::Refused(
            "nothing was written: add --yes to do this".to_owned(),
        ))
    }
}

/// A failure of the write itself, after which the database may or may not hold it.
pub(crate) fn unsure(failure: impl Into<Failure>) -> Failure {
    match failure.into() {
        Failure::Database(message) => Failure::Database(format!(
            "{message}\nthe write may or may not have happened: check before running it again"
        )),
        failure => failure,
    }
}

/// Whether the failure of a write shows that it did not happen. An `ERROR` from the server
/// rolls its transaction back, and a pool that gives no connection has sent nothing. A `FATAL`
/// can follow a commit.
fn wrote_nothing(error: &StoreError) -> bool {
    match error {
        StoreError::Database(sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed) => true,
        StoreError::Database(error) => error
            .as_database_error()
            .and_then(|server| server.try_downcast_ref::<PgDatabaseError>())
            .is_some_and(|server| matches!(server.severity(), PgSeverity::Error)),
        _ => false,
    }
}

/// Why a `stop` was not written, or may not have been.
pub(crate) fn failed_stop(error: StoreError) -> Failure {
    let certain = wrote_nothing(&error);
    match Failure::from(error) {
        Failure::Database(why) | Failure::Refused(why) if certain => {
            Failure::Refused(format!("{why}\nnothing was written: run `stop` again"))
        }
        failure => unsure_stop(failure),
    }
}

/// [`unsure`] for `stop`, which is always safe to run again.
pub(crate) fn unsure_stop(failure: impl Into<Failure>) -> Failure {
    match failure.into() {
        Failure::Database(message) => Failure::Unconfirmed(format!(
            "{message}\nthe stop may or may not have been written: run `stop` again"
        )),
        failure => failure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_database_failure_leaves_a_write_unsure() {
        let lost = unsure(sqlx::Error::PoolTimedOut).report();
        assert_eq!(lost.0, UNTRUSTED);
        assert!(lost.1.contains("may or may not"), "{}", lost.1);
        let refused = unsure(LedgerError::WouldOverdraw).report();
        assert_eq!(
            refused,
            (REFUSED, "the account does not hold enough\n".to_owned())
        );
        assert_eq!(
            unsure_stop(sqlx::Error::PoolTimedOut).report().0,
            UNCONFIRMED
        );
        assert_eq!(unsure_stop(LedgerError::WouldOverdraw).report().0, REFUSED);
    }

    #[test]
    fn a_stop_is_known_unwritten_only_where_nothing_can_have_committed() {
        let lost = || std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let report = |error: sqlx::Error| failed_stop(error.into()).report();
        let (code, why) = report(sqlx::Error::PoolTimedOut);
        assert_eq!(code, REFUSED);
        assert!(
            why.contains("nothing was written: run `stop` again"),
            "{why}"
        );
        assert_eq!(report(sqlx::Error::PoolClosed).0, REFUSED);
        let (code, why) = report(sqlx::Error::Io(lost()));
        assert_eq!(code, UNCONFIRMED);
        assert!(why.contains("may or may not"), "{why}");
        // Nothing but what is shown to be unwritten counts as it.
        assert_eq!(failed_stop(StoreError::Time).report().0, UNCONFIRMED);
    }

    #[test]
    fn what_cannot_be_trusted_is_not_a_refusal() {
        assert_eq!(Failure::from(StoreError::Time).report().0, UNTRUSTED);
        assert_eq!(Failure::from(StoreError::Altered).report().0, REFUSED);
        assert_eq!(
            Failure::Usage(String::new()).report(),
            (USAGE, "\n".to_owned())
        );
    }
}
