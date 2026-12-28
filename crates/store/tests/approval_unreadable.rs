//! A claim the database cannot answer, or whose rows have been tampered with, is not approved.

mod common;

use std::time::Duration;

use common::approval::*;
use common::{DAY, code, migrate, run, session};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim, RequestId};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const UNDEFINED_TABLE: &str = "42P01";
const PERMISSION_DENIED: &str = "42501";
const READ_ONLY: &str = "25006";

/// A migrated database holding one approval that would be claimed.
async fn approved(pool: &PgPool) -> RequestId {
    migrate(pool).await;
    let id = file(pool, &publish()).await;
    answer(pool, id, true).await;
    id
}

async fn assert_unreadable(pool: &PgPool, id: RequestId, expected: &str) {
    let outcome = claim(pool, id, &publish()).await;
    assert_eq!(
        claim_code(&outcome).as_deref(),
        Some(expected),
        "{outcome:?}"
    );
}

async fn assert_approved(pool: &PgPool, id: RequestId) {
    let outcome = claim(pool, id, &publish()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn an_unreachable_database_is_unreadable(pool: PgPool) {
    let id = approved(&pool).await;
    let nowhere = pool.connect_options().as_ref().clone().port(1);
    let unreachable = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy_with(nowhere);

    let outcome = claim(&unreachable, id, &publish()).await;
    assert!(
        matches!(
            outcome,
            Claim::Unreadable(StoreError::Database(
                sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut
            ))
        ),
        "{outcome:?}"
    );
    assert_approved(&pool, id).await;
}

#[sqlx::test(migrations = false)]
async fn a_database_never_migrated_is_unreadable(pool: PgPool) {
    assert_unreadable(&pool, RequestId(1), UNDEFINED_TABLE).await;
}

#[sqlx::test(migrations = false)]
async fn a_missing_table_is_unreadable(pool: PgPool) {
    let id = approved(&pool).await;
    for table in ["approval_request", "approval_decision", "approval_use"] {
        let rename = format!("alter table geekofio.{table} rename to elsewhere");
        let restore = format!("alter table geekofio.elsewhere rename to {table}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(rename))
            .execute(&pool)
            .await
            .unwrap();
        assert_unreadable(&pool, id, UNDEFINED_TABLE).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(restore))
            .execute(&pool)
            .await
            .unwrap();
    }
    assert_approved(&pool, id).await;
}

#[sqlx::test(migrations = false)]
async fn a_missing_permission_is_unreadable(pool: PgPool) {
    let id = approved(&pool).await;
    for role in ["set role pg_monitor", AS_STEWARD] {
        assert_unreadable(&session(&pool, role).await, id, PERMISSION_DENIED).await;
    }
    let gateway = session(&pool, AS_GATEWAY).await;
    for (revoke, grant) in [
        (
            "revoke select on geekofio.approval_decision from geekofio_gateway",
            "grant select on geekofio.approval_decision to geekofio_gateway",
        ),
        (
            "revoke insert (request_id) on geekofio.approval_use from geekofio_gateway",
            "grant insert (request_id) on geekofio.approval_use to geekofio_gateway",
        ),
    ] {
        run(&pool, revoke).await;
        assert_unreadable(&gateway, id, PERMISSION_DENIED).await;
        run(&pool, grant).await;
    }
    assert_approved(&gateway, id).await;
}

#[sqlx::test(migrations = false)]
async fn a_use_that_is_not_recorded_is_not_an_approval(pool: PgPool) {
    let id = approved(&pool).await;

    let read_only = session(&pool, "set default_transaction_read_only = on").await;
    assert_unreadable(&read_only, id, READ_ONLY).await;

    // Fails the commit, after the insert has succeeded.
    run(
        &pool,
        "create function public.fail() returns trigger language plpgsql as
           $$ begin raise exception using errcode = 'check_violation'; end $$;
         create constraint trigger fail after insert on geekofio.approval_use
           deferrable initially deferred for each row execute function public.fail()",
    )
    .await;
    assert_unreadable(&pool, id, "23514").await;

    // Swallows the insert without an error.
    run(
        &pool,
        "drop trigger fail on geekofio.approval_use;
         create function public.swallow() returns trigger language plpgsql as
           $$ begin return null; end $$;
         create trigger swallow before insert on geekofio.approval_use
           for each row execute function public.swallow()",
    )
    .await;
    let outcome = claim(&pool, id, &publish()).await;
    assert!(matches!(outcome, Claim::AlreadyUsed), "{outcome:?}");

    assert_eq!(uses(&pool).await, 0);
    run(&pool, "drop trigger swallow on geekofio.approval_use").await;
    assert_approved(&pool, id).await;
}

#[sqlx::test(migrations = false)]
async fn a_stored_field_changed_after_approval_is_not_approved(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();
    for change in [
        "chain = array['Geekofio::Agent::\"root\"']",
        "action = 'Geekofio::Action::\"writeTask\"'",
        "resource = 'Geekofio::Export::\"q4\"'",
        "context = context || '{\"copies\": 3}'",
        "context = context || '{\"added\": null}'",
    ] {
        let id = file(&pool, &action).await;
        answer(&pool, id, true).await;
        let sql = format!("update geekofio.approval_request set {change} where id = $1");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.0)
            .execute(&pool)
            .await
            .unwrap();

        let outcome = claim(&pool, id, &action).await;
        assert!(
            matches!(outcome, Claim::Unreadable(StoreError::Altered)),
            "{change}: {outcome:?}"
        );
    }
    assert_eq!(uses(&pool).await, 0);
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_request_filed_with_another_actions_digest_approves_neither(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let mut harmless = publish();
    harmless.resource = uid("Export", "harmless");
    let harmful = publish();
    let honest = file(&gateway, &harmless).await;

    let forged: i64 = sqlx::query_scalar(
        "insert into geekofio.approval_request
             (expires_at, chain, action, resource, context, digest)
         select expires_at, chain, action, $2, context, digest
           from geekofio.approval_request where id = $1
         returning id",
    )
    .bind(honest.0)
    .bind(harmful.resource.to_string())
    .fetch_one(&gateway)
    .await
    .unwrap();
    let forged = RequestId(forged);
    answer(&steward, forged, true).await;

    let outcome = claim(&gateway, forged, &harmless).await;
    assert!(
        matches!(outcome, Claim::Unreadable(StoreError::Altered)),
        "{outcome:?}"
    );
    let outcome = claim(&gateway, forged, &harmful).await;
    assert!(matches!(outcome, Claim::Unknown), "{outcome:?}");

    answer(&steward, honest, true).await;
    let outcome = claim(&gateway, honest, &harmless).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn a_decision_with_another_digest_is_not_approved_without_its_constraint(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter table geekofio.approval_decision
           drop constraint approval_decision_matches_request,
           alter column digest drop not null",
    )
    .await;
    let action = publish();

    for digest in [Some(vec![0_u8; 32]), None] {
        let id = file(&pool, &action).await;
        sqlx::query(
            "insert into geekofio.approval_decision (request_id, approved, digest)
             values ($1, true, $2)",
        )
        .bind(id.0)
        .bind(digest)
        .execute(&pool)
        .await
        .unwrap();

        let outcome = claim(&pool, id, &action).await;
        assert!(
            matches!(outcome, Claim::Unreadable(StoreError::Altered)),
            "{outcome:?}"
        );
    }
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_null_where_a_value_belongs_is_not_approved(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter table geekofio.approval_request
           alter column expires_at drop not null,
           alter column context drop not null,
           drop constraint approval_request_chain_flat_and_whole;
         alter table geekofio.approval_decision alter column approved drop not null",
    )
    .await;
    let action = publish();

    for change in [
        "update geekofio.approval_request set expires_at = null where id = $1",
        "update geekofio.approval_request set context = null where id = $1",
        "update geekofio.approval_request set chain = chain || null::text where id = $1",
        "update geekofio.approval_decision set approved = null where request_id = $1",
    ] {
        let id = file(&pool, &action).await;
        answer(&pool, id, true).await;
        sqlx::query(change).bind(id.0).execute(&pool).await.unwrap();

        let outcome = claim(&pool, id, &action).await;
        assert!(
            matches!(outcome, Claim::Unreadable(_) | Claim::Pending),
            "{change}: {outcome:?}"
        );
    }
    assert_eq!(uses(&pool).await, 0);
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_other_calls_report_a_database_that_refuses(pool: PgPool) {
    migrate(&pool).await;
    let id = file(&pool, &publish()).await;
    let digest = digest_of(&pool, id).await;
    let stranger = session(&pool, "set role pg_monitor").await;

    for error in [
        approval::request(&stranger, &publish().proposal(), DAY)
            .await
            .map(drop),
        approval::decide(&stranger, id, true, &digest).await,
        approval::pending(&stranger).await.map(drop),
    ] {
        assert!(
            matches!(&error, Err(StoreError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
            "{error:?}"
        );
    }
    assert_happy_path(&pool).await;
}
