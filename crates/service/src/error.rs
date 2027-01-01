//! The two ways to say no: the service could not decide or record, or a store would not
//! give it what a decision needs.

use geekofio_gateway::DenyReason;
use geekofio_store::StoreError;
use geekofio_store::action::ActionError;
use geekofio_store::ledger::LedgerError;

use crate::EffectError;

/// Why a call has no outcome. Treat it as a refusal. It may be retried.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("the decision could not be logged: {0}")]
    Log(#[source] StoreError),
    #[error("the approval queue would not take a request or answer a claim: {0}")]
    Approval(#[source] StoreError),
    /// The refusal is in the log, and the proposed subordinate is still registered.
    #[error("a refused proposal could not be retired: {0}")]
    Retire(#[source] StoreError),
    /// Nothing was logged.
    #[error("a name of the gateway's own does not parse: {0:?}")]
    Name(Box<DenyReason>),
    /// Nothing was logged.
    #[error("the request could not be encoded: {0}")]
    Request(#[source] StoreError),
    /// Among these is a key that already names a different request.
    #[error("the action could not be recorded or read: {0}")]
    Action(#[source] ActionError),
    /// The action has not ended, and nothing of it was written by this try.
    #[error("the effect could not be made: {0}")]
    Effect(#[source] EffectError),
    /// Nothing was recorded or logged.
    #[error("the registry could not say what kind an agent is: {0}")]
    Registry(#[source] StoreError),
    #[error("another call under this key, or too many of this agent's, are still running")]
    InFlight,
    /// Nothing was recorded or logged.
    #[error("the connections that hold keys could not take one: {0}")]
    Keys(#[source] ActionError),
}

/// Why the registry's answer about an agent refuses.
pub(crate) fn registry(error: StoreError) -> Box<DenyReason> {
    Box::new(match error {
        StoreError::AgentUnknown(agent) => DenyReason::UnknownAgent { agent },
        StoreError::AgentProposed(agent) => DenyReason::ProposedAgent { agent },
        StoreError::AgentRetired(agent) => DenyReason::RetiredAgent { agent },
        StoreError::AgentExpired(agent) => DenyReason::ExpiredAgent { agent },
        StoreError::AgentNotProposed(_)
        | StoreError::KindUnapproved(_)
        | StoreError::KindRetired(_) => {
            return registry_refused(&error);
        }
        other => DenyReason::RegistryUnreadable {
            message: other.to_string(),
        },
    })
}

pub(crate) fn registry_refused(error: &StoreError) -> Box<DenyReason> {
    Box::new(DenyReason::RegistryRefused {
        message: error.to_string(),
    })
}

pub(crate) fn ledger(error: &LedgerError) -> Box<DenyReason> {
    Box::new(DenyReason::LedgerUnreadable {
        message: error.to_string(),
    })
}
