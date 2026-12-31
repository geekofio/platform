//! What the monthly cap refuses, what counts toward it, and what `spending` reports.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::{check_in, migrate, session};
use geekofio_store::ledger::{self, LedgerError};
use sqlx::PgPool;

const LEASE_MIGRATION: &str = include_str!("../migrations/0001_lease.sql");
const LEDGER_MIGRATION: &str = include_str!("../migrations/0003_ledger.sql");
const AGENT_MIGRATION: &str = include_str!("../migrations/0005_agents.sql");
const CAP_MIGRATION: &str = include_str!("../migrations/0010_spending_cap.sql");

const CAP_SET: &str = "spending_cap_set";
const EXCEEDED: &str = "spending_cap_not_exceeded";

/// `root` holds 100 micros and no cap is set.
async fn funded_uncapped(pool: PgPool) -> Books {
    let books = uncapped(pool).await;
    ledger::fund(&books.steward, "root", micros(100), "", None)
        .await
        .unwrap();
    books
}

fn cost(amount: i64) -> String {
    insert("cost", "root", "cost", &amount.to_string())
}

fn assert_no_cap<T: std::fmt::Debug>(result: Result<T, LedgerError>) {
    assert!(matches!(result, Err(LedgerError::NoCap)), "{result:?}");
}

fn assert_exceeds<T: std::fmt::Debug>(result: Result<T, LedgerError>) {
    assert!(
        matches!(result, Err(LedgerError::CapExceeded)),
        "{result:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn with_no_cap_every_cost_is_refused(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    let gateway = &books.gateway;

    assert_no_cap(ledger::record_cost(gateway, "root", micros(1), "").await);
    refused(gateway, cost(1), CHECK_VIOLATION, Some(CAP_SET)).await;
    assert_no_cap(ledger::spending(gateway).await);
    assert_no_cap(ledger::spending(&books.steward).await);
    assert_eq!(held(gateway, "root").await, 100);
    assert_eq!(assert_balanced(&books.owner).await, 1);

    ledger::set_cap(&books.steward, micros(1)).await.unwrap();
    ledger::record_cost(gateway, "root", micros(1), "")
        .await
        .unwrap();
    assert_eq!(spent(&books).await, 1);
}

#[sqlx::test(migrations = false)]
async fn costs_reach_the_cap_exactly_and_not_a_millionth_more(pool: PgPool) {
    let books = uncapped(pool).await;
    let gateway = &books.gateway;
    ledger::fund(&books.steward, "root", micros(1000), "month", None)
        .await
        .unwrap();
    ledger::set_cap(&books.steward, micros(250)).await.unwrap();

    for _ in 0..2 {
        ledger::record_cost(gateway, "root", micros(100), "model")
            .await
            .unwrap();
    }
    assert_exceeds(ledger::record_cost(gateway, "root", micros(51), "").await);
    ledger::record_cost(gateway, "root", micros(50), "cloud")
        .await
        .unwrap();
    assert_exceeds(ledger::record_cost(gateway, "root", micros(1), "").await);
    refused(gateway, cost(1), CHECK_VIOLATION, Some(EXCEEDED)).await;

    let spending = ledger::spending(gateway).await.unwrap();
    assert_eq!((spending.cap_micros, spending.spent_micros), (250, 250));
    assert_eq!(ledger::spending(&books.steward).await.unwrap(), spending);
    let month: bool = sqlx::query_scalar(
        "select to_timestamp($1) = date_trunc('month', clock_timestamp(), 'UTC')",
    )
    .bind(
        spending
            .month
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64(),
    )
    .fetch_one(&books.owner)
    .await
    .unwrap();
    assert!(month, "{spending:?}");
    assert_eq!(held(gateway, "root").await, 750);
    assert_eq!(held(gateway, "cost").await, 250);
    assert_eq!(assert_balanced(&books.owner).await, 4);
}

#[sqlx::test(migrations = false)]
async fn an_overdraw_within_the_cap_is_still_an_overdraw_and_counts_nothing(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    cap(&books, 500).await;

    assert_overdraws(ledger::record_cost(&books.gateway, "root", micros(101), "").await);
    assert_eq!(spent(&books).await, 0);
    ledger::record_cost(&books.gateway, "root", micros(100), "")
        .await
        .unwrap();
    assert_eq!(spent(&books).await, 100);
}

#[sqlx::test(migrations = false)]
async fn the_rows_of_one_statement_count_together(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    cap(&books, 50).await;
    let two = |amount: i64| {
        let (root, sink) = (id("root"), id("cost"));
        format!(
            "insert into geekofio.ledger_transaction
                 (kind, from_account_id, to_account_id, amount_micros, memo)
             values ('cost', {root}, {sink}, {amount}, ''), ('cost', {root}, {sink}, {amount}, '')"
        )
    };

    refused(&books.gateway, two(26), CHECK_VIOLATION, Some(EXCEEDED)).await;
    assert_eq!(spent(&books).await, 0);
    ok(&books.gateway, two(25)).await;
    assert_eq!(spent(&books).await, 50);
}

#[sqlx::test(migrations = false)]
async fn a_new_cap_holds_from_then_on_and_changes_nothing_recorded(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    let gateway = &books.gateway;
    cap(&books, 80).await;
    ledger::record_cost(gateway, "root", micros(40), "")
        .await
        .unwrap();

    for lower in [39, 40, 0] {
        cap(&books, lower).await;
        assert_exceeds(ledger::record_cost(gateway, "root", micros(1), "").await);
        let spending = ledger::spending(gateway).await.unwrap();
        assert_eq!((spending.cap_micros, spending.spent_micros), (lower, 40));
    }
    assert_eq!(assert_balanced(&books.owner).await, 2);

    cap(&books, 41).await;
    assert_exceeds(ledger::record_cost(gateway, "root", micros(2), "").await);
    ledger::record_cost(gateway, "root", micros(1), "")
        .await
        .unwrap();
    assert_eq!(spent(&books).await, 41);

    let history: Vec<i64> =
        sqlx::query_scalar("select micros from geekofio.spending_cap order by id")
            .fetch_all(gateway)
            .await
            .unwrap();
    assert_eq!(history, [80, 39, 40, 0, 41]);
}

#[sqlx::test(migrations = false)]
async fn the_last_row_of_an_insert_is_the_cap(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    ok(
        &books.steward,
        "insert into geekofio.spending_cap (micros) values (90), (5)",
    )
    .await;
    assert_eq!(
        ledger::spending(&books.gateway).await.unwrap().cap_micros,
        5
    );
}

#[sqlx::test(migrations = false)]
async fn a_cap_is_a_whole_number_of_millionths_from_zero(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    let set = |value: &str| format!("insert into geekofio.spending_cap (micros) values ({value})");

    refused(
        &books.steward,
        set("-1"),
        CHECK_VIOLATION,
        Some("spending_cap_not_negative"),
    )
    .await;
    refused(&books.steward, set("null"), NOT_NULL_VIOLATION, None).await;
    refused(
        &books.steward,
        set("9223372036854775808"),
        OUT_OF_RANGE,
        None,
    )
    .await;
    // None of those became the cap.
    assert_no_cap(ledger::spending(&books.gateway).await);

    ledger::set_cap(&books.steward, micros(i64::MAX))
        .await
        .unwrap();
    assert_eq!(
        ledger::spending(&books.gateway).await.unwrap().cap_micros,
        i64::MAX
    );
    for amount in [0, -1] {
        refused(
            &books.gateway,
            cost(amount),
            CHECK_VIOLATION,
            Some("ledger_transaction_amount_positive"),
        )
        .await;
    }
    assert_eq!(spent(&books).await, 0);
}

#[sqlx::test(migrations = false)]
async fn only_costs_count_and_only_costs_are_capped(pool: PgPool) {
    let books = uncapped(pool).await;
    let gateway = &books.gateway;
    let everything_else = async || {
        ledger::fund(&books.steward, "root", micros(100), "", None)
            .await
            .unwrap();
        ledger::delegate(gateway, "root", "a", micros(60), "", None)
            .await
            .unwrap();
        ledger::give_back(gateway, "a", "root", micros(10), "", None)
            .await
            .unwrap();
        ledger::record_simulated_pay(gateway, "a", micros(50), "", None)
            .await
            .unwrap();
    };

    everything_else().await;
    cap(&books, 0).await;
    everything_else().await;
    assert_eq!(spent(&books).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_cost_past_bigint_is_over_the_cap_and_the_total_never_wraps(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    cap(&books, i64::MAX).await;
    ledger::record_cost(&books.gateway, "root", micros(1), "")
        .await
        .unwrap();
    assert_exceeds(ledger::record_cost(&books.gateway, "root", micros(i64::MAX), "").await);
    assert_eq!(spent(&books).await, 1);

    // The cost sink's balance stops a real total here, so the owner writes one.
    ok(
        &books.owner,
        "update geekofio.spending_total set total_micros = 9223372036854775806",
    )
    .await;
    refused(&books.gateway, cost(2), CHECK_VIOLATION, Some(EXCEEDED)).await;
    ok(&books.gateway, cost(1)).await;
    assert_eq!(spent(&books).await, i64::MAX);
    refused(&books.gateway, cost(1), CHECK_VIOLATION, Some(EXCEEDED)).await;
    assert_eq!(spent(&books).await, i64::MAX);
}

#[sqlx::test(migrations = false)]
async fn a_replica_session_is_capped_too(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    let replica = session(&books.owner, "set session_replication_role = replica").await;

    refused(&replica, cost(1), CHECK_VIOLATION, Some(CAP_SET)).await;
    ok(
        &replica,
        "insert into geekofio.spending_cap (micros) values (5)",
    )
    .await;
    refused(&replica, cost(6), CHECK_VIOLATION, Some(EXCEEDED)).await;
    ok(&replica, cost(5)).await;
    assert_eq!(spent(&books).await, 5);
}

#[sqlx::test(migrations = false)]
async fn absent_data_refuses(pool: PgPool) {
    let books = funded_uncapped(pool).await;
    let gateway = &books.gateway;
    cap(&books, 50).await;

    ok(
        &books.owner,
        "alter table geekofio.spending_total alter column total_micros drop not null;
         update geekofio.spending_total set total_micros = null",
    )
    .await;
    refused(gateway, cost(1), CHECK_VIOLATION, Some(EXCEEDED)).await;
    let result = ledger::spending(gateway).await;
    assert!(matches!(result, Err(LedgerError::Time)), "{result:?}");

    // A total with no month cannot say which month it counts.
    ok(
        &books.owner,
        "update geekofio.spending_total set total_micros = 0;
         alter table geekofio.spending_total alter column month drop not null;
         update geekofio.spending_total set month = null",
    )
    .await;
    let cost_with_no_month = ledger::record_cost(gateway, "root", micros(1), "").await;
    assert!(
        matches!(cost_with_no_month, Err(LedgerError::Time)),
        "{cost_with_no_month:?}"
    );
    let result = ledger::spending(gateway).await;
    assert!(matches!(result, Err(LedgerError::Time)), "{result:?}");

    ok(&books.owner, "delete from geekofio.spending_total").await;
    assert_no_cap(ledger::record_cost(gateway, "root", micros(1), "").await);
    assert_no_cap(ledger::spending(gateway).await);
    assert_eq!(assert_balanced(&books.owner).await, 1);
}

/// The migration counts from the first instant of the month in UTC, whatever zone runs it.
#[sqlx::test(migrations = false)]
async fn the_migration_counts_what_this_month_already_spent(pool: PgPool) {
    ok(&pool, LEASE_MIGRATION).await;
    ok(&pool, LEDGER_MIGRATION).await;
    ok(&pool, AGENT_MIGRATION).await;
    check_in(&pool, common::DAY).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    // The schema as it stood then counted cents, and opened no account by itself.
    let root = "insert into geekofio.agent (uid, expires_at)
                values ('root', now() + interval '1 day')";
    ok(&pool, root).await;
    ok(
        &gateway,
        "insert into geekofio.ledger_account (agent_uid) values ('root')",
    )
    .await;
    let in_cents = |sql: String| sql.replace("amount_micros", "amount_cents");
    ok(&steward, in_cents(insert("fund", "funding", "root", "100"))).await;
    for (amount, at) in [
        (20, "2099-12-31 23:59:59.999999+00"),
        (7, "2100-01-01 00:00:00+00"),
        (2, "2100-01-31 09:00:00+00"),
    ] {
        let stamped = in_cents(cost(amount))
            .replace("memo)", "memo, recorded_at)")
            .replace("'raw')", &format!("'raw', '{at}')"));
        ok(&pool, stamped).await;
    }
    // Not a cost, and inside the month the migration counts.
    let pay = in_cents(insert("simulated_pay", "root", "simulated_pay", "11"))
        .replace("memo)", "memo, recorded_at)")
        .replace("'raw')", "'raw', '2100-01-15 00:00:00+00')");
    ok(&pool, pay).await;
    // Late in January by UTC, and already February fourteen hours ahead.
    ok(
        &pool,
        "alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
         create function pg_catalog.clock_timestamp() returns timestamptz
           language sql as $$ select timestamptz '2100-01-31 23:00:00+00' $$",
    )
    .await;
    let east = session(&pool, "set timezone = 'Pacific/Kiritimati'").await;

    ok(&east, CAP_MIGRATION).await;

    let month: bool =
        sqlx::query_scalar("select month = '2100-01-01 00:00:00+00' from geekofio.spending_total")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(month);
    ok(
        &steward,
        "insert into geekofio.spending_cap (cents) values (10)",
    )
    .await;
    let spent: i64 = sqlx::query_scalar("select total_cents from geekofio.spending_total")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(spent, 9);
    let exceeding = in_cents(cost(2));
    refused(&gateway, exceeding, CHECK_VIOLATION, Some(EXCEEDED)).await;
    ok(&gateway, in_cents(cost(1))).await;
}

#[sqlx::test(migrations = false)]
async fn a_fresh_database_has_no_cap_and_nothing_spent(pool: PgPool) {
    migrate(&pool).await;
    let row: (i64, Option<i64>, i64) = sqlx::query_as(
        "select count(*), max(cap_micros), max(total_micros) from geekofio.spending_total",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, (1, None, 0));
    let caps: i64 = sqlx::query_scalar("select count(*) from geekofio.spending_cap")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(caps, 0);
}
