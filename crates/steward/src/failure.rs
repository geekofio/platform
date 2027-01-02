//! Why a command did not finish.

use geekofio_store::StoreError;
use geekofio_store::charter::AdoptError;
use geekofio_store::ledger::LedgerError;
use geekofio_store::pilot::EndError;
use geekofio_store::reservation::CloseError;
use geekofio_store::stop::{ResumeError, StopError};
use geekofio_store::text::TextError;

use crate::text::escape;
use crate::{DIFFERS, REFUSED, UNCONFIRMED, UNTRUSTED, USAGE};

/// Text in a variant that came from the database is escaped already.
#[derive(Debug)]
pub(crate) enum Failure {
    Refused(String),
    Usage(String),
    Database(String),
    /// A `stop` that may not have stopped anything.
    Unconfirmed(String),
    /// A `schema check` that ran and found the database unlike the release.
    Differs(String),
}

impl Failure {
    /// This failure with a later one's message under its own. Its exit code stands.
    pub(crate) fn then(self, later: Self) -> Self {
        let (_, later) = later.report();
        let both = |message: String| format!("{message}\n{}", later.trim_end());
        match self {
            Self::Refused(message) => Self::Refused(both(message)),
            Self::Usage(message) => Self::Usage(both(message)),
            Self::Database(message) => Self::Database(both(message)),
            Self::Unconfirmed(message) => Self::Unconfirmed(both(message)),
            Self::Differs(message) => Self::Differs(both(message)),
        }
    }

    pub(crate) fn report(self) -> (u8, String) {
        let (code, message) = match self {
            Self::Refused(message) => (REFUSED, message),
            Self::Usage(message) => (USAGE, message),
            Self::Database(message) => (UNTRUSTED, message),
            Self::Unconfirmed(message) => (UNCONFIRMED, message),
            Self::Differs(message) => (DIFFERS, message),
        };
        (code, format!("{message}\n"))
    }
}

impl From<geekofio_connect::Error> for Failure {
    fn from(error: geekofio_connect::Error) -> Self {
        match error {
            geekofio_connect::Error::Usage(message) => Self::Usage(message),
            geekofio_connect::Error::Database(message) => Self::Database(message),
        }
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
            StoreError::ApprovalBusy | StoreError::AgentBusy | StoreError::LeaseBusy => busy(),
            StoreError::Stopped => stopped(),
            error @ (StoreError::Audit(_)
            | StoreError::Row { .. }
            | StoreError::PilotRecord
            | StoreError::CharterRecord
            | StoreError::KindUnreadable(_)
            | StoreError::Time) => Self::Database(escape(&error.to_string())),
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

impl From<TextError> for Failure {
    fn from(error: TextError) -> Self {
        match error {
            TextError::Database(error) => error.into(),
            error => Self::Database(error.to_string()),
        }
    }
}

pub(crate) fn stopped() -> Failure {
    Failure::Refused(
        "nothing was written: the system is stopped. Review why, then `resume` before a \
         check-in."
            .to_owned(),
    )
}

/// A test instance's store records no end of a pilot. The database refuses one too, and this
/// says why.
pub(crate) async fn not_a_test_store(pool: &sqlx::PgPool) -> Result<(), Failure> {
    if geekofio_store::instance::is_test(pool).await? {
        return Err(Failure::Refused(
            "nothing was written: this store is a test instance's, which records no end of \
             a pilot"
                .to_owned(),
        ));
    }
    Ok(())
}

/// For a write that gave up waiting for a lock and was rolled back. A read says its own.
pub(crate) fn busy() -> Failure {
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

/// Why a `stop` was not written, or may not have been. Only a failed commit leaves that open.
pub(crate) fn failed_stop(error: StopError) -> Failure {
    let why = match error {
        StopError::Unknown(error) => return unsure_stop(lost(&error)),
        StopError::Database(error) => Failure::from(error).report().1.trim_end().to_owned(),
        StopError::Busy => "the database is busy".to_owned(),
    };
    Failure::Refused(format!("{why}\nnothing was written: run `stop` again"))
}

/// Why a `resume` was not written, or may not have been.
pub(crate) fn failed_resume(error: ResumeError) -> Failure {
    match error {
        ResumeError::Unknown(error) => unsure(lost(&error)),
        ResumeError::Database(error) => error.into(),
        ResumeError::Busy => busy(),
        error => Failure::Refused(format!("nothing was written: {error}")),
    }
}

/// Why a reservation was not closed, or may not have been.
pub(crate) fn failed_close(error: CloseError) -> Failure {
    match error {
        CloseError::Unknown(error) => unsure(lost(&error)),
        CloseError::Database(error) => error.into(),
        CloseError::Busy => busy(),
        error => Failure::Refused(format!("nothing was written: {error}")),
    }
}

/// Why the end of the pilot was not recorded, or may not have been.
pub(crate) fn failed_end(error: EndError) -> Failure {
    match error {
        EndError::Unknown(error) => unsure(lost(&error)),
        EndError::Database(error) => error.into(),
        EndError::Busy => busy(),
        error => Failure::Refused(format!("nothing was written: {error}")),
    }
}

/// Why a release of the charter was not recorded, or may not have been.
pub(crate) fn failed_adopt(error: AdoptError) -> Failure {
    match error {
        AdoptError::Unknown(error) => unsure(lost(&error)),
        AdoptError::Database(error) => error.into(),
        AdoptError::Busy => busy(),
        error => Failure::Refused(format!("nothing was written: {error}")),
    }
}

/// A commit that failed, whatever the server called it.
fn lost(error: &sqlx::Error) -> Failure {
    Failure::Database(format!("the commit failed: {}", escape(&error.to_string())))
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
    fn only_a_failed_commit_leaves_a_stop_or_a_resume_unsure() {
        let lost = || sqlx::Error::PoolTimedOut;
        let (code, why) = failed_stop(StopError::Unknown(lost())).report();
        assert_eq!(code, UNCONFIRMED);
        assert!(why.contains("may or may not"), "{why}");
        for error in [StopError::Database(lost()), StopError::Busy] {
            let (code, why) = failed_stop(error).report();
            assert_eq!(code, REFUSED);
            assert!(
                why.contains("nothing was written: run `stop` again"),
                "{why}"
            );
        }
        let (code, why) = failed_resume(ResumeError::Unknown(lost())).report();
        assert_eq!(code, UNTRUSTED);
        assert!(why.contains("may or may not"), "{why}");
        assert_eq!(
            failed_resume(ResumeError::Database(lost())).report().0,
            UNTRUSTED
        );
        for error in [ResumeError::Busy, ResumeError::ReasonMissing] {
            let (code, why) = failed_resume(error).report();
            assert_eq!(code, REFUSED);
            assert!(why.contains("nothing was written"), "{why}");
        }
    }

    #[test]
    fn only_a_failed_commit_leaves_a_close_unsure() {
        let lost = || sqlx::Error::PoolTimedOut;
        let (code, why) = failed_close(CloseError::Unknown(lost())).report();
        assert_eq!(code, UNTRUSTED);
        assert!(why.contains("may or may not"), "{why}");
        let (code, why) = failed_close(CloseError::Database(lost())).report();
        assert_eq!(code, UNTRUSTED);
        assert!(!why.contains("may or may not"), "{why}");
        for error in [CloseError::Busy, CloseError::TooYoung] {
            let (code, why) = failed_close(error).report();
            assert_eq!(code, REFUSED);
            assert!(why.contains("nothing was written"), "{why}");
        }
    }

    #[test]
    fn only_a_failed_commit_leaves_the_end_of_the_pilot_unsure() {
        let lost = || sqlx::Error::PoolTimedOut;
        let (code, why) = failed_end(EndError::Unknown(lost())).report();
        assert_eq!(code, UNTRUSTED);
        assert!(why.contains("may or may not"), "{why}");
        let (code, why) = failed_end(EndError::Database(lost())).report();
        assert_eq!(code, UNTRUSTED);
        assert!(!why.contains("may or may not"), "{why}");
        for error in [EndError::Busy, EndError::AlreadyEnded] {
            let (code, why) = failed_end(error).report();
            assert_eq!(code, REFUSED);
            assert!(why.contains("nothing was written"), "{why}");
        }
        let (_, why) = failed_end(EndError::Busy).report();
        assert!(why.contains("the database is busy"), "{why}");
    }

    #[test]
    fn only_a_failed_commit_leaves_an_adoption_unsure() {
        let lost = || sqlx::Error::PoolTimedOut;
        let (code, why) = failed_adopt(AdoptError::Unknown(lost())).report();
        assert_eq!(code, UNTRUSTED);
        assert!(why.contains("may or may not"), "{why}");
        let (code, why) = failed_adopt(AdoptError::Database(lost())).report();
        assert_eq!(code, UNTRUSTED);
        assert!(!why.contains("may or may not"), "{why}");
        for error in [AdoptError::Busy, AdoptError::Version] {
            let (code, why) = failed_adopt(error).report();
            assert_eq!(code, REFUSED);
            assert!(why.contains("nothing was written"), "{why}");
        }
        let (_, why) = failed_adopt(AdoptError::Busy).report();
        assert!(why.contains("the database is busy"), "{why}");
    }

    #[test]
    fn what_cannot_be_trusted_is_not_a_refusal() {
        assert_eq!(
            Failure::from(StoreError::CharterRecord).report().0,
            UNTRUSTED
        );
        assert_eq!(Failure::from(StoreError::Time).report().0, UNTRUSTED);
        assert_eq!(Failure::from(StoreError::PilotRecord).report().0, UNTRUSTED);
        assert_eq!(Failure::from(StoreError::Altered).report().0, REFUSED);
        assert_eq!(
            Failure::Usage(String::new()).report(),
            (USAGE, "\n".to_owned())
        );
    }
}
