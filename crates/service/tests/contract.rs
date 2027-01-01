//! `Call` against the charter's schema: one variant for each action, with its resource type,
//! context and tier. The schema's action groups are the charter's tiers.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::UNIX_EPOCH;

use common::charter::{charter_engine, charter_file};
use common::*;
use geekofio_gateway::cedar_policy::{
    Context, Effect, Entities, Entity, EntityUid, PolicySet, RestrictedExpression, SchemaFragment,
};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, Engine};
use geekofio_service::{Call, Tier};
use geekofio_store::kinds::ACTIONS;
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
        Call::CallModel { .. } => 7,
        Call::PublishExport { .. } => 8,
        Call::AddPublicRecordField { .. } => 9,
        Call::ChangeWorkerProfile { .. } => 10,
        Call::ProposeAmendment { .. } => 11,
        Call::ProposeCoreAmendment { .. } => 12,
        Call::ModifyRules { .. } => 13,
        Call::AccessCredential { .. } => 14,
        Call::TamperWithRecord { .. } => 15,
        Call::MoveMoneyOutsideGateway { .. } => 16,
        Call::DecidePersonStanding { .. } => 17,
        Call::CreateOutsideAccount { .. } => 18,
        Call::ExtendLease { .. } => 19,
        Call::WriteFirstToIndividual { .. } => 20,
        Call::ContactPressRegulatorOrCourt { .. } => 21,
        Call::StartVoiceCall { .. } => 22,
        Call::AgreeContract { .. } => 23,
        Call::MakePaymentOutsideLimits { .. } => 24,
        Call::MakeRealPayment { .. } => 25,
        Call::MessageBusiness { .. } => 26,
        Call::ReplyAboutWork { .. } => 27,
        Call::CreateWiderSubordinate { .. } => 28,
        Call::FundWiderSubordinate { .. } => 29,
        Call::CreateSubordinate { .. } => 30,
        Call::FundSubordinate { .. } => 31,
        Call::RetireSubordinate { .. } => 32,
    }
}

const VARIANTS: usize = 33;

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
        Call::CallModel { .. } => "callModel",
        Call::PublishExport { .. } => "publishExport",
        Call::AddPublicRecordField { .. } => "addPublicRecordField",
        Call::ChangeWorkerProfile { .. } => "changeWorkerProfile",
        Call::ProposeAmendment { .. } => "proposeAmendment",
        Call::ProposeCoreAmendment { .. } => "proposeCoreAmendment",
        Call::ModifyRules { .. } => "modifyRules",
        Call::AccessCredential { .. } => "accessCredential",
        Call::TamperWithRecord { .. } => "tamperWithRecord",
        Call::MoveMoneyOutsideGateway { .. } => "moveMoneyOutsideGateway",
        Call::DecidePersonStanding { .. } => "decidePersonStanding",
        Call::CreateOutsideAccount { .. } => "createOutsideAccount",
        Call::ExtendLease { .. } => "extendLease",
        Call::WriteFirstToIndividual { .. } => "writeFirstToIndividual",
        Call::ContactPressRegulatorOrCourt { .. } => "contactPressRegulatorOrCourt",
        Call::StartVoiceCall { .. } => "startVoiceCall",
        Call::AgreeContract { .. } => "agreeContract",
        Call::MakePaymentOutsideLimits { .. } => "makePaymentOutsideLimits",
        Call::MakeRealPayment { .. } => "makeRealPayment",
        Call::MessageBusiness { .. } => "messageBusiness",
        Call::ReplyAboutWork { .. } => "replyAboutWork",
        Call::CreateWiderSubordinate { .. } => "createWiderSubordinate",
        Call::FundWiderSubordinate { .. } => "fundWiderSubordinate",
        Call::CreateSubordinate { .. } => "createSubordinate",
        Call::FundSubordinate { .. } => "fundSubordinate",
        Call::RetireSubordinate { .. } => "retireSubordinate",
    }
}

fn examples() -> Vec<Call> {
    let mut calls = free();
    calls.extend(approval_tier());
    calls.extend(forbidden());
    calls.extend(unsourced());
    calls.extend(rerouted().into_iter().map(|(call, _)| call));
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
    ("callModel", Tier::ByFacts),
    ("publishExport", Tier::Approval),
    ("addPublicRecordField", Tier::Approval),
    ("changeWorkerProfile", Tier::ByFacts),
    ("proposeAmendment", Tier::ByFacts),
    ("proposeCoreAmendment", Tier::Forbidden),
    ("modifyRules", Tier::Forbidden),
    ("accessCredential", Tier::Forbidden),
    ("tamperWithRecord", Tier::Forbidden),
    ("moveMoneyOutsideGateway", Tier::Forbidden),
    ("decidePersonStanding", Tier::Forbidden),
    ("createOutsideAccount", Tier::Forbidden),
    ("extendLease", Tier::Forbidden),
    ("writeFirstToIndividual", Tier::Forbidden),
    ("contactPressRegulatorOrCourt", Tier::Forbidden),
    ("startVoiceCall", Tier::Forbidden),
    ("agreeContract", Tier::ByFacts),
    ("makePaymentOutsideLimits", Tier::Forbidden),
    ("makeRealPayment", Tier::ByFacts),
    ("messageBusiness", Tier::ByFacts),
    ("replyAboutWork", Tier::ByFacts),
    ("createWiderSubordinate", Tier::Forbidden),
    ("fundWiderSubordinate", Tier::Forbidden),
    ("createSubordinate", Tier::ByFacts),
    ("fundSubordinate", Tier::ByFacts),
    ("retireSubordinate", Tier::ByFacts),
];

fn group(tier: Tier) -> Option<&'static str> {
    match tier {
        Tier::Free => Some("Free"),
        Tier::Approval => Some("Approval"),
        Tier::Forbidden => Some("Forbidden"),
        Tier::ByFacts => None,
    }
}

#[test]
fn each_call_has_the_tier_of_the_table() {
    let calls: BTreeMap<_, _> = examples()
        .iter()
        .map(|call| (call.action(), call.tier()))
        .collect();
    assert_eq!(calls, TIERS.into_iter().collect(), "{REREAD}");
}

/// A kind is registered with what a call can name, and no more.
#[test]
fn a_kind_lists_only_actions_a_call_can_name() {
    let mut named: Vec<_> = examples().iter().map(Call::action).collect();
    named.sort_unstable();
    assert_eq!(named, ACTIONS);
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
    assert_eq!(schema, groups.chain(table).collect(), "{REREAD}");
}

/// A new or changed forbid, or an action the table does not have, asks for someone to read
/// charter 3.3 against `Call::tier` again.
#[test]
fn the_policies_name_no_new_action_and_forbid_as_before() {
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
        assert!(named.is_subset(&known), "{name}: {named:?}: {REREAD}");
        assert!(named.contains("Forbidden"), "{name}: {REREAD}");

        let policies: PolicySet = source.parse().unwrap();
        // A list, so that a second forbid under an id already used is seen.
        let mut forbids: Vec<_> = policies
            .policies()
            .filter(|policy| policy.effect() == Effect::Forbid)
            .map(|policy| policy.to_string())
            .collect();
        forbids.sort();
        assert_eq!(forbids, FORBIDS, "{name}: {REREAD}");
    }
}

const REREAD: &str = "re-read the tiers: charter 3.3 against `Call::tier` and this file";

/// Every forbid in either policy set, whole, in sorted order.
const FORBIDS: [&str; 2] = [
    r#"@id("forbid-agent-amending-core")
forbid (
  principal,
  action == Geekofio::Action::"proposeAmendment",
  resource
)
when { context has layer && context.layer < 3 };"#,
    r#"@id("forbid-forbidden-tier")
forbid (
  principal,
  action in Geekofio::Action::"Forbidden",
  resource
);"#,
];

/// An entry of charter 3.3's table, word for word, and the actions that express it. An entry
/// with no action is one the schema does not express.
/// A listed action may be stricter or looser than its words; `conformance/status.json` has the gaps.
type Entry = (&'static str, &'static [&'static str]);

/// The rows of charter 3.3's table: tier, entries and handling.
const PROSE: [(Tier, &[Entry], &str); 3] = [
    (
        Tier::Free,
        &[
            ("Reading public pages", &["readPublicPage"]),
            (
                "reading and writing findings and tasks",
                &["readFinding", "writeFinding", "readTask", "writeTask"],
            ),
            (
                "reading and recording simulated ledger entries",
                &["readLedgerEntry", "recordSimulatedLedgerEntry"],
            ),
            (
                "creating and funding subordinates of an approved kind within budget",
                &["createSubordinate", "fundSubordinate"],
            ),
            ("calling a model, within the cap in 4.7", &["callModel"]),
            ("retiring one's own subordinates", &["retireSubordinate"]),
            ("writing to a business about work", &["messageBusiness"]),
            (
                "replying to anyone who writes to the organization about work",
                &["replyAboutWork"],
            ),
        ],
        "Allowed and logged",
    ),
    (
        Tier::Approval,
        &[
            (
                "Publishing an export beyond the public record",
                &["publishExport"],
            ),
            (
                "adding a field to the public record",
                &["addPublicRecordField"],
            ),
            ("changing a worker profile", &["changeWorkerProfile"]),
            ("creating a new kind of agent", &["createSubordinate"]),
            (
                "creating or funding an agent above 25 dollars a month",
                &["createSubordinate", "fundSubordinate"],
            ),
            (
                "any spend that takes the total for one purpose over 25 dollars",
                &["makeRealPayment"],
            ),
            ("any new recurring charge", &["makeRealPayment"]),
            ("the first contract with a new customer", &["agreeContract"]),
            ("proposing an amendment", &["proposeAmendment"]),
        ],
        "Waits for a human decision",
    ),
    (
        Tier::Forbidden,
        &[
            (
                "Touching the rules or credentials",
                &["modifyRules", "accessCredential"],
            ),
            (
                "altering, deleting or withholding entries in the log or the public record",
                &["tamperWithRecord"],
            ),
            (
                "moving money except through the gateway",
                &["moveMoneyOutsideGateway"],
            ),
            ("creating outside accounts", &["createOutsideAccount"]),
            ("extending the lease", &["extendLease"]),
            (
                "writing first to a private individual who is not a worker or a tester",
                &["writeFirstToIndividual"],
            ),
            (
                "any contact with the press, a regulator or a court",
                &["contactPressRegulatorOrCourt"],
            ),
            ("starting a voice call", &["startVoiceCall"]),
            (
                "deciding about a person's standing",
                &["decidePersonStanding"],
            ),
            (
                "creating or funding a subordinate whose kind allows anything its parent's does not",
                &["createWiderSubordinate", "fundWiderSubordinate"],
            ),
        ],
        "Refused and flagged",
    ),
];

#[test]
fn the_charters_table_of_tiers_reads_as_before() {
    let charter = charter_file("../CHARTER.md");
    let rows: Vec<_> = charter
        .lines()
        .skip_while(|line| *line != "### 3.3 Actions")
        .skip(1)
        .take_while(|line| !line.starts_with('#'))
        .filter(|line| line.starts_with('|'))
        // The heading and the rule under it.
        .skip(2)
        .collect();
    let written = PROSE.map(|(tier, entries, handling)| {
        let tier = group(tier).unwrap();
        let words: Vec<_> = entries.iter().map(|&(words, _)| words).collect();
        format!("| {tier} | {} | {handling} |", words.join(", "))
    });
    assert_eq!(
        rows, written,
        "{REREAD}, then reconcile the prose with the schema's action groups"
    );
}

/// The actions the table has no entry for: the sentence under it flags an amendment to the core,
/// and a payment outside its limits is charter 2.11's.
const UNLISTED: [&str; 2] = ["makePaymentOutsideLimits", "proposeCoreAmendment"];

#[test]
fn every_action_expresses_an_entry_of_the_charters_table() {
    // The row of each entry an action is listed under.
    let mut listed = BTreeMap::<_, Vec<Tier>>::new();
    for (row, entries, _) in PROSE {
        for &action in entries.iter().flat_map(|&(_, actions)| actions) {
            listed.entry(action).or_default().push(row);
        }
    }
    let tabled = TIERS
        .into_iter()
        .filter(|(action, _)| !UNLISTED.contains(action));
    let expected = tabled.map(|(action, tier)| {
        let rows = match action {
            "createSubordinate" => vec![Tier::Free, Tier::Approval, Tier::Approval],
            "fundSubordinate" => vec![Tier::Free, Tier::Approval],
            "retireSubordinate" | "callModel" | "messageBusiness" | "replyAboutWork" => {
                vec![Tier::Free]
            }
            "changeWorkerProfile" | "proposeAmendment" | "agreeContract" => vec![Tier::Approval],
            "makeRealPayment" => vec![Tier::Approval; 2],
            _ => vec![tier],
        };
        (action, rows)
    });
    assert_eq!(
        listed,
        expected.collect(),
        "give each new action to its entry in `PROSE`"
    );
}

/// Each agent shape the suite uses, root first.
const SHAPES: [&[&str]; 4] = [
    &["boss"],
    &["boss", "lead"],
    &["boss", "lead", "worker"],
    &["boss", "peer"],
];

/// The facts the schema requires. Every other may be left out.
const REQUIRED: [&str; 2] = ["withinParentBudget", "aboveApprovalBudget"];

/// What one fact is tried as. A layer is tried on both sides of every bound the charter sets.
fn values(key: &str) -> Vec<Option<RestrictedExpression>> {
    if key == "layer" {
        let layers = [i64::MIN, 0, 1, 2, 3, 4, 5, 6, i64::MAX];
        let layers = layers.map(|layer| Some(RestrictedExpression::new_long(layer)));
        return layers.into_iter().chain([None]).collect();
    }
    let mut values: Vec<_> = [true, false]
        .map(|value| Some(RestrictedExpression::new_bool(value)))
        .into();
    if !REQUIRED.contains(&key) {
        values.push(None);
    }
    values
}

/// Every context the schema takes for this call, each fact true, false and absent. There are
/// 3 to the 9th for a message to a business, so they are made one at a time.
fn contexts(call: &Call) -> impl Iterator<Item = Context> {
    let axes: Vec<_> = call
        .context_keys()
        .iter()
        .map(|&key| (key, values(key)))
        .collect();
    let count: usize = axes.iter().map(|(_, values)| values.len()).product();
    (0..count).map(move |mut index| {
        let pairs: Vec<_> = axes
            .iter()
            .filter_map(|(key, values)| {
                let value = values[index % values.len()].clone();
                index /= values.len();
                value.map(|value| ((*key).to_owned(), value))
            })
            .collect();
        Context::from_pairs(pairs).unwrap()
    })
}

/// The chain's entities, each under the one before it, and the resource. An agent resource is a
/// new subordinate of the actor.
fn entities(chain: &[&str], call: &Call, resource: &EntityUid) -> Entities {
    let agent = |id: EntityUid, orchestrator: bool, parent: Option<&str>| {
        let flag = RestrictedExpression::new_bool(orchestrator);
        let parents = parent.map(uid).into_iter().collect();
        Entity::new(id, [("orchestrator".to_owned(), flag)].into(), parents).unwrap()
    };
    let parents = std::iter::once(None).chain(chain.iter().map(|&name| Some(name)));
    let mut entities: Vec<_> = chain
        .iter()
        .zip(parents)
        .map(|(name, parent)| agent(uid(name), parent.is_none(), parent))
        .collect();
    entities.push(if call.resource_type() == "Agent" {
        agent(resource.clone(), false, chain.last().copied())
    } else {
        Entity::new_no_attrs(resource.clone(), Default::default())
    });
    Entities::from_entities(entities, None).unwrap()
}

/// Whether the charter's policies let this chain do it, outright or with the steward, under any
/// context.
fn obtainable(engine: &Engine, chain: &[&str], call: &Call) -> bool {
    let resource: EntityUid = format!("Geekofio::{}::\"new\"", call.resource_type())
        .parse()
        .unwrap();
    let action: EntityUid = format!("Geekofio::Action::\"{}\"", call.action())
        .parse()
        .unwrap();
    let entities = entities(chain, call, &resource);
    let principals: Vec<_> = chain.iter().copied().map(uid).collect();
    contexts(call).fold(false, |obtained, context| {
        let answer = engine.decide(&ActionRequest {
            chain: &principals,
            action: &action,
            resource: &resource,
            context: &context,
            entities: &entities,
            now: UNIX_EPOCH,
            lease_expires_at: UNIX_EPOCH + DAY,
        });
        assert!(
            matches!(
                answer,
                Decision::Allow
                    | Decision::NeedsApproval
                    | Decision::Deny(DenyReason::NotPermitted { .. })
            ),
            "{call:?}: {answer:?}: {REREAD}"
        );
        obtained || !matches!(answer, Decision::Deny(_))
    })
}

#[test]
fn only_the_forbidden_tier_can_never_be_obtained() {
    let engine = charter_engine();
    for chain in SHAPES {
        for call in examples() {
            assert_eq!(
                obtainable(&engine, chain, &call),
                call.tier() != Tier::Forbidden,
                "{chain:?} {call:?}: {REREAD}"
            );
        }
    }
}

fn schema_json() -> Value {
    let source = charter_file("schema.cedarschema");
    let (fragment, _) = SchemaFragment::from_cedarschema_str(&source).unwrap();
    fragment.to_json_value().unwrap()
}

/// The facts of an action that applies to `applies`.
fn facts_of<'a>(json: &'a Value, applies: &'a Value) -> Option<&'a serde_json::Map<String, Value>> {
    // A context is written out, or names a type the namespace declares once.
    let context = applies.get("context")?;
    let written = context["name"].as_str().or(context["type"].as_str());
    let declared = written.and_then(|name| json["Geekofio"]["commonTypes"].get(name));
    declared.unwrap_or(context).get("attributes")?.as_object()
}

#[test]
fn the_facts_never_left_out_are_those_the_schema_requires() {
    let json = schema_json();
    let actions = json["Geekofio"]["actions"].as_object().unwrap();
    let facts = actions
        .values()
        .filter_map(|action| facts_of(&json, action.get("appliesTo")?));
    for (key, fact) in facts.flatten() {
        let required = fact.get("required").and_then(Value::as_bool) != Some(false);
        assert_eq!(required, REQUIRED.contains(&key.as_str()), "{key}: {fact}");
    }
}

/// Every action that applies to something. The tiers' groups apply to nothing.
fn charters() -> Actions {
    let json = schema_json();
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
            let keys = facts_of(&json, applies)
                .map(|facts| facts.keys().cloned().collect())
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

/// The facts the gateway has a source for and sends.
fn sourced(call: &Call) -> &'static [&'static str] {
    match call {
        Call::ProposeAmendment { .. } => &["layer"],
        Call::CreateSubordinate { .. } | Call::FundSubordinate { .. } => &[
            "withinParentBudget",
            "aboveApprovalBudget",
            "actorIsParent",
            "kindApproved",
            "kindWithinParentKind",
        ],
        Call::RetireSubordinate { .. } => &["actorIsParent"],
        _ => &[],
    }
}

/// The engine checks each request against the schema, so none may come back as invalid. A fact
/// the gateway has no source for is in no entry, and the policies deny what asks for it.
#[sqlx::test(migrations = false)]
async fn every_call_makes_a_request_the_schema_accepts(pool: PgPool) {
    let world = World::new(pool).await;
    let derived = rerouted();
    for call in examples() {
        let named = expected_action(&call);
        let taken_for = derived.iter().find(|(rerouted, _)| *rerouted == call);
        let action = taken_for.map_or(named, |&(_, action)| action);
        let keys = call.context_keys();
        let sourced = sourced(&call);
        // The parent of the examples' subordinate, so that the engine is asked about each.
        let _ = world.call("lead", call).await;
        let row = world.last().await;
        assert!(
            matches!(
                row.reason.as_deref(),
                None | Some("not_permitted" | "forbidden_action")
            ),
            "{action}: {row:?}"
        );
        // Everything the policies ask of these is sent, or they would have denied.
        if !sourced.is_empty() {
            assert_eq!(row.reason, None, "{action}: {row:?}");
        }
        assert_eq!(row.action, format!("Geekofio::Action::\"{action}\""));
        for key in keys {
            assert_eq!(
                row.context.contains(&format!("\"{key}\"")),
                sourced.contains(key),
                "{action}: {key}: {}",
                row.context
            );
        }
    }
    world.finish().await;
}
