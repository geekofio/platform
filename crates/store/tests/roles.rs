//! What the gateway's and the steward's roles can do with the lease.

mod common;

use common::audit::append;
use common::{DAY, check_in, code, decide, migrate, reading_code, run, session};
use geekofio_gateway::Decision;
use geekofio_store::StoreError;
use geekofio_store::{audit, lease};
use sqlx::PgPool;

const AS_GATEWAY: &str = "set role geekofio_gateway";
const AS_STEWARD: &str = "set role geekofio_steward";
const AS_AUDITOR: &str = "set role geekofio_auditor";
const PERMISSION_DENIED: &str = "42501";

async fn assert_denied(pool: &PgPool, sql: &'static str) {
    let error = sqlx::query(sql).execute(pool).await.expect_err(sql);
    assert_eq!(
        code(&error).as_deref(),
        Some(PERMISSION_DENIED),
        "{sql}: {error}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_gateway_can_only_read(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let gateway = session(&pool, AS_GATEWAY).await;

    assert_eq!(decide(&lease::read(&gateway).await), Decision::Allow);
    for sql in [
        "insert into geekofio.steward_check_in (expires_at) values (now() + interval '1 day')",
        "update geekofio.steward_check_in set expires_at = now() + interval '1 day'",
        "delete from geekofio.steward_check_in",
        "truncate geekofio.steward_check_in",
    ] {
        assert_denied(&gateway, sql).await;
    }
    let refused = lease::check_in(&gateway, DAY).await;
    assert!(
        matches!(&refused, Err(StoreError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{refused:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_steward_can_only_read_and_add_an_expiry(pool: PgPool) {
    migrate(&pool).await;
    let steward = session(&pool, AS_STEWARD).await;

    check_in(&steward, DAY).await;
    assert_eq!(decide(&lease::read(&steward).await), Decision::Allow);
    for sql in [
        "insert into geekofio.steward_check_in (checked_in_at, expires_at)
         values (now() + interval '1 year', now() + interval '2 years')",
        "update geekofio.steward_check_in set expires_at = now() + interval '1 day'",
        "delete from geekofio.steward_check_in",
        "truncate geekofio.steward_check_in",
    ] {
        assert_denied(&steward, sql).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_role_with_no_grant_reads_a_lapsed_lease(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    // A built-in role that holds nothing on the lease.
    let stranger = session(&pool, "set role pg_monitor").await;

    let reading = lease::read(&stranger).await;
    assert_eq!(reading_code(&reading).as_deref(), Some(PERMISSION_DENIED));
    assert_eq!(decide(&reading), common::LAPSED);
}

#[sqlx::test(migrations = false)]
async fn the_grants_are_exactly_these(pool: PgPool) {
    // A database that hands every new table and sequence to these roles.
    run(
        &pool,
        "do $$ begin create role geekofio_gateway nologin;
         exception when duplicate_object or unique_violation then null; end $$;
         do $$ begin create role geekofio_role_holder nologin;
         exception when duplicate_object or unique_violation then null; end $$;
         alter default privileges grant all on schemas
             to public, geekofio_gateway, geekofio_role_holder, pg_monitor;
         alter default privileges grant all on tables
             to public, geekofio_gateway, geekofio_role_holder, pg_monitor;
         alter default privileges grant all on sequences
             to public, geekofio_gateway, geekofio_role_holder, pg_monitor;
         alter default privileges grant all on functions
             to public, geekofio_gateway, geekofio_role_holder, pg_monitor",
    )
    .await;
    migrate(&pool).await;

    let grants: Vec<(String, String, String, bool)> = sqlx::query_as(
        "with acls as (
            select 'schema ' || nspname as target, (aclexplode(nspacl)).*, nspowner as owner
              from pg_namespace where nspname = 'geekofio'
            union all
            select relname || '.*', (aclexplode(relacl)).*, relowner
              from pg_class where relnamespace = 'geekofio'::regnamespace
            union all
            select relname || '.' || attname, (aclexplode(attacl)).*, relowner
              from pg_attribute join pg_class on pg_class.oid = attrelid
             where relnamespace = 'geekofio'::regnamespace
            union all
            select proname || '()', (aclexplode(coalesce(proacl, acldefault('f', proowner)))).*,
                   proowner
              from pg_proc where pronamespace = 'geekofio'::regnamespace
         )
         select coalesce(rolname, 'public')::text, privilege_type, target::text, is_grantable
           from acls left join pg_roles on pg_roles.oid = grantee
          where grantee <> owner
          order by 1, 2, 3",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    let grant = |role: &str, privilege: &str, target: &str| {
        (
            role.to_owned(),
            privilege.to_owned(),
            target.to_owned(),
            false,
        )
    };
    assert_eq!(
        grants,
        [
            grant("geekofio_auditor", "SELECT", "audit_entry.*"),
            grant("geekofio_auditor", "SELECT", "charter_in_force.*"),
            grant("geekofio_auditor", "SELECT", "model_close.*"),
            grant("geekofio_auditor", "SELECT", "pilot_end.*"),
            grant("geekofio_auditor", "SELECT", "steward_resume.*"),
            grant("geekofio_auditor", "SELECT", "steward_stop.*"),
            grant("geekofio_auditor", "USAGE", "schema geekofio"),
            grant("geekofio_gateway", "EXECUTE", "agent_retire_expired()"),
            grant("geekofio_gateway", "EXECUTE", "ledger_hold_return()"),
            grant("geekofio_gateway", "EXECUTE", "month_roll()"),
            grant("geekofio_gateway", "EXECUTE", "steward_stop_state()"),
            grant("geekofio_gateway", "INSERT", "action.caller"),
            grant("geekofio_gateway", "INSERT", "action.key"),
            grant("geekofio_gateway", "INSERT", "action.request_digest"),
            grant("geekofio_gateway", "INSERT", "action_allowed.action_id"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "action_allowed.audit_sequence"
            ),
            grant("geekofio_gateway", "INSERT", "action_end.action_id"),
            grant("geekofio_gateway", "INSERT", "action_end.audit_sequence"),
            grant("geekofio_gateway", "INSERT", "action_end.outcome"),
            grant("geekofio_gateway", "INSERT", "action_end.result"),
            grant("geekofio_gateway", "INSERT", "action_held.action_id"),
            grant("geekofio_gateway", "INSERT", "action_held.request_id"),
            grant("geekofio_gateway", "INSERT", "agent.expires_at"),
            grant("geekofio_gateway", "INSERT", "agent.kind_id"),
            grant("geekofio_gateway", "INSERT", "agent.parent_id"),
            grant("geekofio_gateway", "INSERT", "agent.uid"),
            grant("geekofio_gateway", "INSERT", "agent_activation.agent_id"),
            grant("geekofio_gateway", "INSERT", "agent_allowance.agent_id"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "agent_allowance.monthly_micros"
            ),
            grant("geekofio_gateway", "INSERT", "agent_kind.name"),
            grant("geekofio_gateway", "INSERT", "agent_kind_action.action"),
            grant("geekofio_gateway", "INSERT", "agent_kind_action.kind_id"),
            grant("geekofio_gateway", "INSERT", "agent_retirement.agent_id"),
            grant("geekofio_gateway", "INSERT", "approval_request.action"),
            grant("geekofio_gateway", "INSERT", "approval_request.chain"),
            grant("geekofio_gateway", "INSERT", "approval_request.context"),
            grant("geekofio_gateway", "INSERT", "approval_request.digest"),
            grant("geekofio_gateway", "INSERT", "approval_request.expires_at"),
            grant("geekofio_gateway", "INSERT", "approval_request.resource"),
            grant("geekofio_gateway", "INSERT", "approval_use.request_id"),
            grant("geekofio_gateway", "INSERT", "audit_entry.*"),
            grant("geekofio_gateway", "INSERT", "kept_text.body"),
            grant("geekofio_gateway", "INSERT", "ledger_transaction.action_id"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "ledger_transaction.amount_micros"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "ledger_transaction.excess_billed_micros"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "ledger_transaction.from_account_id"
            ),
            grant("geekofio_gateway", "INSERT", "ledger_transaction.kind"),
            grant("geekofio_gateway", "INSERT", "ledger_transaction.memo"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "ledger_transaction.reservation_id"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "ledger_transaction.to_account_id"
            ),
            grant("geekofio_gateway", "INSERT", "model_excess.billed_micros"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_excess.cache_read_tokens"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_excess.cache_write_1h_tokens"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_excess.cache_write_5m_tokens"
            ),
            grant("geekofio_gateway", "INSERT", "model_excess.input_tokens"),
            grant("geekofio_gateway", "INSERT", "model_excess.model"),
            grant("geekofio_gateway", "INSERT", "model_excess.output_tokens"),
            grant("geekofio_gateway", "INSERT", "model_excess.reservation_id"),
            grant("geekofio_gateway", "INSERT", "model_reservation.account_id"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_reservation.amount_micros"
            ),
            grant("geekofio_gateway", "INSERT", "model_reservation.token"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_settlement.amount_micros"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_settlement.cache_read_tokens"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_settlement.cache_write_1h_tokens"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_settlement.cache_write_5m_tokens"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_settlement.input_tokens"
            ),
            grant("geekofio_gateway", "INSERT", "model_settlement.model"),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_settlement.output_tokens"
            ),
            grant(
                "geekofio_gateway",
                "INSERT",
                "model_settlement.reservation_id"
            ),
            grant("geekofio_gateway", "SELECT", "action.*"),
            grant("geekofio_gateway", "SELECT", "action_allowed.*"),
            grant("geekofio_gateway", "SELECT", "action_end.*"),
            grant("geekofio_gateway", "SELECT", "action_held.*"),
            grant("geekofio_gateway", "SELECT", "agent.*"),
            grant("geekofio_gateway", "SELECT", "agent_activation.*"),
            grant("geekofio_gateway", "SELECT", "agent_allowance.*"),
            grant("geekofio_gateway", "SELECT", "agent_kind.*"),
            grant("geekofio_gateway", "SELECT", "agent_kind_action.*"),
            grant("geekofio_gateway", "SELECT", "agent_kind_approval.*"),
            grant("geekofio_gateway", "SELECT", "agent_kind_retirement.*"),
            grant("geekofio_gateway", "SELECT", "agent_retirement.*"),
            grant("geekofio_gateway", "SELECT", "approval_decision.*"),
            grant("geekofio_gateway", "SELECT", "approval_request.*"),
            grant("geekofio_gateway", "SELECT", "approval_use.*"),
            grant("geekofio_gateway", "SELECT", "audit_entry.*"),
            grant(
                "geekofio_gateway",
                "SELECT",
                "charter_in_force.charter_commit"
            ),
            grant(
                "geekofio_gateway",
                "SELECT",
                "charter_in_force.charter_version"
            ),
            grant("geekofio_gateway", "SELECT", "charter_in_force.id"),
            grant(
                "geekofio_gateway",
                "SELECT",
                "charter_in_force.policies_sha256"
            ),
            grant("geekofio_gateway", "SELECT", "charter_in_force.recorded_at"),
            grant("geekofio_gateway", "SELECT", "kept_text.*"),
            grant("geekofio_gateway", "SELECT", "ledger_account.*"),
            grant("geekofio_gateway", "SELECT", "ledger_transaction.*"),
            grant("geekofio_gateway", "SELECT", "model_excess.*"),
            grant("geekofio_gateway", "SELECT", "model_reservation.*"),
            grant("geekofio_gateway", "SELECT", "model_settlement.*"),
            grant("geekofio_gateway", "SELECT", "pilot_end.ended_at"),
            grant("geekofio_gateway", "SELECT", "pilot_end.insured"),
            grant(
                "geekofio_gateway",
                "SELECT",
                "pilot_end.legal_entity_exists"
            ),
            grant(
                "geekofio_gateway",
                "SELECT",
                "pilot_end.may_lawfully_employ"
            ),
            grant("geekofio_gateway", "SELECT", "pilot_end.results_published"),
            grant("geekofio_gateway", "SELECT", "spending_cap.*"),
            grant("geekofio_gateway", "SELECT", "spending_total.*"),
            grant("geekofio_gateway", "SELECT", "steward_check_in.*"),
            grant("geekofio_gateway", "SELECT", "steward_resume.*"),
            grant("geekofio_gateway", "SELECT", "steward_stop.*"),
            grant("geekofio_gateway", "USAGE", "schema geekofio"),
            grant("geekofio_role_holder", "INSERT", "kept_text.body"),
            grant("geekofio_role_holder", "INSERT", "steward_stop.fingerprint"),
            grant("geekofio_role_holder", "INSERT", "steward_stop.text_id"),
            grant("geekofio_role_holder", "SELECT", "kept_text.body"),
            grant("geekofio_role_holder", "SELECT", "kept_text.by_steward"),
            grant("geekofio_role_holder", "SELECT", "kept_text.id"),
            grant("geekofio_role_holder", "SELECT", "kept_text.key"),
            grant("geekofio_role_holder", "SELECT", "steward_resume.*"),
            grant("geekofio_role_holder", "SELECT", "steward_stop.*"),
            grant("geekofio_role_holder", "USAGE", "schema geekofio"),
            grant("geekofio_steward", "EXECUTE", "kept_text_delete()"),
            grant("geekofio_steward", "EXECUTE", "month_roll()"),
            grant("geekofio_steward", "EXECUTE", "steward_stop_state()"),
            grant("geekofio_steward", "INSERT", "action.caller"),
            grant("geekofio_steward", "INSERT", "action.key"),
            grant("geekofio_steward", "INSERT", "action.request_digest"),
            grant("geekofio_steward", "INSERT", "agent.expires_at"),
            grant("geekofio_steward", "INSERT", "agent.kind_id"),
            grant("geekofio_steward", "INSERT", "agent.orchestrator"),
            grant("geekofio_steward", "INSERT", "agent.uid"),
            grant("geekofio_steward", "INSERT", "agent_allowance.agent_id"),
            grant(
                "geekofio_steward",
                "INSERT",
                "agent_allowance.monthly_micros"
            ),
            grant("geekofio_steward", "INSERT", "agent_kind.name"),
            grant("geekofio_steward", "INSERT", "agent_kind_action.action"),
            grant("geekofio_steward", "INSERT", "agent_kind_action.kind_id"),
            grant("geekofio_steward", "INSERT", "agent_kind_approval.kind_id"),
            grant(
                "geekofio_steward",
                "INSERT",
                "agent_kind_retirement.kind_id"
            ),
            grant("geekofio_steward", "INSERT", "agent_retirement.agent_id"),
            grant("geekofio_steward", "INSERT", "approval_decision.approved"),
            grant("geekofio_steward", "INSERT", "approval_decision.digest"),
            grant("geekofio_steward", "INSERT", "approval_decision.request_id"),
            grant(
                "geekofio_steward",
                "INSERT",
                "charter_in_force.charter_commit"
            ),
            grant(
                "geekofio_steward",
                "INSERT",
                "charter_in_force.charter_version"
            ),
            grant(
                "geekofio_steward",
                "INSERT",
                "charter_in_force.policies_sha256"
            ),
            grant("geekofio_steward", "INSERT", "kept_text.body"),
            grant("geekofio_steward", "INSERT", "ledger_transaction.action_id"),
            grant(
                "geekofio_steward",
                "INSERT",
                "ledger_transaction.amount_micros"
            ),
            grant(
                "geekofio_steward",
                "INSERT",
                "ledger_transaction.from_account_id"
            ),
            grant("geekofio_steward", "INSERT", "ledger_transaction.kind"),
            grant("geekofio_steward", "INSERT", "ledger_transaction.memo"),
            grant(
                "geekofio_steward",
                "INSERT",
                "ledger_transaction.to_account_id"
            ),
            grant("geekofio_steward", "INSERT", "model_close.reason"),
            grant("geekofio_steward", "INSERT", "model_close.reservation_id"),
            grant("geekofio_steward", "INSERT", "pilot_end.insured"),
            grant(
                "geekofio_steward",
                "INSERT",
                "pilot_end.legal_entity_exists"
            ),
            grant(
                "geekofio_steward",
                "INSERT",
                "pilot_end.may_lawfully_employ"
            ),
            grant("geekofio_steward", "INSERT", "pilot_end.results_published"),
            grant("geekofio_steward", "INSERT", "spending_cap.micros"),
            grant("geekofio_steward", "INSERT", "steward_check_in.expires_at"),
            grant("geekofio_steward", "INSERT", "steward_resume.fingerprint"),
            grant("geekofio_steward", "INSERT", "steward_resume.stop_id"),
            grant(
                "geekofio_steward",
                "INSERT",
                "steward_resume.stops_reviewed"
            ),
            grant("geekofio_steward", "INSERT", "steward_resume.text_id"),
            grant("geekofio_steward", "INSERT", "steward_stop.fingerprint"),
            grant("geekofio_steward", "INSERT", "steward_stop.text_id"),
            grant("geekofio_steward", "SELECT", "action.*"),
            grant("geekofio_steward", "SELECT", "action_allowed.*"),
            grant("geekofio_steward", "SELECT", "action_end.*"),
            grant("geekofio_steward", "SELECT", "action_held.*"),
            grant("geekofio_steward", "SELECT", "agent.*"),
            grant("geekofio_steward", "SELECT", "agent_activation.*"),
            grant("geekofio_steward", "SELECT", "agent_allowance.*"),
            grant("geekofio_steward", "SELECT", "agent_kind.*"),
            grant("geekofio_steward", "SELECT", "agent_kind_action.*"),
            grant("geekofio_steward", "SELECT", "agent_kind_approval.*"),
            grant("geekofio_steward", "SELECT", "agent_kind_retirement.*"),
            grant("geekofio_steward", "SELECT", "agent_retirement.*"),
            grant("geekofio_steward", "SELECT", "approval_decision.*"),
            grant("geekofio_steward", "SELECT", "approval_request.*"),
            grant("geekofio_steward", "SELECT", "approval_use.*"),
            grant("geekofio_steward", "SELECT", "audit_entry.*"),
            grant("geekofio_steward", "SELECT", "charter_in_force.*"),
            grant("geekofio_steward", "SELECT", "kept_text.*"),
            grant("geekofio_steward", "SELECT", "ledger_account.*"),
            grant("geekofio_steward", "SELECT", "ledger_transaction.*"),
            grant("geekofio_steward", "SELECT", "model_close.*"),
            grant("geekofio_steward", "SELECT", "model_excess.*"),
            grant("geekofio_steward", "SELECT", "model_reservation.*"),
            grant("geekofio_steward", "SELECT", "model_settlement.*"),
            grant("geekofio_steward", "SELECT", "pilot_end.*"),
            grant("geekofio_steward", "SELECT", "spending_cap.*"),
            grant("geekofio_steward", "SELECT", "spending_total.*"),
            grant("geekofio_steward", "SELECT", "steward_check_in.*"),
            grant("geekofio_steward", "SELECT", "steward_resume.*"),
            grant("geekofio_steward", "SELECT", "steward_stop.*"),
            grant("geekofio_steward", "USAGE", "schema geekofio"),
        ]
    );

    for role in [AS_GATEWAY, "set role pg_monitor"] {
        let session = session(&pool, role).await;
        for sql in [
            "insert into geekofio.steward_check_in (expires_at) values (now() + interval '1 day')",
            "update geekofio.steward_check_in set expires_at = now() + interval '1 day'",
            "delete from geekofio.steward_check_in",
            "truncate geekofio.steward_check_in",
            "select setval('geekofio.steward_check_in_id_seq', 1)",
        ] {
            assert_denied(&session, sql).await;
        }
    }
}

#[sqlx::test(migrations = false)]
async fn the_roles_cannot_log_in_and_hold_nothing_else(pool: PgPool) {
    migrate(&pool).await;

    let roles: Vec<(String, bool)> = sqlx::query_as(
        "select rolname::text,
                rolcanlogin or rolsuper or rolcreaterole or rolcreatedb or rolreplication
                or rolbypassrls
                or exists (select from pg_auth_members where member = pg_roles.oid)
           from pg_roles where rolname in ('geekofio_auditor', 'geekofio_gateway', 'geekofio_steward')
          order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    assert_eq!(
        roles,
        [
            ("geekofio_auditor".to_owned(), false),
            ("geekofio_gateway".to_owned(), false),
            ("geekofio_steward".to_owned(), false),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn the_roles_cannot_create_drop_or_replace_anything_in_the_schema(pool: PgPool) {
    migrate(&pool).await;

    for role in [AS_AUDITOR, AS_GATEWAY, AS_STEWARD] {
        let session = session(&pool, role).await;
        for sql in [
            "create table geekofio.other (id int)",
            "create view geekofio.other as select 1",
            "create function geekofio.other() returns int language sql as 'select 1'",
            "alter table geekofio.steward_check_in rename to other",
            "drop table geekofio.steward_check_in",
            "drop sequence geekofio.steward_check_in_id_seq cascade",
            "drop schema geekofio cascade",
            "alter schema geekofio rename to other",
        ] {
            assert_denied(&session, sql).await;
        }
    }
}

#[sqlx::test(migrations = false)]
async fn the_roles_reach_the_lease_without_the_public_schema(pool: PgPool) {
    run(&pool, "revoke all on schema public from public").await;
    migrate(&pool).await;

    check_in(&session(&pool, AS_STEWARD).await, DAY).await;
    let reading = lease::read(&session(&pool, AS_GATEWAY).await).await;

    assert!(reading.error.is_none(), "{:?}", reading.error);
    assert_eq!(decide(&reading), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn the_auditor_reads_the_log_the_stops_the_closes_the_pilots_end_and_no_more(pool: PgPool) {
    migrate(&pool).await;
    append(&pool).await;
    let auditor = session(&pool, AS_AUDITOR).await;

    let head = audit::head(&auditor).await.unwrap();
    assert_eq!(head.count, 1);
    for sql in [
        "insert into geekofio.audit_entry default values",
        "update geekofio.audit_entry set action = 'other'",
        "delete from geekofio.audit_entry",
        "truncate geekofio.audit_entry",
    ] {
        assert_denied(&auditor, sql).await;
    }

    for sql in [
        "insert into geekofio.steward_stop default values",
        "delete from geekofio.steward_stop",
        "insert into geekofio.steward_resume default values",
        "delete from geekofio.steward_resume",
        "insert into geekofio.model_close default values",
        "delete from geekofio.model_close",
        "insert into geekofio.pilot_end default values",
        "delete from geekofio.pilot_end",
        "insert into geekofio.charter_in_force default values",
        "delete from geekofio.charter_in_force",
    ] {
        assert_denied(&auditor, sql).await;
    }
    for table in [
        "steward_stop",
        "steward_resume",
        "model_close",
        "pilot_end",
        "charter_in_force",
    ] {
        let sql = format!("select * from geekofio.{table}");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(&auditor)
            .await
            .unwrap();
    }

    // Every other table, view and sequence, whichever part made it.
    let others: Vec<(String, bool)> = sqlx::query_as(
        "select oid::regclass::text, relkind = 'S' from pg_class
          where relnamespace = 'geekofio'::regnamespace
            and relkind in ('r', 'p', 'v', 'm', 'f', 'S')
            and relname not in
                ('audit_entry', 'charter_in_force', 'model_close', 'pilot_end', 'steward_stop',
                 'steward_resume')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    // The lease, approvals, ledger and registry are all there to be tried.
    for table in [
        "steward_check_in",
        "steward_gate",
        "steward_stop_id_seq",
        "approval_request",
        "approval_decision",
        "approval_use",
        "ledger_account",
        "ledger_transaction",
        "agent",
        "agent_activation",
        "agent_retirement",
        "model_reservation",
        "model_settlement",
        "model_excess",
        "action",
        "action_id_seq",
        "action_held",
        "action_allowed",
        "action_end",
        "charter_in_force_gate",
        "charter_in_force_id_seq",
        "kept_text",
        "kept_text_id_seq",
    ] {
        let table = format!("geekofio.{table}");
        assert!(others.iter().any(|(name, _)| *name == table), "{table}");
    }
    for (name, sequence) in others {
        let statements: &[&str] = if sequence {
            &["select * from ", "select pg_catalog.nextval('"]
        } else {
            &[
                "select * from ",
                "delete from ",
                "truncate ",
                "insert into ",
            ]
        };
        for statement in statements {
            let tail = match *statement {
                "select pg_catalog.nextval('" => "')",
                "insert into " => " default values",
                _ => "",
            };
            let sql = format!("{statement}{name}{tail}");
            let error = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .execute(&auditor)
                .await
                .expect_err(&sql);
            assert_eq!(
                code(&error).as_deref(),
                Some(PERMISSION_DENIED),
                "{sql}: {error}"
            );
        }
        // Updates name a column, so ask the catalog.
        let update: bool = sqlx::query_scalar(if sequence {
            "select has_sequence_privilege('geekofio_auditor', $1, 'update')"
        } else {
            "select has_any_column_privilege('geekofio_auditor', $1, 'update')"
        })
        .bind(&name)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!update, "{name}");
    }

    let callable: i64 = sqlx::query_scalar(
        "select count(*) from pg_proc
          where pronamespace = 'geekofio'::regnamespace
            and has_function_privilege('geekofio_auditor', oid, 'execute')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(callable, 0);
}

#[sqlx::test(migrations = false)]
async fn the_role_holders_role_cannot_log_in_and_changes_nothing_in_the_schema(pool: PgPool) {
    migrate(&pool).await;

    let more: bool = sqlx::query_scalar(
        "select rolcanlogin or rolsuper or rolcreaterole or rolcreatedb or rolreplication
             or rolbypassrls
             or exists (select from pg_auth_members where member = pg_roles.oid)
           from pg_roles where rolname = 'geekofio_role_holder'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!more);

    let holder = session(&pool, "set role geekofio_role_holder").await;
    for sql in [
        "create table geekofio.other (id int)",
        "create function geekofio.other() returns int language sql as 'select 1'",
        "drop table geekofio.steward_stop",
        "alter table geekofio.steward_stop disable trigger all",
    ] {
        assert_denied(&holder, sql).await;
    }
}
