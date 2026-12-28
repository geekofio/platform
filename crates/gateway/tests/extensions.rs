//! The engine takes no extension value, though Cedar has them compiled in.

mod common;

use common::*;
use geekofio_gateway::cedar_policy::{
    Authorizer, Context, Entities, PolicySet, Request, Schema, ValidationMode, Validator,
};
use geekofio_gateway::{
    Decision, DenyReason, Engine, EngineError, PolicySetName, context_from_json,
};
use serde_json::{Value, json};

/// Every extension function, in a condition that evaluates.
const CALLS: [(&str, &str); 19] = [
    ("ip", r#"ip("10.0.0.1") == ip("10.0.0.1")"#),
    ("isIpv4", r#"ip("10.0.0.1").isIpv4()"#),
    ("isIpv6", r#"ip("::1").isIpv6()"#),
    ("isLoopback", r#"ip("::1").isLoopback()"#),
    ("isMulticast", r#"ip("ff00::1").isMulticast()"#),
    ("isInRange", r#"ip("10.0.0.1").isInRange(ip("10.0.0.0/8"))"#),
    ("decimal", r#"decimal("1.0") == decimal("1.0")"#),
    ("lessThan", r#"decimal("1.0").lessThan(decimal("2.0"))"#),
    (
        "lessThanOrEqual",
        r#"decimal("1.0").lessThanOrEqual(decimal("2.0"))"#,
    ),
    (
        "greaterThan",
        r#"decimal("2.0").greaterThan(decimal("1.0"))"#,
    ),
    (
        "greaterThanOrEqual",
        r#"decimal("2.0").greaterThanOrEqual(decimal("1.0"))"#,
    ),
    (
        "datetime",
        r#"datetime("2024-01-01") < datetime("2025-01-01")"#,
    ),
    ("duration", r#"duration("1d") > duration("1h")"#),
    (
        "offset",
        r#"datetime("2024-01-01").offset(duration("1d")) == datetime("2024-01-02")"#,
    ),
    (
        "durationSince",
        r#"datetime("2024-01-02").durationSince(datetime("2024-01-01")) == duration("1d")"#,
    ),
    (
        "toDate",
        r#"datetime("2024-01-01").toDate() == datetime("2024-01-01")"#,
    ),
    (
        "toTime",
        r#"datetime("2024-01-01").toTime() == duration("0ms")"#,
    ),
    (
        "toMilliseconds",
        r#"duration("1s").toMilliseconds() == 1000"#,
    ),
    ("toDays", r#"duration("2d").toDays() == 2"#),
];

const VALUES: [(&str, &str, &str); 4] = [
    ("ipaddr", "ip", "10.0.0.1"),
    ("decimal", "decimal", "1.5"),
    ("datetime", "datetime", "2024-01-01"),
    ("duration", "duration", "1h"),
];

fn value(function: &str, argument: &str) -> Value {
    json!({ "__extn": { "fn": function, "arg": argument } })
}

fn plain_cedar_allows(policies: &str) -> bool {
    let case = Case::new(&["a"]);
    let request = Request::new(
        agent("a"),
        case.action,
        case.resource,
        Context::empty(),
        None,
    )
    .unwrap();
    let policies: PolicySet = policies.parse().unwrap();
    let response = Authorizer::new().is_authorized(&request, &policies, &case.entities);
    assert_eq!(response.diagnostics().errors().count(), 0, "{policies}");
    response.decision() == geekofio_gateway::cedar_policy::Decision::Allow
}

#[test]
fn a_policy_that_calls_an_extension_function_is_refused_in_either_set() {
    for (function, condition) in CALLS {
        let policy = format!("permit(principal, action, resource) when {{ {condition} }};");
        assert!(plain_cedar_allows(&policy), "{function}");
        let (schema, _) = Schema::from_cedarschema_str(SCHEMA).unwrap();
        let validated =
            Validator::new(schema).validate(&policy.parse().unwrap(), ValidationMode::Strict);
        assert!(validated.validation_passed(), "{function}: {validated}");

        for (permitted, autonomous, set) in [
            (policy.as_str(), PERMIT_ALL, PolicySetName::Permitted),
            (PERMIT_ALL, policy.as_str(), PolicySetName::Autonomous),
        ] {
            match Engine::new(SCHEMA, permitted, autonomous).map(drop) {
                Err(EngineError::Extension {
                    set: found,
                    function: named,
                }) => {
                    assert_eq!(found, set, "{function}");
                    // The first call the engine meets is named, not always the outer one.
                    assert!(CALLS.iter().any(|(name, _)| *name == named), "{named}");
                }
                other => panic!("{function}: {other:?}"),
            }
        }
    }
}

#[test]
fn a_call_anywhere_in_a_condition_is_found() {
    for condition in [
        r#"when { [ip("::1")].contains(ip("::1")) }"#,
        r#"when { { a: ip("::1") } has a }"#,
        r#"when { if true then ip("::1").isLoopback() else false }"#,
        r#"when { false || !(ip("::1").isLoopback()) || true }"#,
        r#"unless { ip("::1").isLoopback() }"#,
        r#"when { true } when { decimal("1.0") == 1 || true }"#,
    ] {
        let policy = format!("forbid(principal, action, resource) {condition};");
        let refused = Engine::new(SCHEMA, &policy, PERMIT_ALL).map(drop);
        assert!(
            matches!(refused, Err(EngineError::Extension { .. })),
            "{condition}: {refused:?}"
        );
    }
}

#[test]
fn a_schema_that_uses_an_extension_type_is_refused() {
    for (ty, _, _) in VALUES {
        let action = "action push appliesTo { principal: Agent, resource: Repo";
        let schemas = [
            format!("entity Agent; entity Repo {{ v: {ty} }}; {action} }};"),
            format!("entity Agent {{ v?: __cedar::{ty} }}; entity Repo; {action} }};"),
            format!("entity Agent; entity Repo tags {ty}; {action} }};"),
            format!("entity Agent; entity Repo tags Set<{ty}>; {action} }};"),
            format!("entity Agent; entity Repo; {action}, context: {{ v: {ty} }} }};"),
            format!(
                "entity Agent; entity Repo; {action}, context: {{ r: {{ s: Set<{ty}> }} }} }};"
            ),
            format!("type T = {ty}; entity Agent; entity Repo {{ v: T }}; {action} }};"),
        ];
        for schema in schemas {
            assert!(Schema::from_cedarschema_str(&schema).is_ok(), "{schema}");
            match Engine::new(&schema, PERMIT_ALL, PERMIT_ALL).map(drop) {
                Err(EngineError::SchemaExtension { name }) => assert_eq!(name, ty, "{schema}"),
                other => panic!("{schema}: {other:?}"),
            }
            let plain = schema.replace(&format!("__cedar::{ty}"), "Long");
            let plain = plain.replace(ty, "Long");
            assert!(
                Engine::new(&plain, PERMIT_ALL, PERMIT_ALL).is_ok(),
                "{plain}"
            );
        }
    }
}

#[test]
fn an_extension_value_in_a_context_is_refused() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    for (_, function, argument) in VALUES {
        let extension = value(function, argument);
        for wrapped in [
            extension.clone(),
            json!([extension.clone()]),
            json!({ "a": [1, { "b": extension }] }),
        ] {
            let json = json!({ "plain": 1, "v": wrapped });
            let mut case = Case::new(&["a"]);
            case.context = Context::from_json_value(json.clone(), None).unwrap();
            let refused = DenyReason::ContextExtension {
                name: "v".to_owned(),
            };
            assert_eq!(case.decide(&engine), Decision::Deny(refused.clone()));
            let parsed = context_from_json(json.to_string().as_bytes());
            assert_eq!(parsed.map(drop), Err(Box::new(refused)));
        }
    }
    assert_eq!(Case::new(&["a"]).decide(&engine), Decision::Allow);
}

#[test]
fn an_extension_value_on_an_entity_is_refused() {
    let engine = engine(PERMIT_ALL, PERMIT_ALL);
    for (_, function, argument) in VALUES {
        for place in ["attrs", "tags"] {
            let mut resource = json!({
                "uid": { "type": "Repo", "id": "octo-org/example" }, "attrs": {}, "parents": []
            });
            resource[place] = json!({ "v": [{ "a": value(function, argument) }] });
            let agent = json!({
                "uid": { "type": "Agent", "id": "a" }, "attrs": {}, "parents": []
            });
            let mut case = Case::new(&["a"]);
            case.entities = Entities::from_json_value(json!([agent, resource]), None).unwrap();
            let uid = case.resource.clone();
            let name = "v".to_owned();
            assert_eq!(
                case.decide(&engine),
                Decision::Deny(DenyReason::EntityExtension { uid, name }),
                "{function} {place}"
            );
        }
    }
}

#[test]
fn plain_cedar_takes_the_same_values() {
    for (_, function, argument) in VALUES {
        let json = json!({ "v": value(function, argument) });
        let context = Context::from_json_value(json, None).unwrap();
        let case = Case::new(&["a"]);
        let request = Request::new(agent("a"), case.action, case.resource, context, None).unwrap();
        let policy = format!(
            r#"permit(principal, action, resource) when {{ context.v == {function}("{argument}") }};"#
        );
        let response =
            Authorizer::new().is_authorized(&request, &policy.parse().unwrap(), &case.entities);
        assert_eq!(
            response.decision(),
            geekofio_gateway::cedar_policy::Decision::Allow,
            "{function}"
        );
    }
}

#[test]
fn an_extension_call_in_agent_json_is_refused_whatever_it_returns() {
    let ip = |text| value("ip", text);
    let duration = value("duration", "1ms");
    let decimal = |text| value("decimal", text);
    let calls = [
        value("ip", "10.0.0.1"),
        json!({ "__extn": { "fn": "isIpv4", "arg": ip("10.0.0.1") } }),
        json!({ "__extn": { "fn": "toMilliseconds", "arg": duration } }),
        json!({ "__extn": { "fn": "lessThan", "args": [decimal("1.0"), decimal("2.0")] } }),
        json!({ "__extn": { "fn": "isInRange", "args": [ip("10.0.0.1"), ip("10.0.0.0/8")] } }),
        json!({ "__extn": { "fn": "no such function", "arg": "" } }),
        json!({ "__extn": 1 }),
        json!({ "__expr": "1 + 1" }),
    ];
    for call in calls {
        for wrapped in [
            call.clone(),
            json!([1, call.clone()]),
            json!({ "a": [{ "b": call }] }),
        ] {
            let json = json!({ "plain": 1, "v": wrapped }).to_string();
            let name = "v".to_owned();
            assert_eq!(
                context_from_json(json.as_bytes()).map(drop),
                Err(Box::new(DenyReason::ContextExtension { name })),
                "{json}"
            );
        }
    }
    // The key is what it says once read, and it can be the context's own.
    for (json, key) in [
        (r#"{"v":{"\u005f_extn":{"fn":"ip","arg":"::1"}}}"#, "v"),
        (r#"{"__extn":{"fn":"unknown","arg":"x"}}"#, "__extn"),
        (r#"{"__expr":"x"}"#, "__expr"),
    ] {
        let name = key.to_owned();
        assert_eq!(
            context_from_json(json.as_bytes()).map(drop),
            Err(Box::new(DenyReason::ContextExtension { name })),
            "{json}"
        );
    }
}

#[test]
fn plain_cedar_runs_a_call_that_leaves_no_extension_value() {
    let json = json!({ "v": { "__extn": { "fn": "isIpv4", "arg": value("ip", "10.0.0.1") } } });
    let context = Context::from_json_value(json, None).unwrap();
    assert_eq!(context.to_json_value().unwrap(), json!({ "v": true }));
}
