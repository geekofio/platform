//! Check-in and stop.

mod common;

use std::time::Duration;

use common::store::{DAY, LAPSED, decide};
use common::*;
use geekofio_gateway::Decision;
use geekofio_store::lease::{self, LeaseReading};
use sqlx::PgPool;

fn left(reading: &LeaseReading) -> Duration {
    reading
        .expires_at
        .duration_since(reading.now)
        .unwrap_or_default()
}

#[sqlx::test(migrations = false)]
async fn a_check_in_holds_the_lease_for_as_long_as_it_says(pool: PgPool) {
    migrate(&pool).await;
    let out = done(&pool, &["check-in", "--for", "1d2h", "--yes"]).await;
    assert!(out.contains("check in for 1d 2h 0m"), "{out}");
    assert!(out.contains("RESUMES"), "{out}");
    assert!(!out.contains("SHORTENS"), "{out}");
    assert!(out.contains("done. lease: current, expires "), "{out}");
    let held = left(&lease::read(&pool).await);
    assert!(held > DAY + Duration::from_secs(7100), "{held:?}");
    assert!(held <= DAY + Duration::from_secs(7200), "{held:?}");

    let out = done(&pool, &["check-in", "--for", "2d", "--yes"]).await;
    assert!(out.starts_with("lease: current, expires "), "{out}");
    assert!(out.contains("(in 1d 1h 59m)"), "{out}");
    assert!(
        !out.contains("SHORTENS") && !out.contains("RESUMES"),
        "{out}"
    );

    let out = done(&pool, &["check-in", "--for", "1h", "--yes"]).await;
    assert!(out.contains("SHORTENS"), "{out}");
    assert!(left(&lease::read(&pool).await) <= Duration::from_secs(3600));
}

#[sqlx::test(migrations = false)]
async fn nothing_is_written_without_yes(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let before = rows(&pool).await;
    for line in [&["check-in", "--for", "1h"][..], &["stop"]] {
        let output = refused(&pool, line, "add --yes").await;
        assert!(output.out.contains("lease: current"), "{output:?}");
    }
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn stop_lapses_the_lease_at_once(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, "set role geekofio_gateway").await;
    check_in(&pool, DAY).await;
    let allowed = decide(&lease::read(&gateway).await);
    assert_eq!(allowed, Decision::Allow);

    let out = done(&pool, &["stop", "--yes"]).await;
    assert!(out.contains("stopped. lease: lapsed at "), "{out}");
    let reading = lease::read(&gateway).await;
    assert!(reading.error.is_none(), "{reading:?}");
    assert!(reading.now >= reading.expires_at, "{reading:?}");
    assert_eq!(decide(&reading), LAPSED);

    let out = done(&pool, &["stop", "--yes"]).await;
    assert!(out.starts_with("lease: lapsed at "), "{out}");
}

#[sqlx::test(migrations = false)]
async fn stop_says_so_when_it_did_not_stop(pool: PgPool) {
    migrate(&pool).await;
    // A later row, which is the latest check-in, lands behind the stop's.
    run(
        &pool,
        "create function public.later() returns trigger language plpgsql as
           $$ begin
               if pg_trigger_depth() = 1 then
                   insert into geekofio.steward_check_in (expires_at)
                   values (now() + interval '1 day');
               end if;
               return null;
           end $$;
         create trigger later after insert on geekofio.steward_check_in
           for each row execute function public.later()",
    )
    .await;
    refused(&pool, &["stop", "--yes"], "THE SYSTEM IS NOT STOPPED").await;
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_cannot_be_read_does_not_hold_back_a_stop(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.steward_check_in from geekofio_steward",
    )
    .await;
    let before = rows(&pool).await;
    untrusted(
        &pool,
        &["check-in", "--for", "1h", "--yes"],
        "cannot be read",
    )
    .await;
    assert_eq!(rows(&pool).await, before);

    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_written_unconfirmed(&output);
    assert!(
        output.out.starts_with("lease: cannot be read"),
        "{output:?}"
    );
    assert!(output.out.contains("the stop was written."), "{output:?}");
    assert_ne!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_that_cannot_be_read_back_is_still_made(pool: PgPool) {
    migrate(&pool).await;
    blind_after(&pool, "steward_check_in", "steward_check_in").await;
    let before = rows(&pool).await;
    let output = tool(&pool, &["check-in", "--for", "1h", "--yes"]).await;
    assert_written_unconfirmed(&output);
    assert!(output.out.ends_with("done.\n"), "{output:?}");
    assert_ne!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_that_fails_in_flight_is_reported_as_unsure(pool: PgPool) {
    migrate(&pool).await;
    plant(&pool, "steward_check_in", "raise exception 'broken';").await;
    for line in [
        &["check-in", "--for", "1h", "--yes"][..],
        &["stop", "--yes"],
    ] {
        untrusted(&pool, line, "may or may not have happened").await;
    }
}
