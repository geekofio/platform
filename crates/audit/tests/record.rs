mod common;

use std::time::{Duration, UNIX_EPOCH};

use common::{at, chain, context, record, uid};
use geekofio_audit::{AuditError, Entry, Outcome, ReasonCode};
use geekofio_gateway::cedar_policy::{Context, Entities};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, MAX_CONTEXT_BYTES, MAX_CONTEXT_DEPTH};
use serde_json::json;

fn allowed(previous: Option<&Entry>, time: std::time::SystemTime) -> Result<Entry, AuditError> {
    record(previous, time, &Context::empty(), &Decision::Allow)
}

#[test]
fn records_the_request_and_links_to_the_previous_entry() {
    let first = allowed(None, UNIX_EPOCH + Duration::from_nanos(2_000_003_999)).unwrap();
    assert_eq!(first.sequence, 0);
    assert_eq!(first.time_micros, 2_000_003);
    assert_eq!(first.chain, [r#"Agent::"root""#, r#"Agent::"child""#]);
    assert_eq!(first.action, r#"Action::"push""#);
    assert_eq!(first.resource, r#"Repo::"octo-org/example""#);
    assert_eq!(first.outcome, Outcome::Allow);
    assert_eq!(first.previous_hash, [0; 32]);
    assert_eq!(first.hash, first.computed_hash());

    let second = allowed(Some(&first), at(3)).unwrap();
    assert_eq!(second.sequence, 1);
    assert_eq!(second.previous_hash, first.hash);
    assert_eq!(second.hash, second.computed_hash());
}

#[test]
fn refuses_a_time_before_1970() {
    assert_eq!(allowed(None, UNIX_EPOCH).unwrap().time_micros, 0);
    let early = UNIX_EPOCH - Duration::from_nanos(100);
    assert_eq!(
        allowed(None, early),
        Err(AuditError::TimeBeforeEpoch { sequence: 0 })
    );
}

#[test]
fn refuses_a_time_that_does_not_fit() {
    let last = UNIX_EPOCH + Duration::from_micros(u64::MAX);
    assert_eq!(allowed(None, last).unwrap().time_micros, u64::MAX);
    assert_eq!(
        allowed(None, last + Duration::from_micros(1)),
        Err(AuditError::TimeOverflow { sequence: 0 })
    );
}

#[test]
fn refuses_to_wrap_the_sequence() {
    let mut previous = chain(1).remove(0);
    previous.sequence = u64::MAX - 1;
    let last = allowed(Some(&previous), at(1)).unwrap();
    assert_eq!(last.sequence, u64::MAX);
    assert_eq!(
        allowed(Some(&last), at(1)),
        Err(AuditError::SequenceOverflow { sequence: u64::MAX })
    );
}

#[test]
fn gives_every_deny_reason_its_code_and_detail() {
    let child = || uid(r#"Agent::"child""#);
    let text = |text: &str| text.to_owned();
    let cases = [
        (DenyReason::LeaseLapsed, "lease_lapsed", ""),
        (DenyReason::EmptyChain, "empty_chain", ""),
        (
            DenyReason::InvalidRequest {
                principal: child(),
                message: text("bad context"),
            },
            "invalid_request",
            r#"principal Agent::"child": bad context"#,
        ),
        (
            DenyReason::InvalidEntities {
                message: text("bad store"),
            },
            "invalid_entities",
            "bad store",
        ),
        (
            DenyReason::MissingEntity { uid: child() },
            "missing_entity",
            r#"Agent::"child""#,
        ),
        (
            DenyReason::UnreadableValue { name: text("size") },
            "unreadable_value",
            "size",
        ),
        (
            DenyReason::NotPermitted { principal: child() },
            "not_permitted",
            r#"Agent::"child""#,
        ),
        (
            DenyReason::ContextTooDeep { depth: 33 },
            "context_too_deep",
            "depth 33, the limit is 32",
        ),
        (
            DenyReason::ContextTooLarge { bytes: 65537 },
            "context_too_large",
            "65537 bytes, the limit is 65536",
        ),
        (
            DenyReason::ContextExtension { name: text("from") },
            "context_extension",
            "from",
        ),
        (
            DenyReason::InvalidContext {
                message: text("not JSON"),
            },
            "invalid_context",
            "not JSON",
        ),
        (
            DenyReason::EntityTooDeep {
                uid: child(),
                depth: 33,
            },
            "entity_too_deep",
            r#"Agent::"child": depth 33, the limit is 32"#,
        ),
        (
            DenyReason::EntityExtension {
                uid: child(),
                name: text("from"),
            },
            "entity_extension",
            r#"Agent::"child": from"#,
        ),
    ];
    for (deny, code, detail) in cases {
        let entry = record(None, at(1), &Context::empty(), &Decision::Deny(deny)).unwrap();
        let Outcome::Deny {
            reason,
            detail: found,
        } = entry.outcome
        else {
            panic!("{code} was not recorded as a deny");
        };
        assert_eq!((reason.as_str(), found.as_str()), (code, detail));
    }
    assert_eq!(ReasonCode::EvaluationError.as_str(), "evaluation_error");
}

fn past_each_limit() -> [(Context, DenyReason); 2] {
    let deep = (0..MAX_CONTEXT_DEPTH + 1).fold(json!(1), |inner, _| json!([inner]));
    let long = "x".repeat(MAX_CONTEXT_BYTES);
    [
        (
            context(json!({ "v": deep })),
            DenyReason::ContextTooDeep {
                depth: MAX_CONTEXT_DEPTH + 1,
            },
        ),
        (
            context(json!({ "v": long })),
            DenyReason::ContextTooLarge {
                bytes: MAX_CONTEXT_BYTES + 3,
            },
        ),
    ]
}

#[test]
fn a_context_past_the_limits_is_recorded_empty_under_its_denial() {
    for (context, reason) in past_each_limit() {
        let decision = Decision::Deny(reason);
        let entry = record(None, at(1), &context, &decision).unwrap();
        assert!(entry.context.is_empty());
        assert_eq!(entry.outcome, Outcome::from(&decision));
        assert_eq!(entry.hash, entry.computed_hash());
    }
}

#[test]
fn a_context_past_the_limits_is_recorded_under_no_other_decision() {
    let first = chain(1).remove(0);
    for (context, _) in past_each_limit() {
        for decision in [
            Decision::Allow,
            Decision::NeedsApproval,
            Decision::Deny(DenyReason::LeaseLapsed),
        ] {
            assert_eq!(
                record(Some(&first), at(1), &context, &decision),
                Err(AuditError::UnrecordableContext { sequence: 1 })
            );
        }
    }
}

fn follow(context: &Context, outcome: &Outcome) -> Result<Entry, AuditError> {
    let action = uid(r#"Action::"push""#);
    let resource = uid(r#"Repo::"octo-org/example""#);
    let request = ActionRequest {
        chain: &[],
        action: &action,
        resource: &resource,
        context,
        entities: &Entities::empty(),
        now: at(100),
        lease_expires_at: at(200),
    };
    Entry::follow(Some(&chain(1)[0]), at(101), &request, outcome)
}

#[test]
fn an_entry_takes_the_outcome_it_is_given() {
    let failed = Outcome::Failed {
        reason: ReasonCode::EffectUnknown,
        detail: "no reply".to_owned(),
    };
    for outcome in [Outcome::Done, failed] {
        let entry = follow(&context(json!({ "v": 1 })), &outcome).unwrap();
        assert_eq!(entry.outcome, outcome);
        assert_eq!(entry.context.len(), 1);
        assert_eq!(entry.sequence, 1);
        assert_eq!(entry.hash, entry.computed_hash());
    }
}

#[test]
fn a_context_past_the_limits_is_recorded_under_no_done_or_failed_entry() {
    for (context, _) in past_each_limit() {
        let failed = |reason| Outcome::Failed {
            reason,
            detail: String::new(),
        };
        for outcome in [
            Outcome::Done,
            failed(ReasonCode::ContextTooDeep),
            failed(ReasonCode::ContextTooLarge),
        ] {
            assert_eq!(
                follow(&context, &outcome),
                Err(AuditError::UnrecordableContext { sequence: 1 })
            );
        }
    }
}

#[test]
fn a_context_within_the_limits_is_recorded_whatever_the_decision() {
    let at_the_limit = (0..MAX_CONTEXT_DEPTH).fold(json!(1), |inner, _| json!([inner]));
    let ip = json!({ "__extn": { "fn": "ip", "arg": "10.0.0.1" } });
    let name = "v".to_owned();
    for (value, decision) in [
        (at_the_limit, Decision::Allow),
        (ip, Decision::Deny(DenyReason::ContextExtension { name })),
        (
            json!(1),
            Decision::Deny(DenyReason::ContextTooDeep { depth: 40 }),
        ),
    ] {
        let context = context(json!({ "v": value }));
        let entry = record(None, at(1), &context, &decision).unwrap();
        assert_eq!(entry.context.len(), 1);
    }
}
