//! Check-in and stop.

mod common;

use std::time::Duration;

use common::store::{DAY, LAPSED, decide};
use common::*;
use geekofio_gateway::Decision;
use geekofio_steward::{DONE, Output, REFUSED, Setup, UNCONFIRMED, run as program};
use geekofio_store::lease::{self, LeaseReading, LeaseState};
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

    done(&pool, &["stop", "--yes"]).await;
    let before = rows(&pool).await;
    for line in [&routine[..], &resume[..]] {
        let output = refused(&pool, line, "`resume` before a check-in").await;
        assert!(output.out.contains("lease: stopped"), "{output:?}");
        assert!(!output.out.contains("sending"), "{output:?}");
    }
    assert_eq!(rows(&pool).await, before);
    done(
        &pool,
        &[
            "resume", "1", "--seen", "1", "--reason", "reviewed", "--yes",
        ],
    )
    .await;
    refused(&pool, &routine, "add --resume").await;
    let out = done(&pool, &resume).await;
    assert!(out.find("RESUMES").unwrap() < out.find("sending").unwrap());
}

#[sqlx::test(migrations = false)]
async fn stop_records_a_stop_that_holds_until_it_is_resumed(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, "set role geekofio_gateway").await;
    check_in(&pool, DAY).await;
    let allowed = decide(&lease::read(&gateway).await);
    assert_eq!(allowed, Decision::Allow);

    let out = done(&pool, &["stop", "--note", "odd spending", "--yes"]).await;
    assert!(out.contains("stopped.\nstop 1: in force since 2"), "{out}");
    assert!(out.contains("  note      | odd spending\n"), "{out}");
    assert!(out.contains("until a `resume` and a check-in."), "{out}");
    let reading = lease::read(&gateway).await;
    assert!(
        matches!(reading.state(), LeaseState::Stopped),
        "{reading:?}"
    );
    assert_eq!(decide(&reading), LAPSED);

    let out = done(&pool, &["stop", "--note", "again", "--yes"]).await;
    assert!(out.contains("stop 2: in force since 2"), "{out}");
    assert!(out.contains("| again\n"), "{out}");
    let out = done(&pool, &["status"]).await;
    assert!(
        out.starts_with("lease: stopped by the steward\nstop 1: in force since 2"),
        "{out}"
    );
}

#[sqlx::test(migrations = false)]
async fn resume_ends_the_stop_that_was_reviewed_and_no_other(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let reason = [
        "resume",
        "1",
        "--seen",
        "1",
        "--reason",
        "the log was read",
        "--yes",
    ];
    refused(&pool, &reason, "the system is not stopped").await;
    done(&pool, &["stop", "--yes"]).await;

    let before = rows(&pool).await;
    let output = refused(&pool, &reason[..6], "add --yes").await;
    assert!(output.out.contains("stop 1: in force"), "{output:?}");
    let other = ["resume", "2", "--seen", "2", "--reason", "x", "--yes"];
    refused(&pool, &other, "the stop in force is 1, not 2").await;
    let blank = ["resume", "1", "--seen", "1", "--reason", " ", "--yes"];
    refused(&pool, &blank, "a resume needs a reason").await;
    assert_eq!(rows(&pool).await, before);
    let output = tool(&pool, &["resume", "1", "--seen", "1", "--yes"]).await;
    assert_eq!(output.code, geekofio_steward::USAGE, "{output:?}");

    let out = done(&pool, &reason).await;
    assert!(
        out.ends_with("done. lease: lapsed: no check-in since the last stop\n"),
        "{out}"
    );
    let out = done(&pool, &["status"]).await;
    assert!(out.contains("\nstop 1: made 2"), "{out}");
    assert!(out.contains(", resumed 2"), "{out}");
    assert!(out.contains("  reason    | the log was read\n"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_resume_that_cannot_be_read_back_is_still_made(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &["stop", "--yes"]).await;
    blind_after(&pool, "steward_resume", "steward_check_in").await;
    let output = tool(
        &pool,
        &["resume", "1", "--seen", "1", "--reason", "x", "--yes"],
    )
    .await;
    assert_written_unconfirmed(&output);
    assert!(output.out.ends_with("done.\n"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn what_was_written_about_a_stop_is_escaped(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &["stop", "--note", "caf\u{e9} \\ bar", "--yes"]).await;
    let out = done(&pool, &["status"]).await;
    assert!(out.contains(r"| caf\u{e9} \\ bar"), "{out}");
    let line = ["resume", "1", "--seen", "1", "--reason", "\u{3a9}", "--yes"];
    done(&pool, &line).await;
    let out = done(&pool, &["status"]).await;
    assert!(out.contains(r"| \u{3a9}"), "{out}");
    assert!(out.is_ascii(), "{out:?}");
}

#[sqlx::test(migrations = false)]
async fn stop_says_so_when_it_did_not_stop(pool: PgPool) {
    migrate(&pool).await;
    // A resume that lands behind the stop.
    run(
        &pool,
        "create function public.undo() returns trigger language plpgsql as
           $$ declare kept bigint;
           begin
               insert into geekofio.kept_text (body) values ('x') returning id into kept;
               insert into geekofio.steward_resume (stop_id, stops_reviewed, text_id, fingerprint)
                   values (new.id, (select pg_catalog.count(*) from geekofio.steward_stop), kept, decode(repeat('00', 32), 'hex'));
               return null;
           end $$;
         create trigger undo after insert on geekofio.steward_stop
           for each row execute function public.undo()",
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
    let unconfirmed = "the stop was written. It could not be read back: run `status`.";
    assert!(output.out.contains(unconfirmed), "{output:?}");
    assert!(!output.out.contains("The engine refuses"), "{output:?}");
    assert_ne!(rows(&pool).await, before);

    // A stop of a stopped system is written, and is as far from confirmed.
    let before = rows(&pool).await;
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.out.contains(unconfirmed), "{output:?}");
    assert!(!output.out.contains("nothing new"), "{output:?}");
    assert_ne!(rows(&pool).await, before);

    // One that is turned down claims no write.
    plant(&pool, "steward_stop", "raise exception 'broken';").await;
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, REFUSED, "{output:?}");
    assert!(
        !format!("{output:?}").contains("was written."),
        "{output:?}"
    );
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
    // A stop's commit is its own step, so the same end before it wrote nothing.
    run(
        &pool,
        "create trigger end_session before insert on geekofio.steward_stop
           for each row execute function public.end_session()",
    )
    .await;
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, REFUSED, "{output:?}");
    assert!(output.err.contains("nothing was written"), "{output:?}");

    // A session that ends at the commit leaves it open.
    run(
        &pool,
        "drop trigger end_session on geekofio.steward_stop;
         create constraint trigger end_session after insert on geekofio.steward_stop
           deferrable initially deferred
           for each row execute function public.end_session()",
    )
    .await;
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.err.contains("may or may not"), "{output:?}");
    assert!(output.err.contains("run `stop` again"), "{output:?}");
    assert!(
        !format!("{output:?}").contains("DID NOT STOP"),
        "{output:?}"
    );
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
    sqlx::query("lock table geekofio.steward_stopping in exclusive mode")
        .execute(&mut *holder)
        .await
        .unwrap();
    let setup = Setup {
        lock_timeout: Duration::from_millis(500),
        ..Setup::default()
    };
    let output = tool_setup(setup, &pool, &["stop", "--yes"]).await;
    assert_not_stopped(&output, "the database is busy");
    holder.rollback().await.unwrap();

    plant(&pool, "steward_stop", "raise exception 'broken';").await;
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
        "steward_stop",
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

#[sqlx::test(migrations = false)]
async fn a_resume_names_the_count_of_stops_the_status_gave(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &["stop", "--note", "the first reason", "--yes"]).await;
    let out = done(&pool, &["status"]).await;
    let next = "stops recorded: 1. After reviewing them: resume 1 --seen 1\n";
    assert!(out.contains(next), "{out}");
    done(&pool, &["stop", "--yes"]).await;

    let stale = ["resume", "2", "--seen", "1", "--reason", "x", "--yes"];
    refused(&pool, &stale, "run `status` and review them").await;

    // A stop that is rolled back takes a number, so the count is not the latest stop's.
    run(
        &pool,
        "begin; insert into geekofio.steward_stop default values; rollback",
    )
    .await;

    // A resume ends them all, so each of them is shown, however many there are.
    let as_holder = session(&pool, "set role geekofio_role_holder").await;
    for _ in 0..23 {
        run(
            &as_holder,
            "insert into geekofio.steward_stop default values",
        )
        .await;
    }
    let out = done(&pool, &["status"]).await;
    let heads: Vec<&str> = out
        .lines()
        .filter_map(|line| line.split_once(": in force since ").map(|part| part.0))
        .collect();
    let numbers = (1..=2).chain(4..=26);
    let every: Vec<String> = numbers.map(|id| format!("stop {id}")).collect();
    assert_eq!(heads, every, "{out}");
    assert!(
        out.contains("UTC, by the steward\n  note      | the first reason\n"),
        "{out}"
    );
    assert!(
        out.contains("UTC, by a role holder\n  note      none\n"),
        "{out}"
    );
    assert_eq!(out.matches("  note      none\n").count(), 24, "{out}");
    assert!(out.contains("stops recorded: 25."), "{out}");
    assert!(out.contains("resume 26 --seen 25\n"), "{out}");

    run(&pool, "delete from geekofio.kept_text").await;
    let out = done(&pool, &["status"]).await;
    assert!(
        out.contains("  note      [the text has been deleted]\n"),
        "{out}"
    );

    done(
        &pool,
        &["resume", "26", "--seen", "25", "--reason", "x", "--yes"],
    )
    .await;
    let out = done(&pool, &["status"]).await;
    assert!(!out.contains("in force since"), "{out}");
    assert!(!out.contains("--seen"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_by_neither_role_says_so_and_one_with_no_role_says_nothing(pool: PgPool) {
    migrate(&pool).await;
    // The tables' owner is a superuser here, and is neither.
    run(&pool, "insert into geekofio.steward_stop default values").await;
    run(
        &pool,
        "alter table geekofio.steward_stop disable trigger steward_stop_by_role;
         insert into geekofio.steward_stop default values;
         alter table geekofio.steward_stop enable always trigger steward_stop_by_role",
    )
    .await;

    let out = done(&pool, &["status"]).await;

    let lines: Vec<&str> = out
        .lines()
        .filter(|line| line.contains(": in force since "))
        .collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].ends_with(" UTC, by another writer"), "{out}");
    assert!(lines[1].ends_with(" UTC"), "{out}");
}
