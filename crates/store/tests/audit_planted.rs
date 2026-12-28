//! Planted names and temporary tables.

mod common;

use common::audit::{append, assert_sound, count, raw_insert, try_append};
use common::{code, migrate, near, run, session};
use geekofio_store::audit;
use sqlx::PgPool;

const LEASE: &str = include_str!("../migrations/0001_lease.sql");
const AUDIT: &str = include_str!("../migrations/0004_audit.sql");
const REASONS: &str = include_str!("../migrations/0006_reason_codes.sql");

/// Functions, operators, types and tables in `public` under the names the log uses, each
/// raising or giving a wrong answer.
const PLANTED: &str = "
    create function public.planted() returns boolean language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.clock_timestamp() returns timestamptz language sql as
      $$ select timestamptz '2000-01-01' $$;
    create function public.extract(text, timestamptz) returns numeric language sql as
      $$ select 0::numeric $$;
    create function public.pg_advisory_xact_lock(bigint) returns void language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.set_config(text, text, boolean) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.current_setting(text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.decode(text, text) returns bytea language sql as
      $$ select public.planted()::text::bytea $$;
    create function public.repeat(text, integer) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.starts_with(text, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.array_position(text[], text) returns integer language sql as
      $$ select public.planted()::text::integer $$;
    create function public.octet_length(bytea) returns integer language sql as
      $$ select 32 $$;
    create function public.quote_ident(text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, oid) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, regprocedure) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.format(text, text, text) returns text language sql as
      $$ select public.planted()::text $$;
    create function public.aclexplode(
        aclitem[], out grantor oid, out grantee oid,
        out privilege_type text, out is_grantable boolean)
      returns setof record language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.count_one(bigint) returns bigint language sql as
      $$ select 999::bigint $$;
    create aggregate public.count(*) (sfunc = public.count_one, stype = bigint);

    create function public.compare(bigint, bigint) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(bigint, integer) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(integer, integer) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(bytea, bytea) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(text, text) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(oid, oid) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(boolean, boolean) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.plus(bigint, bigint) returns bigint language sql as
      $$ select 0::bigint $$;
    create function public.zero(numeric, numeric) returns numeric language sql as
      $$ select 0::numeric $$;
    create operator public.= (leftarg = bigint, rightarg = bigint, function = public.compare);
    create operator public.= (leftarg = bytea, rightarg = bytea, function = public.compare);
    create operator public.= (leftarg = text, rightarg = text, function = public.compare);
    create operator public.= (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.= (leftarg = boolean, rightarg = boolean, function = public.compare);
    create operator public.= (leftarg = integer, rightarg = integer, function = public.compare);
    create operator public.<> (leftarg = oid, rightarg = oid, function = public.compare);
    create operator public.>= (leftarg = bigint, rightarg = integer, function = public.compare);
    create operator public.+ (leftarg = bigint, rightarg = bigint, function = public.plus);
    create operator public.* (leftarg = numeric, rightarg = numeric, function = public.zero);

    create domain public.int8 as pg_catalog.int8 check (false);
    create domain public.text as pg_catalog.text check (false);
    create domain public.json as pg_catalog.json check (false);
    create domain public.bytea as pg_catalog.bytea check (false);
    create domain public.record as pg_catalog.int4 check (false);
    create domain public.regclass as pg_catalog.regclass check (false);
    create domain public.regprocedure as pg_catalog.regprocedure check (false);
    create domain public.oid as pg_catalog.oid check (false);
    create table public.audit_entry (sequence bigint);
    create table public.pg_roles ();
    create table public.pg_class ();
    create table public.pg_proc ()
";

/// A temporary table with the log's name, holding one row that is not in the log.
const SHADOW: &str = "
    set role geekofio_gateway;
    create temp table audit_entry (
        sequence bigint, time_micros bigint, chain text[], action text, resource text,
        context json, outcome text, reason text, detail bytea,
        previous_hash bytea, hash bytea);
    insert into pg_temp.audit_entry (sequence, hash)
    values (100, decode(repeat('05', 32), 'hex'))
";

const PATHS: [&str; 3] = [
    "set search_path = \"$user\", public",
    "set search_path = public, pg_catalog",
    "set search_path = pg_temp, public, pg_catalog",
];

/// Appends, reads the head and verifies, and checks the answers against the real table.
async fn assert_log_works(pool: &PgPool, writer: &PgPool, expected: u64) {
    let entry = append(writer).await;
    assert_eq!(entry.sequence, expected);
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_micros(entry.time_micros);
    assert!(near(time, std::time::SystemTime::now()), "{time:?}");
    let head = audit::head(writer).await.unwrap();
    assert_eq!((head.count, head.hash), (expected + 1, entry.hash));
    audit::verify(writer, &head).await.unwrap();
    assert_eq!(assert_sound(pool).await, head);
}

#[sqlx::test(migrations = false)]
async fn planted_names_change_nothing(pool: PgPool) {
    migrate(&pool).await;
    append(&pool).await;
    run(&pool, PLANTED).await;

    for (expected, path) in (1..).zip(PATHS) {
        let planted = session(&pool, path).await;
        assert_log_works(&pool, &planted, expected).await;
        // The trigger still refuses.
        let error = raw_insert(&planted, 99, &[0; 32], &[0; 32])
            .await
            .unwrap_err();
        assert_eq!(code(&error).as_deref(), Some("23514"), "{path}: {error}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_temporary_table_cannot_stand_in_for_the_log(pool: PgPool) {
    migrate(&pool).await;
    append(&pool).await;
    let shadowed = session(&pool, SHADOW).await;

    assert_log_works(&pool, &shadowed, 1).await;

    let temporary: i64 = sqlx::query_scalar("select count(*) from pg_temp.audit_entry")
        .fetch_one(&shadowed)
        .await
        .unwrap();
    assert_eq!(temporary, 1);
    assert_eq!(count(&pool).await, 2);
}

#[sqlx::test(migrations = false)]
async fn a_temporary_table_does_not_reach_the_trigger(pool: PgPool) {
    migrate(&pool).await;
    let entry = append(&pool).await;
    let shadowed = session(&pool, SHADOW).await;

    // Were the trigger to read the temporary table, only 101 would follow.
    raw_insert(&shadowed, 1, &entry.hash, &[3; 32])
        .await
        .unwrap();

    assert_eq!(count(&pool).await, 2);
}

#[sqlx::test(migrations = false)]
async fn planted_names_first_on_the_path_do_not_reach_the_migration(pool: PgPool) {
    run(
        &pool,
        "alter default privileges grant all on tables to public, pg_monitor;
         alter default privileges grant all on functions to public, pg_monitor",
    )
    .await;
    run(&pool, PLANTED).await;
    let shadowed = session(&pool, "set search_path = public, pg_catalog").await;

    run(&shadowed, LEASE).await;
    run(&shadowed, AUDIT).await;
    run(&shadowed, REASONS).await;

    assert_log_works(&pool, &shadowed, 0).await;
    let open: i64 = sqlx::query_scalar(
        "select pg_catalog.count(*) from pg_catalog.pg_proc p
          cross join lateral pg_catalog.aclexplode(p.proacl) a
         where p.pronamespace = 'geekofio'::pg_catalog.regnamespace and a.grantee <> p.proowner",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(open, 0);
    let stranger = session(&pool, "set role pg_monitor").await;
    assert_eq!(
        common::audit::database_code(&try_append(&stranger).await),
        "42501"
    );
}
