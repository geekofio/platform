use geekofio_model::{ModelError, Refused};
use geekofio_store::StoreError;
use geekofio_store::ledger::LedgerError;
use geekofio_store::reservation::ReservationError;
use geekofio_store::stop::StopId;

use crate::Record;

/// Why there is no answer. Every variant but [`Refusal::Failed`] and [`Refusal::RetryRefused`]
/// means nothing was sent to the API.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("the steward's lease is not current")]
    LeaseNotCurrent,
    /// The id is of a stop that has been resumed since the call was let in. A reading of a
    /// stop in force carries none.
    #[error("the steward has stopped the system")]
    Stopped(Option<StopId>),
    #[error("the agent may not act: {0}")]
    AgentNotActive(#[source] StoreError),
    /// Also when no cap is set.
    #[error("no room under the month's cap")]
    NoRoomUnderCap,
    #[error("no room in the agent's balance")]
    NoRoomInBalance,
    #[error("the model is not one that may be asked for")]
    ModelNotAllowed,
    #[error("the request is too large")]
    TooLarge,
    #[error("the request is not one the model client takes: {0}")]
    BadRequest(#[source] Refused),
    #[error("the database is busy")]
    Busy,
    #[error("the records could not be read or written: {0}")]
    Unavailable(String),
    #[error("an earlier call's cost is not in the ledger yet, so nothing more is sent")]
    LedgerShort,
    /// The request was reserved for, and the call gave no usable reply.
    #[error("the model call failed, charged {charged_micro_usd}: {error}")]
    Failed {
        #[source]
        error: ModelError,
        charged_micro_usd: u64,
        record: Record,
    },
    /// A request of the call had been let go and had failed, and the next one was held back. A
    /// request is let go by the check's yes, so one whose connection then failed never left. `why`
    /// is what held the next one back, and `error` is the model client's account of it.
    #[error("a retry was refused, charged {charged_micro_usd}: {why}")]
    RetryRefused {
        #[source]
        why: Box<Refusal>,
        error: ModelError,
        charged_micro_usd: u64,
        record: Record,
    },
}

impl From<Refused> for Refusal {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::UnknownModel => Self::ModelNotAllowed,
            Refused::TooLarge => Self::TooLarge,
            other => Self::BadRequest(other),
        }
    }
}

impl From<StoreError> for Refusal {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::AgentUnknown(_)
            | StoreError::AgentProposed(_)
            | StoreError::AgentRetired(_)
            | StoreError::AgentExpired(_) => Self::AgentNotActive(error),
            StoreError::AgentBusy => Self::Busy,
            other => Self::Unavailable(other.to_string()),
        }
    }
}

impl From<ReservationError> for Refusal {
    fn from(error: ReservationError) -> Self {
        match error {
            ReservationError::Ledger(LedgerError::CapExceeded | LedgerError::NoCap) => {
                Self::NoRoomUnderCap
            }
            ReservationError::Ledger(LedgerError::WouldOverdraw) => Self::NoRoomInBalance,
            ReservationError::Ledger(LedgerError::Busy) => Self::Busy,
            other => Self::Unavailable(other.to_string()),
        }
    }
}
