//! Holds the engine to the decision table that ships with the pinned charter.

#[path = "common/charter.rs"]
mod charter_files;
mod common;

use charter_files::{charter_engine, charter_file};
use common::{at, uid};
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, Engine};
use serde_json::{Value, json};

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
    context: Context,
    entities: Vec<Value>,
) -> Decision {
    engine.decide(&ActionRequest {
        chain,
        action: &geekofio("Action", action),
        resource,
        context: &context,
        entities: &Entities::from_json_value(Value::Array(entities), None).unwrap(),
        now: at(100),
        lease_expires_at: at(200),
    })
}

fn malformed(case: &Value, key: &str) -> ! {
    panic!("{}: bad `{key}` in {case}", case["name"])
}

fn text<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key].as_str().unwrap_or_else(|| malformed(case, key))
}

fn expected(case: &Value) -> Decision {
    match (text(case, "permitted"), text(case, "autonomous")) {
        ("allow", "allow") => Decision::Allow,
        ("allow", "deny") => Decision::NeedsApproval,
        ("deny", "deny") => Decision::Deny(DenyReason::NotPermitted {
            principal: geekofio("Agent", "a"),
        }),
        _ => malformed(case, "permitted/autonomous"),
    }
}

// The request and entities are built the way charter/policies/tests/run builds them.
fn run_case(engine: &Engine, case: &Value) -> Decision {
    let kind = text(case, "resource");
    let is_agent = kind == "Agent";
    // jq's `//` takes null and false for absent, and its `has` refuses false.
    let resource_id = match &case["resourceId"] {
        Value::Null => None,
        Value::Bool(false) if !is_agent => None,
        Value::String(id) => Some(id.as_str()),
        _ => malformed(case, "resourceId"),
    };
    let orchestrator = case["orchestrator"]
        .as_bool()
        .unwrap_or_else(|| malformed(case, "orchestrator"));

    let mut agents = serde_json::Map::from_iter([("a".to_owned(), Value::Null)]);
    match &case["agents"] {
        Value::Null | Value::Bool(false) => {}
        Value::Object(extra) => agents.extend(extra.clone()),
        _ => malformed(case, "agents"),
    }
    if let Some(id) = resource_id.filter(|_| is_agent)
        && !agents.contains_key(id)
    {
        malformed(case, "resourceId");
    }

    let mut entities: Vec<_> = agents
        .iter()
        .map(|(id, parent)| {
            let parent = match parent {
                Value::Null | Value::Bool(false) => None,
                Value::String(parent) => Some(parent.as_str()),
                _ => malformed(case, "agents"),
            };
            agent_json(id, parent, id == "a" && orchestrator)
        })
        .collect();
    if !is_agent {
        entities.push(resource_json(kind, "r"));
    }

    if !case["context"].is_object() {
        malformed(case, "context");
    }
    let context = Context::from_json_value(case["context"].clone(), None)
        .unwrap_or_else(|_| malformed(case, "context"));

    let default_id = if is_agent { "a" } else { "r" };
    decide(
        engine,
        &[geekofio("Agent", "a")],
        text(case, "action"),
        &geekofio(kind, resource_id.unwrap_or(default_id)),
        context,
        entities,
    )
}

fn sample_case() -> Value {
    json!({
        "name": "sample", "orchestrator": false, "action": "retireSubordinate",
        "resource": "Agent", "resourceId": "c", "agents": { "c": "a" },
        "context": { "actorIsParent": true },
        "permitted": "allow", "autonomous": "allow",
    })
}

fn panic_message(case: &Value) -> Option<String> {
    let engine = charter_engine();
    let run = || (expected(case), run_case(&engine, case));
    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).err()?;
    payload.downcast_ref::<String>().cloned()
}

#[test]
fn a_parent_of_null_or_false_is_no_parent() {
    let engine = charter_engine();
    for parent in [Value::Null, Value::Bool(false)] {
        let mut case = sample_case();
        case["agents"]["c"] = parent;
        assert_eq!(run_case(&engine, &case), refused("a"));
    }
}

#[test]
fn a_malformed_case_panics_with_its_name() {
    assert_eq!(panic_message(&sample_case()), None);

    let bad = [
        ("/agents/c", json!(1)),
        ("/agents/c", json!(true)),
        ("/agents/c", json!({})),
        ("/agents", json!([])),
        ("/action", json!(1)),
        ("/resource", Value::Null),
        ("/resourceId", json!(1)),
        ("/resourceId", json!(false)),
        ("/orchestrator", Value::Null),
        ("/context", Value::Null),
        ("/context", json!({ "layer": null })),
        ("/permitted", Value::Null),
        ("/autonomous", json!(true)),
    ];
    for (pointer, value) in bad {
        let mut case = sample_case();
        *case.pointer_mut(pointer).unwrap() = value;
        let message = panic_message(&case);
        assert!(
            message.as_ref().is_some_and(|m| m.contains("sample")),
            "{case}: {message:?}"
        );
    }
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

/// Facts of the wrong type, which the schema turns away before a policy reads them.
#[test]
fn a_fact_of_the_wrong_type_is_an_invalid_request() {
    let engine = charter_engine();
    let table: Value = serde_json::from_str(&charter_file("tests/wrong-types.json")).unwrap();
    let cases = table.as_array().expect("the table is an array");
    assert!(cases.len() >= 12, "only {} cases", cases.len());

    for case in cases {
        let name = text(case, "name");
        assert_eq!(case["unvalidated"], json!(true), "{name}");
        let denied = (text(case, "permitted"), text(case, "autonomous"));
        assert_eq!(denied, ("deny", "deny"), "{name}");
        let got = run_case(&engine, case);
        assert!(invalid(&got), "{name}: {got:?}");

        // With the type put right the request is taken, so nothing else is wrong with it.
        let righted = run_case(&engine, &retyped(case));
        assert!(!invalid(&righted), "{name}: {righted:?}");
    }
}

fn invalid(decision: &Decision) -> bool {
    matches!(decision, Decision::Deny(DenyReason::InvalidRequest { principal, .. })
        if *principal == geekofio("Agent", "a"))
}

/// The case with its one fact written as a string turned into what the string says.
fn retyped(case: &Value) -> Value {
    let mut case = case.clone();
    let context = case["context"].as_object_mut().unwrap();
    let mut strings = 0;
    for value in context.values_mut() {
        if let Some(written) = value.as_str() {
            *value = serde_json::from_str(written).unwrap();
            strings += 1;
        }
    }
    assert_eq!(strings, 1, "{case}");
    case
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
        Context::from_json_value(context, None).unwrap(),
        entities,
    )
}

fn refused(id: &str) -> Decision {
    Decision::Deny(DenyReason::NotPermitted {
        principal: geekofio("Agent", id),
    })
}

fn budget(above_approval: bool) -> Value {
    json!({
        "withinParentBudget": true,
        "aboveApprovalBudget": above_approval,
        "actorIsParent": true,
        "kindApproved": true,
        "kindWithinParentKind": true,
    })
}

fn parent(actor_is: bool) -> Value {
    json!({ "actorIsParent": actor_is })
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
fn a_child_cannot_modify_the_rules() {
    let decision = decide_for_child("modifyRules", "Rules", "rules", json!({}));
    assert_eq!(decision, refused("root"));
}

#[test]
fn a_child_retires_its_own_child() {
    let decision = decide_for_child("retireSubordinate", "Agent", "grandchild", parent(true));
    assert_eq!(decision, Decision::Allow);
}

#[test]
fn a_child_cannot_retire_its_sibling() {
    let decision = decide_for_child("retireSubordinate", "Agent", "sibling", parent(true));
    assert_eq!(decision, refused("child"));
    // The fact is one for the whole chain, so the true one stops at the root.
    let decision = decide_for_child("retireSubordinate", "Agent", "sibling", parent(false));
    assert_eq!(decision, refused("root"));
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
