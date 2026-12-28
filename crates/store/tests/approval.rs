//! The approval queue against a real database: only an approved, unexpired, unused request
//! for exactly this action is claimed.

mod common;

use std::time::{Duration, SystemTime};

use common::approval::*;
use common::charter::charter_engine;
use common::{DAY, migrate, near, run, session};
use geekofio_gateway::cedar_policy::{Context, Entities, RestrictedExpression};
use geekofio_gateway::{ActionRequest, Decision};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim, MAX_WAIT, Proposal, RequestId};
use serde_json::{Value, json};
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn the_charter_asks_for_approval_and_one_approval_is_one_use(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let chain = [uid("Agent", "a")];
    let action = uid("Action", "publishExport");
    let resource = uid("Export", "q3");
    let context = context(json!({}));
    let entities = Entities::from_json_value(
        json!([
            {
                "uid": { "type": "Geekofio::Agent", "id": "a" },
                "attrs": { "orchestrator": false },
                "parents": [],
            },
            {
                "uid": { "type": "Geekofio::Export", "id": "q3" },
                "attrs": {},
                "parents": [],
            },
        ]),
        None,
    )
    .unwrap();
    let now = SystemTime::now();
    let decision = charter_engine().decide(&ActionRequest {
        chain: &chain,
        action: &action,
        resource: &resource,
        context: &context,
        entities: &entities,
        now,
        lease_expires_at: now + DAY,
    });
    assert_eq!(decision, Decision::NeedsApproval);

    let proposal = Proposal {
        chain: &chain,
        action: &action,
        resource: &resource,
        context: &context,
    };
    let id = approval::request(&gateway, &proposal, DAY).await.unwrap();
    let waiting = intact(&steward).await;
    assert_eq!(waiting.len(), 1);
    approval::decide(&steward, id, true, &waiting[0].digest)
        .await
        .unwrap();

    let first = approval::claim(&gateway, id, &proposal).await;
    assert!(matches!(first, Claim::Approved), "{first:?}");
    let second = approval::claim(&gateway, id, &proposal).await;
    assert!(matches!(second, Claim::AlreadyUsed), "{second:?}");
    assert_eq!(uses(&pool).await, 1);

    expire(&pool, id).await;
    let later = approval::claim(&gateway, id, &proposal).await;
    assert!(matches!(later, Claim::AlreadyUsed), "{later:?}");
}

#[sqlx::test(migrations = false)]
async fn the_steward_is_shown_what_was_filed(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let first = file(&gateway, &publish()).await;
    let second = file(&gateway, &publish()).await;

    let waiting = intact(&steward).await;
    let ids: Vec<_> = waiting.iter().map(|p| p.id).collect();
    assert_eq!(ids, [first, second]);
    let shown = &waiting[0];
    assert_eq!(
        shown.chain,
        [r#"Geekofio::Agent::"root""#, r#"Geekofio::Agent::"worker""#]
    );
    assert_eq!(shown.action, r#"Geekofio::Action::"publishExport""#);
    assert_eq!(shown.resource, r#"Geekofio::Export::"q3""#);
    let stored: Value = serde_json::from_str(&shown.context).unwrap();
    assert_eq!(
        stored,
        json!({
            "note": "quarterly",
            "copies": 2,
            "public": false,
            "tags": ["finance", "q3"],
            "owner": { "entity": r#"Geekofio::Agent::"root""# },
            "window": { "record": {
                "days": 7,
                "from": { "extension": r#"datetime("2026-01-01")"# },
            } },
        })
    );
    assert!(near(shown.requested_at, SystemTime::now()), "{shown:?}");
    let wait = shown.expires_at.duration_since(shown.requested_at).unwrap();
    assert_eq!(wait, DAY);
    assert_eq!(shown.digest, waiting[1].digest);

    answer(&steward, first, false).await;
    let left = intact(&steward).await;
    assert_eq!(left.iter().map(|p| p.id).collect::<Vec<_>>(), [second]);
    expire(&pool, second).await;
    assert!(intact(&steward).await.is_empty());
}

#[sqlx::test(migrations = false)]
async fn nothing_short_of_a_current_approval_is_claimed(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let action = publish();

    let absent = claim(&gateway, RequestId(1), &action).await;
    assert!(matches!(absent, Claim::Unknown), "{absent:?}");

    let waiting = file(&gateway, &action).await;
    let outcome = claim(&gateway, waiting, &action).await;
    assert!(matches!(outcome, Claim::Pending), "{outcome:?}");

    let refused = file(&gateway, &action).await;
    answer(&steward, refused, false).await;
    let outcome = claim(&gateway, refused, &action).await;
    assert!(matches!(outcome, Claim::Refused), "{outcome:?}");
    expire(&pool, refused).await;
    let outcome = claim(&gateway, refused, &action).await;
    assert!(matches!(outcome, Claim::Refused), "{outcome:?}");

    let undecided = file(&gateway, &action).await;
    expire(&pool, undecided).await;
    let outcome = claim(&gateway, undecided, &action).await;
    assert!(matches!(outcome, Claim::Expired), "{outcome:?}");

    let late = file(&gateway, &action).await;
    answer(&steward, late, true).await;
    expire(&pool, late).await;
    let outcome = claim(&gateway, late, &action).await;
    assert!(matches!(outcome, Claim::Expired), "{outcome:?}");

    assert_eq!(uses(&pool).await, 0);
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn an_approval_covers_no_request_that_differs_in_any_field(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;
    answer(&steward, id, true).await;

    let mut different = Vec::new();
    let mut change = |name: &'static str, change: &dyn Fn(&mut Action)| {
        let mut action = publish();
        change(&mut action);
        different.push((name, action));
    };
    change("a chain element", &|a| a.chain[1] = uid("Agent", "other"));
    change("chain order", &|a| a.chain.reverse());
    change("a shorter chain", &|a| a.chain.truncate(1));
    change("a longer chain", &|a| a.chain.push(uid("Agent", "extra")));
    change("action", &|a| a.action = uid("Action", "writeTask"));
    change("resource", &|a| a.resource = uid("Export", "q4"));
    change("no context", &|a| a.context = context(json!({})));
    for (key, value) in [
        ("note", json!("annual")),
        ("copies", json!(3)),
        ("copies", json!("2")),
        ("public", json!(true)),
        ("tags", json!(["finance"])),
        ("tags", json!(["finance", "q3", "q4"])),
        ("owner", json!(r#"Geekofio::Agent::"root""#)),
        ("window", json!({ "days": 8 })),
        ("added", json!(false)),
    ] {
        let mut altered = base_context();
        altered[key] = value;
        change("a context value", &|a| a.context = context(altered.clone()));
    }
    let mut removed = base_context();
    removed.as_object_mut().unwrap().remove("public");
    change("a removed key", &|a| a.context = context(removed.clone()));

    for (name, action) in &different {
        let outcome = claim(&gateway, id, action).await;
        assert!(matches!(outcome, Claim::Unknown), "{name}: {outcome:?}");
    }
    let outcome = claim(&gateway, id, &publish()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn the_order_a_context_is_written_in_does_not_matter(pool: PgPool) {
    migrate(&pool).await;
    let mut action = publish();
    action.context = context(json!({ "zz": 1, "a": ["y", "x"], "mmm": { "b": 1, "a": 2 } }));
    let id = file(&pool, &action).await;
    answer(&pool, id, true).await;

    action.context = context(json!({ "mmm": { "a": 2, "b": 1 }, "a": ["x", "y"], "zz": 1 }));
    let outcome = claim(&pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn approving_one_of_two_identical_requests_leaves_the_other_waiting(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();
    let first = file(&pool, &action).await;
    let second = file(&pool, &action).await;
    answer(&pool, second, true).await;

    let outcome = claim(&pool, first, &action).await;
    assert!(matches!(outcome, Claim::Pending), "{outcome:?}");
    let outcome = claim(&pool, second, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    let outcome = claim(&pool, first, &action).await;
    assert!(matches!(outcome, Claim::Pending), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn of_two_claims_past_the_look_up_one_is_approved(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();
    let id = file(&pool, &action).await;
    answer(&pool, id, true).await;
    let (first, second) = (
        session(&pool, AS_GATEWAY).await,
        session(&pool, AS_GATEWAY).await,
    );

    // Lets both claims read an unused approval and then holds their inserts.
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.approval_use in share mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let release = async {
        let mut waiting = 0_i64;
        for _ in 0..200 {
            waiting = sqlx::query_scalar(
                "select count(*) from pg_locks
                  where not granted and relation = 'geekofio.approval_use'::regclass",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        lock.commit().await.unwrap();
        waiting
    };
    let (one, other, waiting) = tokio::join!(
        claim(&first, id, &action),
        claim(&second, id, &action),
        release
    );

    assert_eq!(waiting, 2);
    assert!(
        matches!(
            (&one, &other),
            (Claim::Approved, Claim::AlreadyUsed) | (Claim::AlreadyUsed, Claim::Approved)
        ),
        "{one:?} {other:?}"
    );
    assert_eq!(uses(&pool).await, 1);
}

#[sqlx::test(migrations = false)]
async fn racing_claims_never_both_win(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let other = session(&pool, AS_GATEWAY).await;
    let action = publish();

    for round in 1..=100 {
        let id = file(&gateway, &action).await;
        answer(&steward, id, true).await;
        let (one, two) = tokio::join!(claim(&gateway, id, &action), claim(&other, id, &action));
        let approved = [&one, &two]
            .iter()
            .filter(|claim| matches!(claim, Claim::Approved))
            .count();
        assert_eq!(approved, 1, "round {round}: {one:?} {two:?}");
    }
    assert_eq!(uses(&pool).await, 100);
}

#[sqlx::test(migrations = false)]
async fn a_wait_that_is_over_at_once_or_does_not_fit_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();

    let zero = approval::request(&pool, &action.proposal(), Duration::ZERO).await;
    assert!(matches!(zero, Err(StoreError::Database(_))), "{zero:?}");
    let huge = approval::request(&pool, &action.proposal(), Duration::MAX).await;
    assert!(matches!(huge, Err(StoreError::Wait)), "{huge:?}");
    let longer = MAX_WAIT + Duration::from_micros(1);
    let longer = approval::request(&pool, &action.proposal(), longer).await;
    assert!(matches!(longer, Err(StoreError::Wait)), "{longer:?}");
    assert!(approval::pending(&pool).await.unwrap().is_empty());
    approval::request(&pool, &action.proposal(), MAX_WAIT)
        .await
        .unwrap();

    let mut nobody = publish();
    nobody.chain.clear();
    let empty = approval::request(&pool, &nobody.proposal(), DAY).await;
    assert!(matches!(empty, Err(StoreError::Database(_))), "{empty:?}");

    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn writes_wait_for_the_disk_when_the_session_would_not(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "create table public.seen (name text, setting text);
         grant insert on public.seen to public;
         create function public.note() returns trigger language plpgsql as $$
         begin
             insert into public.seen
             values (tg_table_name, pg_catalog.current_setting('synchronous_commit'));
             return new;
         end $$;
         create trigger note after insert on geekofio.approval_request
           for each row execute function public.note();
         create trigger note after insert on geekofio.approval_decision
           for each row execute function public.note();
         create trigger note after insert on geekofio.approval_use
           for each row execute function public.note()",
    )
    .await;
    let lax = session(&pool, "set synchronous_commit = off").await;
    let action = publish();

    let id = file(&lax, &action).await;
    answer(&lax, id, true).await;
    let outcome = claim(&lax, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");

    let seen: Vec<(String, String)> = sqlx::query_as("select name, setting from public.seen")
        .fetch_all(&pool)
        .await
        .unwrap();
    let on = |name: &str| (name.to_owned(), "on".to_owned());
    assert_eq!(
        seen,
        [
            on("approval_request"),
            on("approval_decision"),
            on("approval_use")
        ]
    );
}

/// A context holding `depth` records or sets, one inside another.
fn nested(depth: usize, record: bool) -> Value {
    let mut value = json!(1);
    for _ in 0..depth {
        value = if record {
            json!({ "a": value })
        } else {
            json!([value])
        };
    }
    json!({ "deep": value })
}

#[sqlx::test(migrations = false)]
async fn a_context_is_filed_only_as_deep_as_it_can_be_read_back(pool: PgPool) {
    migrate(&pool).await;
    for record in [true, false] {
        let mut action = publish();
        action.context = context(nested(32, record));
        let id = file(&pool, &action).await;
        answer(&pool, id, true).await;
        let outcome = claim(&pool, id, &action).await;
        assert!(matches!(outcome, Claim::Approved), "{outcome:?}");

        action.context = context(nested(33, record));
        let refused = approval::request(&pool, &action.proposal(), DAY).await;
        assert!(matches!(refused, Err(StoreError::Depth)), "{refused:?}");
    }
    assert!(intact(&pool).await.is_empty());
}

#[sqlx::test(migrations = false)]
async fn a_context_key_that_serde_json_treats_as_its_own_round_trips(pool: PgPool) {
    migrate(&pool).await;
    let key = "$serde_json::private::RawValue";
    let text = |text: &str| RestrictedExpression::new_string(text.to_owned());
    let record = |value| RestrictedExpression::new_record([(key.to_owned(), value)]).unwrap();
    let mut action = publish();
    action.context = Context::from_pairs([
        (key.to_owned(), text(r#"{"amount":1}"#)),
        ("nested".to_owned(), record(text("2"))),
        (
            "set".to_owned(),
            RestrictedExpression::new_set([record(text("[3]")), record(text("x"))]),
        ),
    ])
    .unwrap();

    let id = file(&pool, &action).await;
    let shown = intact(&pool).await;
    assert_eq!(
        shown[0].context,
        format!(
            r#"{{"{key}":"{{\"amount\":1}}","nested":{{"record":{{"{key}":"2"}}}},"set":[{{"record":{{"{key}":"[3]"}}}},{{"record":{{"{key}":"x"}}}}]}}"#
        )
    );
    answer(&pool, id, true).await;
    let outcome = claim(&pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}
