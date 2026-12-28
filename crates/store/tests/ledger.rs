//! The Rust API, and readers that fail rather than guess.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use books::*;
use common::{code, migrate, session};
use geekofio_store::ledger::{self, Account, Cents, LedgerError};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const HOUR: Duration = Duration::from_secs(3600);

fn state<T: std::fmt::Debug>(result: Result<T, LedgerError>) -> String {
    match result {
        Err(LedgerError::Database(error)) => code(&error).unwrap_or_else(|| error.to_string()),
        other => panic!("{other:?}"),
    }
}

fn assert_unknown<T: std::fmt::Debug>(result: Result<T, LedgerError>) {
    assert!(
        matches!(result, Err(LedgerError::UnknownAccount)),
        "{result:?}"
    );
}

#[test]
fn an_amount_is_at_least_one_cent() {
    for refused in [0, -1, i64::MIN] {
        assert!(matches!(Cents::new(refused), Err(LedgerError::NotPositive)));
    }
    for amount in [1, i64::MAX] {
        assert_eq!(Cents::new(amount).unwrap().get(), amount);
    }
}

#[sqlx::test(migrations = false)]
async fn each_call_records_its_kind_amount_and_memo(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;

    ledger::delegate(gateway, "root", "a", cents(40), "d")
        .await
        .unwrap();
    ledger::give_back(gateway, "a", "root", cents(3), "r")
        .await
        .unwrap();
    ledger::record_cost(gateway, "a", cents(7), "c")
        .await
        .unwrap();
    ledger::record_simulated_pay(gateway, "a", cents(11), "p")
        .await
        .unwrap();

    let rows: Vec<(String, i64, String)> = sqlx::query_as(
        "select kind, amount_cents, memo from geekofio.ledger_transaction order by id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap();
    let row = |kind: &str, amount, memo: &str| (kind.to_owned(), amount, memo.to_owned());
    assert_eq!(
        rows,
        [
            row("fund", 100, "month"),
            row("delegate", 40, "d"),
            row("return", 3, "r"),
            row("cost", 7, "c"),
            row("simulated_pay", 11, "p"),
        ]
    );
    for (name, holds) in [
        ("funding", -100),
        ("root", 63),
        ("a", 19),
        ("b", 0),
        ("cost", 7),
        ("simulated_pay", 11),
    ] {
        assert_eq!(held(gateway, name).await, holds, "{name}");
        assert_eq!(held(&books.steward, name).await, holds, "{name}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_refusal_that_is_not_an_overdraw_says_so(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    let long = "x".repeat(201);

    for (result, sqlstate) in [
        (
            ledger::record_cost(gateway, "root", cents(1), &long).await,
            CHECK_VIOLATION,
        ),
        (
            ledger::delegate(gateway, "a", "c", cents(1), "").await,
            CHECK_VIOLATION,
        ),
        (
            ledger::open_account(gateway, "root").await,
            UNIQUE_VIOLATION,
        ),
        (
            ledger::record_cost(&books.steward, "root", cents(1), "").await,
            PERMISSION_DENIED,
        ),
    ] {
        assert_eq!(state(result), sqlstate);
    }
}

#[sqlx::test(migrations = false)]
async fn a_name_with_no_account_is_an_error(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    let one = cents(1);

    assert_unknown(ledger::balance(gateway, Account::Agent("nobody")).await);
    let unregistered = ledger::open_account(gateway, "nobody").await;
    assert!(
        matches!(unregistered, Err(LedgerError::Unregistered)),
        "{unregistered:?}"
    );
    // A registered agent whose parent has no account yet.
    register(&books.owner, "d", Some("root")).await;
    register(&books.owner, "e", Some("d")).await;
    assert_unknown(ledger::open_account(gateway, "e").await);
    assert_unknown(ledger::fund(&books.steward, "nobody", one, "").await);
    assert_unknown(ledger::delegate(gateway, "root", "nobody", one, "").await);
    assert_unknown(ledger::delegate(gateway, "nobody", "a", one, "").await);
    assert_unknown(ledger::give_back(gateway, "a", "nobody", one, "").await);
    assert_unknown(ledger::record_cost(gateway, "nobody", one, "").await);
    assert_unknown(ledger::record_simulated_pay(gateway, "nobody", one, "").await);
    assert_unknown(ledger::balance(gateway, Account::Agent("x")).await);
    assert_eq!(assert_balanced(&books.owner).await, 1);
}

#[sqlx::test(migrations = false)]
async fn spend_counts_cost_from_the_given_moment(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    assert_eq!(ledger::spent_since(gateway, UNIX_EPOCH).await.unwrap(), 0);

    ledger::record_cost(gateway, "root", cents(7), "")
        .await
        .unwrap();
    ledger::record_simulated_pay(gateway, "root", cents(5), "")
        .await
        .unwrap();
    ledger::delegate(gateway, "root", "a", cents(20), "")
        .await
        .unwrap();
    ledger::record_cost(gateway, "a", cents(2), "")
        .await
        .unwrap();

    let stamps: Vec<i64> = sqlx::query_scalar(
        "select (extract(epoch from recorded_at) * 1000000)::int8
           from geekofio.ledger_transaction where kind = 'cost' order by id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap();
    let at = |micros: i64| UNIX_EPOCH + Duration::from_micros(micros.try_into().unwrap());
    let tick = Duration::from_micros(1);
    for (since, total) in [
        (UNIX_EPOCH, 9),
        (at(stamps[0]), 9),
        (at(stamps[0]) + tick, 2),
        (at(stamps[1]), 2),
        (at(stamps[1]) + tick, 0),
        (SystemTime::now() + HOUR, 0),
    ] {
        assert_eq!(
            ledger::spent_since(gateway, since).await.unwrap(),
            total,
            "{since:?}"
        );
    }
    for since in [UNIX_EPOCH - tick, UNIX_EPOCH + Duration::MAX / 2] {
        let result = ledger::spent_since(gateway, since).await;
        assert!(matches!(result, Err(LedgerError::Time)), "{result:?}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_transaction_is_stamped_when_it_is_recorded(pool: PgPool) {
    let books = funded(pool).await;
    let mut transaction = books.gateway.begin().await.unwrap();
    sqlx::query("select pg_sleep(1)")
        .execute(&mut *transaction)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(insert("cost", "root", "cost", "1")))
        .execute(&mut *transaction)
        .await
        .unwrap();
    let late: bool = sqlx::query_scalar(
        "select recorded_at - now() >= interval '1 second'
           from geekofio.ledger_transaction where kind = 'cost'",
    )
    .fetch_one(&mut *transaction)
    .await
    .unwrap();
    assert!(late);
}

/// Every reader fails with this SQLSTATE.
async fn assert_unreadable(pool: &PgPool, sqlstate: &str) {
    assert_eq!(state(ledger::balance(pool, Account::Cost).await), sqlstate);
    assert_eq!(state(ledger::spent_since(pool, UNIX_EPOCH).await), sqlstate);
}

#[sqlx::test(migrations = false)]
async fn a_reader_with_no_tables_or_no_grant_gets_an_error(pool: PgPool) {
    // undefined_table
    assert_unreadable(&pool, "42P01").await;

    migrate(&pool).await;
    assert_eq!(ledger::balance(&pool, Account::Cost).await.unwrap(), 0);
    let stranger = session(&pool, "set role pg_monitor").await;
    assert_unreadable(&stranger, PERMISSION_DENIED).await;
}

#[sqlx::test(migrations = false)]
async fn an_unreachable_database_is_an_error(pool: PgPool) {
    let nowhere = pool.connect_options().as_ref().clone().port(1);
    let unreachable = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy_with(nowhere);

    for error in [
        ledger::balance(&unreachable, Account::Cost).await,
        ledger::spent_since(&unreachable, UNIX_EPOCH).await,
    ] {
        assert!(
            matches!(
                error,
                Err(LedgerError::Database(
                    sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut
                ))
            ),
            "{error:?}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_null_is_an_error_and_not_a_smaller_total(pool: PgPool) {
    let books = funded(pool).await;
    ledger::record_cost(&books.gateway, "root", cents(7), "")
        .await
        .unwrap();
    ledger::record_cost(&books.gateway, "root", cents(2), "")
        .await
        .unwrap();

    // A row with no time counts whenever the total is taken from.
    ok(
        &books.owner,
        "alter table geekofio.ledger_transaction alter column recorded_at drop not null;
         update geekofio.ledger_transaction set recorded_at = null where amount_cents = 2",
    )
    .await;
    let later = SystemTime::now() + HOUR;
    assert_eq!(ledger::spent_since(&books.gateway, later).await.unwrap(), 2);

    ok(
        &books.owner,
        "alter table geekofio.ledger_transaction alter column amount_cents drop not null;
         update geekofio.ledger_transaction set amount_cents = null where amount_cents = 2;
         alter table geekofio.ledger_account alter column balance drop not null;
         update geekofio.ledger_account set balance = null where kind = 'cost'",
    )
    .await;
    let spent = ledger::spent_since(&books.gateway, UNIX_EPOCH).await;
    let balance = ledger::balance(&books.gateway, Account::Cost).await;
    for result in [spent, balance] {
        assert!(
            matches!(
                result,
                Err(LedgerError::Database(sqlx::Error::ColumnDecode { .. }))
            ),
            "{result:?}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_total_past_bigint_is_an_error(pool: PgPool) {
    let books = tree(pool).await;
    // The sinks' balances stop a total this large, so it takes the owner to make one.
    ok(
        &books.owner,
        "alter table geekofio.ledger_transaction disable trigger all",
    )
    .await;
    let most = insert("cost", "root", "cost", "9223372036854775807");
    ok(&books.owner, most).await;
    assert_eq!(
        ledger::spent_since(&books.gateway, UNIX_EPOCH)
            .await
            .unwrap(),
        i64::MAX
    );
    ok(&books.owner, insert("cost", "root", "cost", "1")).await;

    assert_eq!(
        state(ledger::spent_since(&books.gateway, UNIX_EPOCH).await),
        OUT_OF_RANGE
    );
}
