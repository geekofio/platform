//! What the database asks of a row that says what became of an action.

#[path = "common/action.rs"]
mod acts;
#[path = "common/ledger.rs"]
mod books;
mod common;

use acts::*;
use books::*;
use common::approval::{file, publish};
use common::audit::append;
use common::{code, migrate, session};
use geekofio_store::action::Caller;
use sqlx::PgPool;

const AGENT: Caller<'_> = Caller::Agent("a");
const UNSUPPORTED: &str = "0A000";
const REPLICA: &str = "set session_replication_role = replica; set role geekofio_gateway";
const ENDED: &str = "action_not_ended";

struct World {
    gateway: PgPool,
    replica: PgPool,
    request: i64,
    action: i64,
}

/// One request, two log entries, and one action with nothing recorded.
async fn world(pool: &PgPool) -> World {
    migrate(pool).await;
    let gateway = session(pool, AS_GATEWAY).await;
    let request = file(&gateway, &publish()).await.0;
    append(&gateway).await;
    append(&gateway).await;
    let action = begun(&gateway, AGENT, "k").await.0;
    World {
        replica: session(pool, REPLICA).await,
        gateway,
        request,
        action,
    }
}

#[sqlx::test(migrations = false)]
async fn nothing_is_held_or_allowed_once_an_action_has_ended(pool: PgPool) {
    let w = world(&pool).await;
    ok(&w.gateway, end(w.action, "refused", 0, "null")).await;

    for role in [&w.gateway, &w.replica] {
        for sql in [hold(w.action, w.request), allow(w.action, 1)] {
            refused(role, sql, CHECK_VIOLATION, Some(ENDED)).await;
        }
    }

    // Another action is still open.
    let next = begun(&w.gateway, AGENT, "l").await.0;
    ok(&w.gateway, hold(next, w.request)).await;
    ok(&w.gateway, allow(next, 1)).await;
}

/// What `second` answers while another session has made `first` and not yet committed it.
async fn behind(pool: &PgPool, first: String, second: String) -> Result<(), sqlx::Error> {
    let gateway = session(pool, AS_GATEWAY).await;
    let mut holder = pool.begin().await.unwrap();
    let first = format!("set local role geekofio_gateway; {first}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(first))
        .execute(&mut *holder)
        .await
        .unwrap();
    let commit = async {
        until_blocked(pool).await;
        holder.commit().await.unwrap();
    };
    tokio::join!(execute(&gateway, second), commit).0
}

fn assert_ended(answer: Result<(), sqlx::Error>) {
    let error = answer.unwrap_err();
    let constraint = error.as_database_error().and_then(|e| e.constraint());
    assert_eq!(constraint, Some(ENDED), "{error}");
}

#[sqlx::test(migrations = false)]
async fn an_allow_that_races_an_end_waits_for_it_and_is_refused(pool: PgPool) {
    let w = world(&pool).await;
    let first = end(w.action, "refused", 0, "null");
    assert_ended(behind(&pool, first, allow(w.action, 1)).await);
}

#[sqlx::test(migrations = false)]
async fn a_hold_that_races_an_end_waits_for_it_and_is_refused(pool: PgPool) {
    let w = world(&pool).await;
    let first = end(w.action, "refused", 0, "null");
    assert_ended(behind(&pool, first, hold(w.action, w.request)).await);
}

#[sqlx::test(migrations = false)]
async fn an_end_waits_for_an_allow_that_is_in_flight(pool: PgPool) {
    let w = world(&pool).await;
    let second = end(w.action, "done", 1, "null");
    behind(&pool, allow(w.action, 0), second).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn an_action_is_recorded_at_read_committed_only(pool: PgPool) {
    let w = world(&pool).await;
    let rows = [
        hold(w.action, w.request),
        allow(w.action, 0),
        end(w.action, "done", 1, "null"),
    ];

    for sql in rows {
        for level in ["repeatable read", "serializable"] {
            let own = session(&pool, "reset role").await;
            let strict = format!(
                "begin isolation level {level}; set local role geekofio_gateway; {sql}; commit"
            );
            refused(&own, strict, UNSUPPORTED, None).await;
        }
        ok(&w.gateway, sql).await;
    }
}

#[sqlx::test(migrations = false)]
async fn nothing_records_what_became_of_the_stewards_action(pool: PgPool) {
    let w = world(&pool).await;
    let steward = session(&pool, AS_STEWARD).await;
    let theirs = begun(&steward, Caller::Steward, "k").await.0;
    let not_theirs = Some("action_record_not_the_stewards");

    for role in [&w.gateway, &w.replica, &pool] {
        for sql in [
            hold(theirs, w.request),
            allow(theirs, 0),
            end(theirs, "done", 0, "null"),
        ] {
            refused(role, sql, CHECK_VIOLATION, not_theirs).await;
        }
    }
}

#[sqlx::test(migrations = false)]
async fn a_replica_session_cannot_name_what_does_not_exist(pool: PgPool) {
    let w = world(&pool).await;
    let none = w.action + 1;

    for (sql, constraint) in [
        (hold(none, w.request), "action_held_of_an_action"),
        (allow(none, 0), "action_allowed_of_an_action"),
        (end(none, "done", 0, "null"), "action_end_of_an_action"),
        (hold(w.action, w.request + 1), "action_held_of_a_request"),
        (allow(w.action, 2), "action_allowed_of_an_entry"),
        (end(w.action, "done", 2, "null"), "action_end_of_an_entry"),
    ] {
        refused(&w.replica, sql, FOREIGN_KEY_VIOLATION, Some(constraint)).await;
    }
    ok(&w.replica, allow(w.action, 1)).await;
}

#[sqlx::test(migrations = false)]
async fn the_foreign_keys_hold_without_the_trigger(pool: PgPool) {
    let w = world(&pool).await;
    let none = w.action + 1;

    for (table, sql) in [
        ("action_held", hold(none, w.request)),
        ("action_allowed", allow(none, 0)),
        ("action_end", end(none, "done", 0, "null")),
    ] {
        let off = format!("alter table geekofio.{table} disable trigger action_open");
        ok(&pool, off).await;
        let constraint = format!("{table}_of_an_action");
        refused(&w.gateway, sql, FOREIGN_KEY_VIOLATION, Some(&constraint)).await;
    }

    ok(
        &pool,
        "alter table geekofio.action_held disable trigger action_names_a_request",
    )
    .await;
    let unfiled = hold(w.action, w.request + 1);
    let key = Some("action_held_of_a_request");
    refused(&w.gateway, unfiled, FOREIGN_KEY_VIOLATION, key).await;
}

#[sqlx::test(migrations = false)]
async fn a_result_is_at_most_4096_bytes(pool: PgPool) {
    let w = world(&pool).await;
    // A JSON string is its characters and two quotes.
    let result = |bytes: usize| format!(r#"'"{}"'"#, "a".repeat(bytes - 2));

    // Bytes are counted, not characters: these are 2050 characters in 4098 bytes.
    let wide = format!(r#"'"{}"'"#, "é".repeat(2048));
    let small = Some("action_end_result_small");
    for over in [result(4097), wide] {
        let over = end(w.action, "done", 0, &over);
        refused(&w.gateway, over, CHECK_VIOLATION, small).await;
    }
    ok(&w.gateway, end(w.action, "done", 0, &result(4096))).await;
}

#[sqlx::test(migrations = false)]
async fn what_a_record_must_say_cannot_be_null(pool: PgPool) {
    let w = world(&pool).await;
    let digest = "decode(repeat('01', 32), 'hex')";
    let action = |values: String| {
        format!("insert into geekofio.action (caller, key, request_digest) values ({values})")
    };
    let id = w.action;

    let mut accepted = Vec::new();
    for sql in [
        action(format!("null, 'x', {digest}")),
        action(format!("'a', null, {digest}")),
        action("'a', 'x', null".to_owned()),
        format!("insert into geekofio.action_held (action_id, request_id) values ({id}, null)"),
        format!(
            "insert into geekofio.action_allowed (action_id, audit_sequence) values ({id}, null)"
        ),
        format!(
            "insert into geekofio.action_end (action_id, outcome, audit_sequence)
             values ({id}, null, 0)"
        ),
        format!(
            "insert into geekofio.action_end (action_id, outcome, audit_sequence)
             values ({id}, 'done', null)"
        ),
    ] {
        let answer = execute(&w.gateway, sql.clone()).await;
        let state = answer.err().and_then(|error| code(&error));
        if state.as_deref() != Some(NOT_NULL_VIOLATION) {
            accepted.push((sql, state));
        }
    }
    assert_eq!(accepted, []);

    // No role is granted the time, so only the owner can leave it out.
    let timeless = format!(
        "insert into geekofio.action (caller, key, request_digest, begun_at)
         values ('a', 'x', {digest}, null)"
    );
    refused(&pool, timeless, NOT_NULL_VIOLATION, None).await;
}
