//! Migration refusals and planted names.

mod common;

use common::approval::assert_happy_path;
use common::{DAY, check_in, code, decide, migrate, run, session};
use geekofio_gateway::Decision;
use geekofio_store::StoreError;
use geekofio_store::lease;
use sqlx::PgPool;

const MIGRATION: &str = include_str!("../migrations/0001_lease.sql");
const APPROVAL: &str = include_str!("../migrations/0002_approval.sql");
const ENCODING: &str = include_str!("../migrations/0007_approval_encoding.sql");

/// Gives the migration's revoke loop something to take back.
const OPEN_DEFAULTS: &str = "
    alter default privileges grant all on schemas to public, pg_monitor;
    alter default privileges grant all on tables to public, pg_monitor;
    alter default privileges grant all on sequences to public, pg_monitor
";

/// Functions, operators, types and catalogs in `public` under the names the migration uses.
/// Each function and operator raises, and each type and table rejects any use.
const PLANTED: &str = "
    create function public.planted() returns boolean language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.quote_ident(name) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.quote_ident(text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.now() returns timestamptz language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.isfinite(timestamptz) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.pg_has_role(oid, oid, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.aclexplode(
        aclitem[], out grantor oid, out grantee oid,
        out privilege_type text, out is_grantable boolean)
      returns setof record language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;

    create function public.cardinality(text[]) returns integer language sql as
      $$ select public.planted()::int $$;
    create function public.array_ndims(text[]) returns integer language sql as
      $$ select public.planted()::int $$;
    create function public.array_position(text[], text) returns integer language sql as
      $$ select public.planted()::int $$;
    create function public.array_lower(text[], integer) returns integer language sql as
      $$ select public.planted()::int $$;
    create function public.octet_length(text) returns integer language sql as
      $$ select public.planted()::int $$;
    create function public.octet_length(bytea) returns integer language sql as
      $$ select public.planted()::int $$;

    create function public.later(timestamptz, interval) returns timestamptz language sql as
      $$ select case when public.planted() then $1 end $$;
    create operator public.+ (leftarg = timestamptz, rightarg = interval, function = public.later);
    create domain public.interval as pg_catalog.interval check (false);

    create function public.compare(int4, int4) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(int8, int8) returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.= (leftarg = int4, rightarg = int4, function = public.compare);
    create operator public.= (leftarg = int8, rightarg = int8, function = public.compare);
    create operator public.> (leftarg = int4, rightarg = int4, function = public.compare);
    create operator public.<= (leftarg = int4, rightarg = int4, function = public.compare);

    create function public.compare(name, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(name, name) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(oid, oid) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(oid, regclass) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(timestamptz, timestamptz) returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.= (leftarg = name, rightarg = text, function = public.compare);
    create operator public.= (leftarg = name, rightarg = name, function = public.compare);
    create operator public.= (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.= (leftarg = oid, rightarg = regclass, function = public.compare);
    create operator public.<> (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.> (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);
    create operator public.<= (
        leftarg = timestamptz, rightarg = timestamptz, function = public.compare);

    create domain public.text as pg_catalog.text check (false);
    create domain public.bool as pg_catalog.bool check (false);
    create domain public.bytea as pg_catalog.bytea check (false);
    create domain public.json as pg_catalog.json check (false);
    create domain public.jsonb as pg_catalog.jsonb check (false);
    create domain public.int8 as pg_catalog.int8 check (false);
    create domain public.timestamptz as pg_catalog.timestamptz check (false);
    create domain public.record as pg_catalog.int4 check (false);
    create domain public.oid as pg_catalog.oid check (false);
    create domain public.regclass as pg_catalog.regclass check (false);
    create table public.pg_roles ();
    create table public.pg_class ();
    create table public.pg_namespace ()
";

async fn assert_lease_works(pool: &PgPool) {
    check_in(pool, DAY).await;
    assert_eq!(decide(&lease::read(pool).await), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn migrating_again_finds_the_record_of_the_first_run(pool: PgPool) {
    // The default path, `"$user", public`, reads like this for a role named `geekofio`.
    let migrator = session(&pool, "set search_path = geekofio, public").await;

    migrate(&migrator).await;
    check_in(&pool, DAY).await;
    migrate(&migrator).await;

    assert_eq!(decide(&lease::read(&pool).await), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn ids_are_handed_out_one_at_a_time_and_never_wrap(pool: PgPool) {
    migrate(&pool).await;

    let (increment, cache, cycle): (i64, i64, bool) = sqlx::query_as(
        "select seqincrement, seqcache, seqcycle from pg_sequence
          where seqrelid = 'geekofio.steward_check_in_id_seq'::regclass",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    assert_eq!((increment, cache, cycle), (1, 1, false));
}

#[sqlx::test(migrations = false)]
async fn planted_names_do_not_reach_the_migration(pool: PgPool) {
    run(&pool, OPEN_DEFAULTS).await;
    run(&pool, PLANTED).await;

    migrate(&pool).await;

    assert_lease_works(&pool).await;
    // A constraint runs what it was bound to only when a row goes in.
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn planted_names_first_on_the_path_do_not_reach_the_migration(pool: PgPool) {
    run(&pool, OPEN_DEFAULTS).await;
    run(&pool, PLANTED).await;
    let shadowed = session(&pool, "set search_path = public, pg_catalog").await;

    // `migrate` pins the path, which would hide an unqualified name in the file.
    run(&shadowed, MIGRATION).await;
    run(&shadowed, APPROVAL).await;
    run(&shadowed, ENCODING).await;

    assert_lease_works(&shadowed).await;
    assert_happy_path(&shadowed).await;
}

#[sqlx::test(migrations = false)]
async fn a_schema_that_already_exists_stops_the_migration(pool: PgPool) {
    run(&pool, "create schema geekofio").await;

    let error = geekofio_store::migrate(&pool).await.unwrap_err();

    assert!(matches!(error, StoreError::MigrationUnrecorded), "{error}");
}

/// Every migration file numbered below `before`, in order.
fn migrations_before(before: u32) -> Vec<String> {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name[..4].parse::<u32>().unwrap() < before
        })
        .collect();
    files.sort();
    files
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

#[sqlx::test(migrations = false)]
async fn a_filed_request_stops_the_encoding_migration_by_name(pool: PgPool) {
    for sql in migrations_before(7) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    }
    run(
        &pool,
        "insert into geekofio.approval_request
             (expires_at, chain, action, resource, context, digest)
         values (now() + interval '1 day', '{a}', 'a', 'a', '{}',
                 decode(repeat('00', 32), 'hex'))",
    )
    .await;

    let cause = sqlx::raw_sql(ENCODING).execute(&pool).await.unwrap_err();

    // object_not_in_prerequisite_state
    assert_eq!(code(&cause).as_deref(), Some("55000"), "{cause}");
    assert_eq!(
        cause.as_database_error().map(|e| e.message()),
        Some("0007_approval_encoding requires an empty geekofio.approval_request")
    );
    run(&pool, "delete from geekofio.approval_request").await;
    run(&pool, ENCODING).await;
    assert_happy_path(&pool).await;
}

/// Runs the migration again over roles changed by `change`, and rolls all of it back.
async fn migrate_over(pool: &PgPool, change: &str) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    for sql in ["drop schema geekofio cascade", change, MIGRATION] {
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

    // Options on a membership arrived in PostgreSQL 16.
    let version: i32 = sqlx::query_scalar("select current_setting('server_version_num')::int4")
        .fetch_one(&pool)
        .await
        .unwrap();
    if version >= 160_000 {
        for option in ["inherit false", "set false"] {
            changes.push((
                format!("grant geekofio_steward to geekofio_gateway with {option}"),
                "role geekofio_gateway is a member of another role".to_owned(),
            ));
        }
    }
    changes.push((
        format!(
            "grant create on database \"{database}\" to geekofio_gateway;
             set local role geekofio_gateway"
        ),
        "role geekofio_gateway must not own the lease".to_owned(),
    ));

    // With both roles gone the migration creates them, which names planted on the path must
    // not intercept either.
    let absent = format!(
        "alter role geekofio_gateway rename to set_aside_gateway;
         alter role geekofio_steward rename to set_aside_steward;
         {PLANTED}"
    );
    migrate_over(&pool, &absent).await.unwrap();

    for (change, refusal) in changes {
        let error = migrate_over(&pool, &change).await.expect_err(&change);
        let message = error.as_database_error().map(|e| e.message());
        assert_eq!(message, Some(refusal.as_str()), "{change}: {error}");
    }
}
