//! Real decisions, written to a real database and read back.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::audit::case::{self, Case};
use common::audit::{AS_GATEWAY, append, assert_sound, request};
use common::{charter_engine, check_in, migrate, near, run, session};
use geekofio_audit::{ContextValue, Entry, Head, Outcome, ReasonCode, verify};
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, Engine};
use geekofio_store::{StoreError, audit, lease};
use serde_json::{Value, json};
use sqlx::PgPool;

fn every_kind_of_value() -> Context {
    let entity = json!({ "type": "Agent", "id": "a" });
    let ip = json!({ "fn": "ip", "arg": "10.0.0.1" });
    Context::from_json_value(
        json!({
            "address": { "__extn": ip },
            "addressText": "10.0.0.1",
            "who": { "__entity": entity },
            "whoText": "Agent::\"a\"",
            "least": i64::MIN,
            "most": i64::MAX,
            "yes": true,
            "nested": { "inner": { "set": [[1], [2, 3], []], "empty": {} } },
            "mixed": [1, "1", true, { "__extn": ip }, "10.0.0.1", { "__entity": entity }, { "a": 1 }],
            "nul\u{0}key": "a\u{0}b",
            "text": "quote \" backslash \\ é 🦀\n",
        }),
        None,
    )
    .unwrap()
}

/// One request for each decision the engine can be made to give, all with every kind of value
/// where the engine lets it through.
fn decisions() -> Vec<(Case, Decision)> {
    let permit = case::PERMIT_ALL;
    let open = case::engine(permit, permit);
    let held = case::engine(permit, "forbid(principal, action, resource);");
    let shut = case::engine("forbid(principal, action, resource);", permit);
    let mut all = Vec::new();
    let mut add = |engine: &Engine, case: Case| {
        let decision = case.decide(engine);
        all.push((case, decision));
    };

    add(&open, Case::new(&["a", "b"]));
    add(&held, Case::new(&["a"]));
    add(&shut, Case::new(&["a"]));
    let mut lapsed = Case::new(&["a"]);
    lapsed.lease_expires_at = lapsed.now;
    add(&open, lapsed);
    add(&open, Case::new(&[]));
    let mut unexpected = Case::new(&["a"]);
    unexpected.context = every_kind_of_value();
    add(&open, unexpected);
    let mut absent = Case::new(&["a"]);
    absent.entities = Entities::empty();
    add(&open, absent);
    let mut invalid = Case::new(&["a"]);
    invalid.entities = Entities::from_json_value(
        json!([{ "uid": { "type": "Agent", "id": "a" }, "attrs": { "x": 1 }, "parents": [] }]),
        None,
    )
    .unwrap();
    add(&open, invalid);
    let overflow = Engine::new(case::OVERFLOW_SCHEMA, case::OVERFLOWING_FORBID, permit).unwrap();
    add(&overflow, case::overflow_case(&["a"]));
    all
}

fn reason(entry: &Entry) -> Option<ReasonCode> {
    match entry.outcome {
        Outcome::Deny { reason, .. } => Some(reason),
        _ => None,
    }
}

#[sqlx::test(migrations = false)]
async fn what_is_appended_is_what_is_read_back(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;

    let mut entries: Vec<Entry> = Vec::new();
    for (case, decision) in decisions() {
        let request = request(&case);
        let entry = audit::append(&gateway, &request, &decision).await.unwrap();
        let time = UNIX_EPOCH + Duration::from_micros(entry.time_micros);
        assert!(near(time, SystemTime::now()), "{time:?}");
        let expected = Entry::record(entries.last(), time, &request, &decision).unwrap();
        assert_eq!(entry, expected);
        entries.push(entry);
    }

    let outcomes: Vec<_> = entries.iter().map(reason).collect();
    use ReasonCode::*;
    assert_eq!(
        outcomes,
        [
            None,
            None,
            Some(NotPermitted),
            Some(LeaseLapsed),
            Some(EmptyChain),
            Some(InvalidRequest),
            Some(MissingEntity),
            Some(InvalidEntities),
            Some(EvaluationError),
        ]
    );
    assert_eq!(entries[0].outcome, Outcome::Allow);
    assert_eq!(entries[1].outcome, Outcome::NeedsApproval);
    let rich = &entries[5].context;
    assert_eq!(rich["least"], ContextValue::Long(i64::MIN));
    assert_ne!(rich["address"], rich["addressText"]);
    assert_ne!(rich["who"], rich["whoText"]);
    assert!(rich.contains_key("nul\u{0}key"));

    // The last entry is the only one read one at a time, so the whole log is compared here.
    let head = audit::head(&gateway).await.unwrap();
    assert_eq!(head, Head::of(entries.last()).unwrap());
    audit::verify(&gateway, &head).await.unwrap();
    assert_eq!(verify(&entries, &head), Ok(()));
}

#[sqlx::test(migrations = false)]
async fn a_nul_in_a_denial_is_still_logged(pool: PgPool) {
    migrate(&pool).await;
    let mut case = Case::new(&["a"]);
    case.context = Context::from_json_value(json!({ "a\u{0}b": 1 }), None).unwrap();
    let decision = Decision::Deny(DenyReason::UnreadableValue {
        name: "a\u{0}b".to_owned(),
    });

    let entry = audit::append(&pool, &request(&case), &decision)
        .await
        .unwrap();

    assert_eq!(
        entry.outcome,
        Outcome::Deny {
            reason: ReasonCode::UnreadableValue,
            detail: "a\u{0}b".to_owned()
        }
    );
    assert_sound(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_context_too_deep_to_read_back_is_not_written(pool: PgPool) {
    migrate(&pool).await;
    let nested = |depth| {
        let value = (0..depth).fold(json!(1), |inner, _| Value::Array(vec![inner]));
        let mut case = Case::new(&["a"]);
        case.context = Context::from_json_value(json!({ "deep": value }), None).unwrap();
        case
    };

    let fits = nested(50);
    audit::append(&pool, &request(&fits), &Decision::Allow)
        .await
        .unwrap();
    let deep = nested(80);
    let refused = audit::append(&pool, &request(&deep), &Decision::Allow).await;

    assert!(
        matches!(
            refused,
            Err(StoreError::Row {
                sequence: Some(1),
                column: "context"
            })
        ),
        "{refused:?}"
    );
    assert_eq!(assert_sound(&pool).await.count, 1);
    assert_eq!(append(&pool).await.sequence, 1);
}

#[sqlx::test(migrations = false)]
async fn the_time_is_the_databases_clock(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
         create function pg_catalog.clock_timestamp() returns timestamptz
           language sql as $$ select timestamptz '2100-01-01 00:00:00.000007Z' $$",
    )
    .await;

    assert_eq!(append(&pool).await.time_micros, 4_102_444_800_000_007);
    assert_sound(&pool).await;

    run(
        &pool,
        "create or replace function pg_catalog.clock_timestamp() returns timestamptz
           language sql as $$ select timestamptz '1960-01-01' $$",
    )
    .await;
    let refused = common::audit::try_append(&pool).await;
    assert!(matches!(refused, Err(StoreError::Time)), "{refused:?}");
    assert_eq!(assert_sound(&pool).await.count, 1);
}

/// The charter's answer to one agent acting on one resource under the lease as it is now.
async fn decide_and_log(pool: &PgPool, action: &str, kind: &str) -> Entry {
    let uid = |kind: &str, id: &str| -> EntityUid {
        format!(r#"Geekofio::{kind}::"{id}""#).parse().unwrap()
    };
    let attrs = |kind: &str| match kind {
        "Agent" => json!({ "orchestrator": false }),
        _ => json!({}),
    };
    let entity = |kind: &str, id: &str| {
        let uid = json!({ "type": format!("Geekofio::{kind}"), "id": id });
        json!({ "uid": uid, "attrs": attrs(kind), "parents": [] })
    };
    let entities = json!([entity("Agent", "a"), entity(kind, "target")]);
    let entities = Entities::from_json_value(entities, None).unwrap();
    let reading = lease::read(pool).await;
    assert!(reading.error.is_none(), "{:?}", reading.error);
    let request = ActionRequest {
        chain: &[uid("Agent", "a")],
        action: &uid("Action", action),
        resource: &uid(kind, "target"),
        context: &Context::empty(),
        entities: &entities,
        now: reading.now,
        lease_expires_at: reading.expires_at,
    };
    let decision = charter_engine().decide(&request);
    audit::append(pool, &request, &decision).await.unwrap()
}

#[sqlx::test(migrations = false)]
async fn the_charters_decisions_under_a_real_lease_are_logged(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    check_in(&pool, Duration::from_secs(5)).await;

    let free = decide_and_log(&gateway, "readPublicPage", "PublicPage").await;
    let held = decide_and_log(&gateway, "publishExport", "Export").await;
    let never = decide_and_log(&gateway, "contactOutsideParty", "OutsideParty").await;
    run(&pool, "select pg_sleep(6)").await;
    let lapsed = decide_and_log(&gateway, "readPublicPage", "PublicPage").await;

    assert_eq!(free.outcome, Outcome::Allow);
    assert_eq!(held.outcome, Outcome::NeedsApproval);
    assert_eq!(reason(&never), Some(ReasonCode::NotPermitted));
    assert_eq!(reason(&lapsed), Some(ReasonCode::LeaseLapsed));
    let entries = [free, held, never, lapsed];
    let head = audit::head(&gateway).await.unwrap();
    assert_eq!(head, Head::of(entries.last()).unwrap());
    audit::verify(&gateway, &head).await.unwrap();
}
