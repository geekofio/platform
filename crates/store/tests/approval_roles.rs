//! What the database itself refuses, whatever the Rust API does.

mod common;

use common::approval::*;
use common::{code, migrate, session};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, RequestId};
use sqlx::PgPool;

const PERMISSION_DENIED: &str = "42501";
const CHECK_VIOLATION: &str = "23514";
const FOREIGN_KEY_VIOLATION: &str = "23503";
const UNIQUE_VIOLATION: &str = "23505";
const NOT_NULL_VIOLATION: &str = "23502";

/// Runs `sql`, binding `id`, and expects this refusal from the database.
async fn assert_refused(pool: &PgPool, sql: &str, id: RequestId, state: &str, by: Option<&str>) {
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()));
    if sql.contains("$1") {
        query = query.bind(id.0);
    }
    let error = query.execute(pool).await.expect_err(sql);
    assert_eq!(code(&error).as_deref(), Some(state), "{sql}: {error}");
    if let Some(by) = by {
        let constraint = error.as_database_error().and_then(|e| e.constraint());
        assert_eq!(constraint, Some(by), "{sql}: {error}");
    }
}

const USE: &str = "insert into geekofio.approval_use (request_id) values ($1)";
const APPROVE: &str = "insert into geekofio.approval_decision (request_id, approved, digest)
    select id, true, digest from geekofio.approval_request where id = $1";

#[sqlx::test(migrations = false)]
async fn the_gateway_files_requests_and_uses_approvals_and_no_more(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;

    for sql in [
        APPROVE,
        "update geekofio.approval_decision set approved = true",
        "delete from geekofio.approval_decision",
        "truncate geekofio.approval_decision",
        "update geekofio.approval_request set resource = 'other'",
        "delete from geekofio.approval_request",
        "truncate geekofio.approval_request cascade",
        "update geekofio.approval_use set used_at = now()",
        "delete from geekofio.approval_use",
        "truncate geekofio.approval_use",
        "insert into geekofio.approval_use (request_id, used_at) values ($1, now())",
        "insert into geekofio.approval_request
           (id, expires_at, chain, action, resource, context, digest)
           overriding system value values (99, now(), '{a}', 'a', 'a', '{}', '')",
        "insert into geekofio.approval_request
           (requested_at, expires_at, chain, action, resource, context, digest)
           values (now(), now(), '{a}', 'a', 'a', '{}', '')",
        "select setval('geekofio.approval_request_id_seq', 1)",
        "set session_replication_role = replica",
    ] {
        assert_refused(&gateway, sql, id, PERMISSION_DENIED, None).await;
    }

    assert_refused(
        &gateway,
        USE,
        id,
        CHECK_VIOLATION,
        Some("approval_use_approved"),
    )
    .await;
    answer(&steward, id, true).await;
    sqlx::query(USE).bind(id.0).execute(&gateway).await.unwrap();
    assert_refused(
        &gateway,
        USE,
        id,
        UNIQUE_VIOLATION,
        Some("approval_use_pkey"),
    )
    .await;
}

#[sqlx::test(migrations = false)]
async fn a_refused_or_expired_approval_cannot_be_used(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    // Current and approved, so a check of the wrong row would let the others through.
    let live = file(&gateway, &publish()).await;
    answer(&steward, live, true).await;
    let refused = file(&gateway, &publish()).await;
    answer(&steward, refused, false).await;
    let expired = file(&gateway, &publish()).await;
    answer(&steward, expired, true).await;
    expire(&pool, expired).await;

    for id in [refused, expired, RequestId(99)] {
        assert_refused(
            &gateway,
            USE,
            id,
            CHECK_VIOLATION,
            Some("approval_use_approved"),
        )
        .await;
    }
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_steward_decides_once_and_no_more(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;

    for sql in [
        "insert into geekofio.approval_request (expires_at, chain, action, resource, context, digest)
           values (now() + interval '1 day', '{a}', 'a', 'a', '{}', '')",
        USE,
        "insert into geekofio.approval_decision (request_id, approved, digest, decided_at)
           values ($1, true, '', now())",
    ] {
        assert_refused(&steward, sql, id, PERMISSION_DENIED, None).await;
    }
    answer(&steward, id, false).await;
    for sql in [
        "update geekofio.approval_decision set approved = true",
        "delete from geekofio.approval_decision",
        "truncate geekofio.approval_decision",
        "update geekofio.approval_request set expires_at = now() + interval '1 year'",
        "delete from geekofio.approval_request",
        "delete from geekofio.approval_use",
    ] {
        assert_refused(&steward, sql, id, PERMISSION_DENIED, None).await;
    }
    assert_refused(
        &steward,
        APPROVE,
        id,
        UNIQUE_VIOLATION,
        Some("approval_decision_pkey"),
    )
    .await;
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_decision_must_carry_the_requests_digest(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;
    let mut digest = digest_of(&steward, id).await;
    digest[31] ^= 1;

    let refused = approval::decide(&steward, id, true, &digest).await;
    assert!(
        matches!(&refused, Err(StoreError::Database(e)) if code(e).as_deref() == Some(FOREIGN_KEY_VIOLATION)),
        "{refused:?}"
    );
    digest[31] ^= 1;
    approval::decide(&steward, id, true, &digest).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn an_expired_request_cannot_be_decided(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    // Current, so a check of the wrong row would let the expired one through.
    file(&gateway, &publish()).await;
    let id = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, id).await;
    expire(&pool, id).await;

    for approved in [true, false] {
        let refused = approval::decide(&steward, id, approved, &digest).await;
        assert!(
            matches!(&refused, Err(StoreError::Database(e))
                if e.as_database_error().and_then(|e| e.constraint())
                    == Some("approval_decision_before_expiry")),
            "{refused:?}"
        );
    }
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_request_must_be_well_formed(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let soon = "now() + interval '1 day'";
    let digest = "decode(repeat('00', 32), 'hex')";

    for (expires_at, chain, digest, by) in [
        (
            "'infinity'",
            "'{a}'",
            digest,
            "approval_request_expires_at_finite",
        ),
        (
            "now()",
            "'{a}'",
            digest,
            "approval_request_expires_after_request",
        ),
        (
            "'294276-12-31'",
            "'{a}'",
            digest,
            "approval_request_expires_within_30_days",
        ),
        (
            "now() + interval '720 hours 1 microsecond'",
            "'{a}'",
            digest,
            "approval_request_expires_within_30_days",
        ),
        (
            soon,
            "'{}'",
            digest,
            "approval_request_chain_flat_and_whole",
        ),
        (
            soon,
            "array['a', null]",
            digest,
            "approval_request_chain_flat_and_whole",
        ),
        (
            soon,
            "'[0:1]={a,b}'",
            digest,
            "approval_request_chain_flat_and_whole",
        ),
        (
            soon,
            "'{{a},{b}}'",
            digest,
            "approval_request_chain_flat_and_whole",
        ),
        (
            soon,
            "'{a}'",
            "decode(repeat('00', 31), 'hex')",
            "approval_request_digest_sha256",
        ),
        (
            soon,
            "'{a}'",
            "decode(repeat('00', 33), 'hex')",
            "approval_request_digest_sha256",
        ),
    ] {
        let sql = format!(
            "insert into geekofio.approval_request
                 (expires_at, chain, action, resource, context, digest)
             values ({expires_at}, {chain}, 'a', 'a', '{{}}', {digest})"
        );
        assert_refused(&gateway, &sql, RequestId(0), CHECK_VIOLATION, Some(by)).await;
    }
    assert_happy_path(&pool).await;
}

const TRIGGERS: [(&str, &str); 15] = [
    ("approval_decision", "approval_decision_approves_kind"),
    ("approval_decision", "approval_decision_awaits_stop"),
    ("approval_decision", "approval_decision_before_stop"),
    ("approval_decision", "approval_decision_commit_awaits_stop"),
    ("approval_decision", "approval_decision_in_time"),
    ("approval_decision", "approval_decision_still_before_stop"),
    ("approval_decision", "approval_decision_still_in_time"),
    ("approval_request", "approval_request_after_stop"),
    ("approval_request", "approval_request_stop_is_final"),
    ("approval_use", "approval_use_allowed"),
    ("approval_use", "approval_use_awaits_stop"),
    ("approval_use", "approval_use_before_stop"),
    ("approval_use", "approval_use_commit_awaits_stop"),
    ("approval_use", "approval_use_still_allowed"),
    ("approval_use", "approval_use_still_before_stop"),
];

const FUNCTIONS: [&str; 7] = [
    "approval_awaits_stop",
    "approval_before_stop",
    "approval_decision_approves_kind",
    "approval_decision_in_time",
    "approval_request_after_stop",
    "approval_request_stop_is_final",
    "approval_use_allowed",
];

#[sqlx::test(migrations = false)]
async fn the_roles_cannot_change_or_stand_in_for_the_triggers(pool: PgPool) {
    migrate(&pool).await;
    // Every statement below names something that exists, so only privilege refuses it.
    let triggers: Vec<(String, String)> = sqlx::query_as(
        "select relname::text, tgname::text
           from pg_trigger join pg_class on pg_class.oid = tgrelid
          where relnamespace = 'geekofio'::regnamespace and not tgisinternal
            and starts_with(relname::text, 'approval_')
          order by 1, 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected: Vec<_> = TRIGGERS
        .iter()
        .map(|&(table, trigger)| (table.to_owned(), trigger.to_owned()))
        .collect();
    assert_eq!(triggers, expected);

    let enabled: Vec<String> = sqlx::query_scalar(
        "select tgenabled::text
           from pg_trigger join pg_class on pg_class.oid = tgrelid
          where relnamespace = 'geekofio'::regnamespace and not tgisinternal
            and starts_with(relname::text, 'approval_')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(enabled, ["A"; 15]);

    for role in [AS_GATEWAY, AS_STEWARD] {
        let session = session(&pool, role).await;
        let mut statements = Vec::new();
        for function in FUNCTIONS {
            statements.extend([
                format!(
                    "create or replace function geekofio.{function}() returns trigger
                       language plpgsql as 'begin return new; end'"
                ),
                format!("alter function geekofio.{function}() rename to other"),
                format!("alter function geekofio.{function}() set search_path = public"),
                format!("drop function geekofio.{function}() cascade"),
            ]);
        }
        for (table, trigger) in TRIGGERS {
            statements.extend([
                format!("alter table geekofio.{table} disable trigger {trigger}"),
                format!("alter trigger {trigger} on geekofio.{table} rename to other"),
                format!("drop trigger {trigger} on geekofio.{table}"),
                format!(
                    "create trigger other before insert on geekofio.{table}
                       for each row execute function suppress_redundant_updates_trigger()"
                ),
            ]);
        }
        for sql in statements {
            assert_refused(&session, &sql, RequestId(0), PERMISSION_DENIED, None).await;
        }
    }

    let executable: bool = sqlx::query_scalar(
        "select bool_or(has_function_privilege(role, 'geekofio.' || name || '()', 'execute'))
           from unnest(array['geekofio_gateway', 'geekofio_steward', 'pg_monitor']) role,
                unnest($1::text[]) name",
    )
    .bind(&FUNCTIONS[..])
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!executable);

    let settings: Vec<Option<Vec<String>>> = sqlx::query_scalar(
        "select proconfig from pg_proc where pronamespace = 'geekofio'::regnamespace
            and starts_with(proname::text, 'approval_')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        settings,
        vec![Some(vec!["search_path=pg_catalog, pg_temp".to_owned()]); FUNCTIONS.len()]
    );
}

/// The bound is on the text as stored, spaces and all.
#[sqlx::test(migrations = false)]
async fn the_database_takes_a_context_of_1mib_and_no_more(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;

    let insert = |length: usize| {
        format!(
            "insert into geekofio.approval_request
                 (expires_at, chain, action, resource, context, digest)
             values (now() + interval '1 day', '{{a}}', 'a', 'a',
                     ('{{}}' || repeat(' ', {length} - 2))::json,
                     decode(repeat('00', 32), 'hex'))"
        )
    };
    let by = Some("approval_request_context_at_most_1mib");
    let over = insert(1_048_577);
    assert_refused(&gateway, &over, RequestId(0), CHECK_VIOLATION, by).await;
    sqlx::query(sqlx::AssertSqlSafe(insert(1_048_576)))
        .execute(&gateway)
        .await
        .unwrap();

    let none = "insert into geekofio.approval_request (expires_at, chain, action, resource, digest)
        values (now() + interval '1 day', '{a}', 'a', 'a', decode(repeat('00', 32), 'hex'))";
    assert_refused(&gateway, none, RequestId(0), NOT_NULL_VIOLATION, None).await;
}
