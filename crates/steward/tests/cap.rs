//! The monthly spending cap: what is shown, what is refused and what a write reports.

mod common;

use std::time::Duration;

use common::store::approval::AS_GATEWAY;
use common::*;
use geekofio_steward::{DONE, REFUSED, Setup, UNTRUSTED, USAGE};
use geekofio_store::ledger::{self, Micros};
use sqlx::PgPool;

const BOSS: &str = r#"Geekofio::Agent::"boss""#;

async fn migrated_with_boss(pool: &PgPool) {
    migrate(pool).await;
    let root = [
        "agents",
        "create-root",
        "boss",
        "--expires",
        "2099-01-01",
        "--kind=reader",
        "--actions=readTask",
    ];
    done(pool, &[&root[..], &["--yes"]].concat()).await;
    let budget = Micros::new(100_000_000).unwrap();
    ledger::fund(pool, BOSS, budget, "", None).await.unwrap();
}

async fn spend(pool: &PgPool, micros: i64) {
    let gateway = session(pool, AS_GATEWAY).await;
    let amount = Micros::new(micros).unwrap();
    ledger::record_cost(&gateway, BOSS, amount, "model")
        .await
        .unwrap();
}

async fn caps(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar("select micros from geekofio.spending_cap order by id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn set(pool: &PgPool, amount: &str) -> String {
    done(pool, &["cap", "set", amount, "--yes"]).await
}

#[sqlx::test(migrations = false)]
async fn with_no_cap_it_says_every_cost_is_refused(pool: PgPool) {
    migrate(&pool).await;

    let out = done(&pool, &["cap", "show"]).await;

    assert_eq!(out, "spending cap: none set, so every cost is refused\n");
}

#[sqlx::test(migrations = false)]
async fn it_shows_the_month_the_cap_what_is_spent_and_what_is_left(pool: PgPool) {
    migrated_with_boss(&pool).await;
    set(&pool, "20").await;
    spend(&pool, 1_250_001).await;

    let out = done(&pool, &["cap", "show"]).await;

    let month: String = sqlx::query_scalar(
        "select to_char(now() at time zone 'UTC', 'YYYY-MM') || '-01 00:00:00 UTC'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        out,
        format!(
            "month from {month}\n\
             spending cap: $20.00 (20000000 millionths)\n\
             spent: $1.250001 (1250001 millionths)\n\
             remaining: $18.749999 (18749999 millionths)\n"
        )
    );
    let status = done(&pool, &["status"]).await;
    let line = "spending this month: $1.250001 (1250001 millionths) of the $20.00 \
                (20000000 millionths) cap\n";
    assert!(status.contains(line), "{status}");
}

#[sqlx::test(migrations = false)]
async fn spending_above_the_cap_leaves_nothing_and_says_by_how_much(pool: PgPool) {
    migrated_with_boss(&pool).await;
    set(&pool, "20").await;
    spend(&pool, 5_000_000).await;
    set(&pool, "5").await;
    let out = done(&pool, &["cap", "show"]).await;
    assert!(out.ends_with("remaining: $0.00 (0 millionths)\n"), "{out}");
    set(&pool, "3").await;

    let out = done(&pool, &["cap", "show"]).await;

    assert!(out.contains("remaining: $0.00 (0 millionths)\n"), "{out}");
    assert!(
        out.contains("over the cap by $2.00 (2000000 millionths)\n"),
        "{out}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_cap_that_stops_spending_says_so_before_the_write(pool: PgPool) {
    const LOWER: &str = "taken back at once";
    const STOPS: &str = "THIS STOPS all further model and paid actions this month";
    migrated_with_boss(&pool).await;
    set(&pool, "20").await;
    spend(&pool, 5_000_000).await;

    for (amount, stops) in [("4.99", true), ("5", true), ("5.01", false)] {
        let output = refused(&pool, &["cap", "set", amount], "add --yes").await;
        assert_eq!(output.out.contains(STOPS), stops, "{amount}: {output:?}");
        assert!(!output.out.contains("sending"), "{output:?}");
    }
    assert_eq!(caps(&pool).await, [20_000_000]);

    let out = set(&pool, "4").await;
    assert!(out.contains(LOWER), "{out}");
    assert!(!set(&pool, "4").await.contains(LOWER), "{out}");
    let (before, after) = out.split_once("sending\n").unwrap();
    assert!(before.contains(STOPS), "{out}");
    assert!(after.starts_with("done.\n"), "{out}");
    assert!(after.contains("spending cap: $4.00"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn old_and_new_are_shown_before_a_cap_is_written(pool: PgPool) {
    migrate(&pool).await;

    let first = set(&pool, "10").await;
    let (before, _) = first.split_once("sending\n").unwrap();
    assert!(before.contains("old cap: none set"), "{first}");
    assert!(before.contains("new cap: $10.00"), "{first}");

    let raised = set(&pool, "300.00").await;
    let (before, after) = raised.split_once("sending\n").unwrap();
    assert!(before.contains("old cap: $10.00 (10000000"), "{raised}");
    assert!(before.contains("new cap: $300.00 (300000000"), "{raised}");
    assert!(!before.contains("THIS STOPS"), "{raised}");
    assert!(after.contains("spending cap: $300.00"), "{raised}");
    assert_eq!(caps(&pool).await, [10_000_000, 300_000_000]);
}

#[sqlx::test(migrations = false)]
async fn an_amount_that_is_not_one_is_refused(pool: PgPool) {
    migrate(&pool).await;

    for amount in ["", "ten", "-1", "1.005", "1e2", "0", "$5"] {
        let output = tool(&pool, &["cap", "set", amount, "--yes"]).await;
        assert_eq!(output.code, USAGE, "{amount}: {output:?}");
    }
    let output = tool(&pool, &["cap", "set", "300.01", "--yes"]).await;
    assert_eq!(output.code, USAGE, "{output:?}");
    let why = "the cap is at most 300.00, the organisation's whole monthly limit";
    assert!(output.err.contains(why), "{output:?}");
    assert_eq!(caps(&pool).await, [0i64; 0]);
}

#[sqlx::test(migrations = false)]
async fn a_cap_kept_waiting_is_reported_as_not_written(pool: PgPool) {
    migrate(&pool).await;
    set(&pool, "1").await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("select only_row from geekofio.spending_total for update")
        .fetch_all(&mut *holder)
        .await
        .unwrap();

    let output = tool(&pool, &["cap", "set", "2", "--yes"]).await;

    assert_eq!(output.code, REFUSED, "{output:?}");
    assert_eq!(
        output.err,
        "the database is busy: nothing was written, run it again\n"
    );
    holder.rollback().await.unwrap();
    assert_eq!(caps(&pool).await, [1_000_000]);
    set(&pool, "2").await;
}

#[sqlx::test(migrations = false)]
async fn a_read_kept_waiting_says_nothing_of_writing(pool: PgPool) {
    migrate(&pool).await;
    set(&pool, "1").await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.spending_total in access exclusive mode")
        .execute(&mut *holder)
        .await
        .unwrap();
    let setup = Setup {
        lock_timeout: Duration::from_millis(500),
        ..Setup::default()
    };

    let output = tool_setup(setup, &pool, &["cap", "show"]).await;

    assert_eq!(output.code, REFUSED, "{output:?}");
    assert_eq!(
        output.err,
        "the spending could not be read: the database is busy\n"
    );
}

#[sqlx::test(migrations = false)]
async fn a_write_that_fails_is_not_claimed_either_way(pool: PgPool) {
    migrate(&pool).await;
    plant(&pool, "spending_cap", "raise exception 'planted';").await;

    let output = tool(&pool, &["cap", "set", "2", "--yes"]).await;

    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("may or may not"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_cap_that_cannot_be_read_back_is_still_reported_as_written(pool: PgPool) {
    migrate(&pool).await;
    blind_after(&pool, "spending_cap", "spending_total").await;

    let output = tool(&pool, &["cap", "set", "2", "--yes"]).await;

    assert_written_unconfirmed(&output);
    assert!(output.out.ends_with("sending\ndone.\n"), "{output:?}");
    assert!(!output.err.contains("nothing was written"), "{output:?}");
    assert_eq!(caps(&pool).await, [2_000_000]);
}

#[sqlx::test(migrations = false)]
async fn a_cap_that_reads_back_as_another_is_not_confirmed(pool: PgPool) {
    migrate(&pool).await;
    // Sorts after the store's own trigger, so it has the last word.
    run(
        &pool,
        "create function public.other() returns trigger language plpgsql security definer as
           $$ begin update geekofio.spending_total set cap_micros = 7; return null; end $$;
         create trigger zzz after insert on geekofio.spending_cap
           for each row execute function public.other()",
    )
    .await;

    let output = tool(&pool, &["cap", "set", "2", "--yes"]).await;

    assert!(output.err.starts_with("THE WRITE WAS MADE."), "{output:?}");
    let now = "the cap in force now reads $0.000007 (7 millionths)";
    assert!(output.err.contains(now), "{output:?}");
    assert!(!output.out.contains("spending cap:"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_month_ahead_of_the_clock_is_not_trusted(pool: PgPool) {
    migrate(&pool).await;
    set(&pool, "1").await;
    run(
        &pool,
        "update geekofio.spending_total set month = month + interval '1 year'",
    )
    .await;

    untrusted(&pool, &["cap", "show"], "the spending could not be read").await;
    untrusted(&pool, &["cap", "set", "2", "--yes"], "could not be read").await;
    assert_eq!(caps(&pool).await, [1_000_000]);
    let output = untrusted(&pool, &["status"], "could not be read").await;
    let line = "spending this month: unavailable, see the error\n";
    assert!(output.out.contains(line), "{output:?}");
    assert!(
        output.out.contains("forbidden since check-in: 0"),
        "{output:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn another_role_neither_reads_nor_sets_it(pool: PgPool) {
    migrate(&pool).await;
    let before = rows(&pool).await;
    let lines = [
        &["cap", "show"][..],
        &["cap", "set", "1", "--yes"],
        &["flagged"],
    ];
    for line in lines {
        let output = tool_with("set role geekofio_gateway", &url(&pool), line).await;
        assert_eq!(output.code, UNTRUSTED, "{output:?}");
        assert!(output.err.contains("nothing is done"), "{output:?}");
        assert_eq!(output.out, "", "{output:?}");
    }
    assert_eq!(rows(&pool).await, before);
    for line in lines {
        done(&pool, line).await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_cap_that_is_never_read_back_is_still_reported_as_written(pool: PgPool) {
    migrate(&pool).await;
    // The spending is read at once before the cap is written, and slowly after it.
    sqlx::raw_sql(
        "alter table geekofio.spending_total enable row level security;
         create policy stall on geekofio.spending_total for select to geekofio_steward using (
             case when exists (select from geekofio.spending_cap)
                  then pg_sleep(8) is null else true end)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let setup = Setup {
        command_timeout: Duration::from_secs(3),
        ..Setup::default()
    };

    let output = tool_setup(setup, &pool, &["cap", "set", "2", "--yes"]).await;

    assert_eq!(output.code, DONE, "{output:?}");
    assert!(output.err.starts_with("THE WRITE WAS MADE."), "{output:?}");
    assert_eq!(caps(&pool).await, [2_000_000]);
}
