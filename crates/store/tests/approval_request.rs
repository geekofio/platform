//! What can be filed, and that what is filed is what gets claimed.

mod common;

use common::approval::*;
use common::{DAY, migrate, run, session};
use geekofio_gateway::cedar_policy::{Context, RestrictedExpression};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim};
use serde_json::{Value, json};
use sqlx::PgPool;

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

#[sqlx::test(migrations = false)]
async fn a_context_longer_than_the_database_takes_is_refused_by_name(pool: PgPool) {
    migrate(&pool).await;
    let mut action = publish();
    // `{"a": "..."}` is nine bytes around the string as the database prints it.
    let text = |length: usize| context(json!({ "a": "x".repeat(length) }));
    action.context = text(1_048_576 - 9);
    let id = file(&pool, &action).await;
    answer(&pool, id, true).await;
    let outcome = claim(&pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");

    action.context = text(1_048_576 - 8);
    let refused = approval::request(&pool, &action.proposal(), DAY).await;
    assert!(matches!(refused, Err(StoreError::Size)), "{refused:?}");
}
