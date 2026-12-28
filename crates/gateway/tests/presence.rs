mod common;

use common::*;
use geekofio_gateway::cedar_policy::{Authorizer, EntityUid, PolicySet, Request};
use geekofio_gateway::{Decision, DenyReason, Engine};

const GROUP_SCHEMA: &str = r#"
    entity Group;
    entity Agent in [Group];
    entity Repo;
    action push appliesTo { principal: Agent, resource: Repo };
"#;

const GROUP_FORBID: &str = r#"
    permit(principal, action, resource);
    forbid(principal in Group::"x", action, resource);
"#;

fn group_engine() -> Engine {
    Engine::new(GROUP_SCHEMA, GROUP_FORBID, PERMIT_ALL).unwrap()
}

fn missing(uid: EntityUid) -> Decision {
    Decision::Deny(DenyReason::MissingEntity { uid })
}

#[test]
fn forbid_on_a_group_denies_a_member() {
    let mut case = Case::new(&["root"]);
    case.entities = store([
        entity(agent("root"), &[uid(r#"Group::"x""#)]),
        entity(uid(r#"Group::"x""#), &[]),
        entity(case.resource.clone(), &[]),
    ]);
    assert_eq!(case.decide(&group_engine()), not_permitted("root"));
}

#[test]
fn missing_principal_denies_where_cedar_would_allow() {
    let mut case = Case::new(&["root"]);
    case.entities = store([entity(case.resource.clone(), &[])]);

    let request = Request::new(
        agent("root"),
        case.action.clone(),
        case.resource.clone(),
        case.context.clone(),
        None,
    )
    .unwrap();
    let policies: PolicySet = GROUP_FORBID.parse().unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);
    assert_eq!(
        response.decision(),
        geekofio_gateway::cedar_policy::Decision::Allow
    );
    assert_eq!(response.diagnostics().errors().count(), 0);

    assert_eq!(case.decide(&group_engine()), missing(agent("root")));
}

#[test]
fn missing_resource_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root"]);
    case.entities = store([entity(agent("root"), &[])]);
    assert_eq!(case.decide(&engine), missing(case.resource.clone()));
}

#[test]
fn missing_ancestor_in_the_chain_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root", "child"]);
    case.entities = store([
        entity(agent("child"), &[]),
        entity(case.resource.clone(), &[]),
    ]);
    assert_eq!(case.decide(&engine), missing(agent("root")));
}

const NESTED_SCHEMA: &str = r#"
    entity Group in [Group];
    entity Agent in [Group];
    entity Repo;
    action push appliesTo { principal: Agent, resource: Repo };
"#;

fn group(id: &str) -> EntityUid {
    uid(&format!(r#"Group::"{id}""#))
}

#[test]
fn missing_parent_group_denies_where_cedar_would_allow() {
    let engine = Engine::new(NESTED_SCHEMA, GROUP_FORBID, PERMIT_ALL).unwrap();
    let mut case = Case::new(&["root"]);
    case.entities = store([
        entity(agent("root"), &[group("team")]),
        entity(case.resource.clone(), &[]),
    ]);

    let request = Request::new(
        agent("root"),
        case.action.clone(),
        case.resource.clone(),
        case.context.clone(),
        None,
    )
    .unwrap();
    let policies: PolicySet = GROUP_FORBID.parse().unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);
    assert_eq!(
        response.decision(),
        geekofio_gateway::cedar_policy::Decision::Allow
    );
    assert_eq!(response.diagnostics().errors().count(), 0);

    assert_eq!(case.decide(&engine), missing(group("team")));
}

#[test]
fn missing_group_further_up_denies() {
    let engine = Engine::new(NESTED_SCHEMA, GROUP_FORBID, PERMIT_ALL).unwrap();
    let mut case = Case::new(&["root"]);
    case.entities = store([
        entity(agent("root"), &[group("squad")]),
        entity(group("squad"), &[group("team")]),
        entity(case.resource.clone(), &[]),
    ]);
    assert_eq!(case.decide(&engine), missing(group("team")));

    case.entities = store([
        entity(agent("root"), &[group("squad")]),
        entity(group("squad"), &[group("team")]),
        entity(group("team"), &[group("x")]),
        entity(group("x"), &[]),
        entity(case.resource.clone(), &[]),
    ]);
    assert_eq!(case.decide(&engine), not_permitted("root"));
}
