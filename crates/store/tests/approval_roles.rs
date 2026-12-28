//! What the database itself refuses, whatever the Rust API does.

mod common;

use common::approval::*;
use common::{code, migrate, run, session};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, RequestId};
use sqlx::PgPool;

const PERMISSION_DENIED: &str = "42501";
const CHECK_VIOLATION: &str = "23514";
const FOREIGN_KEY_VIOLATION: &str = "23503";
const UNIQUE_VIOLATION: &str = "23505";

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

/// `now()` stands at the start of the transaction, before the request expires.
#[sqlx::test(migrations = false)]
async fn a_transaction_left_open_past_expiry_can_neither_decide_nor_use(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let undecided = file(&gateway, &publish()).await;
    let approved = file(&gateway, &publish()).await;
    answer(&steward, approved, true).await;
    for (role, sql, id, by) in [
        (
            AS_STEWARD,
            APPROVE,
            undecided,
            "approval_decision_before_expiry",
        ),
        (AS_GATEWAY, USE, approved, "approval_use_approved"),
    ] {
        let session = session(&pool, role).await;
        run(
            &pool,
            "update geekofio.approval_request set expires_at = now() + interval '2 seconds'",
        )
        .await;
        let mut transaction = session.begin().await.unwrap();
        sqlx::query("select pg_sleep(3)")
            .execute(&mut *transaction)
            .await
            .unwrap();
        let error = sqlx::query(sql)
            .bind(id.0)
            .execute(&mut *transaction)
            .await
            .expect_err(sql);
        let constraint = error.as_database_error().and_then(|e| e.constraint());
        assert_eq!(constraint, Some(by), "{error}");
    }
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

#[sqlx::test(migrations = false)]
async fn the_roles_cannot_change_or_stand_in_for_the_triggers(pool: PgPool) {
    migrate(&pool).await;
    for role in [AS_GATEWAY, AS_STEWARD] {
        let session = session(&pool, role).await;
        for function in ["approval_decision_in_time", "approval_use_allowed"] {
            for sql in [
                format!(
                    "create or replace function geekofio.{function}() returns trigger
                       language plpgsql as 'begin return new; end'"
                ),
                format!("alter function geekofio.{function}() rename to other"),
                format!("alter function geekofio.{function}() set search_path = public"),
                format!("drop function geekofio.{function}() cascade"),
            ] {
                assert_refused(&session, &sql, RequestId(0), PERMISSION_DENIED, None).await;
            }
        }
        for table in ["approval_decision", "approval_use"] {
            for sql in [
                format!("alter table geekofio.{table} disable trigger all"),
                format!("drop trigger {table}_guard on geekofio.{table}"),
                format!(
                    "create trigger other before insert on geekofio.{table}
                       for each row execute function suppress_redundant_updates_trigger()"
                ),
            ] {
                let error = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                    .execute(&session)
                    .await
                    .expect_err(&sql);
                // A missing trigger is reported before the permission to drop it.
                let state = code(&error).unwrap();
                assert!(
                    state == PERMISSION_DENIED || state == "42704",
                    "{sql}: {error}"
                );
            }
        }
    }

    let executable: bool = sqlx::query_scalar(
        "select bool_or(has_function_privilege(role, function, 'execute'))
           from unnest(array['geekofio_gateway', 'geekofio_steward', 'pg_monitor']) role,
                unnest(array['geekofio.approval_decision_in_time()',
                             'geekofio.approval_use_allowed()']) function",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!executable);

    let settings: Vec<Option<Vec<String>>> = sqlx::query_scalar(
        "select proconfig from pg_proc where pronamespace = 'geekofio'::regnamespace",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        settings,
        vec![Some(vec!["search_path=pg_catalog, pg_temp".to_owned()]); 2]
    );
}
