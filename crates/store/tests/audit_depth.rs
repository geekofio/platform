//! A row nested past what the gateway records, written past the engine.

mod common;

use common::audit::case::Case;
use common::audit::{AS_GATEWAY, request};
use common::{migrate, session};
use geekofio_audit::{Anchor, Head};
use geekofio_gateway::cedar_policy::Context;
use geekofio_gateway::{Decision, MAX_CONTEXT_DEPTH};
use geekofio_store::{StoreError, audit};
use serde_json::json;
use sqlx::PgPool;

/// The column's text for one value inside `depth` sets.
fn nested(depth: usize) -> String {
    let sets = r#"[null,"set",1],"#.repeat(depth - 1);
    format!(r#"[[null,"record",1],["deep","set",1],{sets}[null,"long",1]]"#)
}

fn assert_unreadable<T: std::fmt::Debug>(read: Result<T, StoreError>) {
    assert!(
        matches!(
            read,
            Err(StoreError::Row {
                sequence: Some(0),
                column: "context"
            })
        ),
        "{read:?}"
    );
}

/// Plants one row as the gateway, then has every reader of rows meet it on a small stack.
async fn every_reader_refuses(pool: PgPool, depth: usize) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    sqlx::query(
        "insert into geekofio.audit_entry
            (sequence, time_micros, chain, action, resource, context, outcome,
             previous_hash, hash)
         values (0, 1, '{}', 'a', 'r', $1::json, 'allow',
                 decode(repeat('00', 32), 'hex'), decode(repeat('01', 32), 'hex'))",
    )
    .bind(nested(depth))
    .execute(&gateway)
    .await
    .unwrap();
    let options = pool.connect_options().as_ref().clone();

    let small = std::thread::Builder::new().stack_size(2 << 20);
    let read = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let pool = PgPool::connect_with(options).await.unwrap();
            let gateway = session(&pool, AS_GATEWAY).await;
            assert_unreadable(audit::head(&gateway).await);
            let anchored = Anchor::never_anchored();
            assert_unreadable(audit::verify_from(&gateway, &anchored).await);
            let empty = Head::of(None).unwrap();
            assert_unreadable(audit::verify(&gateway, &empty).await);
            let case = Case::new(&["a"]);
            let appended = audit::append(&gateway, &request(&case), &Decision::Allow).await;
            assert_unreadable(appended);
        });
    };
    small.spawn(read).unwrap().join().unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_row_one_level_too_deep_is_refused(pool: PgPool) {
    every_reader_refuses(pool, MAX_CONTEXT_DEPTH + 1).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_nested_far_too_deep_is_refused_without_overflowing(pool: PgPool) {
    every_reader_refuses(pool, 100_000).await;
}

#[sqlx::test(migrations = false)]
async fn an_entry_as_deep_as_the_gateway_records_is_read(pool: PgPool) {
    migrate(&pool).await;
    let deep = (0..MAX_CONTEXT_DEPTH).fold(json!(1), |inner, _| json!([inner]));
    let mut case = Case::new(&["a"]);
    case.context = Context::from_json_value(json!({ "deep": deep }), None).unwrap();

    audit::append(&pool, &request(&case), &Decision::Allow)
        .await
        .unwrap();

    let head = audit::head(&pool).await.unwrap();
    audit::verify(&pool, &head).await.unwrap();
    let verified = audit::verify_from(&pool, &Anchor::never_anchored()).await;
    assert_eq!(verified.unwrap(), head);
}
