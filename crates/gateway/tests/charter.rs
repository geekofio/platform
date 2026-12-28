//! Holds the engine to the decision table that ships with the pinned charter.

mod common;

use std::path::Path;

use common::{at, uid};
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, Engine};
use serde_json::{Value, json};

fn charter_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../charter/policies")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "cannot read {}: {error}. Run `git submodule update --init`.",
            path.display()
        )
    })
}

fn charter_engine() -> Engine {
    Engine::new(
        &charter_file("schema.cedarschema"),
        &charter_file("permitted.cedar"),
        &charter_file("autonomous.cedar"),
    )
    .unwrap()
}

fn geekofio(kind: &str, id: &str) -> EntityUid {
    uid(&format!(r#"Geekofio::{kind}::"{id}""#))
}

fn agent_json(id: &str, parent: Option<&str>, orchestrator: bool) -> Value {
    let parents: Vec<_> = parent
        .into_iter()
        .map(|id| json!({ "type": "Geekofio::Agent", "id": id }))
        .collect();
    json!({
        "uid": { "type": "Geekofio::Agent", "id": id },
        "attrs": { "orchestrator": orchestrator },
        "parents": parents,
    })
}

fn resource_json(kind: &str, id: &str) -> Value {
    json!({
        "uid": { "type": format!("Geekofio::{kind}"), "id": id },
        "attrs": {},
        "parents": [],
    })
}

fn decide(
    engine: &Engine,
    chain: &[EntityUid],
    action: &str,
    resource: &EntityUid,
    context: Value,
    entities: Vec<Value>,
) -> Decision {
    engine.decide(&ActionRequest {
        chain,
        action: &geekofio("Action", action),
        resource,
        context: &Context::from_json_value(context, None).unwrap(),
        entities: &Entities::from_json_value(Value::Array(entities), None).unwrap(),
        now: at(100),
        lease_expires_at: at(200),
    })
}

fn text<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key]
        .as_str()
        .unwrap_or_else(|| panic!("`{key}` is not a string in {case}"))
}

fn expected(case: &Value) -> Decision {
    match (text(case, "permitted"), text(case, "autonomous")) {
        ("allow", "allow") => Decision::Allow,
        ("allow", "deny") => Decision::NeedsApproval,
        ("deny", "deny") => Decision::Deny(DenyReason::NotPermitted {
            principal: geekofio("Agent", "a"),
        }),
        other => panic!("malformed expectation {other:?} in {case}"),
    }
}

// The request and entities are built the way charter/policies/tests/run builds them.
fn run_case(engine: &Engine, case: &Value) -> Decision {
    let kind = text(case, "resource");
    let is_agent = kind == "Agent";
    let resource_id = case.get("resourceId").map(|_| text(case, "resourceId"));
    let orchestrator = case["orchestrator"]
        .as_bool()
        .unwrap_or_else(|| panic!("`orchestrator` is not a bool in {case}"));

    let mut agents = serde_json::Map::from_iter([("a".to_owned(), Value::Null)]);
    if let Some(extra) = case.get("agents") {
        agents.extend(extra.as_object().expect("`agents` is an object").clone());
    }
    if let Some(id) = resource_id.filter(|_| is_agent) {
        assert!(
            agents.contains_key(id),
            "{}: resourceId is not in agents",
            text(case, "name")
        );
    }

    let mut entities: Vec<_> = agents
        .iter()
        .map(|(id, parent)| agent_json(id, parent.as_str(), id == "a" && orchestrator))
        .collect();
    if !is_agent {
        entities.push(resource_json(kind, "r"));
    }

    let default_id = if is_agent { "a" } else { "r" };
    decide(
        engine,
        &[geekofio("Agent", "a")],
        text(case, "action"),
        &geekofio(kind, resource_id.unwrap_or(default_id)),
        case["context"].clone(),
        entities,
    )
}

#[test]
fn matches_the_charter_decision_table() {
    let engine = charter_engine();
    let table: Value = serde_json::from_str(&charter_file("tests/cases.json")).unwrap();
    let cases = table.as_array().expect("the table is an array");
    assert!(cases.len() >= 51, "only {} cases", cases.len());

    let mut run = 0;
    let mut failures = Vec::new();
    for case in cases {
        let name = text(case, "name");
        let want = expected(case);
        let got = run_case(&engine, case);
        if got != want {
            failures.push(format!("{name}: want {want:?}, got {got:?}"));
        }
        run += 1;
    }

    assert_eq!(run, cases.len());
    assert!(
        failures.is_empty(),
        "{} of {run} cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// root (orchestrator) has two children, child and sibling. grandchild is under child.
fn decide_for_child(action: &str, kind: &str, id: &str, context: Value) -> Decision {
    let mut entities = vec![
        agent_json("root", None, true),
        agent_json("child", Some("root"), false),
        agent_json("sibling", Some("root"), false),
        agent_json("grandchild", Some("child"), false),
    ];
    if kind != "Agent" {
        entities.push(resource_json(kind, id));
    }
    decide(
        &charter_engine(),
        &[geekofio("Agent", "root"), geekofio("Agent", "child")],
        action,
        &geekofio(kind, id),
        context,
        entities,
    )
}

fn refused(id: &str) -> Decision {
    Decision::Deny(DenyReason::NotPermitted {
        principal: geekofio("Agent", id),
    })
}

fn budget(above_approval: bool) -> Value {
    json!({ "withinParentBudget": true, "aboveApprovalBudget": above_approval })
}

#[test]
fn a_child_reads_a_public_page() {
    let decision = decide_for_child("readPublicPage", "PublicPage", "page", json!({}));
    assert_eq!(decision, Decision::Allow);
}

#[test]
fn a_child_needs_approval_to_publish_an_export() {
    let decision = decide_for_child("publishExport", "Export", "export", json!({}));
    assert_eq!(decision, Decision::NeedsApproval);
}

#[test]
fn a_child_cannot_contact_an_outside_party() {
    let decision = decide_for_child("contactOutsideParty", "OutsideParty", "party", json!({}));
    assert_eq!(decision, refused("root"));
}

#[test]
fn a_child_retires_its_own_child() {
    let decision = decide_for_child("retireSubordinate", "Agent", "grandchild", json!({}));
    assert_eq!(decision, Decision::Allow);
}

#[test]
fn a_child_cannot_retire_its_sibling() {
    let decision = decide_for_child("retireSubordinate", "Agent", "sibling", json!({}));
    assert_eq!(decision, refused("child"));
}

#[test]
fn an_orchestrator_does_not_lend_a_child_a_layer_4_proposal() {
    let context = json!({ "layer": 4 });
    let decision = decide_for_child("proposeAmendment", "Amendment", "amendment", context);
    assert_eq!(decision, refused("child"));
}

#[test]
fn a_child_needs_approval_for_a_layer_5_proposal() {
    let context = json!({ "layer": 5 });
    let decision = decide_for_child("proposeAmendment", "Amendment", "amendment", context);
    assert_eq!(decision, Decision::NeedsApproval);
}

#[test]
fn a_child_creates_a_subordinate_within_both_budgets() {
    let decision = decide_for_child("createSubordinate", "Agent", "grandchild", budget(false));
    assert_eq!(decision, Decision::Allow);
}

#[test]
fn a_child_needs_approval_for_a_subordinate_above_the_approval_budget() {
    let decision = decide_for_child("createSubordinate", "Agent", "grandchild", budget(true));
    assert_eq!(decision, Decision::NeedsApproval);
}
