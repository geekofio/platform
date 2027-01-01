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
    // The engine never gives a reason below. The gateway's service refuses with them when
    // it cannot put a request together.
    /// An identifier in a call is empty, too long or of the wrong type.
    InvalidIdentifier {
        message: String,
    },
    /// An amount of money under one millionth of a US dollar.
    InvalidAmount {
        micros: i64,
    },
    /// The registry holds no such agent.
    UnknownAgent {
        agent: String,
    },
    /// The agent is registered and has not been activated.
    ProposedAgent {
        agent: String,
    },
    RetiredAgent {
        agent: String,
    },
    ExpiredAgent {
        agent: String,
    },
    RegistryUnreadable {
        message: String,
    },
    /// The registry would not take a proposed subordinate, or holds it in the wrong state.
    RegistryRefused {
        message: String,
    },
    LedgerUnreadable {
        message: String,
    },
    /// The subordinate is not the acting agent's own child.
    ForeignSubordinate {
        agent: String,
    },
    /// The gateway cannot carry out this action, so it does not permit it to be asked for that.
    NoExecutor {
        action: String,
    },
    /// A subordinate's budget is more than its parent holds.
    OverBudget {
        micros: i64,
        held: i64,
    },
    /// After the decision was logged, the lease or an agent stopped being current, or the
    /// lease could not be read. Also a stop that had not committed at any look.
    Overtaken {
        message: String,
    },
    /// The steward has stopped the system.
    Stopped,
    /// The latest record of the charter in force does not name the policy files the gateway
    /// decides by, or there is none, or it could not be read. `message` says which.
    NoCharterInForce {
        message: String,
    },
    /// The lease could not be read, so it was taken as lapsed.
    LeaseUnreadable {
        message: String,
    },
    /// The policies did not refuse the claim, and it gave no approval: either the call
    /// needs none, or the approval queue gave none.
    Unclaimed {
        request: i64,
        why: String,
    },
    /// The action is in the forbidden tier of charter 3.3 and was refused. `refusal` is the
    /// reason it was refused for. `agent` asked, and is absent if its uid cannot be logged.
    ForbiddenAction {
        agent: Option<String>,
        refusal: Box<DenyReason>,
    },
    /// The action is in the forbidden tier and the policies did not refuse it, so they and
    /// the gateway disagree about the charter.
    ForbiddenPermitted {
        agent: Option<String>,
        needs_approval: bool,
    },
}
