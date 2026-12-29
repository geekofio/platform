//! `Call` against the charter's schema: one variant for each action, with its resource type
//! and context.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::charter::charter_file;
use common::*;
use geekofio_gateway::cedar_policy::SchemaFragment;
use geekofio_service::Call;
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
            matches!(row.reason.as_deref(), None | Some("not_permitted")),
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
