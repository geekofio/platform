//! What can be filed, and that what is filed is what gets claimed.

mod common;

use common::approval::*;
use common::{DAY, migrate, run, session};
use geekofio_gateway::cedar_policy::{Context, RestrictedExpression};
use geekofio_gateway::{DenyReason, MAX_CONTEXT_BYTES, check_context};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim, RequestId};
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

/// `depth` records around a number, built without the JSON parser's own limit.
fn built_deep(depth: usize) -> Context {
    let value = (0..depth).fold(RestrictedExpression::new_long(1), |inner, _| {
        RestrictedExpression::new_record([("a".to_owned(), inner)]).unwrap()
    });
    Context::from_pairs([("deep".to_owned(), value)]).unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_built_context_too_deep_to_walk_is_refused_on_a_small_stack(pool: PgPool) {
    migrate(&pool).await;
    let options = pool.connect_options().as_ref().clone();

    // Building and dropping the value recurses, so only the queue runs on a small stack.
    let large = std::thread::Builder::new().stack_size(256 << 20);
    let work = move || {
        let mut action = publish();
        action.context = built_deep(2_000);
        std::thread::scope(|scope| {
            let small = std::thread::Builder::new().stack_size(2 << 20);
            let refuse = || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    let pool = PgPool::connect_with(options).await.unwrap();
                    let refused = approval::request(&pool, &action.proposal(), DAY).await;
                    assert!(matches!(refused, Err(StoreError::Depth)), "{refused:?}");
                    let outcome = claim(&pool, RequestId(1), &action).await;
                    assert!(
                        matches!(outcome, Claim::Unreadable(StoreError::Depth)),
                        "{outcome:?}"
                    );
                });
            };
            small.spawn_scoped(scope, refuse).unwrap().join().unwrap();
        });
    };
    large.spawn(work).unwrap().join().unwrap();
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
            r#"{{"{key}": "{{\"amount\":1}}", "nested": {{"{key}": "2"}}, "set": [{{"{key}": "[3]"}}, {{"{key}": "x"}}]}}"#
        )
    );
    answer(&pool, id, true).await;
    let outcome = claim(&pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

/// `count` distinct numbers of 20 digits, then `pad` bytes of text. The gateway counts 22
/// for each number and 6 and the padding for the rest.
fn of_long_numbers(count: i64, pad: usize) -> Value {
    let numbers: Vec<_> = (0..count).map(|index| i64::MIN + index).collect();
    json!({ "p": "x".repeat(pad), "v": numbers })
}

#[sqlx::test(migrations = false)]
async fn the_largest_context_the_gateway_takes_is_filed(pool: PgPool) {
    migrate(&pool).await;
    let count = 2_978;
    let pad = MAX_CONTEXT_BYTES - 6 - 22 * 2_978;
    let mut action = publish();
    action.context = context(of_long_numbers(count, pad));
    assert_eq!(check_context(&action.context), Ok(()));
    let id = file(&pool, &action).await;
    answer(&pool, id, true).await;
    let outcome = claim(&pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");

    action.context = context(of_long_numbers(count, pad + 1));
    let bytes = MAX_CONTEXT_BYTES + 1;
    assert_eq!(
        check_context(&action.context),
        Err(Box::new(DenyReason::ContextTooLarge { bytes }))
    );
    let refused = approval::request(&pool, &action.proposal(), DAY).await;
    assert!(matches!(refused, Err(StoreError::Size)), "{refused:?}");
}

#[sqlx::test(migrations = false)]
async fn a_context_holding_an_extension_value_is_not_filed(pool: PgPool) {
    migrate(&pool).await;
    let mut action = publish();
    let ip = json!({ "__extn": { "fn": "ip", "arg": "::1" } });
    action.context = context(json!({ "from": ip }));

    let refused = approval::request(&pool, &action.proposal(), DAY).await;

    let Err(StoreError::Context(reason)) = refused else {
        panic!("{refused:?}");
    };
    let name = "from".to_owned();
    assert_eq!(*reason, DenyReason::ContextExtension { name });
    assert!(intact(&pool).await.is_empty());
}
