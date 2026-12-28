//! The migrator's own statements, and the record it keeps of what it has applied.

mod common;

use std::time::Duration;

use common::{DAY, check_in, code, decide, migrate, run, session};
use geekofio_gateway::Decision;
use geekofio_store::StoreError;
use geekofio_store::lease;
use sqlx::migrate::MigrateError;
use sqlx::{AssertSqlSafe, PgPool};

/// Everything sqlx leaves unqualified, under its own name in `public`, and temporary types
/// for the columns of its table.
const PLANTED: &str = "
    create function public.planted() returns boolean language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.now() returns timestamptz language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.current_database() returns name language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.pg_advisory_lock(bigint) returns void language plpgsql as
      $$ begin raise exception 'a planted name was used'; end $$;
    create function public.pg_advisory_unlock(bigint) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(boolean, boolean) returns boolean language sql as
      $$ select public.planted() $$;
    create function public.compare(bigint, bigint) returns boolean language sql as
      $$ select public.planted() $$;
    create operator public.= (leftarg = boolean, rightarg = boolean, function = public.compare);
    create operator public.= (leftarg = bigint, rightarg = bigint, function = public.compare)
";

const SHADOWED: &str = "
    set search_path = public, pg_catalog;
    create domain pg_temp.timestamptz as pg_catalog.timestamptz check (false);
    create domain pg_temp.bytea as pg_catalog.bytea check (false)
";

/// A record in `public`, where it can be made ahead of the migrator, set to raise on any write.
const PUBLIC_RECORD: &str = "
    create table public._sqlx_migrations (
        version bigint primary key, description text not null,
        installed_on timestamptz not null default now(), success boolean not null,
        checksum bytea not null, execution_time bigint not null);
    insert into public._sqlx_migrations values (1, 'planted', now(), false, '', 0);
    create function public.refuse() returns trigger language plpgsql as
      $$ begin raise exception 'the record in public was written'; end $$;
    create trigger refuse before insert or update or delete on public._sqlx_migrations
      for each statement execute function public.refuse()
";

const APPLIED: &str = "
    select version, installed_on::text, execution_time
      from geekofio_migrations._sqlx_migrations order by version
";

async fn applied(pool: &PgPool) -> Vec<(i64, String, i64)> {
    sqlx::query_as(APPLIED).fetch_all(pool).await.unwrap()
}

fn shipped() -> usize {
    sqlx::migrate!().iter().count()
}

async fn assert_lease_works(pool: &PgPool) {
    check_in(pool, DAY).await;
    assert_eq!(decide(&lease::read(pool).await), Decision::Allow);
}

async fn refusal(pool: &PgPool) -> String {
    match geekofio_store::migrate(pool).await {
        Err(StoreError::MigrationRecord(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

async fn has_lease_schema(pool: &PgPool) -> bool {
    sqlx::query_scalar("select to_regnamespace('geekofio') is not null")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn planted_names_do_not_reach_the_migrator(pool: PgPool) {
    run(&pool, PLANTED).await;
    let shadowed = session(&pool, SHADOWED).await;
    for sql in ["select now()", "select pg_advisory_lock(1)"] {
        sqlx::query(sql).execute(&shadowed).await.expect_err(sql);
    }

    migrate(&shadowed).await;
    let first = applied(&pool).await;
    // The second run reads the record back.
    migrate(&shadowed).await;

    assert_eq!(first.len(), shipped());
    assert_eq!(applied(&pool).await, first);
    assert_lease_works(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_callers_connections_keep_their_search_path(pool: PgPool) {
    let caller = session(&pool, "set search_path = geekofio, public").await;
    let path = || sqlx::query_scalar::<_, String>("show search_path").fetch_one(&caller);

    migrate(&caller).await;
    assert_eq!(path().await.unwrap(), "geekofio, public");

    run(
        &pool,
        "grant create on schema geekofio_migrations to public",
    )
    .await;
    refusal(&caller).await;
    assert_eq!(path().await.unwrap(), "geekofio, public");

    // The refused run holds no lock that the next one would wait for.
    run(
        &pool,
        "revoke create on schema geekofio_migrations from public",
    )
    .await;
    let next = tokio::time::timeout(Duration::from_secs(20), geekofio_store::migrate(&pool));
    next.await.expect("the next run waited").unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_record_in_public_is_neither_read_nor_written(pool: PgPool) {
    run(&pool, PUBLIC_RECORD).await;

    migrate(&pool).await;

    assert_eq!(applied(&pool).await.len(), shipped());
    assert_lease_works(&pool).await;
}

async fn assert_unrecorded(pool: &PgPool) {
    let error = geekofio_store::migrate(pool).await.unwrap_err();
    assert!(matches!(error, StoreError::MigrationUnrecorded), "{error}");
    assert!(error.to_string().contains("public._sqlx_migrations"));
}

#[sqlx::test(migrations = false)]
async fn a_database_recorded_in_public_is_refused_and_left_alone(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    run(
        &pool,
        "alter table geekofio_migrations._sqlx_migrations set schema public;
         drop schema geekofio_migrations",
    )
    .await;

    assert_unrecorded(&pool).await;

    let (made, kept): (bool, i64) = sqlx::query_as(
        "select to_regnamespace('geekofio_migrations') is not null,
                (select count(*) from public._sqlx_migrations)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((made, kept), (false, shipped() as i64));
    assert_eq!(decide(&lease::read(&pool).await), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn an_emptied_record_is_refused(pool: PgPool) {
    migrate(&pool).await;
    run(&pool, "delete from geekofio_migrations._sqlx_migrations").await;

    assert_unrecorded(&pool).await;
}

// The key sqlx derives from the database's name.
const HOLD_THE_LOCK: &str = "
    select pg_advisory_lock(1026731422 * crc32(convert_to(current_database(), 'UTF8')))
";

#[sqlx::test(migrations = false)]
async fn a_wait_cancelled_for_another_reason_is_not_called_busy(pool: PgPool) {
    let holder = session(&pool, HOLD_THE_LOCK).await;
    let impatient = session(&pool, "set statement_timeout = '2s'").await;

    let error = geekofio_store::migrate(&impatient).await.unwrap_err();

    // query_canceled
    let StoreError::Migrate(MigrateError::Execute(cause)) = &error else {
        panic!("{error}");
    };
    assert_eq!(code(cause).as_deref(), Some("57014"), "{cause}");
    drop(holder);
}

#[sqlx::test(migrations = false)]
async fn a_held_lock_ends_the_wait(pool: PgPool) {
    let holder = session(&pool, HOLD_THE_LOCK).await;

    let run = tokio::time::timeout(Duration::from_secs(90), geekofio_store::migrate(&pool));
    let error = run.await.expect("the wait had no end").unwrap_err();

    assert!(matches!(error, StoreError::MigrationBusy), "{error}");
    assert!(!has_lease_schema(&pool).await);
    holder.close().await;
    migrate(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn another_failure_to_take_the_lock_is_not_called_busy(pool: PgPool) {
    let _holder = session(&pool, HOLD_THE_LOCK).await;
    // Gives up well before the lock timeout would.
    let caller = session(&pool, "set statement_timeout = '2s'").await;

    let error = geekofio_store::migrate(&caller).await.unwrap_err();

    let StoreError::Migrate(MigrateError::Execute(cause)) = &error else {
        panic!("{error}");
    };
    // query_canceled
    assert_eq!(code(cause).as_deref(), Some("57014"), "{cause}");
}

/// What another role could leave behind, how to take it away, and what the refusal says.
const UNSAFE: [(&str, &str, &str); 11] = [
    (
        "grant insert on geekofio_migrations._sqlx_migrations to pg_monitor",
        "revoke insert on geekofio_migrations._sqlx_migrations from pg_monitor",
        "another role can change its table",
    ),
    (
        "grant trigger on geekofio_migrations._sqlx_migrations to public",
        "revoke trigger on geekofio_migrations._sqlx_migrations from public",
        "another role can change its table",
    ),
    (
        "grant update (checksum) on geekofio_migrations._sqlx_migrations to pg_monitor",
        "revoke update (checksum) on geekofio_migrations._sqlx_migrations from pg_monitor",
        "another role can change its table",
    ),
    (
        "alter schema geekofio_migrations owner to pg_monitor",
        "alter schema geekofio_migrations owner to current_user",
        "role pg_monitor owns its schema; run migrate as that role, or drop \
         geekofio_migrations if that was a failed first run",
    ),
    (
        "grant create on schema geekofio_migrations to pg_monitor",
        "revoke create on schema geekofio_migrations from pg_monitor",
        "another role can create objects in its schema",
    ),
    (
        "grant create on schema geekofio_migrations to public",
        "revoke create on schema geekofio_migrations from public",
        "another role can create objects in its schema",
    ),
    (
        "alter table geekofio_migrations._sqlx_migrations owner to pg_monitor",
        "alter table geekofio_migrations._sqlx_migrations owner to current_user",
        "role pg_monitor owns its table; run migrate as that role, or drop \
         geekofio_migrations if that was a failed first run",
    ),
    (
        "create function public.note() returns trigger language plpgsql as
           $$ begin raise exception 'the trigger ran'; end $$;
         create trigger note before insert or update on geekofio_migrations._sqlx_migrations
           for each statement execute function public.note()",
        "drop function public.note() cascade",
        "its table has a trigger",
    ),
    (
        "create function public.note() returns trigger language plpgsql as
           $$ begin return null; end $$;
         create trigger note after insert on geekofio_migrations._sqlx_migrations
           for each row execute function public.note();
         alter table geekofio_migrations._sqlx_migrations disable trigger note",
        "drop function public.note() cascade",
        "its table has a trigger",
    ),
    (
        "create rule quiet as on insert to geekofio_migrations._sqlx_migrations
           do instead nothing",
        "drop rule quiet on geekofio_migrations._sqlx_migrations",
        "its table has a rule",
    ),
    (
        "drop table geekofio_migrations._sqlx_migrations;
         create view geekofio_migrations._sqlx_migrations as
           select 1::bigint as version, true as success, ''::bytea as checksum",
        "drop view geekofio_migrations._sqlx_migrations;
         drop schema geekofio cascade",
        "its table has a rule",
    ),
];

#[sqlx::test(migrations = false)]
async fn a_record_another_role_could_touch_is_refused(pool: PgPool) {
    migrate(&pool).await;

    for (change, undo, reason) in UNSAFE {
        run(&pool, change).await;
        assert_eq!(refusal(&pool).await, reason, "{change}");
        run(&pool, undo).await;
        migrate(&pool).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_record_made_ahead_of_the_first_run_stops_it(pool: PgPool) {
    run(
        &pool,
        "create schema geekofio_migrations;
         grant usage, create on schema geekofio_migrations to pg_monitor",
    )
    .await;

    assert_eq!(
        refusal(&pool).await,
        "another role can create objects in its schema"
    );
    assert!(!has_lease_schema(&pool).await);

    run(&pool, "drop schema geekofio_migrations").await;
    migrate(&pool).await;
    assert_lease_works(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn only_the_owner_can_use_the_record(pool: PgPool) {
    run(
        &pool,
        "alter default privileges grant usage on schemas to public, pg_monitor;
         alter default privileges grant all on tables to public, pg_monitor",
    )
    .await;

    migrate(&pool).await;

    let grants: i64 = sqlx::query_scalar(AssertSqlSafe(
        "select count(*) from (
             select (aclexplode(nspacl)).grantee, nspowner as owner
               from pg_namespace where nspname = 'geekofio_migrations'
             union all
             select (aclexplode(relacl)).grantee, relowner
               from pg_class where oid = 'geekofio_migrations._sqlx_migrations'::regclass
         ) granted where grantee <> owner",
    ))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grants, 0);
}

#[sqlx::test(migrations = false)]
async fn the_gateway_cannot_migrate(pool: PgPool) {
    const REFUSAL: &str = "geekofio_gateway must not own it";
    migrate(&pool).await;
    let gateway = session(&pool, "set role geekofio_gateway").await;

    assert_eq!(refusal(&gateway).await, REFUSAL);

    // Able to create schemas, it still leaves nothing behind for the owner to trip over.
    run(&pool, "drop schema geekofio, geekofio_migrations cascade").await;
    let database = pool.connect_options().get_database().unwrap().to_owned();
    let grant = format!("grant create on database \"{database}\" to geekofio_gateway");
    sqlx::raw_sql(AssertSqlSafe(grant))
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(refusal(&gateway).await, REFUSAL);
    assert!(!has_lease_schema(&pool).await);
    migrate(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_column_grant_on_the_record_is_taken_back(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "grant select (checksum) on geekofio_migrations._sqlx_migrations to pg_monitor",
    )
    .await;

    migrate(&pool).await;

    let grants: i64 = sqlx::query_scalar(
        "select count(*) from pg_attribute a, aclexplode(a.attacl)
          where a.attrelid = 'geekofio_migrations._sqlx_migrations'::regclass",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grants, 0);
}

/// Holds whoever creates a schema until the advisory lock is free.
const PAUSE: &str = "
    create function public.pause() returns event_trigger language plpgsql as
      $$ begin perform pg_catalog.pg_advisory_xact_lock(1); end $$;
    create event trigger pause on ddl_command_start when tag in ('CREATE SCHEMA')
        execute function public.pause()
";

const HOLDS_A_LOCK: &str = "
    select exists (
        select from pg_locks w join pg_locks h on h.pid = w.pid
         where w.locktype = 'advisory' and not w.granted
           and h.locktype = 'advisory' and h.granted)
";

/// A record with a rule, made by someone else while the migrator is on its way to make one.
const SNEAK: &str = "
    create schema geekofio_migrations;
    create table geekofio_migrations._sqlx_migrations (
        version bigint primary key, description text not null,
        installed_on timestamptz not null default now(), success boolean not null,
        checksum bytea not null, execution_time bigint not null);
    create rule quiet as on insert to geekofio_migrations._sqlx_migrations do instead nothing;
    select pg_advisory_unlock(1)
";

const WAITING: &str = "
    select exists (
        select from pg_locks l join pg_database d on d.oid = l.database
         where d.datname = current_database() and l.locktype = 'advisory' and not l.granted)
";

#[sqlx::test(migrations = false)]
async fn a_record_made_between_the_two_looks_is_refused(pool: PgPool) {
    run(&pool, PAUSE).await;
    let strict = session(
        &pool,
        "set default_transaction_isolation = 'repeatable read'",
    )
    .await;
    let other = session(&pool, "select pg_advisory_lock(1)").await;
    let sneak = async {
        for _ in 0..1000 {
            if sqlx::query_scalar(WAITING).fetch_one(&pool).await.unwrap() {
                // The paused run already holds the lock that keeps other runs out.
                let holds: bool = sqlx::query_scalar(HOLDS_A_LOCK)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert!(holds, "the record is set up without the lock");
                return run(&other, SNEAK).await;
            }
            run(&pool, "select pg_sleep(0.01)").await;
        }
        panic!("the migrator never reached the schema");
    };

    let (reason, ()) = tokio::join!(refusal(&strict), sneak);

    assert_eq!(reason, "its table has a rule");
    assert!(!has_lease_schema(&pool).await);
}

#[sqlx::test(migrations = false)]
async fn runs_at_the_same_moment_take_turns(pool: PgPool) {
    // Connected ahead, so that the runs start together.
    let [w, x, y, z] = [
        session(&pool, "select 1").await,
        session(&pool, "select 1").await,
        session(&pool, "select 1").await,
        session(&pool, "select 1").await,
    ];

    let (a, b, c, d) = tokio::join!(
        geekofio_store::migrate(&w),
        geekofio_store::migrate(&x),
        geekofio_store::migrate(&y),
        geekofio_store::migrate(&z),
    );

    for result in [a, b, c, d] {
        result.unwrap();
    }
    assert_eq!(applied(&pool).await.len(), shipped());
}
