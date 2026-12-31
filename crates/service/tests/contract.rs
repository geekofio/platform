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
const FORBIDS: [&str; 3] = [
    r#"@id("forbid-agent-amending-core")
forbid (
  principal,
  action == Geekofio::Action::"proposeAmendment",
  resource
)
when { context.layer < 3 || context.layer > 5 };"#,
    r#"@id("forbid-forbidden-tier")
forbid (
  principal,
  action in Geekofio::Action::"Forbidden",
  resource
);"#,
    r#"@id("forbid-non-orchestrator-amending-governance")
forbid (
  principal is Geekofio::Agent,
  action == Geekofio::Action::"proposeAmendment",
  resource
)
when { context.layer < 5 && !principal.orchestrator };"#,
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
            ("calling a model, within the cap in 4.7", &[]),
            ("retiring one's own subordinates", &["retireSubordinate"]),
            ("writing to a business about work", &[]),
            (
                "replying to anyone who writes to the organization about work",
                &[],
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
            ("adding a field to the public record", &[]),
            ("changing a worker profile", &["changeWorkerProfile"]),
            ("creating a new kind of agent", &[]),
            (
                "creating or funding an agent above 25 dollars a month",
                &["createSubordinate", "fundSubordinate"],
            ),
            (
                "any spend that takes the total for one purpose over 25 dollars",
                &[],
            ),
            ("any new recurring charge", &[]),
            ("the first contract with a new customer", &[]),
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
                &[],
            ),
            (
                "moving money except through the gateway",
                &["makeRealPayment"],
            ),
            ("creating outside accounts", &["createOutsideAccount"]),
            ("extending the lease", &["extendLease"]),
            (
                "writing first to a private individual who is not a worker or a tester",
                &["contactOutsideParty"],
            ),
            (
                "any contact with the press, a regulator or a court",
                &["contactOutsideParty"],
            ),
            ("starting a voice call", &["contactOutsideParty"]),
            ("deciding about a person's standing", &[]),
            (
                "creating a subordinate whose kind allows anything its parent's does not",
                &[],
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

#[test]
fn every_action_expresses_an_entry_of_the_charters_table() {
    // The row of each entry an action is listed under.
    let mut listed = BTreeMap::<_, Vec<Tier>>::new();
    for (row, entries, _) in PROSE {
        for &action in entries.iter().flat_map(|&(_, actions)| actions) {
            listed.entry(action).or_default().push(row);
        }
    }
    let expected = TIERS.map(|(action, tier)| {
        let rows = match action {
            "createSubordinate" | "fundSubordinate" => vec![Tier::Free, Tier::Approval],
            "retireSubordinate" => vec![Tier::Free],
            "contactOutsideParty" => vec![Tier::Forbidden; 3],
            _ => vec![tier],
        };
        (action, rows)
    });
    assert_eq!(
        listed,
        expected.into_iter().collect(),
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

/// Contexts the schema takes for this call, on both sides of every bound the charter sets.
fn contexts(call: &Call) -> Vec<Context> {
    let context = |pairs: Vec<(&str, RestrictedExpression)>| {
        let pairs = pairs
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value));
        Context::from_pairs(pairs).unwrap()
    };
    match call.context_keys() {
        [] => vec![Context::empty()],
        ["layer"] => [i64::MIN, 0, 1, 2, 3, 4, 5, 6, i64::MAX]
            .into_iter()
            .map(|layer| context(vec![("layer", RestrictedExpression::new_long(layer))]))
            .collect(),
        ["withinParentBudget", "aboveApprovalBudget"] => {
            [(false, false), (false, true), (true, false), (true, true)]
                .into_iter()
                .map(|(within, above)| {
                    context(vec![
                        ("withinParentBudget", RestrictedExpression::new_bool(within)),
                        ("aboveApprovalBudget", RestrictedExpression::new_bool(above)),
                    ])
                })
                .collect()
        }
        keys => panic!("no contexts for {keys:?}: {REREAD}"),
    }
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
    let answers: Vec<_> = contexts(call)
        .iter()
        .map(|context| {
            engine.decide(&ActionRequest {
                chain: &principals,
                action: &action,
                resource: &resource,
                context,
                entities: &entities,
                now: UNIX_EPOCH,
                lease_expires_at: UNIX_EPOCH + DAY,
            })
        })
        .collect();
    for answer in &answers {
        assert!(
            matches!(
                answer,
                Decision::Allow
                    | Decision::NeedsApproval
                    | Decision::Deny(DenyReason::NotPermitted { .. })
            ),
            "{call:?}: {answer:?}: {REREAD}"
        );
    }
    answers
        .iter()
        .any(|answer| !matches!(answer, Decision::Deny(_)))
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
