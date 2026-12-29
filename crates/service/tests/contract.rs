//! `Call` against the charter's schema: one variant for each action, with its resource type,
//! context and tier. The schema's action groups are the charter's tiers.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::charter::charter_file;
use common::*;
use geekofio_gateway::cedar_policy::{Effect, PolicySet, SchemaFragment};
use geekofio_service::{Call, Tier};
use serde_json::Value;
use sqlx::PgPool;

/// The resource type and context keys of each action.
type Actions = BTreeMap<String, (Vec<String>, BTreeSet<String>)>;

// No wildcard, so a new variant fails to build until it has a number, and the count below
// then asks for an example of it.
fn number(call: &Call) -> usize {
    match call {
        Call::ReadPublicPage { .. } => 0,
        Call::WriteFinding { .. } => 1,
        Call::WriteTask { .. } => 2,
        Call::RecordSimulatedLedgerEntry { .. } => 3,
        Call::ReadFinding { .. } => 4,
        Call::ReadTask { .. } => 5,
        Call::ReadLedgerEntry { .. } => 6,
        Call::PublishExport { .. } => 7,
        Call::ChangeWorkerProfile { .. } => 8,
        Call::ProposeAmendment { .. } => 9,
        Call::ModifyRules { .. } => 10,
        Call::AccessCredential { .. } => 11,
        Call::MakeRealPayment { .. } => 12,
        Call::CreateOutsideAccount { .. } => 13,
        Call::ExtendLease { .. } => 14,
        Call::ContactOutsideParty { .. } => 15,
        Call::CreateSubordinate { .. } => 16,
        Call::FundSubordinate { .. } => 17,
        Call::RetireSubordinate { .. } => 18,
    }
}

const VARIANTS: usize = 19;

/// Written out by hand, so that two actions of one shape cannot trade names in `Call`.
fn expected_action(call: &Call) -> &'static str {
    match call {
        Call::ReadPublicPage { .. } => "readPublicPage",
        Call::WriteFinding { .. } => "writeFinding",
        Call::WriteTask { .. } => "writeTask",
        Call::RecordSimulatedLedgerEntry { .. } => "recordSimulatedLedgerEntry",
        Call::ReadFinding { .. } => "readFinding",
        Call::ReadTask { .. } => "readTask",
        Call::ReadLedgerEntry { .. } => "readLedgerEntry",
        Call::PublishExport { .. } => "publishExport",
        Call::ChangeWorkerProfile { .. } => "changeWorkerProfile",
        Call::ProposeAmendment { .. } => "proposeAmendment",
        Call::ModifyRules { .. } => "modifyRules",
        Call::AccessCredential { .. } => "accessCredential",
        Call::MakeRealPayment { .. } => "makeRealPayment",
        Call::CreateOutsideAccount { .. } => "createOutsideAccount",
        Call::ExtendLease { .. } => "extendLease",
        Call::ContactOutsideParty { .. } => "contactOutsideParty",
        Call::CreateSubordinate { .. } => "createSubordinate",
        Call::FundSubordinate { .. } => "fundSubordinate",
        Call::RetireSubordinate { .. } => "retireSubordinate",
    }
}

fn examples() -> Vec<Call> {
    let mut calls = free();
    calls.extend(approval_tier());
    calls.extend(forbidden());
    calls.extend([create("new", 1), fund("worker", 1), retire("worker")]);
    calls
}

/// Charter 3.3, written out by hand.
const TIERS: [(&str, Tier); VARIANTS] = [
    ("readPublicPage", Tier::Free),
    ("writeFinding", Tier::Free),
    ("writeTask", Tier::Free),
    ("recordSimulatedLedgerEntry", Tier::Free),
    ("readFinding", Tier::Free),
    ("readTask", Tier::Free),
    ("readLedgerEntry", Tier::Free),
    ("publishExport", Tier::Approval),
    ("changeWorkerProfile", Tier::Approval),
    ("proposeAmendment", Tier::Approval),
    ("modifyRules", Tier::Forbidden),
    ("accessCredential", Tier::Forbidden),
    ("makeRealPayment", Tier::Forbidden),
    ("createOutsideAccount", Tier::Forbidden),
    ("extendLease", Tier::Forbidden),
    ("contactOutsideParty", Tier::Forbidden),
    ("createSubordinate", Tier::Subordinate),
    ("fundSubordinate", Tier::Subordinate),
    ("retireSubordinate", Tier::Subordinate),
];

fn group(tier: Tier) -> Option<&'static str> {
    match tier {
        Tier::Free => Some("Free"),
        Tier::Approval => Some("Approval"),
        Tier::Forbidden => Some("Forbidden"),
        Tier::Subordinate => None,
    }
}

#[test]
fn each_call_has_the_tier_of_the_table() {
    let calls: BTreeMap<_, _> = examples()
        .iter()
        .map(|call| (call.action(), call.tier()))
        .collect();
    assert_eq!(calls, TIERS.into_iter().collect());
}

#[test]
fn the_tiers_are_the_schemas_action_groups() {
    let source = charter_file("schema.cedarschema");
    let (fragment, _) = SchemaFragment::from_cedarschema_str(&source).unwrap();
    let json = fragment.to_json_value().unwrap();
    let actions = json["Geekofio"]["actions"].as_object().unwrap();
    let schema: BTreeMap<&str, Vec<&str>> = actions
        .iter()
        .map(|(name, action)| {
            let groups = action.get("memberOf").and_then(Value::as_array);
            let groups = groups.into_iter().flatten();
            let ids = groups.map(|group| group["id"].as_str().unwrap());
            (name.as_str(), ids.collect())
        })
        .collect();
    let groups = [Tier::Free, Tier::Approval, Tier::Forbidden]
        .into_iter()
        .filter_map(group)
        .map(|name| (name, Vec::new()));
    let table = TIERS
        .into_iter()
        .map(|(action, tier)| (action, group(tier).into_iter().collect()));
    assert_eq!(schema, groups.chain(table).collect());
}

/// A new forbid, or an action the table does not have, asks for someone to read charter 3.3
/// against `Call::tier` again.
#[test]
fn the_policies_name_no_new_action_or_forbid() {
    let known: BTreeSet<_> = TIERS
        .into_iter()
        .flat_map(|(action, tier)| [Some(action), group(tier)])
        .flatten()
        .collect();
    for name in ["permitted.cedar", "autonomous.cedar"] {
        let source = charter_file(name);
        let named: BTreeSet<_> = source
            .split("Action::\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert!(named.is_subset(&known), "{name}: {named:?}");
        assert!(named.contains("Forbidden"), "{name}");

        let policies: PolicySet = source.parse().unwrap();
        let forbids: BTreeSet<_> = policies
            .policies()
            .filter(|policy| policy.effect() == Effect::Forbid)
            .map(|policy| policy.annotation("id").unwrap())
            .collect();
        let expected = [
            "forbid-forbidden-tier",
            "forbid-agent-amending-core",
            "forbid-non-orchestrator-amending-governance",
        ];
        assert_eq!(forbids, expected.into(), "{name}");
    }
}

/// Every action that applies to something. The tiers' groups apply to nothing.
fn charters() -> Actions {
    let source = charter_file("schema.cedarschema");
    let (fragment, _) = SchemaFragment::from_cedarschema_str(&source).unwrap();
    let json = fragment.to_json_value().unwrap();
    let actions = json["Geekofio"]["actions"].as_object().unwrap();
    actions
        .iter()
        .filter_map(|(name, action)| Some((name, action.get("appliesTo")?)))
        .map(|(name, applies)| {
            let types = applies["resourceTypes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|kind| kind.as_str().unwrap().to_owned())
                .collect();
            let keys = applies
                .get("context")
                .and_then(|context| context.get("attributes"))
                .and_then(Value::as_object)
                .map(|keys| keys.keys().cloned().collect())
                .unwrap_or_default();
            (name.clone(), (types, keys))
        })
        .filter(|(_, (types, _)): &(String, (Vec<String>, BTreeSet<String>))| !types.is_empty())
        .collect()
}

#[test]
fn the_calls_are_the_schemas_actions_one_for_one() {
    let examples = examples();
    let numbers: BTreeSet<_> = examples.iter().map(number).collect();
    assert_eq!(numbers, (0..VARIANTS).collect());
    assert_eq!(examples.len(), VARIANTS);
    let calls: Actions = examples
        .iter()
        .map(|call| {
            let types = vec![call.resource_type().to_owned()];
            let keys = call.context_keys().iter().map(|&key| key.to_owned());
            (call.action().to_owned(), (types, keys.collect()))
        })
        .collect();
    assert_eq!(calls.len(), VARIANTS);
    assert_eq!(calls, charters());
    for call in &examples {
        assert_eq!(call.action(), expected_action(call), "{call:?}");
    }
}

/// The engine checks each request against the schema, so none may come back as invalid.
#[sqlx::test(migrations = false)]
async fn every_call_makes_a_request_the_schema_accepts(pool: PgPool) {
    let world = World::new(pool).await;
    for call in examples() {
        let (action, keys) = (expected_action(&call), call.context_keys());
        let _ = world.call("boss", call).await;
        let row = world.last().await;
        assert!(
            matches!(
                row.reason.as_deref(),
                None | Some("not_permitted" | "forbidden_action")
            ),
            "{action}: {row:?}"
        );
        assert_eq!(row.action, format!("Geekofio::Action::\"{action}\""));
        for key in keys {
            assert!(
                row.context.contains(&format!("\"{key}\"")),
                "{action}: {key}"
            );
        }
    }
    world.finish().await;
}
