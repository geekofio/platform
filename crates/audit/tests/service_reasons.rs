//! What the log says for the reasons the gateway's service gives.

mod common;

use std::time::UNIX_EPOCH;

use common::record;
use geekofio_audit::{Outcome, ReasonCode};
use geekofio_gateway::cedar_policy::Context;
use geekofio_gateway::{Decision, DenyReason};

#[test]
fn each_is_recorded_under_its_own_code_with_its_detail() {
    let text = || "what happened".to_owned();
    for (reason, code, detail) in [
        (DenyReason::Stopped, ReasonCode::Stopped, ""),
        (
            DenyReason::NoCharterInForce { message: text() },
            ReasonCode::NoCharterInForce,
            "what happened",
        ),
        (
            DenyReason::InvalidIdentifier { message: text() },
            ReasonCode::InvalidIdentifier,
            "what happened",
        ),
        (
            DenyReason::InvalidAmount { micros: -3 },
            ReasonCode::InvalidAmount,
            "-3 micros",
        ),
        (
            DenyReason::UnknownAgent { agent: text() },
            ReasonCode::UnknownAgent,
            "what happened",
        ),
        (
            DenyReason::ProposedAgent { agent: text() },
            ReasonCode::ProposedAgent,
            "what happened",
        ),
        (
            DenyReason::RetiredAgent { agent: text() },
            ReasonCode::RetiredAgent,
            "what happened",
        ),
        (
            DenyReason::ExpiredAgent { agent: text() },
            ReasonCode::ExpiredAgent,
            "what happened",
        ),
        (
            DenyReason::RegistryUnreadable { message: text() },
            ReasonCode::RegistryUnreadable,
            "what happened",
        ),
        (
            DenyReason::RegistryRefused { message: text() },
            ReasonCode::RegistryRefused,
            "what happened",
        ),
        (
            DenyReason::LedgerUnreadable { message: text() },
            ReasonCode::LedgerUnreadable,
            "what happened",
        ),
        (
            DenyReason::ForeignSubordinate { agent: text() },
            ReasonCode::ForeignSubordinate,
            "what happened",
        ),
        (
            DenyReason::NoExecutor { action: text() },
            ReasonCode::NoExecutor,
            "what happened",
        ),
        (
            DenyReason::OverBudget { micros: 9, held: 4 },
            ReasonCode::OverBudget,
            "9 micros, the parent holds 4",
        ),
        (
            DenyReason::Overtaken { message: text() },
            ReasonCode::Overtaken,
            "what happened",
        ),
        (
            DenyReason::Unclaimed {
                request: 7,
                why: text(),
            },
            ReasonCode::Unclaimed,
            "request 7: what happened",
        ),
        (
            DenyReason::LeaseUnreadable { message: text() },
            ReasonCode::LeaseUnreadable,
            "what happened",
        ),
        (
            DenyReason::ForbiddenAction {
                agent: Some(text()),
                refusal: Box::new(DenyReason::LeaseLapsed),
            },
            ReasonCode::ForbiddenAction,
            "asked by what happened, refused as lease_lapsed",
        ),
        (
            DenyReason::ForbiddenAction {
                agent: None,
                refusal: Box::new(DenyReason::UnknownAgent { agent: text() }),
            },
            ReasonCode::ForbiddenAction,
            "asked by an agent whose uid cannot be logged, refused as unknown_agent: what happened",
        ),
        (
            DenyReason::ForbiddenPermitted {
                agent: Some(text()),
                needs_approval: false,
            },
            ReasonCode::ForbiddenPermitted,
            "asked by what happened, and the policies answered allow to a forbidden action",
        ),
        (
            DenyReason::ForbiddenPermitted {
                agent: Some(text()),
                needs_approval: true,
            },
            ReasonCode::ForbiddenPermitted,
            "asked by what happened, and the policies answered needs_approval to a forbidden action",
        ),
    ] {
        let decision = Decision::Deny(reason);
        let entry = record(None, UNIX_EPOCH, &Context::empty(), &decision).unwrap();
        let detail = detail.to_owned();
        assert_eq!(
            entry.outcome,
            Outcome::Deny {
                reason: code,
                detail
            }
        );
    }
}
