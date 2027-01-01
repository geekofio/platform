//! The lease read from a real database, judged by the engine and the pinned charter.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{DAY, LAPSED, check_in, decide, migrate, near, reading_code, run, session};
use geekofio_gateway::Decision;
use geekofio_store::StoreError;
use geekofio_store::lease::{self, LeaseReading, LeaseState};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const UNDEFINED_TABLE: &str = "42P01";

fn assert_refuses(reading: &LeaseReading) {
    assert_eq!(reading.expires_at, UNIX_EPOCH);
    assert!(near(reading.now, SystemTime::now()), "{:?}", reading.now);
    assert_eq!(decide(reading), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn no_check_in_denies_and_a_check_in_allows(pool: PgPool) {
    migrate(&pool).await;

    let empty = lease::read(&pool).await;
    assert!(matches!(empty.error, Some(StoreError::NoCheckIn)));
    assert_refuses(&empty);

    check_in(&pool, DAY).await;
    let current = lease::read(&pool).await;
    assert!(current.error.is_none(), "{:?}", current.error);
    assert!(near(current.now, SystemTime::now()), "{:?}", current.now);
    let left = current.expires_at.duration_since(current.now).unwrap();
    assert!(
        left <= DAY && left > DAY - Duration::from_secs(60),
        "{left:?}"
    );
    assert_eq!(decide(&current), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_is_stamped_and_expired_by_the_database(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;

    let (age, period): (f64, f64) = sqlx::query_as(
        "select extract(epoch from now() - checked_in_at)::float8,
                extract(epoch from expires_at - checked_in_at)::float8
           from geekofio.steward_check_in",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    assert!((0.0..60.0).contains(&age), "{age}");
    let over = period - DAY.as_secs_f64();
    assert!((0.0..1.0).contains(&over), "{over}");
}

#[sqlx::test(migrations = false)]
async fn migrating_twice_keeps_the_lease(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    migrate(&pool).await;
    assert_eq!(decide(&lease::read(&pool).await), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn an_expired_check_in_denies_despite_an_earlier_current_one(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "insert into geekofio.steward_check_in (checked_in_at, expires_at) values
            (now() - interval '2 days', now() + interval '5 days'),
            (now() - interval '1 day', now() - interval '1 second')",
    )
    .await;

    let reading = lease::read(&pool).await;
    assert!(reading.error.is_none(), "{:?}", reading.error);
    assert!(reading.expires_at < reading.now);
    assert_eq!(decide(&reading), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn a_later_shorter_check_in_overrides_a_longer_one(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, 7 * DAY).await;
    check_in(&pool, DAY).await;

    let reading = lease::read(&pool).await;
    let left = reading.expires_at.duration_since(reading.now).unwrap();
    assert!(left <= DAY, "{left:?}");
}

#[sqlx::test(migrations = false)]
async fn a_later_insert_wins_over_a_later_check_in_time(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "insert into geekofio.steward_check_in (checked_in_at, expires_at) values
            (now() - interval '1 day', now() + interval '5 days'),
            (now() - interval '2 days', now() - interval '1 second')",
    )
    .await;

    assert_eq!(decide(&lease::read(&pool).await), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn a_shorter_check_in_wins_from_a_session_that_checked_in_before(pool: PgPool) {
    migrate(&pool).await;
    let first = session(&pool, "set role geekofio_steward").await;
    let second = session(&pool, "set role geekofio_steward").await;

    check_in(&first, 7 * DAY).await;
    check_in(&second, 7 * DAY).await;
    check_in(&first, DAY).await;

    let reading = lease::read(&pool).await;
    let left = reading.expires_at.duration_since(reading.now).unwrap();
    assert!(left <= DAY, "{left:?}");
}

/// A temporary table with the lease's name, which an unqualified name would find first.
const SHADOW: &str = "
    create temp table steward_check_in (
        id bigint generated always as identity,
        checked_in_at timestamptz not null default now(),
        expires_at timestamptz not null
    );
    insert into pg_temp.steward_check_in (expires_at) values (now() + interval '100 years')
";

#[sqlx::test(migrations = false)]
async fn a_temporary_table_cannot_stand_in_for_the_lease(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "insert into geekofio.steward_check_in (checked_in_at, expires_at)
         values (now() - interval '1 day', now() - interval '1 second')",
    )
    .await;
    let shadowed = session(&pool, SHADOW).await;

    let reading = lease::read(&shadowed).await;
    assert!(reading.error.is_none(), "{:?}", reading.error);
    assert_eq!(decide(&reading), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_reaches_the_lease_past_a_temporary_table(pool: PgPool) {
    migrate(&pool).await;
    let shadowed = session(&pool, SHADOW).await;

    check_in(&shadowed, DAY).await;

    assert_eq!(decide(&lease::read(&pool).await), Decision::Allow);
    let temporary: i64 = sqlx::query_scalar("select count(*) from pg_temp.steward_check_in")
        .fetch_one(&shadowed)
        .await
        .unwrap();
    assert_eq!(temporary, 1);
}

#[sqlx::test(migrations = false)]
async fn now_comes_from_the_database_clock(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    // Replaces the built-in clock in this test's own database, so it disagrees with the host.
    run(
        &pool,
        "alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
         create function pg_catalog.clock_timestamp() returns timestamptz
           language sql as $$ select pg_catalog.now() + interval '2 days' $$",
    )
    .await;

    let reading = lease::read(&pool).await;
    assert!(reading.error.is_none(), "{:?}", reading.error);
    assert!(reading.now > SystemTime::now() + DAY, "{:?}", reading.now);
    assert_eq!(decide(&reading), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn a_database_time_before_1970_denies(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    run(
        &pool,
        "alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
         create function pg_catalog.clock_timestamp() returns timestamptz
           language sql as $$ select timestamptz '1960-01-01' $$",
    )
    .await;

    let reading = lease::read(&pool).await;
    assert!(matches!(reading.error, Some(StoreError::Time)));
    assert_refuses(&reading);
}

/// Wrong-answer `int8`, functions and operators in `public`.
const PLANTED: &str = "
    create domain public.int8 as pg_catalog.int8 check (value < 0);
    create function public.clock_timestamp() returns timestamptz
      language sql as $$ select timestamptz '2000-01-01' $$;
    create function public.now() returns timestamptz
      language sql as $$ select timestamptz '2100-01-01' $$;
    create function public.extract(text, timestamptz) returns numeric
      language sql as $$ select 0::numeric $$;
    create function public.zero(numeric, integer) returns numeric
      language sql as $$ select 0::numeric $$;
    create function public.zero(numeric, numeric) returns numeric
      language sql as $$ select 0::numeric $$;
    create operator public.* (leftarg = numeric, rightarg = integer, function = public.zero);
    create operator public.* (leftarg = numeric, rightarg = numeric, function = public.zero);
    create function public.later(timestamptz, interval) returns timestamptz
      language sql as $$ select timestamptz '2100-01-01' $$;
    create operator public.+ (leftarg = timestamptz, rightarg = interval, function = public.later)
";

#[sqlx::test(migrations = false)]
async fn planted_functions_and_operators_change_nothing(pool: PgPool) {
    migrate(&pool).await;
    run(&pool, PLANTED).await;

    for path in [
        "set search_path = \"$user\", public",
        "set search_path = public, pg_catalog",
    ] {
        let session = session(&pool, path).await;
        check_in(&session, DAY).await;
        let reading = lease::read(&session).await;

        assert!(reading.error.is_none(), "{path}: {:?}", reading.error);
        assert!(near(reading.now, SystemTime::now()), "{path}: {reading:?}");
        let left = reading.expires_at.duration_since(reading.now).unwrap();
        assert!(
            left <= DAY && left > DAY - Duration::from_secs(60),
            "{left:?}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn now_is_taken_after_waiting_for_a_lock(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, Duration::from_secs(5)).await;
    // Preparing a statement also waits for the lock, so prepare it before the lock is taken.
    let reader = session(&pool, "select 1").await;
    assert_eq!(decide(&lease::read(&reader).await), Decision::Allow);

    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.steward_check_in in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let release = async {
        sqlx::query("select pg_sleep(6)")
            .execute(&mut *lock)
            .await
            .unwrap();
        lock.commit().await.unwrap();
    };
    let (reading, ()) = tokio::join!(lease::read(&reader), release);

    assert!(reading.error.is_none(), "{:?}", reading.error);
    assert_eq!(decide(&reading), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_that_would_never_lapse_or_is_already_over_is_refused(pool: PgPool) {
    migrate(&pool).await;

    for (sql, constraint) in [
        (
            "insert into geekofio.steward_check_in (expires_at) values ('infinity')",
            "steward_check_in_expires_at_finite",
        ),
        (
            "insert into geekofio.steward_check_in (expires_at) values (now())",
            "steward_check_in_expires_after_check_in",
        ),
        (
            "insert into geekofio.steward_check_in (expires_at) values (now() - interval '1 second')",
            "steward_check_in_expires_after_check_in",
        ),
        (
            "insert into geekofio.steward_check_in (expires_at) values ('-infinity')",
            "steward_check_in_expires",
        ),
    ] {
        let error = sqlx::query(sql).execute(&pool).await.unwrap_err();
        let refused_by = error.as_database_error().and_then(|e| e.constraint());
        assert!(
            refused_by.is_some_and(|name| name.starts_with(constraint)),
            "{sql}: {error}"
        );
    }

    for period in [Duration::ZERO, Duration::from_nanos(999), Duration::MAX] {
        let refused = lease::check_in(&pool, period).await;
        assert!(
            matches!(refused, Err(StoreError::Period)),
            "{period:?}: {refused:?}"
        );
    }
    let reading = lease::read(&pool).await;
    assert!(matches!(reading.error, Some(StoreError::NoCheckIn)));
    assert_refuses(&reading);
}

#[sqlx::test(migrations = false)]
async fn an_infinite_expiry_that_gets_past_the_constraint_denies(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "alter table geekofio.steward_check_in drop constraint steward_check_in_expires_at_finite;
         insert into geekofio.steward_check_in (expires_at) values ('infinity')",
    )
    .await;

    let reading = lease::read(&pool).await;
    // feature_not_supported: infinity has no bigint.
    assert_eq!(reading_code(&reading).as_deref(), Some("0A000"));
    assert_refuses(&reading);
}

#[sqlx::test(migrations = false)]
async fn an_expiry_the_clock_cannot_hold_denies(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "insert into geekofio.steward_check_in (checked_in_at, expires_at)
         values ('1900-01-01', '1950-01-01')",
    )
    .await;

    let reading = lease::read(&pool).await;
    assert!(matches!(reading.error, Some(StoreError::Time)));
    assert_refuses(&reading);
}

#[sqlx::test(migrations = false)]
async fn a_missing_table_denies(pool: PgPool) {
    // With no schema there is no function to look with.
    let reading = lease::read(&pool).await;
    // invalid_schema_name
    assert_eq!(reading_code(&reading).as_deref(), Some("3F000"));
    assert_refuses(&reading);

    migrate(&pool).await;
    run(&pool, "drop table geekofio.steward_check_in").await;
    let reading = lease::read(&pool).await;
    assert_eq!(reading_code(&reading).as_deref(), Some(UNDEFINED_TABLE));
    assert_refuses(&reading);
}

#[sqlx::test(migrations = false)]
async fn a_dropped_table_denies_after_a_current_lease(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    assert_eq!(decide(&lease::read(&pool).await), Decision::Allow);

    run(&pool, "drop table geekofio.steward_check_in").await;
    let reading = lease::read(&pool).await;
    assert_eq!(reading_code(&reading).as_deref(), Some(UNDEFINED_TABLE));
    assert_refuses(&reading);
}

#[sqlx::test(migrations = false)]
async fn an_unreachable_database_denies(pool: PgPool) {
    let nowhere = pool.connect_options().as_ref().clone().port(1);
    let unreachable = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy_with(nowhere);

    let reading = lease::read(&unreachable).await;
    assert!(
        matches!(
            reading.error,
            Some(StoreError::Database(
                sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut
            ))
        ),
        "{:?}",
        reading.error
    );
    assert_refuses(&reading);
}

#[test]
fn a_lease_is_over_at_its_expiry_and_not_before() {
    let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
    for (now, current) in [(99, true), (100, false), (101, false)] {
        let reading = LeaseReading {
            now: at(now),
            expires_at: at(100),
            stop: None,
            error: None,
        };
        let state = reading.state();
        assert_eq!(matches!(state, LeaseState::Current), current, "{now}");
        assert_eq!(matches!(state, LeaseState::Lapsed), !current, "{now}");
    }
}
