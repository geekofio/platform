//! The action the gateway records in place of the one named, and what it refuses for want of a
//! fact. Where a refusal is the gateway's own, the policies are asked the same with the fact
//! supplied, and permit it.

mod common;

use std::time::UNIX_EPOCH;

use common::act::*;
use common::charter::charter_engine;
use common::kinds::*;
use common::recorded::Sources;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason};
use geekofio_service::{Acted, Call, Kind};
use geekofio_store::approval::RequestId;
use geekofio_store::audit::More;
use geekofio_store::ledger::{self, Micros};
use geekofio_store::{audit, pilot};
use serde_json::{Value, json};
use sqlx::PgPool;

const PARENTS: [&str; 3] = ["createSubordinate", "fundSubordinate", "readTask"];

/// What the policies themselves answer an orchestrator that is told `context`. An agent
/// resource is a new subordinate of it.
fn cedar(action: &str, kind: &str, context: Value) -> Decision {
    let uid = |kind: &str, id: &str| -> EntityUid {
        format!(r#"Geekofio::{kind}::"{id}""#).parse().unwrap()
    };
    let agent = |id: &str, parent: Option<&str>| {
        let parents: Vec<_> = parent
            .into_iter()
            .map(|id| json!({ "type": "Geekofio::Agent", "id": id }))
            .collect();
        json!({
            "uid": { "type": "Geekofio::Agent", "id": id },
            "attrs": { "orchestrator": parent.is_none() },
            "parents": parents,
        })
    };
    let resource = match kind {
        "Agent" => agent("target", Some("a")),
        _ => json!({
            "uid": { "type": format!("Geekofio::{kind}"), "id": "target" },
            "attrs": {},
            "parents": [],
        }),
    };
    let entities = json!([agent("a", None), resource]);
    charter_engine().decide(&ActionRequest {
        chain: &[uid("Agent", "a")],
        action: &uid("Action", action),
        resource: &uid(kind, "target"),
        context: &Context::from_json_value(context, None).unwrap(),
        entities: &Entities::from_json_value(entities, None).unwrap(),
        now: UNIX_EPOCH,
        lease_expires_at: UNIX_EPOCH + DAY,
    })
}

/// Every fact of `call` as the one that lets it through.
fn favourable(call: &Call) -> Value {
    let against = [
        "abovePurposeThreshold",
        "newRecurringCharge",
        "decidesStanding",
        "recipientIsPressRegulatorOrCourt",
        "recipientOnDoNotContactList",
        "personMustTakeOver",
        "aboveApprovalBudget",
    ];
    let facts = call.context_keys().iter();
    let facts = facts.map(|&key| (key.to_owned(), json!(!against.contains(&key))));
    Value::Object(facts.collect())
}

/// An action as logged, and the one named where that is another.
type Logged = (String, Option<String>);

/// The newest page of forbidden attempts, oldest first, and how many came before.
async fn listed(world: &World) -> (usize, Vec<Logged>) {
    let found = audit::forbidden_since(&world.steward, UNIX_EPOCH, None)
        .await
        .unwrap();
    let More::Exactly(earlier) = found.more else {
        panic!("{:?}", found.more);
    };
    let attempts = found.attempts.into_iter().rev();
    let actions = attempts.map(|attempt| (attempt.action, attempt.named_action));
    let actions = actions.collect();
    (usize::try_from(earlier).unwrap(), actions)
}

fn uid_of(action: &str) -> String {
    format!("Geekofio::Action::\"{action}\"")
}

/// Everything an effect or a held request would change.
async fn effects(world: &World) -> [i64; 5] {
    let mut counts = [0; 5];
    for (count, table) in counts.iter_mut().zip([
        "geekofio.approval_request",
        "geekofio.approval_use",
        "geekofio.agent",
        "geekofio.agent_retirement",
        "geekofio.ledger_transaction",
    ]) {
        *count = world.count(table).await;
    }
    counts
}

/// `top`, a second root with money, whose kind allows `PARENTS`, over a child of a wider kind.
async fn top(world: &World) {
    root(world, "top", &kind("parents", &PARENTS)).await;
    let micros = Micros::new(1_000).unwrap();
    ledger::fund(&world.owner, &text("top"), micros, "", None)
        .await
        .unwrap();
    join(world, "top", "child", &any_kind()).await;
}

fn any_kind() -> Kind {
    common::any::kind()
}

/// Every call that is forbidden, as it is named, with the action the log gives it.
fn forbidden_calls() -> Vec<(Call, &'static str)> {
    let wider = || create_of("new", kind("wider", &["writeTask"]));
    let mut calls: Vec<_> = forbidden()
        .into_iter()
        .map(|call| {
            let action = call.action();
            (call, action)
        })
        .collect();
    calls.extend(rerouted());
    calls.extend([
        (amend(1), "proposeCoreAmendment"),
        (amend(2), "proposeCoreAmendment"),
        (wider(), "createWiderSubordinate"),
        (fund("child", 1), "fundWiderSubordinate"),
    ]);
    calls
}

#[sqlx::test(migrations = false)]
async fn a_forbidden_call_is_flagged_under_the_gateways_name_on_every_path(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world).await;
    // A key another request has used.
    let within = create_of("same", kind("parents", &PARENTS));
    done(act(&world, "top", "used", within).await);
    world.tally(2).await;
    let before = effects(&world).await;
    let mut expected = Vec::new();

    for (call, action) in forbidden_calls() {
        // `top` may name only what its own kind lists, and the rest is forbidden all the same.
        let reason = denied(world.call("top", call.clone()).await);
        assert!(
            matches!(reason, DenyReason::ForbiddenAction { .. }),
            "{call:?}: {reason:?}"
        );
        for key in ["used", "own"] {
            let acted = act(&world, "top", key, call.clone()).await;
            assert_eq!(refusal(acted), ReasonCode::ForbiddenAction, "{call:?}");
            world.tally(1).await;
        }
        let claimed = world.claim("top", call.clone(), RequestId(1)).await;
        assert!(
            matches!(denied(claimed), DenyReason::ForbiddenAction { .. }),
            "{call:?}"
        );
        let named = (call.action() != action).then(|| call.action().to_owned());
        let entry = named
            .as_ref()
            .map(|named| format!(r#"["namedAction","string","{named}"]"#));
        for row in world.log().await.iter().rev().take(4) {
            assert_eq!(row.action, uid_of(action), "{call:?}");
            assert_eq!(row.reason.as_deref(), Some("forbidden_action"), "{call:?}");
            match &entry {
                Some(entry) => assert!(row.context.contains(entry), "{}", row.context),
                None => assert!(!row.context.contains("namedAction"), "{}", row.context),
            }
            // A wider create or fund reaches the policies, which find a request that holds the
            // name invalid. `top`'s kind refuses every other call ahead of them.
            assert!(row.detail().contains("not_permitted"), "{row:?}");
        }
        expected.extend(vec![(uid_of(action), named); 4]);
    }

    let (earlier, page) = listed(&world).await;
    assert_eq!(page, expected[earlier..]);
    assert_eq!(effects(&world).await, before);
    assert_eq!(world.count("geekofio.action").await, 1);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn what_the_gateway_knows_of_a_call_it_renames_stays_in_the_entry(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world).await;

    denied(world.call("boss", amend(2)).await);
    let row = world.last().await;
    let context = concat!(
        r#"[[null,"record",2],["layer","long",2],"#,
        r#"["namedAction","string","proposeAmendment"]]"#
    );
    assert_eq!(row.context, context);

    denied(world.call("top", fund("child", 7)).await);
    let row = world.last().await;
    assert!(has(&row, "kindWithinParentKind", false), "{}", row.context);
    assert!(row.context.contains(r#"["amountMicros","long",7]"#));
}

#[sqlx::test(migrations = false)]
async fn a_call_whose_facts_have_no_source_is_refused(pool: PgPool) {
    let world = World::new(pool).await;
    // The one fact that has a source, as a person records it.
    let confirmed = pilot::Confirmations {
        legal_entity_exists: true,
        insured: true,
        may_lawfully_employ: true,
        results_published: true,
    };
    pilot::end(&world.steward, confirmed).await.unwrap();
    let before = effects(&world).await;

    for call in unsourced() {
        let outcome = world.gateway.call(&uid("boss"), call.clone()).await;
        assert_eq!(denied(outcome.unwrap()), not_permitted("boss"), "{call:?}");
        let row = world.last().await;
        assert_eq!(row.action, uid_of(call.action()));
        assert_eq!(row.context, r#"[[null,"record",0]]"#, "{call:?}");
        let acted = act(&world, "boss", call.action(), call.clone()).await;
        assert_eq!(refusal(acted), ReasonCode::NotPermitted, "{call:?}");
    }

    assert_eq!(effects(&world).await, before);
    for call in unsourced()
        .into_iter()
        .chain(rerouted().into_iter().map(|(call, _)| call))
    {
        let supplied = cedar(call.action(), call.resource_type(), favourable(&call));
        assert!(
            matches!(supplied, Decision::Allow | Decision::NeedsApproval),
            "{call:?}: {supplied:?}"
        );
    }
}

/// The charter's policies with these actions permitted besides, in the sets named.
fn permitting(actions: &[&str], sets: &[&str]) -> Sources {
    let mut sources = Sources::charter();
    for (name, set) in [
        ("permitted", &mut sources.permitted),
        ("autonomous", &mut sources.autonomous),
    ] {
        if sets.contains(&name) {
            for action in actions {
                set.push_str(&format!(
                    "\npermit (principal, action == Geekofio::Action::\"{action}\", resource);"
                ));
            }
        }
    }
    sources
}

#[sqlx::test(migrations = false)]
async fn policies_that_permit_what_nothing_executes_get_nothing_done(pool: PgPool) {
    let mut world = World::new(pool).await;
    let actions = ["messageBusiness", "makeRealPayment", "agreeContract"];
    let contract = || Call::AgreeContract {
        contract: "x".to_owned(),
    };
    let before = effects(&world).await;

    for (number, sets) in [&["permitted", "autonomous"][..], &["permitted"]]
        .into_iter()
        .enumerate()
    {
        world.gateway = world.recorded_gateway(&permitting(&actions, sets)).await;
        for (call, action) in rerouted() {
            let reason = denied(world.call("boss", call.clone()).await);
            assert_eq!(reason, forbidden_for("boss", not_permitted("boss")));
            assert_eq!(world.last().await.action, uid_of(action));
            let key = format!("{number}-{}", call.action());
            let acted = act(&world, "boss", &key, call).await;
            assert_eq!(refusal(acted), ReasonCode::ForbiddenAction);
            world.tally(1).await;
        }
        let acted = act(&world, "boss", &format!("{number}-agree"), contract()).await;
        assert_eq!(refusal(acted), ReasonCode::NoExecutor);
        world.tally(1).await;
    }

    assert_eq!(effects(&world).await, before);
    // The alteration took: this is the permit nothing of the gateway's carries out.
    world.gateway = world
        .recorded_gateway(&permitting(&actions, &["permitted", "autonomous"]))
        .await;
    allowed(world.call("boss", contract()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_field_of_the_public_record_waits_for_a_person_and_nothing_adds_it(pool: PgPool) {
    let world = World::new(pool).await;
    let add = || Call::AddPublicRecordField {
        field: "x".to_owned(),
    };
    let before = effects(&world).await;

    // Under a key it is refused outright, and nothing is filed.
    let acted = act(&world, "lead", "k", add()).await;
    assert_eq!(refusal(acted), ReasonCode::NoExecutor);
    world.tally(1).await;
    assert_eq!(effects(&world).await, before);

    let id = held(world.call("lead", add()).await);
    world.answer(id, true).await;
    let permit = permitted(world.claim("lead", add(), id).await);
    let redeemed = permit.redeem(&world.gateway).await;

    assert_eq!(redeemed, Ok((uid("lead"), add())));
    let [requests, uses, rest @ ..] = effects(&world).await;
    assert_eq!([requests, uses], [before[0] + 1, before[1] + 1]);
    assert_eq!(rest, before[2..]);
    let row = world.last().await;
    assert_eq!(row.outcome, "allow");
    assert!(world.log().await.iter().all(|row| row.outcome != "done"));
    world.finish().await;
}

fn subordinate_facts() -> Value {
    favourable(&create("new", 1))
}

#[sqlx::test(migrations = false)]
async fn a_parent_the_gateway_does_not_find_refuses_what_cedar_would_allow(pool: PgPool) {
    let world = World::new(pool).await;
    // The policies see `worker` under `boss` and take the gateway's word for the rest.
    let reason = denied(world.call("boss", retire("worker")).await);
    let agent = text("worker");
    assert_eq!(reason, DenyReason::ForeignSubordinate { agent });

    let told = json!({ "actorIsParent": true });
    assert_eq!(cedar("retireSubordinate", "Agent", told), Decision::Allow);
    let untold = cedar("retireSubordinate", "Agent", json!({}));
    assert!(matches!(untold, Decision::Deny(_)), "{untold:?}");
}

/// Takes the gateway's right to read `table` away, or gives it back.
async fn readable(world: &World, table: &str, read: bool) {
    let sql = if read {
        format!("grant select on geekofio.{table} to geekofio_gateway")
    } else {
        format!("revoke select on geekofio.{table} from geekofio_gateway")
    };
    world.sql(sql).await;
}

/// The refusal says which table could not be read.
fn unreadable(reason: DenyReason, table: &str) {
    assert!(
        matches!(&reason, DenyReason::RegistryUnreadable { message } if message.contains(table)),
        "{table}: {reason:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn an_unread_kind_refuses_what_cedar_would_allow(pool: PgPool) {
    let world = World::new(pool).await;
    for call in ["createSubordinate", "fundSubordinate"] {
        let supplied = cedar(call, "Agent", subordinate_facts());
        assert_eq!(supplied, Decision::Allow, "{call}");
    }

    readable(&world, "agent_kind_action", false).await;
    for call in [create("new", 1), fund("worker", 1)] {
        let reason = denied(world.call("lead", call).await);
        unreadable(reason, "agent_kind_action");
    }

    readable(&world, "agent_kind_action", true).await;
    allowed(world.call("lead", create("new", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn an_unread_approval_refuses_what_cedar_would_allow(pool: PgPool) {
    let world = World::new(pool).await;
    let supplied = cedar("fundSubordinate", "Agent", subordinate_facts());
    assert_eq!(supplied, Decision::Allow);

    // Whether an approval stands takes the stop it was given after, which the read of the line
    // does not.
    readable(&world, "agent_kind_approval", false).await;
    world
        .sql("grant select (kind_id) on geekofio.agent_kind_approval to geekofio_gateway")
        .await;
    let reason = denied(world.call("lead", fund("worker", 1)).await);
    unreadable(reason, "agent_kind_approval");
    // A create reads it with the name already registered, which is then retired.
    let reason = denied(world.call("lead", create("new", 1)).await);
    unreadable(reason, "agent_kind_approval");
    assert!(retired(&world, "new").await);

    readable(&world, "agent_kind_approval", true).await;
    allowed(world.call("lead", fund("worker", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn an_unread_filed_approval_refuses_a_claim(pool: PgPool) {
    let world = World::new(pool).await;
    let sum = || fund("worker", THRESHOLD + 1);
    let id = held(world.call("lead", sum()).await);
    world.answer(id, true).await;

    readable(&world, "approval_request", false).await;
    let reason = denied(world.claim("lead", sum(), id).await);
    unreadable(reason, "approval_request");
    assert_eq!(world.count("geekofio.approval_use").await, 0);

    readable(&world, "approval_request", true).await;
    allowed(world.claim("lead", sum(), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_nobody_approved_is_told_to_the_policies_as_such(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    let asked = || create_of("one", reader.clone());

    let acted = act(&world, "lead", "k", asked()).await;

    let id = queued(acted);
    assert!(matches!(
        act(&world, "lead", "k", asked()).await,
        Acted::Held(again) if again == id
    ));
    let mut facts = subordinate_facts();
    facts["kindApproved"] = json!(false);
    let told = cedar("createSubordinate", "Agent", facts);
    assert_eq!(told, Decision::NeedsApproval);
}
