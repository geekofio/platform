//! Rows the steward must not approve, or cannot be shown, stay apart from the rest.

mod common;

use common::approval::*;
use common::{migrate, run};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim, Pending, RequestId};
use serde_json::json;
use sqlx::PgPool;

/// Files a copy of `honest` as the gateway, with `column` replaced by `value`.
async fn forge(gateway: &PgPool, honest: RequestId, column: &str, value: &str) -> RequestId {
    let mut columns = [
        "expires_at",
        "chain",
        "action",
        "resource",
        "context",
        "digest",
    ];
    let insert = columns.join(", ");
    for name in &mut columns {
        if *name == column {
            *name = value;
        }
    }
    let sql = format!(
        "insert into geekofio.approval_request ({insert})
         select {} from geekofio.approval_request where id = $1
         returning id",
        columns.join(", ")
    );
    let id = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(honest.0)
        .fetch_one(gateway)
        .await
        .unwrap();
    RequestId(id)
}

#[sqlx::test(migrations = false)]
async fn a_request_filed_with_another_actions_digest_cannot_be_approved(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let mut harmless = publish();
    harmless.resource = uid("Export", "harmless");
    let harmful = publish();
    let honest = file(&gateway, &harmless).await;
    let shown = format!("'{}'", harmful.resource);
    let forged = forge(&gateway, honest, "resource", &shown).await;

    let pending = approval::pending(&steward).await.unwrap();
    let [Pending::Intact(first), Pending::Altered(second)] = &pending[..] else {
        panic!("{pending:?}");
    };
    assert_eq!((first.id, second.id), (honest, forged));
    assert_eq!(second.resource, harmful.resource.to_string());

    for approved in [true, false] {
        let refused = approval::decide(&steward, forged, approved, &second.digest).await;
        assert!(matches!(refused, Err(StoreError::Altered)), "{refused:?}");
    }
    let decisions: i64 = sqlx::query_scalar("select count(*) from geekofio.approval_decision")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(decisions, 0);

    // A decision that gets in by raw SQL still approves neither action.
    sqlx::query(
        "insert into geekofio.approval_decision (request_id, approved, digest)
         select id, true, digest from geekofio.approval_request where id = $1",
    )
    .bind(forged.0)
    .execute(&steward)
    .await
    .unwrap();
    let outcome = claim(&gateway, forged, &harmless).await;
    assert!(
        matches!(outcome, Claim::Unreadable(StoreError::Altered)),
        "{outcome:?}"
    );
    let outcome = claim(&gateway, forged, &harmful).await;
    assert!(matches!(outcome, Claim::Unknown), "{outcome:?}");

    approval::decide(&steward, honest, true, &first.digest)
        .await
        .unwrap();
    let outcome = claim(&gateway, honest, &harmless).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn a_context_too_deep_to_parse_takes_only_its_own_place(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let honest = file(&gateway, &publish()).await;
    let deep = "(repeat('[', 200) || repeat(']', 200))::json";
    let forged = forge(&gateway, honest, "context", deep).await;
    let after = file(&gateway, &publish()).await;

    let pending = approval::pending(&steward).await.unwrap();
    let [
        Pending::Intact(first),
        Pending::Unreadable(id, StoreError::Altered),
        Pending::Intact(last),
    ] = &pending[..]
    else {
        panic!("{pending:?}");
    };
    assert_eq!((first.id, *id, last.id), (honest, forged, after));

    let refused = approval::decide(&steward, forged, true, &first.digest).await;
    assert!(matches!(refused, Err(StoreError::Altered)), "{refused:?}");
    approval::decide(&steward, after, true, &last.digest)
        .await
        .unwrap();
    let outcome = claim(&gateway, after, &publish()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

/// Only the tables' owner can get such rows past the constraints.
#[sqlx::test(migrations = false)]
async fn a_time_or_a_chain_that_cannot_be_read_takes_only_its_own_place(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter table geekofio.approval_request
           drop constraint approval_request_expires_within_30_days,
           drop constraint approval_request_chain_flat_and_whole",
    )
    .await;
    let honest = file(&pool, &publish()).await;
    let far = forge(&pool, honest, "expires_at", "'294276-12-31'::timestamptz").await;
    let endless = forge(&pool, honest, "chain", "array[null]::text[]").await;

    let pending = approval::pending(&pool).await.unwrap();
    let [
        Pending::Intact(first),
        Pending::Unreadable(second, StoreError::Time),
        Pending::Unreadable(third, StoreError::Database(_)),
    ] = &pending[..]
    else {
        panic!("{pending:?}");
    };
    assert_eq!((first.id, *second, *third), (honest, far, endless));
}

#[sqlx::test(migrations = false)]
async fn a_context_that_reads_one_way_and_shows_another_is_not_intact(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let mut million = publish();
    million.context = context(json!({ "amount": 1_000_000 }));
    let honest = file(&gateway, &million).await;
    // `serde_json::Value` reads this payload as the number under the key.
    let disguised = r#"pg_catalog.replace(context::text,
        '1000000', '{"$serde_json::private::RawValue":"1000000"}')::json"#;
    let forged = forge(&gateway, honest, "context", disguised).await;

    let pending = approval::pending(&steward).await.unwrap();
    let [Pending::Intact(first), second] = &pending[..] else {
        panic!("{pending:?}");
    };
    let decided = approval::decide(&steward, forged, true, &first.digest).await;
    let outcome = claim(&gateway, forged, &million).await;
    assert!(
        matches!(second, Pending::Unreadable(_, StoreError::Altered))
            && matches!(decided, Err(StoreError::Altered))
            && !matches!(outcome, Claim::Approved),
        "{second:?}\n{decided:?}\n{outcome:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_contexts_own_whole_numbers_are_given_by_name(pool: PgPool) {
    migrate(&pool).await;
    let gateway = common::session(&pool, AS_GATEWAY).await;
    file(&gateway, &publish()).await;

    let filed = intact(&pool).await;

    // `window.days` is a number inside a record, and not the context's own.
    assert_eq!(filed[0].numbers, [("copies".to_owned(), 2)].into());
}
