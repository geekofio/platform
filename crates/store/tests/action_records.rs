//! What is recorded about an action past its key, each part once and for good.

#[path = "common/action.rs"]
mod acts;
#[path = "common/ledger.rs"]
mod books;
mod common;

use acts::*;
use books::*;
use common::approval::{file, publish};
use common::audit::append;
use common::{migrate, session};
use geekofio_store::action::{self, ActionError, Begun, Caller, Ending, State};
use sqlx::PgPool;

const AGENT: Caller<'_> = Caller::Agent("a");
const RESTRICT: &str = "23001";
const TABLES: [&str; 4] = ["action", "action_held", "action_allowed", "action_end"];

#[sqlx::test(migrations = false)]
async fn the_state_is_the_furthest_the_action_has_got(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let request = file(&gateway, &publish()).await;
    append(&gateway).await;
    append(&gateway).await;
    let id = begun(&gateway, AGENT, "k").await;
    let seen = async || match action::begin(&gateway, AGENT, &key("k"), &DIGEST).await {
        Ok(Begun::Seen(same, state)) if same == id => {
            assert_eq!(action::state(&gateway, id).await.unwrap(), state);
            state
        }
        other => panic!("{other:?}"),
    };

    assert_eq!(seen().await, State::Begun);
    ok(&gateway, hold(id.0, request.0)).await;
    assert_eq!(seen().await, State::Held(request));
    ok(&gateway, allow(id.0, 0)).await;
    assert_eq!(seen().await, State::Allowed { sequence: 0 });
    ok(&gateway, end(id.0, "done", 1, r#"'{"b": 1,  "a": 2}'"#)).await;
    let done = State::Ended {
        ending: Ending::Done,
        sequence: 1,
        result: Some(r#"{"b": 1,  "a": 2}"#.to_owned()),
    };
    assert_eq!(seen().await, done);

    // One action's records say nothing about another's.
    let next = begun(&gateway, AGENT, "l").await;
    assert_eq!(action::state(&gateway, next).await.unwrap(), State::Begun);
}

#[sqlx::test(migrations = false)]
async fn each_ending_reads_back_and_no_other_is_stored_or_read(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    for (sequence, word, ending) in [
        (0, "refused", Ending::Refused),
        (1, "done", Ending::Done),
        (2, "failed", Ending::Failed),
    ] {
        append(&gateway).await;
        let id = begun(&gateway, AGENT, word).await;
        ok(&gateway, end(id.0, word, sequence, "null")).await;
        let ended = State::Ended {
            ending,
            sequence: sequence.try_into().unwrap(),
            result: None,
        };
        assert_eq!(action::state(&gateway, id).await.unwrap(), ended);
    }

    append(&gateway).await;
    let id = begun(&gateway, AGENT, "k").await;
    let other = end(id.0, "other", 3, "null");
    let known = Some("action_end_outcome_known");
    refused(&gateway, other.clone(), CHECK_VIOLATION, known).await;
    ok(
        &pool,
        "alter table geekofio.action_end drop constraint action_end_outcome_known",
    )
    .await;
    ok(&gateway, other).await;
    let state = action::state(&gateway, id).await;
    assert!(
        matches!(state, Err(ActionError::Unreadable("outcome"))),
        "{state:?}"
    );

    ok(
        &pool,
        "alter table geekofio.action_allowed disable trigger action_names_an_entry",
    )
    .await;
    let id = begun(&gateway, AGENT, "l").await;
    ok(&gateway, allow(id.0, -1)).await;
    let state = action::state(&gateway, id).await;
    assert!(
        matches!(state, Err(ActionError::Unreadable("log entry number"))),
        "{state:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn each_record_is_made_once_and_names_what_exists(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let request = file(&gateway, &publish()).await.0;
    let spare = file(&gateway, &publish()).await.0;
    append(&gateway).await;
    append(&gateway).await;
    let (one, two) = (
        begun(&gateway, AGENT, "one").await.0,
        begun(&gateway, AGENT, "two").await.0,
    );
    let none = two + 1;

    for (sql, constraint) in [
        (hold(none, request), "action_held_of_an_action"),
        (hold(one, spare + 1), "action_held_of_a_request"),
        (allow(none, 0), "action_allowed_of_an_action"),
        (allow(one, 2), "action_allowed_of_an_entry"),
        (end(none, "done", 0, "null"), "action_end_of_an_action"),
        (end(one, "done", 2, "null"), "action_end_of_an_entry"),
    ] {
        refused(&gateway, sql, FOREIGN_KEY_VIOLATION, Some(constraint)).await;
    }
    ok(&gateway, hold(one, request)).await;
    ok(&gateway, allow(one, 0)).await;
    for (sql, constraint) in [
        (hold(one, spare), "action_held_once"),
        (hold(two, request), "action_held_request_once"),
        (allow(one, 0), "action_allowed_once"),
        (allow(two, 0), "action_allowed_entry_once"),
    ] {
        refused(&gateway, sql, UNIQUE_VIOLATION, Some(constraint)).await;
    }
    ok(&gateway, end(one, "done", 0, "null")).await;
    for (sql, constraint) in [
        (end(one, "failed", 1, "null"), "action_end_once"),
        (end(two, "done", 0, "null"), "action_end_entry_once"),
    ] {
        refused(&gateway, sql, UNIQUE_VIOLATION, Some(constraint)).await;
    }
}

/// One row in each table.
async fn recorded(pool: &PgPool) {
    let gateway = session(pool, AS_GATEWAY).await;
    let request = file(&gateway, &publish()).await.0;
    append(&gateway).await;
    let id = begun(&gateway, AGENT, "k").await.0;
    ok(&gateway, hold(id, request)).await;
    ok(&gateway, allow(id, 0)).await;
    ok(&gateway, end(id, "done", 0, "null")).await;
}

fn changes(table: &str) -> [String; 3] {
    let column = if table == "action" { "id" } else { "action_id" };
    let set = if table == "action" {
        "caller = caller".to_owned()
    } else {
        format!("{column} = {column}")
    };
    [
        format!("update geekofio.{table} set {set}"),
        format!("delete from geekofio.{table}"),
        format!("truncate geekofio.{table} cascade"),
    ]
}

#[sqlx::test(migrations = false)]
async fn nothing_recorded_can_be_changed_or_removed(pool: PgPool) {
    migrate(&pool).await;
    recorded(&pool).await;
    let replica = session(&pool, "set session_replication_role = replica").await;

    for table in TABLES {
        for sql in changes(table) {
            for owner in [&pool, &replica] {
                let error = execute(owner, sql.clone()).await.expect_err(&sql);
                assert_eq!(common::code(&error).as_deref(), Some(RESTRICT), "{error}");
                // A cascade reaches other tables, so the refusal has to be this one's own.
                let own = format!("rows of {table} cannot");
                assert!(error.to_string().contains(&own), "{sql}: {error}");
            }
        }
    }
}

#[sqlx::test(migrations = false)]
async fn the_roles_write_only_what_is_theirs(pool: PgPool) {
    migrate(&pool).await;
    recorded(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    let auditor = session(&pool, "set role geekofio_auditor").await;

    for table in TABLES {
        let read = format!("select * from geekofio.{table}");
        ok(&gateway, read.clone()).await;
        ok(&steward, read.clone()).await;
        denied(&auditor, read).await;
        for role in [&gateway, &steward, &auditor] {
            for sql in changes(table) {
                denied(role, sql).await;
            }
        }
    }
    for sql in [hold(1, 1), allow(1, 0), end(1, "done", 0, "null")] {
        denied(&steward, sql.clone()).await;
        denied(&auditor, sql).await;
    }
    for role in [&gateway, &steward] {
        for sql in [
            "insert into geekofio.action (id, caller, key, request_digest)
             overriding system value values (9, 'a', 'x', decode(repeat('01', 32), 'hex'))",
            "insert into geekofio.action (begun_at, caller, key, request_digest)
             values (now(), 'a', 'x', decode(repeat('01', 32), 'hex'))",
            "select setval('geekofio.action_id_seq', 1)",
        ] {
            denied(role, sql).await;
        }
    }
}
