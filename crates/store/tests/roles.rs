//! What the gateway's and the steward's roles can do with the lease.

mod common;

use common::{DAY, check_in, decide, migrate, run, session};
use geekofio_gateway::Decision;
use geekofio_store::lease;
use sqlx::PgPool;

const AS_GATEWAY: &str = "set role geekofio_gateway";
const AS_STEWARD: &str = "set role geekofio_steward";
const PERMISSION_DENIED: &str = "42501";

async fn assert_denied(pool: &PgPool, sql: &'static str) {
    let error = sqlx::query(sql).execute(pool).await.expect_err(sql);
    let code = error.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some(PERMISSION_DENIED), "{sql}: {error}");
}

#[sqlx::test(migrations = false)]
async fn the_gateway_can_only_read(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let gateway = session(&pool, AS_GATEWAY).await;

    assert_eq!(decide(&lease::read(&gateway).await), Decision::Allow);
    for sql in [
        "insert into steward_check_in (expires_at) values (now() + interval '1 day')",
        "update steward_check_in set expires_at = now() + interval '1 day'",
        "delete from steward_check_in",
        "truncate steward_check_in",
    ] {
        assert_denied(&gateway, sql).await;
    }
    assert!(lease::check_in(&gateway, DAY).await.is_err());
}

#[sqlx::test(migrations = false)]
async fn the_steward_can_only_read_and_add_an_expiry(pool: PgPool) {
    migrate(&pool).await;
    let steward = session(&pool, AS_STEWARD).await;

    check_in(&steward, DAY).await;
    assert_eq!(decide(&lease::read(&steward).await), Decision::Allow);
    for sql in [
        "insert into steward_check_in (checked_in_at, expires_at)
         values (now() + interval '1 year', now() + interval '2 years')",
        "update steward_check_in set expires_at = now() + interval '1 day'",
        "delete from steward_check_in",
        "truncate steward_check_in",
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
    assert!(reading.error.is_some());
    assert_eq!(decide(&reading), common::LAPSED);
}

#[sqlx::test(migrations = false)]
async fn the_grants_are_exactly_these(pool: PgPool) {
    // A database that hands every new table to everyone.
    run(
        &pool,
        "alter default privileges grant all on tables to public",
    )
    .await;
    migrate(&pool).await;

    let grants: Vec<(String, String, String)> = sqlx::query_as(
        "with acls as (
            select '*' as columns, (aclexplode(relacl)).*, relowner
              from pg_class where oid = 'public.steward_check_in'::regclass
            union all
            select attname, (aclexplode(attacl)).*, relowner
              from pg_attribute join pg_class on pg_class.oid = attrelid
             where attrelid = 'public.steward_check_in'::regclass
         )
         select coalesce(rolname, 'public')::text, privilege_type, columns::text
           from acls left join pg_roles on pg_roles.oid = grantee
          where grantee <> relowner
          order by 1, 2, 3",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    let grant = |role: &str, privilege: &str, columns: &str| {
        (role.to_owned(), privilege.to_owned(), columns.to_owned())
    };
    assert_eq!(
        grants,
        [
            grant("geekofio_gateway", "SELECT", "*"),
            grant("geekofio_steward", "INSERT", "expires_at"),
            grant("geekofio_steward", "SELECT", "*"),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn the_roles_cannot_log_in_and_hold_nothing_else(pool: PgPool) {
    migrate(&pool).await;

    let roles: Vec<(String, bool)> = sqlx::query_as(
        "select rolname::text,
                rolcanlogin or rolsuper or rolcreaterole or rolcreatedb or rolbypassrls
                or exists (select from pg_auth_members where member = pg_roles.oid)
           from pg_roles where rolname like 'geekofio\\_%' order by 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    assert_eq!(
        roles,
        [
            ("geekofio_gateway".to_owned(), false),
            ("geekofio_steward".to_owned(), false),
        ]
    );
}
