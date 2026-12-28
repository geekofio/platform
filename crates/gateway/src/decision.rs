use cedar_policy::{AuthorizationError, EntityUid};

use crate::PolicySetName;

/// The engine's answer to one request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum Decision {
    Allow,
    NeedsApproval,
    Deny(DenyReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyReason {
    LeaseLapsed,
    EmptyChain,
    /// The action, resource, context or a principal does not match the schema.
    InvalidRequest {
        principal: EntityUid,
        message: String,
    },
    /// The entities do not match the schema.
    InvalidEntities {
        message: String,
    },
    /// A principal in the chain or the resource is not among the entities.
    MissingEntity {
        uid: EntityUid,
    },
    /// Cedar skips a policy that errors, so the response cannot be trusted.
    EvaluationError {
        set: PolicySetName,
        principal: EntityUid,
        errors: Vec<AuthorizationError>,
    },
    /// `principal` is the first in the chain that `permitted` does not allow.
    NotPermitted {
        principal: EntityUid,
    },
}
