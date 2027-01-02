//! Records what the engine decides under the pinned charter.

mod common;

use std::path::Path;

use common::{at, context, uid};
use geekofio_audit::{ContextValue, Entry, Head, Outcome, ReasonCode, verify};
use geekofio_gateway::cedar_policy::{Entities, EntityUid};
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

fn geekofio(kind: &str, id: &str) -> EntityUid {
    uid(&format!(r#"Geekofio::{kind}::"{id}""#))
}

fn agent(id: &str, parents: &[&str]) -> Value {
    let parents: Vec<_> = parents
        .iter()
        .map(|id| json!({ "type": "Geekofio::Agent", "id": id }))
        .collect();
    json!({
        "uid": { "type": "Geekofio::Agent", "id": id },
        "attrs": { "orchestrator": false },
        "parents": parents,
    })
}

// A target agent is a child of the acting agent, anything else stands alone.
fn resource(kind: &str, id: &str) -> Value {
    if kind == "Agent" {
        return agent(id, &["a"]);
    }
    json!({ "uid": { "type": format!("Geekofio::{kind}"), "id": id }, "attrs": {}, "parents": [] })
}

struct Log {
    engine: Engine,
    entries: Vec<Entry>,
}

impl Log {
    fn decide(&mut self, action: &str, kind: &str, id: &str, attempt: (Value, u64)) {
        let (values, lease_expires_at) = attempt;
        let entities = vec![agent("a", &[]), resource(kind, id)];
        let entities = Entities::from_json_value(Value::Array(entities), None).unwrap();
        let chain = [geekofio("Agent", "a")];
        let context = context(values);
        let request = ActionRequest {
            chain: &chain,
            action: &geekofio("Action", action),
            resource: &geekofio(kind, id),
            context: &context,
            entities: &entities,
            now: at(100),
            lease_expires_at: at(lease_expires_at),
        };
        let decision = self.engine.decide(&request);
        let entry = Entry::record(self.entries.last(), request.now, &request, &decision).unwrap();
        self.entries.push(entry);
    }
}

#[test]
fn records_the_charter_tiers_and_a_lapsed_lease() {
    let engine = Engine::new(
        &charter_file("schema.cedarschema"),
        &charter_file("permitted.cedar"),
        &charter_file("autonomous.cedar"),
    )
    .unwrap();
    let mut log = Log {
        engine,
        entries: Vec::new(),
    };
    let none = || (json!({}), 200);
    log.decide("readPublicPage", "PublicPage", "page", none());
    log.decide("publishExport", "Export", "export", none());
    log.decide("modifyRules", "Rules", "rules", none());
    log.decide("readPublicPage", "PublicPage", "page", (json!({}), 100));
    let budget = json!({
        "withinParentBudget": true,
        "aboveApprovalBudget": false,
        "actorIsParent": true,
        "kindApproved": true,
        "kindWithinParentKind": true,
    });
    log.decide("createSubordinate", "Agent", "b", (budget, 200));

    let head = Head::of(log.entries.last()).unwrap();
    assert_eq!(head.count, 5);
    assert_eq!(verify(&log.entries, &head), Ok(()));

    let outcomes: Vec<_> = log.entries.iter().map(|entry| &entry.outcome).collect();
    let denied = |reason, detail: &str| Outcome::Deny {
        reason,
        detail: detail.to_owned(),
    };
    assert_eq!(
        outcomes,
        [
            &Outcome::Allow,
            &Outcome::NeedsApproval,
            &denied(ReasonCode::NotPermitted, r#"Geekofio::Agent::"a""#),
            &denied(ReasonCode::LeaseLapsed, ""),
            &Outcome::Allow,
        ]
    );
    assert_eq!(
        log.entries[4].context["withinParentBudget"],
        ContextValue::Bool(true)
    );
    assert_eq!(
        log.entries[4].context["aboveApprovalBudget"],
        ContextValue::Bool(false)
    );
}

const PERMIT: &str = "permit(principal, action, resource);";

// The second and third policies of the set are `policy1` and `policy2`.
const OVERFLOWING: &str = "permit(principal, action, resource);
    forbid(principal, action, resource) when { context.size + 9223372036854775807 > 0 };
    forbid(principal, action, resource) when { context.size * 9223372036854775807 * 2 > 0 };";

/// Records the engine's evaluation error, and checks that the order of errors is not kept.
fn evaluation_error_detail(permitted: &str, autonomous: &str) -> String {
    let engine = Engine::new(
        "entity Agent; entity Repo;
         action push appliesTo { principal: Agent, resource: Repo, context: { size: Long } };",
        permitted,
        autonomous,
    )
    .unwrap();
    let chain = [uid(r#"Agent::"a""#)];
    let resource = uid(r#"Repo::"octo-org/example""#);
    let entities = Entities::from_json_value(
        json!([
            { "uid": { "type": "Agent", "id": "a" }, "attrs": {}, "parents": [] },
            { "uid": { "type": "Repo", "id": "octo-org/example" }, "attrs": {}, "parents": [] },
        ]),
        None,
    )
    .unwrap();
    let context = context(json!({ "size": 1 }));
    let request = ActionRequest {
        chain: &chain,
        action: &uid(r#"Action::"push""#),
        resource: &resource,
        context: &context,
        entities: &entities,
        now: at(100),
        lease_expires_at: at(200),
    };
    let mut decision = engine.decide(&request);
    let entry = Entry::record(None, at(100), &request, &decision).unwrap();

    let Decision::Deny(DenyReason::EvaluationError { errors, .. }) = &mut decision else {
        panic!("not an evaluation error: {decision:?}");
    };
    assert_eq!(errors.len(), 2);
    errors.reverse();
    let reordered = Entry::record(None, at(100), &request, &decision).unwrap();
    assert_eq!(reordered, entry);

    let Outcome::Deny { reason, detail } = entry.outcome else {
        panic!("not a deny: {:?}", entry.outcome);
    };
    assert_eq!(reason, ReasonCode::EvaluationError);
    detail
}

#[test]
fn an_evaluation_error_names_its_set_and_every_failing_policy() {
    for (set, permitted, autonomous) in [
        ("permitted", OVERFLOWING, PERMIT),
        ("autonomous", PERMIT, OVERFLOWING),
    ] {
        let detail = evaluation_error_detail(permitted, autonomous);
        let start = format!(r#"{set} policies, principal Agent::"a": "#);
        assert!(detail.starts_with(&start), "{detail}");
        assert!(detail.contains("`policy1`"), "{detail}");
        assert!(detail.contains("`policy2`"), "{detail}");
    }
}
