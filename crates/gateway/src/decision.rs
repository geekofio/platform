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
    /// `depth` is how far it was seen to go.
    ContextTooDeep {
        depth: usize,
    },
    ContextTooLarge {
        bytes: usize,
    },
    ContextExtension {
        name: String,
    },
    InvalidContext {
        message: String,
    },
    EntityTooDeep {
        uid: EntityUid,
        depth: usize,
    },
    EntityExtension {
        uid: EntityUid,
        name: String,
    },
    /// The action, resource, context or a principal does not match the schema.
    InvalidRequest {
        principal: EntityUid,
        message: String,
    },
    /// The entities do not match the schema.
    InvalidEntities {
        message: String,
    },
    /// An entity the request depends on is not among the entities.
    MissingEntity {
        uid: EntityUid,
    },
    /// An attribute, tag or context value that cannot be read for entity references.
    UnreadableValue {
        name: String,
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
