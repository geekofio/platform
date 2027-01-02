//! The interface's closed list of reasons, each with its HTTP status.

macro_rules! reasons {
    ($($reason:ident = ($name:literal, $status:literal),)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Reason {
            $($reason,)*
        }

        impl Reason {
            pub const ALL: &[Self] = &[$(Self::$reason,)*];

            /// As the interface writes it.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$reason => $name,)*
                }
            }

            pub fn status(self) -> u16 {
                match self {
                    $(Self::$reason => $status,)*
                }
            }
        }
    };
}

reasons! {
    LeaseLapsed = ("lease_lapsed", 403),
    Stopped = ("stopped", 403),
    NotPermitted = ("not_permitted", 403),
    ForbiddenAction = ("forbidden_action", 403),
    ForbiddenPermitted = ("forbidden_permitted", 403),
    ProposedAgent = ("proposed_agent", 403),
    RetiredAgent = ("retired_agent", 403),
    ExpiredAgent = ("expired_agent", 403),
    ForeignSubordinate = ("foreign_subordinate", 403),
    Unclaimed = ("unclaimed", 403),
    OverBudget = ("over_budget", 409),
    RegistryRefused = ("registry_refused", 409),
    Overtaken = ("overtaken", 409),
    InvalidRequest = ("invalid_request", 422),
    InvalidIdentifier = ("invalid_identifier", 422),
    InvalidAmount = ("invalid_amount", 422),
    EvaluationError = ("evaluation_error", 503),
    RegistryUnreadable = ("registry_unreadable", 503),
    LedgerUnreadable = ("ledger_unreadable", 503),
    LeaseUnreadable = ("lease_unreadable", 503),
    NoExecutor = ("no_executor", 501),
    EffectFailed = ("effect_failed", 502),
    EffectUnknown = ("effect_unknown", 502),
    MalformedRequest = ("malformed_request", 400),
    Unauthenticated = ("unauthenticated", 401),
    WrongCaller = ("wrong_caller", 403),
    NotFound = ("not_found", 404),
    IdempotencyConflict = ("idempotency_conflict", 409),
    ReviewRequired = ("review_required", 409),
    DigestMismatch = ("digest_mismatch", 409),
    NotPending = ("not_pending", 409),
    Conflict = ("conflict", 409),
    LogMismatch = ("log_mismatch", 409),
    OutOfRange = ("out_of_range", 422),
    Unavailable = ("unavailable", 503),
}
