//! Check-in and stop.

mod common;

use std::time::Duration;

use common::store::{DAY, LAPSED, decide};
use common::*;
use geekofio_gateway::Decision;
use geekofio_steward::{DONE, Output, REFUSED, Setup, UNCONFIRMED, UNTRUSTED, run as program};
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
    let out = done(&pool, &["check-in", "--for", "1d2h", "--resume", "--yes"]).await;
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

    let before = rows(&pool).await;
    let shorter = ["check-in", "--for", "1h", "--yes"];
    let output = refused(&pool, &shorter, "add --shorten").await;
    assert!(output.out.contains("SHORTENS"), "{output:?}");
    assert!(!output.out.contains("sending"), "{output:?}");
    assert_eq!(rows(&pool).await, before);
    let out = done(&pool, &[&shorter[..], &["--shorten"]].concat()).await;
    assert!(out.find("SHORTENS").unwrap() < out.find("sending").unwrap());
    assert!(left(&lease::read(&pool).await) <= Duration::from_secs(3600));
}

#[sqlx::test(migrations = false)]
async fn nothing_is_written_without_yes(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let before = rows(&pool).await;
    let check_in = ["check-in", "--for", "1h", "--shorten"];
    let output = refused(&pool, &check_in, "add --yes").await;
    assert!(output.out.contains("lease: current"), "{output:?}");
    refused(&pool, &["stop"], "add --yes").await;
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_lapsed_lease_is_not_resumed_by_a_routine_check_in(pool: PgPool) {
    migrate(&pool).await;
    let routine = ["check-in", "--for", "1d", "--yes"];
    let resume = ["check-in", "--for", "1d", "--resume", "--yes"];
    let before = rows(&pool).await;
    let output = refused(&pool, &routine, "add --resume").await;
    assert!(output.out.contains("RESUMES"), "{output:?}");
    assert_eq!(rows(&pool).await, before);
    done(&pool, &resume).await;
    done(&pool, &routine).await;

    let out = done(&pool, &["stop", "--yes"]).await;
    assert!(out.contains("keeps no record that this is a stop"), "{out}");
    let before = rows(&pool).await;
    refused(&pool, &routine, "add --resume").await;
    assert_eq!(rows(&pool).await, before);
    let out = done(&pool, &resume).await;
    assert!(out.find("RESUMES").unwrap() < out.find("sending").unwrap());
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
    assert!(
        out.contains("from now on, until the next check-in."),
        "{out}"
    );

    done(&pool, &["stop", "--yes"]).await;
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
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(
        output.err.contains("THE SYSTEM IS NOT STOPPED"),
        "{output:?}"
    );
    assert!(output.err.contains("Run `stop` again."), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_with_no_check_in_to_read_back_is_not_confirmed(pool: PgPool) {
    migrate(&pool).await;
    run(
        &pool,
        "create function public.vanish() returns trigger language plpgsql security definer as
           $$ begin delete from geekofio.steward_check_in; return null; end $$;
         create trigger vanish after insert on geekofio.steward_check_in
           for each row execute function public.vanish()",
    )
    .await;
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(
        output.err.contains("no check-in can be read back"),
        "{output:?}"
    );
    assert!(!output.out.contains("stopped. lease"), "{output:?}");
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
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.err.contains("permission denied"), "{output:?}");
    assert!(output.err.contains("again is harmless"), "{output:?}");
    assert!(!output.err.contains("do not run"), "{output:?}");
    let unconfirmed = "the stop was written. The lease could not be confirmed: run `status`.";
    assert!(output.out.contains(unconfirmed), "{output:?}");
    assert!(!output.out.contains("The engine refuses"), "{output:?}");
    assert_ne!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_that_cannot_be_read_back_is_still_made(pool: PgPool) {
    migrate(&pool).await;
    blind_after(&pool, "steward_check_in", "steward_check_in").await;
    let before = rows(&pool).await;
    let output = tool(&pool, &["check-in", "--for", "1h", "--resume", "--yes"]).await;
    assert_written_unconfirmed(&output);
    assert!(output.out.ends_with("done.\n"), "{output:?}");
    assert_ne!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_write_that_fails_in_flight_is_reported_as_unsure(pool: PgPool) {
    migrate(&pool).await;
    // The server ends the session with a `FATAL`, which says nothing of the transaction.
    run(
        &pool,
        "create function public.end_session() returns trigger language plpgsql security definer as
           $$ begin
               perform pg_terminate_backend(pg_backend_pid());
               perform pg_sleep(5);
               return new;
           end $$;
         create trigger end_session before insert on geekofio.steward_check_in
           for each row execute function public.end_session()",
    )
    .await;
    let check_in = ["check-in", "--for", "1h", "--resume", "--yes"];
    untrusted(&pool, &check_in, "may or may not have happened").await;
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.err.contains("may or may not"), "{output:?}");
    assert!(output.err.contains("run `stop` again"), "{output:?}");
    assert!(
        !format!("{output:?}").contains("DID NOT STOP"),
        "{output:?}"
    );
    assert_ne!(UNCONFIRMED, UNTRUSTED);
}

/// The server turned the insert down, so the steward is told that nothing stopped.
fn assert_not_stopped(output: &Output, why: &str) {
    assert_eq!(output.code, REFUSED, "{output:?}");
    assert!(output.err.contains(why), "{output:?}");
    let again = "nothing was written: run `stop` again\nTHIS DID NOT STOP THE SYSTEM.\n";
    assert!(output.err.ends_with(again), "{output:?}");
    assert!(
        output.out.ends_with("THIS DID NOT STOP THE SYSTEM.\n"),
        "{output:?}"
    );
    assert!(!output.err.contains("may or may not"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_the_server_turns_down_did_not_stop(pool: PgPool) {
    migrate(&pool).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.steward_check_in in exclusive mode")
        .execute(&mut *holder)
        .await
        .unwrap();
    let setup = Setup {
        lock_timeout: Duration::from_millis(500),
        ..Setup::default()
    };
    let output = tool_setup(setup, &pool, &["stop", "--yes"]).await;
    assert_not_stopped(&output, "lock timeout");
    holder.rollback().await.unwrap();

    plant(&pool, "steward_check_in", "raise exception 'broken';").await;
    let before = rows(&pool).await;
    assert_not_stopped(&tool(&pool, &["stop", "--yes"]).await, "broken");
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_stop_that_writes_nothing_says_it_did_not_stop(pool: PgPool) {
    const SAID: &str = "THIS DID NOT STOP THE SYSTEM.\n";
    migrate(&pool).await;
    let said = |output: &Output, on_screen: bool| {
        assert_ne!(output.code, DONE, "{output:?}");
        assert!(output.err.ends_with(SAID), "{output:?}");
        assert_eq!(output.out.ends_with(SAID), on_screen, "{output:?}");
        assert!(on_screen || output.out.is_empty(), "{output:?}");
    };

    // Without --yes, and with an insert the schema turns down, the plan is on the screen.
    said(&tool(&pool, &["stop"]).await, true);
    plant(
        &pool,
        "steward_check_in",
        "raise exception using errcode = 'check_violation';",
    )
    .await;
    said(&tool(&pool, &["stop", "--yes"]).await, true);

    let line = ["stop", "--yes"];
    let gateway = "set role geekofio_gateway";
    said(&tool_with(gateway, &url(&pool), &line).await, false);
    let nowhere = "postgres://u@127.0.0.1:1/d";
    said(&tool_with(ASSUME, nowhere, &line).await, false);
    said(&program(args(&line), None).await, false);
    said(&program(args(&["stop", "--now"]), None).await, false);

    for other in [&["check-in", "--for", "1d"][..], &["nonsense"]] {
        let output = tool(&pool, other).await;
        assert!(
            !format!("{output:?}").contains("DID NOT STOP"),
            "{output:?}"
        );
    }
    let help = program(args(&["stop", "--help"]), None).await;
    assert!(!help.out.contains("DID NOT STOP"), "{help:?}");
}
