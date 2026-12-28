//! Real decisions, written to a real database and read back.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::audit::case::{self, Case};
use common::audit::{AS_GATEWAY, append, assert_sound, request};
use common::{DAY, charter_engine, check_in, migrate, near, run, session};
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
            "text": "quote \" backslash \\ é 漢\n",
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

// Rows already written are read by this exact form.
#[sqlx::test(migrations = false)]
async fn the_context_column_has_one_form(pool: PgPool) {
    migrate(&pool).await;
    let mut case = Case::new(&["a"]);
    let ip = json!({ "fn": "ip", "arg": "10.0.0.1" });
    let who = json!({ "type": "Agent", "id": "a" });
    case.context = Context::from_json_value(
        json!({ "b": [2, 1], "a": { "d": true, "c": "x" }, "e": { "__extn": ip }, "f": { "__entity": who } }),
        None,
    )
    .unwrap();

    audit::append(&pool, &request(&case), &Decision::Allow)
        .await
        .unwrap();

    let stored: String = sqlx::query_scalar("select context::text from geekofio.audit_entry")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        stored,
        concat!(
            r#"[[null,"record",4],["a","record",2],["c","string","x"],["d","bool",true],"#,
            r#"["b","set",2],[null,"long",1],[null,"long",2],"#,
            r#"["e","extension","ip(\"10.0.0.1\")"],["f","entity","Agent::\"a\""]]"#,
        )
    );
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

/// A thousand sets and records, one inside the other.
fn a_thousand_deep() -> Context {
    let value = (0..1000).fold(json!(1), |inner, level| match level % 2 {
        0 => Value::Array(vec![inner]),
        _ => Value::Object([("a".to_owned(), inner)].into_iter().collect()),
    });
    Context::from_json_value(json!({ "deep": value }), None).unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_context_far_deeper_than_json_parsers_go_is_written(pool: PgPool) {
    migrate(&pool).await;
    let options = pool.connect_options().as_ref().clone();

    // Cedar and the entry's own type recurse, and need more than a test thread's stack.
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let pool = PgPool::connect_with(options).await.unwrap();
                let shut = case::engine("forbid(principal, action, resource);", case::PERMIT_ALL);
                let mut case = Case::new(&["a"]);
                case.context = a_thousand_deep();
                let decision = case.decide(&shut);
                assert!(matches!(decision, Decision::Deny(_)), "{decision:?}");
                let request = request(&case);

                let entry = audit::append(&pool, &request, &decision).await.unwrap();

                let time = UNIX_EPOCH + Duration::from_micros(entry.time_micros);
                let expected = Entry::record(None, time, &request, &decision).unwrap();
                assert_eq!(entry, expected);
                assert_eq!(assert_sound(&pool).await.hash, entry.hash);
            });
        })
        .unwrap()
        .join()
        .unwrap();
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

    // A clock that steps back does not take the log with it, and one that moves on does.
    for (clock, stamped) in [
        ("2000-01-01", 4_102_444_800_000_007),
        ("2100-01-02", 4_102_531_200_000_000),
    ] {
        let replace = format!(
            "create or replace function pg_catalog.clock_timestamp() returns timestamptz
               language sql as $$ select timestamptz '{clock} 00:00:00Z' $$"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(replace))
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(append(&pool).await.time_micros, stamped, "{clock}");
    }
    assert_sound(&pool).await;

    run(
        &pool,
        "create or replace function pg_catalog.clock_timestamp() returns timestamptz
           language sql as $$ select timestamptz '1960-01-01' $$",
    )
    .await;
    let refused = common::audit::try_append(&pool).await;
    assert!(matches!(refused, Err(StoreError::Time)), "{refused:?}");
    assert_eq!(assert_sound(&pool).await.count, 3);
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
    check_in(&pool, DAY).await;

    let free = decide_and_log(&gateway, "readPublicPage", "PublicPage").await;
    let held = decide_and_log(&gateway, "publishExport", "Export").await;
    let never = decide_and_log(&gateway, "contactOutsideParty", "OutsideParty").await;
    check_in(&pool, Duration::from_millis(1)).await;
    run(&pool, "select pg_sleep(0.1)").await;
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

#[sqlx::test(migrations = false)]
async fn a_key_the_json_parser_reserves_is_still_logged(pool: PgPool) {
    migrate(&pool).await;
    let shut = case::engine("forbid(principal, action, resource);", case::PERMIT_ALL);
    // Keys are kept in order, so `$` comes first.
    let reserved = json!({ "x": 0, "$serde_json::private::RawValue": 1 });

    for value in [
        reserved.clone(),
        json!({ "nested": [{ "deep": reserved }] }),
    ] {
        let mut case = Case::new(&["a"]);
        case.context = Context::from_json_value(value, None).unwrap();
        let decision = case.decide(&shut);
        assert!(matches!(decision, Decision::Deny(_)), "{decision:?}");
        audit::append(&pool, &request(&case), &decision)
            .await
            .unwrap();
    }

    assert_eq!(assert_sound(&pool).await.count, 2);
}
