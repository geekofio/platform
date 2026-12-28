mod common;

use common::*;
use geekofio_gateway::cedar_policy::{
    Authorizer, Context, Entities, EntityUid, PolicySet, Request,
};
use geekofio_gateway::{Decision, DenyReason, Engine};
use serde_json::json;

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
        entity(group("x"), &[]),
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
        entity(group("x"), &[]),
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

const REFERENCE_SCHEMA: &str = r#"
    entity Group;
    entity Agent in [Group] { manager?: Agent };
    entity Repo { owner?: Agent } tags Agent;
    action push appliesTo {
        principal: Agent,
        resource: Repo,
        context: { reviews?: Set<{ by: Agent }> }
    };
"#;

const OWNER_FORBID: &str = r#"
    permit(principal, action, resource);
    forbid(principal, action, resource)
    when { resource has owner && resource.owner in Group::"x" };
"#;

fn reference_engine() -> Engine {
    Engine::new(REFERENCE_SCHEMA, OWNER_FORBID, PERMIT_ALL).unwrap()
}

fn owned_by_alice(rest: serde_json::Value) -> Entities {
    let mut all = vec![
        json!({ "uid": { "type": "Group", "id": "x" }, "attrs": {}, "parents": [] }),
        json!({ "uid": { "type": "Agent", "id": "root" }, "attrs": {}, "parents": [] }),
        json!({
            "uid": { "type": "Repo", "id": "octo-org/example" },
            "attrs": { "owner": { "__entity": { "type": "Agent", "id": "alice" } } },
            "parents": []
        }),
    ];
    all.extend(rest.as_array().unwrap().iter().cloned());
    Entities::from_json_value(all.into(), None).unwrap()
}

#[test]
fn missing_attribute_entity_denies_where_cedar_would_allow() {
    let mut case = Case::new(&["root"]);
    case.entities = owned_by_alice(json!([]));

    let request = Request::new(
        agent("root"),
        case.action.clone(),
        case.resource.clone(),
        case.context.clone(),
        None,
    )
    .unwrap();
    let policies: PolicySet = OWNER_FORBID.parse().unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);
    assert_eq!(
        response.decision(),
        geekofio_gateway::cedar_policy::Decision::Allow
    );
    assert_eq!(response.diagnostics().errors().count(), 0);

    assert_eq!(case.decide(&reference_engine()), missing(agent("alice")));
}

#[test]
fn missing_entity_behind_an_attribute_entity_denies() {
    let mut case = Case::new(&["root"]);
    case.entities = owned_by_alice(json!([{
        "uid": { "type": "Agent", "id": "alice" },
        "attrs": {},
        "parents": [{ "type": "Group", "id": "team" }]
    }]));
    assert_eq!(case.decide(&reference_engine()), missing(group("team")));

    case.entities = owned_by_alice(json!([{
        "uid": { "type": "Agent", "id": "alice" },
        "attrs": { "manager": { "__entity": { "type": "Agent", "id": "bob" } } },
        "parents": []
    }]));
    assert_eq!(case.decide(&reference_engine()), missing(agent("bob")));
}

#[test]
fn missing_tag_entity_denies() {
    let mut case = Case::new(&["root"]);
    case.entities = Entities::from_json_value(
        json!([
            { "uid": { "type": "Group", "id": "x" }, "attrs": {}, "parents": [] },
            { "uid": { "type": "Agent", "id": "root" }, "attrs": {}, "parents": [] },
            {
                "uid": { "type": "Repo", "id": "octo-org/example" },
                "attrs": {},
                "parents": [],
                "tags": { "reviewer": { "__entity": { "type": "Agent", "id": "carol" } } }
            }
        ]),
        None,
    )
    .unwrap();
    assert_eq!(case.decide(&reference_engine()), missing(agent("carol")));
}

#[test]
fn missing_context_entity_denies() {
    let mut case = Case::new(&["root"]);
    case.entities = store([
        entity(agent("root"), &[]),
        entity(group("x"), &[]),
        entity(case.resource.clone(), &[]),
    ]);
    case.context = Context::from_json_value(
        json!({ "reviews": [{ "by": { "__entity": { "type": "Agent", "id": "dave" } } }] }),
        None,
    )
    .unwrap();
    assert_eq!(case.decide(&reference_engine()), missing(agent("dave")));
}

#[test]
fn missing_child_denies() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    let mut case = Case::new(&["root", "child"]);
    case.entities = store([
        entity(agent("root"), &[]),
        entity(case.resource.clone(), &[]),
    ]);
    assert_eq!(case.decide(&engine), missing(agent("child")));
}
