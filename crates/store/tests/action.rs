//! A caller's key names one request, and what became of it can be read back.

#[path = "common/action.rs"]
mod acts;
#[path = "common/ledger.rs"]
mod books;
mod common;

use acts::*;
use books::{AS_GATEWAY, AS_STEWARD, CHECK_VIOLATION, PERMISSION_DENIED, ok, pool_of, refused};
use common::{code, migrate, session};
use geekofio_store::action::{self, ActionError, ActionId, Begun, Caller, Key, MAX_KEY, State};
use sqlx::PgPool;

const AGENT: Caller<'_> = Caller::Agent("a");

async fn rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.action")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn insert(caller: &str, key: &str, digest_length: usize) -> String {
    format!(
        "insert into geekofio.action (caller, key, request_digest)
         values ('{caller}', '{key}', decode(repeat('01', {digest_length}), 'hex'))"
    )
}

#[sqlx::test(migrations = false)]
async fn a_repeated_key_is_seen_and_another_request_under_it_conflicts(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let id = begun(&gateway, AGENT, "k").await;

    for _ in 0..2 {
        let again = action::begin(&gateway, AGENT, &key("k"), &DIGEST).await;
        assert_eq!(again.unwrap(), Begun::Seen(id, State::Begun));
    }
    let other = action::begin(&gateway, AGENT, &key("k"), &OTHER).await;
    assert!(matches!(other, Err(ActionError::Conflict)), "{other:?}");
    assert_eq!(rows(&pool).await, 1);

    // Another caller's key, and another key, are other actions.
    let theirs = begun(&gateway, Caller::Agent("b"), "k").await;
    let next = begun(&gateway, AGENT, "l").await;
    assert!(id != theirs && id != next && theirs != next);
    assert_eq!(rows(&pool).await, 3);
}

/// Each text, and whether it is a key.
fn forms() -> Vec<(String, bool)> {
    let mut forms = vec![
        ("a".repeat(MAX_KEY), true),
        ("a".repeat(MAX_KEY + 1), false),
        (String::new(), false),
    ];
    for good in ["a", "AZaz09._:-", "7b0c2f9e-3f1a-4c55-9d0e-2a6b8c1d4e5f"] {
        forms.push((good.to_owned(), true));
    }
    for bad in [" ", "a b", "a\n", "\na", "a/b", "a@b", "é", "a\u{7f}"] {
        forms.push((bad.to_owned(), false));
    }
    forms
}

#[sqlx::test(migrations = false)]
async fn the_type_and_the_database_take_the_same_keys(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    assert_eq!(MAX_KEY, 128);

    for (text, good) in forms() {
        let typed = Key::new(&text);
        let stored = insert("a", &text, 32);
        if good {
            assert_eq!(typed.unwrap().as_str(), text);
            ok(&gateway, stored).await;
        } else {
            assert!(matches!(typed, Err(ActionError::Key)), "{text:?}");
            refused(&gateway, stored, CHECK_VIOLATION, Some("action_key_form")).await;
        }
    }
}

#[sqlx::test(migrations = false)]
async fn a_digest_has_32_bytes_and_a_caller_1_to_256_characters(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;

    let digest = Some("action_request_digest_length");
    for length in [31, 33] {
        refused(&gateway, insert("a", "k", length), CHECK_VIOLATION, digest).await;
    }
    let caller = Some("action_caller_length");
    for name in [String::new(), "a".repeat(257)] {
        refused(&gateway, insert(&name, "k", 32), CHECK_VIOLATION, caller).await;
    }
    ok(&gateway, insert(&"a".repeat(256), "k", 32)).await;
}

#[sqlx::test(migrations = false)]
async fn only_the_steward_writes_as_the_steward_and_only_the_gateway_as_an_agent(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    let replica = "set session_replication_role = replica; set role geekofio_gateway";
    let replica = session(&pool, replica).await;

    for (role, caller) in [
        (&gateway, Caller::Steward),
        (&gateway, Caller::Agent("steward")),
        (&replica, Caller::Steward),
        (&steward, AGENT),
    ] {
        let refusal = action::begin(role, caller, &key("k"), &DIGEST).await;
        assert!(
            matches!(&refusal, Err(ActionError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
            "{caller:?}: {refusal:?}"
        );
    }
    assert_eq!(rows(&pool).await, 0);

    let theirs = begun(&steward, Caller::Steward, "k").await;
    let ours = begun(&gateway, AGENT, "k").await;
    assert_ne!(theirs, ours);
    // The rule holds for a key that the steward has already used.
    let again = action::begin(&gateway, Caller::Steward, &key("k"), &DIGEST).await;
    assert!(matches!(again, Err(ActionError::Database(_))), "{again:?}");
}

#[sqlx::test(migrations = false)]
async fn two_sessions_racing_one_key_leave_one_action(pool: PgPool) {
    migrate(&pool).await;
    let callers = pool_of(&pool, AS_GATEWAY, 2).await;

    for round in 0..50 {
        let text = key(&format!("k{round}"));
        let (first, second) = tokio::join!(
            action::begin(&callers, AGENT, &text, &DIGEST),
            action::begin(&callers, AGENT, &text, &DIGEST),
        );
        match (first.unwrap(), second.unwrap()) {
            (Begun::New(id), Begun::Seen(seen, State::Begun))
            | (Begun::Seen(seen, State::Begun), Begun::New(id)) => assert_eq!(id, seen),
            other => panic!("round {round}: {other:?}"),
        }
        assert_eq!(rows(&pool).await, round + 1);
    }
}

/// What `begin` answers while another session holds the key in a transaction that then ends.
async fn behind(pool: &PgPool, digest: [u8; 32], commit: bool) -> Result<Begun, ActionError> {
    let gateway = session(pool, AS_GATEWAY).await;
    let mut first = pool.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(insert("a", "k", 32)))
        .execute(&mut *first)
        .await
        .unwrap();
    let held = key("k");
    let end = async {
        books::until_blocked(pool).await;
        if commit {
            first.commit().await.unwrap();
        } else {
            first.rollback().await.unwrap();
        }
    };
    let second = action::begin(&gateway, AGENT, &held, &digest);
    tokio::join!(second, end).0
}

#[sqlx::test(migrations = false)]
async fn a_begin_that_waits_on_a_rolled_back_one_is_new(pool: PgPool) {
    migrate(&pool).await;
    let answer = behind(&pool, DIGEST, false).await;
    assert!(matches!(answer, Ok(Begun::New(_))), "{answer:?}");
}

#[sqlx::test(migrations = false)]
async fn a_begin_that_waits_on_a_committed_one_has_seen_it(pool: PgPool) {
    migrate(&pool).await;
    let answer = behind(&pool, DIGEST, true).await;
    assert!(
        matches!(answer, Ok(Begun::Seen(_, State::Begun))),
        "{answer:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_begin_that_waits_on_another_request_conflicts(pool: PgPool) {
    migrate(&pool).await;
    let answer = behind(&pool, OTHER, true).await;
    assert!(matches!(answer, Err(ActionError::Conflict)), "{answer:?}");
}

#[sqlx::test(migrations = false)]
async fn a_begin_does_not_wait_for_ever(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let mut first = pool.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(insert("a", "k", 32)))
        .execute(&mut *first)
        .await
        .unwrap();

    let answer = action::begin(&gateway, AGENT, &key("k"), &DIGEST).await;

    assert!(matches!(answer, Err(ActionError::Busy)), "{answer:?}");
}

#[sqlx::test(migrations = false)]
async fn a_state_that_cannot_be_read_is_an_error_and_never_new(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let id = begun(&gateway, AGENT, "k").await;

    let unknown = action::state(&gateway, ActionId(id.0 + 1)).await;
    assert!(matches!(unknown, Err(ActionError::Unknown)), "{unknown:?}");
    ok(
        &pool,
        "revoke select on geekofio.action_end from geekofio_gateway",
    )
    .await;

    let state = action::state(&gateway, id).await;
    assert!(matches!(state, Err(ActionError::Database(_))), "{state:?}");
    let again = action::begin(&gateway, AGENT, &key("k"), &DIGEST).await;
    assert!(matches!(again, Err(ActionError::Database(_))), "{again:?}");
}
