use geekofio_audit::ReasonCode;

// The list and the match come from the same names, so a new variant fails to build until it
// is in both.
macro_rules! listed {
    ($($variant:ident),* $(,)?) => {{
        const _: fn(ReasonCode) = |code| match code {
            $(ReasonCode::$variant)|* => {}
        };
        &[$(ReasonCode::$variant),*]
    }};
}

pub const ALL: &[ReasonCode] = listed!(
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
);
