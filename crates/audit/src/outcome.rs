use std::str::FromStr;

use geekofio_gateway::{Decision, DenyReason, MAX_CONTEXT_BYTES, MAX_CONTEXT_DEPTH};

use crate::AuditError;

/// What the log records: the engine's decision, or what became of a permitted action.
///
/// An entry that completes an earlier one names it in its context, as `completesSequence` and
/// `completesHash`. One that names none stands alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Allow,
    NeedsApproval,
    Deny {
        reason: ReasonCode,
        detail: String,
    },
    /// The action was carried out.
    Done,
    /// The action was not carried out, or for `effect_unknown` may not have been.
    Failed {
        reason: ReasonCode,
        detail: String,
    },
}

/// Why an action was denied or failed. There is one for each of the gateway's deny reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasonCode {
    LeaseLapsed,
    EmptyChain,
    InvalidRequest,
    InvalidEntities,
    MissingEntity,
    UnreadableValue,
    EvaluationError,
    NotPermitted,
    ContextTooDeep,
    ContextTooLarge,
    ContextExtension,
    InvalidContext,
    EntityTooDeep,
    EntityExtension,
    InvalidIdentifier,
    InvalidAmount,
    UnknownAgent,
    ProposedAgent,
    RetiredAgent,
    ExpiredAgent,
    RegistryUnreadable,
    RegistryRefused,
    LedgerUnreadable,
    ForeignProposal,
    OverBudget,
    Overtaken,
    Unclaimed,
    LeaseUnreadable,
    ForbiddenAction,
    ForbiddenPermitted,
    Stopped,
    NoExecutor,
    ForeignSubordinate,
    EffectFailed,
    EffectUnknown,
    NoCharterInForce,
}

impl ReasonCode {
    // These strings are hashed, so changing one breaks every log that holds it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LeaseLapsed => "lease_lapsed",
            Self::EmptyChain => "empty_chain",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidEntities => "invalid_entities",
            Self::MissingEntity => "missing_entity",
            Self::UnreadableValue => "unreadable_value",
            Self::EvaluationError => "evaluation_error",
            Self::NotPermitted => "not_permitted",
            Self::ContextTooDeep => "context_too_deep",
            Self::ContextTooLarge => "context_too_large",
            Self::ContextExtension => "context_extension",
            Self::InvalidContext => "invalid_context",
            Self::EntityTooDeep => "entity_too_deep",
            Self::EntityExtension => "entity_extension",
            Self::InvalidIdentifier => "invalid_identifier",
            Self::InvalidAmount => "invalid_amount",
            Self::UnknownAgent => "unknown_agent",
            Self::ProposedAgent => "proposed_agent",
            Self::RetiredAgent => "retired_agent",
            Self::ExpiredAgent => "expired_agent",
            Self::RegistryUnreadable => "registry_unreadable",
            Self::RegistryRefused => "registry_refused",
            Self::LedgerUnreadable => "ledger_unreadable",
            Self::ForeignProposal => "foreign_proposal",
            Self::OverBudget => "over_budget",
            Self::Overtaken => "overtaken",
            Self::Unclaimed => "unclaimed",
            Self::LeaseUnreadable => "lease_unreadable",
            Self::ForbiddenAction => "forbidden_action",
            Self::ForbiddenPermitted => "forbidden_permitted",
            Self::Stopped => "stopped",
            Self::NoExecutor => "no_executor",
            Self::ForeignSubordinate => "foreign_subordinate",
            Self::EffectFailed => "effect_failed",
            Self::EffectUnknown => "effect_unknown",
            Self::NoCharterInForce => "no_charter_in_force",
        }
    }
}

/// Reads back what [`ReasonCode::as_str`] writes.
impl FromStr for ReasonCode {
    type Err = AuditError;

    fn from_str(code: &str) -> Result<Self, AuditError> {
        match code {
            "lease_lapsed" => Ok(Self::LeaseLapsed),
            "empty_chain" => Ok(Self::EmptyChain),
            "invalid_request" => Ok(Self::InvalidRequest),
            "invalid_entities" => Ok(Self::InvalidEntities),
            "missing_entity" => Ok(Self::MissingEntity),
            "unreadable_value" => Ok(Self::UnreadableValue),
            "evaluation_error" => Ok(Self::EvaluationError),
            "not_permitted" => Ok(Self::NotPermitted),
            "context_too_deep" => Ok(Self::ContextTooDeep),
            "context_too_large" => Ok(Self::ContextTooLarge),
            "context_extension" => Ok(Self::ContextExtension),
            "invalid_context" => Ok(Self::InvalidContext),
            "entity_too_deep" => Ok(Self::EntityTooDeep),
            "entity_extension" => Ok(Self::EntityExtension),
            "invalid_identifier" => Ok(Self::InvalidIdentifier),
            "invalid_amount" => Ok(Self::InvalidAmount),
            "unknown_agent" => Ok(Self::UnknownAgent),
            "proposed_agent" => Ok(Self::ProposedAgent),
            "retired_agent" => Ok(Self::RetiredAgent),
            "expired_agent" => Ok(Self::ExpiredAgent),
            "registry_unreadable" => Ok(Self::RegistryUnreadable),
            "registry_refused" => Ok(Self::RegistryRefused),
            "ledger_unreadable" => Ok(Self::LedgerUnreadable),
            "foreign_proposal" => Ok(Self::ForeignProposal),
            "over_budget" => Ok(Self::OverBudget),
            "overtaken" => Ok(Self::Overtaken),
            "unclaimed" => Ok(Self::Unclaimed),
            "lease_unreadable" => Ok(Self::LeaseUnreadable),
            "forbidden_action" => Ok(Self::ForbiddenAction),
            "forbidden_permitted" => Ok(Self::ForbiddenPermitted),
            "stopped" => Ok(Self::Stopped),
            "no_executor" => Ok(Self::NoExecutor),
            "foreign_subordinate" => Ok(Self::ForeignSubordinate),
            "effect_failed" => Ok(Self::EffectFailed),
            "effect_unknown" => Ok(Self::EffectUnknown),
            "no_charter_in_force" => Ok(Self::NoCharterInForce),
            _ => Err(AuditError::UnknownReasonCode {
                code: code.to_owned(),
            }),
        }
    }
}

impl From<&Decision> for Outcome {
    fn from(decision: &Decision) -> Self {
        match decision {
            Decision::Allow => Self::Allow,
            Decision::NeedsApproval => Self::NeedsApproval,
            Decision::Deny(reason) => {
                let (reason, detail) = describe(reason);
                Self::Deny { reason, detail }
            }
        }
    }
}

// No wildcard and no `..`, so a new variant or field fails the build until it is recorded.
fn describe(reason: &DenyReason) -> (ReasonCode, String) {
    match reason {
        DenyReason::LeaseLapsed => (ReasonCode::LeaseLapsed, String::new()),
        DenyReason::Stopped => (ReasonCode::Stopped, String::new()),
        DenyReason::NoCharterInForce { message } => (ReasonCode::NoCharterInForce, message.clone()),
        DenyReason::EmptyChain => (ReasonCode::EmptyChain, String::new()),
        DenyReason::InvalidRequest { principal, message } => (
            ReasonCode::InvalidRequest,
            format!("principal {principal}: {message}"),
        ),
        DenyReason::InvalidEntities { message } => (ReasonCode::InvalidEntities, message.clone()),
        DenyReason::MissingEntity { uid } => (ReasonCode::MissingEntity, uid.to_string()),
        DenyReason::UnreadableValue { name } => (ReasonCode::UnreadableValue, name.clone()),
        DenyReason::EvaluationError {
            set,
            principal,
            errors,
        } => {
            let mut errors: Vec<_> = errors.iter().map(ToString::to_string).collect();
            errors.sort();
            (
                ReasonCode::EvaluationError,
                format!(
                    "{set} policies, principal {principal}: {}",
                    errors.join("; ")
                ),
            )
        }
        DenyReason::NotPermitted { principal } => (ReasonCode::NotPermitted, principal.to_string()),
        DenyReason::ContextTooDeep { depth } => (
            ReasonCode::ContextTooDeep,
            format!("depth {depth}, the limit is {MAX_CONTEXT_DEPTH}"),
        ),
        DenyReason::ContextTooLarge { bytes } => (
            ReasonCode::ContextTooLarge,
            format!("{bytes} bytes, the limit is {MAX_CONTEXT_BYTES}"),
        ),
        DenyReason::ContextExtension { name } => (ReasonCode::ContextExtension, name.clone()),
        DenyReason::InvalidContext { message } => (ReasonCode::InvalidContext, message.clone()),
        DenyReason::EntityTooDeep { uid, depth } => (
            ReasonCode::EntityTooDeep,
            format!("{uid}: depth {depth}, the limit is {MAX_CONTEXT_DEPTH}"),
        ),
        DenyReason::EntityExtension { uid, name } => {
            (ReasonCode::EntityExtension, format!("{uid}: {name}"))
        }
        DenyReason::InvalidIdentifier { message } => {
            (ReasonCode::InvalidIdentifier, message.clone())
        }
        DenyReason::InvalidAmount { micros } => {
            (ReasonCode::InvalidAmount, format!("{micros} micros"))
        }
        DenyReason::UnknownAgent { agent } => (ReasonCode::UnknownAgent, agent.clone()),
        DenyReason::ProposedAgent { agent } => (ReasonCode::ProposedAgent, agent.clone()),
        DenyReason::RetiredAgent { agent } => (ReasonCode::RetiredAgent, agent.clone()),
        DenyReason::ExpiredAgent { agent } => (ReasonCode::ExpiredAgent, agent.clone()),
        DenyReason::RegistryUnreadable { message } => {
            (ReasonCode::RegistryUnreadable, message.clone())
        }
        DenyReason::RegistryRefused { message } => (ReasonCode::RegistryRefused, message.clone()),
        DenyReason::LedgerUnreadable { message } => (ReasonCode::LedgerUnreadable, message.clone()),
        DenyReason::ForeignSubordinate { agent } => (ReasonCode::ForeignSubordinate, agent.clone()),
        DenyReason::NoExecutor { action } => (ReasonCode::NoExecutor, action.clone()),
        DenyReason::OverBudget { micros, held } => (
            ReasonCode::OverBudget,
            format!("{micros} micros, the parent holds {held}"),
        ),
        DenyReason::Overtaken { message } => (ReasonCode::Overtaken, message.clone()),
        DenyReason::LeaseUnreadable { message } => (ReasonCode::LeaseUnreadable, message.clone()),
        DenyReason::Unclaimed { request, why } => {
            (ReasonCode::Unclaimed, format!("request {request}: {why}"))
        }
        DenyReason::ForbiddenAction { agent, refusal } => {
            let (code, detail) = describe(refusal);
            let detail = if detail.is_empty() {
                detail
            } else {
                format!(": {detail}")
            };
            (
                ReasonCode::ForbiddenAction,
                format!(
                    "asked by {}, refused as {}{detail}",
                    asker(agent),
                    code.as_str()
                ),
            )
        }
        DenyReason::ForbiddenPermitted {
            agent,
            needs_approval,
        } => {
            let answer = if *needs_approval {
                "needs_approval"
            } else {
                "allow"
            };
            (
                ReasonCode::ForbiddenPermitted,
                format!(
                    "asked by {}, and the policies answered {answer} to a forbidden action",
                    asker(agent)
                ),
            )
        }
    }
}

fn asker(agent: &Option<String>) -> &str {
    agent
        .as_deref()
        .unwrap_or("an agent whose uid cannot be logged")
}
