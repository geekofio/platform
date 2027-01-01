//! The figure a request was filed with, which its approval is held to.

mod common;

use common::approval::*;
use common::migrate;
use geekofio_gateway::MAX_CONTEXT_DEPTH;
use geekofio_store::approval::{self, ALLOWANCE_AFTER_MICROS, RequestId};
use serde_json::{Value, json};
use sqlx::PgPool;

/// A subordinate's 300 with 7 added.
const AFTER: i64 = 307;

async fn filed(pool: &PgPool, context_of: Value) -> RequestId {
    let action = Action {
        context: context(context_of),
        ..publish()
    };
    file(pool, &action).await
}

async fn figure(pool: &PgPool, id: RequestId) -> Option<i64> {
    approval::filed_number(pool, id, ALLOWANCE_AFTER_MICROS)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn the_filed_figure_is_the_one_under_its_name(pool: PgPool) {
    migrate(&pool).await;
    let context = json!({ "amountMicros": 7, "allowanceAfterMicros": AFTER });

    let id = filed(&pool, context).await;

    assert_eq!(figure(&pool, id).await, Some(AFTER));
}

#[sqlx::test(migrations = false)]
async fn a_request_without_the_figure_has_none(pool: PgPool) {
    migrate(&pool).await;
    for context in [
        json!({ "amountMicros": 7 }),
        json!({ "allowanceAfterMicros": "307" }),
        json!({ "allowanceAfterMicros": true }),
    ] {
        let id = filed(&pool, context.clone()).await;

        assert_eq!(figure(&pool, id).await, None, "{context}");
    }
    assert_eq!(figure(&pool, RequestId(999)).await, None);
}

/// A context as deep as the engine takes is one record higher than its own values.
#[sqlx::test(migrations = false)]
async fn the_figure_is_read_out_of_the_deepest_context(pool: PgPool) {
    migrate(&pool).await;
    let mut context = nested(MAX_CONTEXT_DEPTH, false);
    context["allowanceAfterMicros"] = json!(AFTER);

    let id = filed(&pool, context).await;

    assert_eq!(figure(&pool, id).await, Some(AFTER));
}
