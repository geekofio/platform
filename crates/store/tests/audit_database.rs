//! What the database itself refuses, whatever the Rust does.

mod common;

use common::audit::{AS_GATEWAY, AS_STEWARD, append, assert_sound, count, raw_insert};
use common::{code, migrate, run, session};
use sqlx::PgPool;

const PERMISSION_DENIED: &str = "42501";
const CHECK_VIOLATION: &str = "23514";
const UNIQUE_VIOLATION: &str = "23505";
const APPEND_ONLY: &str = "23001";
const HASH: [u8; 32] = [7; 32];

fn refusal(result: Result<(), sqlx::Error>) -> (String, String) {
    let error = result.unwrap_err();
    let constraint = error.as_database_error().and_then(|e| e.constraint());
    (
        code(&error).unwrap(),
        constraint.unwrap_or_default().to_owned(),
    )
}

fn check(constraint: &str) -> (String, String) {
    (CHECK_VIOLATION.to_owned(), constraint.to_owned())
}

#[sqlx::test(migrations = false)]
async fn a_row_that_does_not_follow_the_last_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let zero = [0; 32];
    let sequence = check("audit_entry_next_sequence");
    let link = check("audit_entry_previous_hash_links");

    for first in [-1, 1] {
        assert_eq!(
            refusal(raw_insert(&gateway, first, &zero, &HASH).await),
            sequence
        );
    }
    assert_eq!(refusal(raw_insert(&gateway, 0, &HASH, &HASH).await), link);
    assert_eq!(count(&pool).await, 0);
    raw_insert(&gateway, 0, &zero, &HASH).await.unwrap();

    for wrong in [0, 2, -1] {
        assert_eq!(
            refusal(raw_insert(&gateway, wrong, &HASH, &HASH).await),
            sequence
        );
    }
    for wrong in [&zero[..], &[8; 32], &HASH[..31]] {
        assert_eq!(refusal(raw_insert(&gateway, 1, wrong, &HASH).await), link);
    }
    for wrong in [&[][..], &HASH[..31], &[7; 33]] {
        assert_eq!(
            refusal(raw_insert(&gateway, 1, &HASH, wrong).await),
            check("audit_entry_hash_length")
        );
    }
    assert_eq!(count(&pool).await, 1);
    raw_insert(&gateway, 1, &HASH, &[9; 32]).await.unwrap();
    // The link is to the last row, not to any earlier one.
    assert_eq!(refusal(raw_insert(&gateway, 2, &HASH, &HASH).await), link);
    raw_insert(&gateway, 2, &[9; 32], &HASH).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_multi_row_insert_cannot_leave_a_gap_or_a_fork(pool: PgPool) {
    migrate(&pool).await;
    let insert = |rows: &str| {
        let sql = format!(
            "insert into geekofio.audit_entry
                (sequence, time_micros, chain, action, resource, context, outcome,
                 previous_hash, hash)
             select s, 1, '{{}}', 'a', 'r', '{{}}', 'allow',
                    decode(repeat(p, 32), 'hex'), decode(repeat(h, 32), 'hex')
               from (values {rows}) as row (s, p, h)"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool)
    };

    for rows in [
        "(0, '00', '01'), (2, '01', '02')",
        "(0, '00', '01'), (1, '00', '02')",
        "(0, '00', '01'), (0, '00', '02')",
    ] {
        insert(rows).await.expect_err(rows);
    }
    assert_eq!(count(&pool).await, 0);
    insert("(0, '00', '01'), (1, '01', '02')").await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn two_uncommitted_appends_cannot_both_take_a_sequence(pool: PgPool) {
    migrate(&pool).await;
    let first = session(&pool, AS_GATEWAY).await;
    let second = session(&pool, AS_GATEWAY).await;

    let mut open = first.begin().await.unwrap();
    raw_insert(&mut *open, 0, &[0; 32], &HASH).await.unwrap();
    let commit = async {
        run(&pool, "select pg_sleep(1)").await;
        open.commit().await.unwrap();
    };
    let zero = [0; 32];
    let other = [9; 32];
    let (refused, ()) = tokio::join!(raw_insert(&second, 0, &zero, &other), commit);

    assert_eq!(refusal(refused).0, UNIQUE_VIOLATION);
    assert_eq!(count(&pool).await, 1);
}

#[sqlx::test(migrations = false)]
async fn fields_the_log_cannot_hold_are_refused(pool: PgPool) {
    migrate(&pool).await;

    for (values, constraint) in [
        ("-1, 'allow', null, null", "audit_entry_time_after_1970"),
        ("1, 'maybe', null, null", "audit_entry_outcome_known"),
        (
            "1, 'allow', 'empty_chain', null",
            "audit_entry_reason_only_for_deny",
        ),
        (
            "1, 'allow', null, ''::bytea",
            "audit_entry_detail_only_for_deny",
        ),
        (
            "1, 'deny', null, ''::bytea",
            "audit_entry_reason_only_for_deny",
        ),
        (
            "1, 'deny', 'empty_chain', null",
            "audit_entry_detail_only_for_deny",
        ),
    ] {
        let sql = format!(
            "insert into geekofio.audit_entry
                (sequence, chain, action, resource, context, previous_hash, hash,
                 time_micros, outcome, reason, detail)
             values (0, '{{}}', 'a', 'r', '{{}}', decode(repeat('00', 32), 'hex'),
                     decode(repeat('01', 32), 'hex'), {values})"
        );
        let refused = sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .map(|_| ());
        assert_eq!(refusal(refused), check(constraint), "{values}");
    }
    assert_eq!(count(&pool).await, 0);
}

// The trigger refuses a wrong link first, so the constraint is tried without it.
#[sqlx::test(migrations = false)]
async fn a_previous_hash_of_the_wrong_length_is_refused_without_the_trigger(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter table geekofio.audit_entry disable trigger audit_entry_follows",
    )
    .await;

    for wrong in [&[][..], &[0; 31], &[0; 33]] {
        assert_eq!(
            refusal(raw_insert(&pool, 0, wrong, &HASH).await),
            check("audit_entry_previous_hash_length")
        );
    }
    raw_insert(&pool, 0, &[0; 32], &HASH).await.unwrap();
}

const REWRITES: [&str; 3] = [
    "update geekofio.audit_entry set time_micros = 0",
    "delete from geekofio.audit_entry",
    "truncate geekofio.audit_entry",
];

#[sqlx::test(migrations = false)]
async fn the_roles_cannot_rewrite_the_log(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let entry = append(&gateway).await;
    let steward = session(&pool, AS_STEWARD).await;
    let stranger = session(&pool, "set role pg_monitor").await;

    for role in [&gateway, &steward, &stranger] {
        for sql in REWRITES.into_iter().chain([
            "alter table geekofio.audit_entry disable trigger all",
            "set session_replication_role = replica",
            "create or replace function geekofio.audit_entry_follows() returns trigger
               language plpgsql as 'begin return new; end'",
            "drop function geekofio.audit_entry_follows() cascade",
            "drop function geekofio.audit_entry_is_final() cascade",
            "drop trigger audit_entry_follows on geekofio.audit_entry",
        ]) {
            let error = sqlx::query(sql).execute(role).await.expect_err(sql);
            assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
        }
    }
    for role in [&steward, &stranger] {
        let refused = raw_insert(role, 1, &entry.hash, &HASH).await;
        assert_eq!(refusal(refused).0, PERMISSION_DENIED);
    }
    assert_eq!(count(&steward).await, 1);
    assert_sound(&steward).await;
    raw_insert(&gateway, 1, &entry.hash, &HASH).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_mistaken_grant_or_the_owner_still_cannot_rewrite_the_log(pool: PgPool) {
    migrate(&pool).await;
    append(&pool).await;
    run(
        &pool,
        "grant update, delete, truncate on geekofio.audit_entry to geekofio_gateway",
    )
    .await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let replica = session(&pool, "set session_replication_role = replica").await;

    for role in [&gateway, &pool, &replica] {
        for sql in REWRITES {
            let error = sqlx::query(sql).execute(role).await.expect_err(sql);
            assert_eq!(code(&error).as_deref(), Some(APPEND_ONLY), "{sql}: {error}");
        }
    }
    assert_eq!(
        refusal(raw_insert(&replica, 5, &HASH, &HASH).await),
        check("audit_entry_next_sequence")
    );
    assert_sound(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_trigger_functions_run_as_the_caller_and_belong_to_the_migrator(pool: PgPool) {
    migrate(&pool).await;

    let functions: Vec<(String, bool, Vec<String>, bool, i64)> = sqlx::query_as(
        "select proname::text, prosecdef, proconfig, pg_get_userbyid(proowner) = current_user,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where pronamespace = 'geekofio'::regnamespace
          order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    let expected = |name: &str| {
        let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
        (name.to_owned(), false, path, true, 0)
    };
    assert_eq!(
        functions,
        [
            expected("audit_entry_follows"),
            expected("audit_entry_is_final")
        ]
    );
}
