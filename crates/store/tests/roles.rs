//! What the gateway's and the steward's roles can do with the lease.

mod common;

use common::{DAY, check_in, code, decide, migrate, reading_code, run, session};
use geekofio_gateway::Decision;
use geekofio_store::StoreError;
use geekofio_store::lease;
use sqlx::PgPool;
use sqlx::migrate::MigrateError;

const AS_GATEWAY: &str = "set role geekofio_gateway";
const AS_STEWARD: &str = "set role geekofio_steward";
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
         alter default privileges grant all on schemas to public, geekofio_gateway, pg_monitor;
         alter default privileges grant all on tables to public, geekofio_gateway, pg_monitor;
         alter default privileges grant all on sequences to public, geekofio_gateway, pg_monitor",
    )
    .await;
    migrate(&pool).await;

    let grants: Vec<(String, String, String)> = sqlx::query_as(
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
         )
         select coalesce(rolname, 'public')::text, privilege_type, target::text
           from acls left join pg_roles on pg_roles.oid = grantee
          where grantee <> owner
          order by 1, 2, 3",
    )
    .fetch_all(&pool)
    .await
    .unwrap();

    let grant = |role: &str, privilege: &str, target: &str| {
        (role.to_owned(), privilege.to_owned(), target.to_owned())
    };
    assert_eq!(
        grants,
        [
            grant("geekofio_gateway", "SELECT", "steward_check_in.*"),
            grant("geekofio_gateway", "USAGE", "schema geekofio"),
            grant("geekofio_steward", "INSERT", "steward_check_in.expires_at"),
            grant("geekofio_steward", "SELECT", "steward_check_in.*"),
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

/// Runs the migration again over roles changed by `change`, and rolls all of it back.
async fn migrate_over(pool: &PgPool, change: &str) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    for sql in [
        "drop schema geekofio cascade",
        change,
        include_str!("../migrations/0001_lease.sql"),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *transaction)
            .await?;
    }
    transaction.rollback().await
}

// Roles are shared by every database on the cluster. Each change stays inside a transaction
// that never commits, so no other test sees it, and one test makes them one at a time.
#[sqlx::test(migrations = false)]
async fn an_adopted_role_that_can_do_more_stops_the_migration(pool: PgPool) {
    migrate(&pool).await;
    migrate_over(&pool, "select 1").await.unwrap();

    let database = pool.connect_options().get_database().unwrap().to_owned();
    let mut changes = Vec::new();
    for role in ["geekofio_gateway", "geekofio_steward"] {
        for attribute in [
            "superuser",
            "createrole",
            "createdb",
            "replication",
            "bypassrls",
            "login",
        ] {
            changes.push((
                format!("alter role {role} {attribute}"),
                format!("role {role} has attributes it must not have"),
            ));
        }
    }
    for change in [
        "grant pg_write_all_data to geekofio_gateway".to_owned(),
        "grant geekofio_steward to geekofio_gateway".to_owned(),
        "create role passed_through; grant pg_write_all_data to passed_through;
         grant passed_through to geekofio_gateway"
            .to_owned(),
        // Owning the database makes a role a member of `pg_database_owner`.
        format!("alter database \"{database}\" owner to geekofio_gateway"),
    ] {
        changes.push((
            change,
            "role geekofio_gateway is a member of another role".to_owned(),
        ));
    }

    changes.push((
        format!(
            "grant create on database \"{database}\" to geekofio_gateway;
             set local role geekofio_gateway"
        ),
        "role geekofio_gateway must not own the lease".to_owned(),
    ));

    for (change, refusal) in changes {
        let error = migrate_over(&pool, &change).await.expect_err(&change);
        let message = error.as_database_error().map(|e| e.message());
        assert_eq!(message, Some(refusal.as_str()), "{change}: {error}");
    }
}

#[sqlx::test(migrations = false)]
async fn the_roles_cannot_create_drop_or_replace_anything_in_the_schema(pool: PgPool) {
    migrate(&pool).await;

    for role in [AS_GATEWAY, AS_STEWARD] {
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
async fn a_schema_that_already_exists_stops_the_migration(pool: PgPool) {
    run(&pool, "create schema geekofio").await;

    let error = geekofio_store::migrate(&pool).await.unwrap_err();

    let StoreError::Migrate(MigrateError::ExecuteMigration(cause, 1)) = &error else {
        panic!("{error}");
    };
    // duplicate_schema
    assert_eq!(code(cause).as_deref(), Some("42P06"), "{cause}");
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
