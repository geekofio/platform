use std::time::Duration;

use crate::{Cost, IdentityError, Usage};

/// Why a request was turned down before anything was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("the model is not in the table")]
    UnknownModel,
    #[error("max_tokens is zero or above the limit")]
    MaxTokens,
    #[error("the request is larger than the limit")]
    TooLarge,
    #[error("a tool's input schema is not a shallow object schema")]
    ToolSchema,
    #[error("the last message is not from the user")]
    LastMessage,
    #[error("an earlier reply holds a block that cannot be sent back")]
    Content,
    #[error("the request could not be built")]
    Invalid,
}

/// Every way a call fails. No variant holds a token or anything from the request; the reason in
/// [`ModelError::SendRefused`] is the words of the caller's own check.
///
/// Ask [`ModelError::may_have_been_billed`] before treating a failure as free.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    #[error("refused before sending: {0}")]
    Refused(#[from] Refused),
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error("the identity token was not accepted")]
    ExchangeRefused { request_id: Option<String> },
    /// Also a connection that failed during the exchange, which is not retried.
    #[error("the token exchange failed, status {status:?}")]
    ExchangeFailed {
        status: Option<u16>,
        request_id: Option<String>,
    },
    #[error("the access token was not accepted")]
    Unauthorized { request_id: Option<String> },
    #[error("the token's scope does not allow this")]
    ScopeForbidden { request_id: Option<String> },
    #[error("rate limited")]
    RateLimited {
        retry_after: Option<Duration>,
        request_id: Option<String>,
    },
    #[error("the API is overloaded")]
    Overloaded {
        retry_after: Option<Duration>,
        request_id: Option<String>,
    },
    #[error("the API rejected the request, status {status}")]
    Rejected {
        status: u16,
        request_id: Option<String>,
    },
    #[error("server error, status {status}; the call may have been billed")]
    ServerErrorMayHaveBilled {
        status: u16,
        request_id: Option<String>,
    },
    #[error("the API could not be reached")]
    Unreachable,
    #[error("timed out before the request was sent")]
    TimedOut,
    #[error("timed out; the call may have been billed")]
    TimedOutMayHaveBilled,
    #[error("the connection was lost; the call may have been billed")]
    ConnectionLostMayHaveBilled,
    #[error("the reply stream failed; the call may have been billed")]
    StreamFailedMayHaveBilled { request_id: Option<String> },
    #[error("the reply could not be decoded; the call may have been billed")]
    UndecodableMayHaveBilled { request_id: Option<String> },
    #[error("the reply has no stop reason; it was billed")]
    Unusable {
        cost: Cost,
        usage: Usage,
        request_id: Option<String>,
    },
    /// No reply is handed out, so that a check and an execution cannot read different arguments.
    #[error("a tool call's input holds a reserved key; it was billed")]
    UnsafeToolInput {
        cost: Cost,
        usage: Usage,
        request_id: Option<String>,
    },
    #[error("the cost does not fit in the ledger's number; the call was billed")]
    CostOverflow,
    /// The caller's check did not let a request go. `after` is how the request before it failed,
    /// and `None` if the call had sent none.
    #[error("the request was not sent: {reason}")]
    SendRefused {
        reason: String,
        after: Option<Box<ModelError>>,
    },
}

impl ModelError {
    pub fn may_have_been_billed(&self) -> bool {
        if let Self::SendRefused { after, .. } = self {
            return after
                .as_ref()
                .is_some_and(|after| after.may_have_been_billed());
        }
        matches!(
            self,
            Self::ServerErrorMayHaveBilled { .. }
                | Self::TimedOutMayHaveBilled
                | Self::ConnectionLostMayHaveBilled
                | Self::StreamFailedMayHaveBilled { .. }
                | Self::UndecodableMayHaveBilled { .. }
                | Self::Unusable { .. }
                | Self::UnsafeToolInput { .. }
                | Self::CostOverflow
        )
    }
}

#[cfg(test)]
mod tests;
