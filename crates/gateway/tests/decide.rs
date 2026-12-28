mod common;

use std::time::Duration;

use common::*;
use geekofio_gateway::cedar_policy::{Authorizer, Entities, PolicySet, Request, Schema};
use geekofio_gateway::{Decision, DenyReason, Engine, PolicySetName};

#[test]
fn allows_when_both_sets_permit() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    assert_eq!(Case::new(&["root"]).decide(&engine), Decision::Allow);
}

#[test]
fn needs_approval_when_only_permitted_permits() {
    let engine = engine(PERMIT_ALL, "");
    assert_eq!(
        Case::new(&["root"]).decide(&engine),
        Decision::NeedsApproval
    );
}

#[test]
fn denies_when_neither_set_permits() {
    let engine = engine("", "");
    assert_eq!(Case::new(&["root"]).decide(&engine), not_permitted("root"));
}

#[test]
fn autonomous_alone_does_not_permit() {
    let engine = engine("", PERMIT_ALL);
    assert_eq!(Case::new(&["root"]).decide(&engine), not_permitted("root"));
}

#[test]
fn forbid_overrides_permit() {
    let permitted = r#"
        permit(principal, action, resource);
        forbid(principal == Agent::"root", action, resource);
    "#;
    let engine = engine(permitted, PERMIT_ALL);
    assert_eq!(Case::new(&["root"]).decide(&engine), not_permitted("root"));
}

#[test]
fn forbid_in_autonomous_needs_approval() {
    let autonomous = "permit(principal, action, resource); forbid(principal, action, resource);";
    let engine = engine(PERMIT_ALL, autonomous);
    assert_eq!(
        Case::new(&["root"]).decide(&engine),
        Decision::NeedsApproval
    );
}

#[test]
fn cedar_skips_an_erroring_forbid_and_allows() {
    let case = overflow_case(&["root"]);
    let request = Request::new(
        case.chain[0].clone(),
        case.action.clone(),
        case.resource.clone(),
        case.context.clone(),
        None,
    )
    .unwrap();
    let policies: PolicySet = OVERFLOWING_FORBID.parse().unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);

    assert_eq!(
        response.decision(),
        geekofio_gateway::cedar_policy::Decision::Allow
    );
    assert_eq!(response.diagnostics().errors().count(), 1);
}

#[test]
fn evaluation_error_in_either_set_denies() {
    for (failing, permitted, autonomous) in [
        (PolicySetName::Permitted, OVERFLOWING_FORBID, PERMIT_ALL),
        (PolicySetName::Autonomous, PERMIT_ALL, OVERFLOWING_FORBID),
    ] {
        let engine = Engine::new(OVERFLOW_SCHEMA, permitted, autonomous).unwrap();
        match overflow_case(&["root"]).decide(&engine) {
            Decision::Deny(DenyReason::EvaluationError {
                set,
                principal,
                errors,
            }) => {
                assert_eq!(set, failing);
                assert_eq!(principal, agent("root"));
                assert_eq!(errors.len(), 1);
                assert!(errors[0].to_string().contains("overflow"), "{}", errors[0]);
            }
            other => panic!("expected an evaluation error, got {other:?}"),
        }
    }
}

#[test]
fn evaluation_error_outranks_an_earlier_refusal() {
    let permitted = r#"
        permit(principal == Agent::"child", action, resource);
        forbid(principal == Agent::"child", action, resource)
        when { context.size + 9223372036854775807 > 0 };
    "#;
    let engine = Engine::new(OVERFLOW_SCHEMA, permitted, "").unwrap();
    let case = overflow_case(&["root", "child"]);
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::EvaluationError { .. })
    ));
}

#[test]
fn lapsed_lease_denies_from_the_expiry_instant() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let lapsed = Decision::Deny(DenyReason::LeaseLapsed);
    let mut case = Case::new(&["root"]);

    case.now = case.lease_expires_at - Duration::from_nanos(1000);
    assert_eq!(case.decide(&engine), Decision::Allow);
    case.now = case.lease_expires_at;
    assert_eq!(case.decide(&engine), lapsed);
    case.now = case.lease_expires_at + Duration::from_secs(1);
    assert_eq!(case.decide(&engine), lapsed);
}

#[test]
fn ancestor_that_is_not_permitted_denies_the_child() {
    let permitted = r#"permit(principal == Agent::"child", action, resource);"#;
    let engine = engine(permitted, PERMIT_ALL);
    assert_eq!(Case::new(&["child"]).decide(&engine), Decision::Allow);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        not_permitted("root")
    );
}

#[test]
fn ancestor_that_is_not_autonomous_needs_approval() {
    let autonomous = r#"permit(principal == Agent::"child", action, resource);"#;
    let engine = engine(PERMIT_ALL, autonomous);
    assert_eq!(Case::new(&["child"]).decide(&engine), Decision::Allow);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        Decision::NeedsApproval
    );
}

#[test]
fn empty_chain_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    assert_eq!(
        Case::new(&[]).decide(&engine),
        Decision::Deny(DenyReason::EmptyChain)
    );
}

#[test]
fn action_outside_the_schema_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root"]);
    case.action = uid(r#"Action::"delete""#);
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::InvalidRequest { .. })
    ));
}

#[test]
fn context_outside_the_schema_denies() {
    let engine = Engine::new(OVERFLOW_SCHEMA, PERMIT_ALL, PERMIT_ALL).unwrap();
    assert!(matches!(
        Case::new(&["root"]).decide(&engine),
        Decision::Deny(DenyReason::InvalidRequest { .. })
    ));
}

#[test]
fn entity_outside_the_schema_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root"]);
    case.entities = Entities::from_json_value(
        serde_json::json!([{
            "uid": { "type": "Repo", "id": "octo-org/example" },
            "attrs": { "undeclared": true },
            "parents": []
        }]),
        None,
    )
    .unwrap();
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::InvalidEntities { .. })
    ));
}

#[test]
fn forbid_on_an_action_group_applies_without_caller_supplied_actions() {
    let schema = r#"
        entity Agent;
        entity Repo;
        action write;
        action push in [write] appliesTo { principal: Agent, resource: Repo };
    "#;
    let permitted = r#"
        permit(principal, action, resource);
        forbid(principal, action in Action::"write", resource);
    "#;
    let engine = Engine::new(schema, permitted, PERMIT_ALL).unwrap();
    let mut case = Case::new(&["root"]);
    assert_eq!(case.decide(&engine), not_permitted("root"));

    let (schema, _) = Schema::from_cedarschema_str(schema).unwrap();
    let base = case.entities.clone();
    let actions = schema.action_entities().unwrap();
    case.entities = base
        .clone()
        .add_entities(actions.iter().cloned(), None)
        .unwrap();
    assert_eq!(case.decide(&engine), not_permitted("root"));

    let forged = entity(uid(r#"Action::"push""#), &[]);
    case.entities = base.add_entities([forged], None).unwrap();
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::InvalidEntities { .. })
    ));
}

#[test]
fn autonomous_evaluation_error_on_a_later_principal_denies() {
    let autonomous = r#"
        permit(principal == Agent::"child", action, resource);
        forbid(principal == Agent::"child", action, resource)
        when { context.size + 9223372036854775807 > 0 };
    "#;
    let engine = Engine::new(OVERFLOW_SCHEMA, PERMIT_ALL, autonomous).unwrap();
    match overflow_case(&["root", "child"]).decide(&engine) {
        Decision::Deny(DenyReason::EvaluationError { set, principal, .. }) => {
            assert_eq!(set, PolicySetName::Autonomous);
            assert_eq!(principal, agent("child"));
        }
        other => panic!("expected an evaluation error, got {other:?}"),
    }
}

const ROOT_ONLY: &str = r#"permit(principal == Agent::"root", action, resource);"#;

#[test]
fn child_that_is_not_permitted_denies() {
    let engine = engine(ROOT_ONLY, PERMIT_ALL);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        not_permitted("child")
    );
}

#[test]
fn child_that_is_not_autonomous_needs_approval() {
    let engine = engine(PERMIT_ALL, ROOT_ONLY);
    assert_eq!(
        Case::new(&["root", "child"]).decide(&engine),
        Decision::NeedsApproval
    );
}

#[test]
fn invalid_request_later_in_the_chain_outranks_everything_before_it() {
    let schema = r#"
        entity Agent;
        entity Service;
        entity Repo;
        action push appliesTo {
            principal: Agent,
            resource: Repo,
            context: { size: Long }
        };
    "#;
    let engine = Engine::new(schema, OVERFLOWING_FORBID, PERMIT_ALL).unwrap();
    let mut case = overflow_case(&["root"]);
    assert!(matches!(
        case.decide(&engine),
        Decision::Deny(DenyReason::EvaluationError { .. })
    ));

    let service = uid(r#"Service::"deploy""#);
    case.chain.push(service.clone());
    let present = case
        .entities
        .clone()
        .add_entities([entity(service.clone(), &[])], None)
        .unwrap();
    // Root is absent from the second store, so the presence check would refuse it.
    let absent = store([entity(case.resource.clone(), &[])]);
    for entities in [present, absent] {
        case.entities = entities;
        match case.decide(&engine) {
            Decision::Deny(DenyReason::InvalidRequest { principal, .. }) => {
                assert_eq!(principal, service);
            }
            other => panic!("expected an invalid request, got {other:?}"),
        }
    }
}

#[test]
fn evaluation_error_on_the_root_alone_denies_in_either_set() {
    let failing_for_root = r#"
        permit(principal, action, resource);
        forbid(principal == Agent::"root", action, resource)
        when { context.size + 9223372036854775807 > 0 };
    "#;
    for (failing, permitted, autonomous) in [
        (PolicySetName::Permitted, failing_for_root, PERMIT_ALL),
        (PolicySetName::Autonomous, PERMIT_ALL, failing_for_root),
    ] {
        let engine = Engine::new(OVERFLOW_SCHEMA, permitted, autonomous).unwrap();
        match overflow_case(&["root", "child"]).decide(&engine) {
            Decision::Deny(DenyReason::EvaluationError { set, principal, .. }) => {
                assert_eq!(set, failing);
                assert_eq!(principal, agent("root"));
            }
            other => panic!("expected an evaluation error, got {other:?}"),
        }
    }
}
