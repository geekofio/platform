//! A month is a calendar month in UTC, by the database's clock when the cost is written.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, UNIX_EPOCH};

use books::*;
use common::session;
use geekofio_store::ledger::{self, LedgerError, Spending};
use sqlx::PgPool;

/// Replaces the built-in clock in this test's own database with a table the test sets.
const CLOCK: &str = "
    create table public.fake_clock (at timestamptz not null);
    insert into public.fake_clock values ('2100-01-31 23:59:00+00');
    grant select on public.fake_clock to public;
    alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
    create function pg_catalog.clock_timestamp() returns timestamptz
      language sql as $$ select at from public.fake_clock $$
";

/// 2100-01-01 and 2100-02-01, UTC.
const JANUARY: u64 = 4_102_444_800;
const FEBRUARY: u64 = JANUARY + 31 * 24 * 60 * 60;

/// `root` and `other` hold 1000 micros each, the cap is 100, and it is late January 2100.
async fn january(pool: PgPool) -> Books {
    let books = tree(pool).await;
    for agent in ["root", "other"] {
        ledger::fund(&books.owner, agent, micros(1000), "", None)
            .await
            .unwrap();
    }
    cap(&books, 100).await;
    ok(&books.owner, CLOCK).await;
    keep_balances(&books.owner).await;
    books
}

async fn at(books: &Books, time: &str) {
    ok(
        &books.owner,
        format!("update public.fake_clock set at = '{time}'"),
    )
    .await;
}

fn month(start: u64, spent: i64) -> Spending {
    Spending {
        cap_micros: 100,
        spent_micros: spent,
        month: UNIX_EPOCH + Duration::from_secs(start),
    }
}

async fn assert_spending(books: &Books, expected: Spending) {
    assert_eq!(ledger::spending(&books.gateway).await.unwrap(), expected);
}

async fn spend(books: &Books, amount: i64) -> Result<(), LedgerError> {
    ledger::record_cost(&books.gateway, "root", micros(amount), "").await
}

/// The months the recorded costs are stamped in, oldest row first.
async fn stamps(books: &Books) -> Vec<String> {
    sqlx::query_scalar(
        "select to_char(recorded_at at time zone 'UTC', 'YYYY-MM-DD HH24:MI')
           from geekofio.ledger_transaction where kind = 'cost' order by id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_new_month_starts_from_nothing(pool: PgPool) {
    let books = january(pool).await;
    spend(&books, 100).await.unwrap();
    assert_spending(&books, month(JANUARY, 100)).await;
    let full = spend(&books, 1).await;
    assert!(matches!(full, Err(LedgerError::CapExceeded)), "{full:?}");

    at(&books, "2100-02-01 00:00:00+00").await;
    // Read before anything is written in the new month.
    assert_spending(&books, month(FEBRUARY, 0)).await;
    let over = spend(&books, 101).await;
    assert!(matches!(over, Err(LedgerError::CapExceeded)), "{over:?}");
    spend(&books, 100).await.unwrap();
    assert_spending(&books, month(FEBRUARY, 100)).await;
    assert_eq!(
        stamps(&books).await,
        ["2100-01-31 23:59", "2100-02-01 00:00"]
    );
}

#[sqlx::test(migrations = false)]
async fn a_month_adds_up_across_its_days(pool: PgPool) {
    let books = january(pool).await;
    at(&books, "2100-01-01 00:00:00+00").await;
    spend(&books, 60).await.unwrap();
    at(&books, "2100-01-31 23:59:59.999999+00").await;
    let over = spend(&books, 41).await;
    assert!(matches!(over, Err(LedgerError::CapExceeded)), "{over:?}");
    spend(&books, 40).await.unwrap();
    assert_spending(&books, month(JANUARY, 100)).await;
}

#[sqlx::test(migrations = false)]
async fn a_cost_that_waits_into_the_next_month_counts_there(pool: PgPool) {
    let books = january(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;

    let mut first = spenders.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(insert("cost", "root", "cost", "60")))
        .execute(&mut *first)
        .await
        .unwrap();
    // The second begins its transaction and its insert in January.
    let second = ledger::record_cost(&spenders, "other", micros(60), "");
    let turn = async {
        until_blocked(&books.owner).await;
        at(&books, "2100-02-01 00:00:05+00").await;
        first.commit().await.unwrap();
    };
    let (second, ()) = tokio::join!(second, turn);

    second.unwrap();
    assert_eq!(
        stamps(&books).await,
        ["2100-01-31 23:59", "2100-02-01 00:00"]
    );
    assert_spending(&books, month(FEBRUARY, 60)).await;
}

#[sqlx::test(migrations = false)]
async fn the_month_is_utcs_whatever_the_sessions_zone(pool: PgPool) {
    let books = january(pool).await;
    // Fourteen hours ahead, where it is already February.
    let east = session(
        &books.owner,
        "set role geekofio_gateway; set timezone = 'Pacific/Kiritimati'",
    )
    .await;

    ledger::record_cost(&east, "root", micros(7), "")
        .await
        .unwrap();

    assert_eq!(ledger::spending(&east).await.unwrap(), month(JANUARY, 7));
}

#[sqlx::test(migrations = false)]
async fn a_clock_behind_the_month_being_spent_refuses(pool: PgPool) {
    let books = january(pool).await;
    at(&books, "2100-02-01 00:00:00+00").await;
    spend(&books, 100).await.unwrap();

    at(&books, "2100-01-31 23:59:00+00").await;
    let cost = spend(&books, 1).await;
    assert!(matches!(cost, Err(LedgerError::Time)), "{cost:?}");
    refused(
        &books.gateway,
        insert("cost", "root", "cost", "1"),
        CHECK_VIOLATION,
        Some("spending_month_not_past"),
    )
    .await;
    let reading = ledger::spending(&books.gateway).await;
    assert!(matches!(reading, Err(LedgerError::Time)), "{reading:?}");

    // February's total is still there once the clock is back.
    at(&books, "2100-02-02 00:00:00+00").await;
    assert_spending(&books, month(FEBRUARY, 100)).await;
}

#[sqlx::test(migrations = false)]
async fn a_month_before_1970_is_an_error(pool: PgPool) {
    let books = january(pool).await;
    ok(
        &books.owner,
        "update geekofio.spending_total set month = '-infinity'",
    )
    .await;
    at(&books, "1960-01-15 00:00:00+00").await;

    let reading = ledger::spending(&books.gateway).await;
    assert!(matches!(reading, Err(LedgerError::Time)), "{reading:?}");
}

#[sqlx::test(migrations = false)]
async fn even_the_owner_cannot_choose_the_month_of_a_cost(pool: PgPool) {
    let books = january(pool).await;
    let backdated = insert("cost", "root", "cost", "1")
        .replace("memo)", "memo, recorded_at)")
        .replace("'raw')", "'raw', '2000-01-01')");

    ok(&books.owner, backdated).await;

    assert_eq!(stamps(&books).await, ["2100-01-31 23:59"]);
    assert_spending(&books, month(JANUARY, 1)).await;
}

/// The statement the owner runs after a wrong clock.
const REPAIR: &str = "
    update geekofio.spending_total
       set month = date_trunc('month', clock_timestamp(), 'UTC'),
           total_micros = (select coalesce(sum(amount_micros), 0) from geekofio.ledger_transaction
                           where kind = 'cost'
                             and recorded_at >= date_trunc('month', clock_timestamp(), 'UTC')),
           rolled = '-infinity'
";

#[sqlx::test(migrations = false)]
async fn the_owner_can_repair_a_month_left_ahead(pool: PgPool) {
    let books = january(pool).await;
    at(&books, "2100-02-01 00:00:00+00").await;
    spend(&books, 30).await.unwrap();
    at(&books, "2100-01-31 23:59:00+00").await;

    for role in [&books.gateway, &books.steward] {
        denied(role, REPAIR).await;
    }
    ok(&books.owner, REPAIR).await;

    // The cost stamped ahead was still spent, so it counts.
    assert_spending(&books, month(JANUARY, 30)).await;
    spend(&books, 70).await.unwrap();
    let over = spend(&books, 1).await;
    assert!(matches!(over, Err(LedgerError::CapExceeded)), "{over:?}");
}
