mod common;

use common::{Case, PERMIT_ALL, agent, entity, not_permitted, store, uid};
use geekofio_gateway::cedar_policy::{Authorizer, Decision as CedarDecision, PolicySet, Request};
use geekofio_gateway::{Decision, DenyReason, Engine};

const SCHEMA: &str = r#"
    entity Group in [Group];
    entity Agent in [Group] { friend?: Agent };
    entity Repo;
    action write;
    action push in [write] appliesTo { principal: Agent, resource: Repo };
"#;

const FORBID_NESTED_GROUP: &str = r#"
    permit(principal, action, resource);
    forbid(principal, action, resource) when { Group::"a" in Group::"b" };
"#;

fn group(id: &str) -> String {
    format!(r#"Group::"{id}""#)
}

fn case_with(groups: &[(&str, &[&str])]) -> Case {
    let mut case = Case::new(&["root"]);
    let mut entities = vec![
        entity(agent("root"), &[]),
        entity(case.resource.clone(), &[]),
    ];
    for (id, parents) in groups {
        let parents: Vec<_> = parents.iter().map(|id| uid(&group(id))).collect();
        entities.push(entity(uid(&group(id)), &parents));
    }
    case.entities = store(entities);
    case
}

fn missing(source: &str) -> Decision {
    Decision::Deny(DenyReason::MissingEntity { uid: uid(source) })
}

fn cedar_allows(policies: &str, case: &Case) -> bool {
    let policies: PolicySet = policies.parse().unwrap();
    let request = Request::new(
        case.chain[0].clone(),
        case.action.clone(),
        case.resource.clone(),
        case.context.clone(),
        None,
    )
    .unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);
    assert_eq!(response.diagnostics().errors().count(), 0);
    response.decision() == CedarDecision::Allow
}

/// Loads `policies` as each set in turn, with the other one naming nothing.
fn engines(policies: &str) -> [Engine; 2] {
    [
        Engine::new(SCHEMA, policies, PERMIT_ALL).unwrap(),
        Engine::new(SCHEMA, PERMIT_ALL, policies).unwrap(),
    ]
}

#[test]
fn a_forbid_on_supplied_literals_applies() {
    let case = case_with(&[("a", &["b"]), ("b", &[])]);
    let [permitted, autonomous] = engines(FORBID_NESTED_GROUP);
    assert_eq!(case.decide(&permitted), not_permitted("root"));
    assert_eq!(case.decide(&autonomous), Decision::NeedsApproval);
}

#[test]
fn an_absent_literal_denies_where_cedar_would_allow() {
    for (supplied, absent) in [("b", "a"), ("a", "b")] {
        let case = case_with(&[(supplied, &[])]);
        assert!(cedar_allows(FORBID_NESTED_GROUP, &case));
        for engine in engines(FORBID_NESTED_GROUP) {
            assert_eq!(case.decide(&engine), missing(&group(absent)));
        }
    }
}

#[test]
fn a_literal_anywhere_in_a_policy_must_be_supplied() {
    let forbids = [
        r#"forbid(principal == Agent::"x", action, resource);"#,
        r#"forbid(principal in Group::"x", action, resource);"#,
        r#"forbid(principal is Agent in Group::"x", action, resource);"#,
        r#"forbid(principal, action, resource == Repo::"x");"#,
        r#"forbid(principal, action, resource) when { principal in [Group::"x"] };"#,
        r#"forbid(principal, action, resource) unless { !(principal in Group::"x") };"#,
        r#"forbid(principal, action, resource)
           when { principal has friend && principal.friend == Agent::"x" };"#,
        r#"forbid(principal, action, resource)
           when { if principal in Group::"x" then true else false };"#,
        r#"forbid(principal, action, resource)
           when { { inner: [principal in Group::"x"] }.inner.contains(true) };"#,
    ];
    let case = case_with(&[]);
    for forbid in forbids {
        let policies = format!("{PERMIT_ALL}{forbid}");
        let named = ["Agent", "Group", "Repo"]
            .into_iter()
            .map(|kind| format!(r#"{kind}::"x""#))
            .find(|literal| forbid.contains(literal.as_str()))
            .unwrap();
        for engine in engines(&policies) {
            assert_eq!(case.decide(&engine), missing(&named), "{forbid}");
        }
    }
}

#[test]
fn action_literals_need_not_be_supplied() {
    let policies = r#"
        permit(principal, action in Action::"write", resource);
        forbid(principal, action, resource)
        when { action == Action::"push" && principal has friend };
    "#;
    let engine = Engine::new(SCHEMA, policies, policies).unwrap();
    assert_eq!(case_with(&[]).decide(&engine), Decision::Allow);
}
