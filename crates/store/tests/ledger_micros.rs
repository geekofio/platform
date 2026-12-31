//! 0012 turns a database that counted cents into one that counts millionths of a dollar.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use agent::{activation, text};
use books::*;
use common::{code, session};
use geekofio_store::StoreError;
use geekofio_store::ledger::{self, LedgerError};
use sqlx::PgPool;
use sqlx::migrate::MigrateError;

/// The most cents that still fit once multiplied by 10000.
const MOST: i64 = 922_337_203_685_477;

const AMOUNTS: &str = "
    select kind, amount_cents from geekofio.ledger_transaction order by id
";
const BALANCES: &str = "
    select coalesce(agent_uid, kind), balance from geekofio.ledger_account order by id
";
const CAPS: &str = "
    select 'cap', cents from geekofio.spending_cap order by id
";
const TOTALS: &str = "
    select 'cap', cap_cents from geekofio.spending_total
     union all select 'spent', total_cents from geekofio.spending_total
";

/// Migrates as far as `version`, with the record where `migrate` keeps it.
async fn run_to(version: i64, pool: &PgPool) {
    let mut migrator = sqlx::migrate!();
    migrator.dangerous_set_table_name("geekofio_migrations._sqlx_migrations");
    migrator.run_to(version, pool).await.unwrap();
}

/// A database that stopped at 0011.
async fn before(pool: &PgPool) {
    ok(pool, "create schema geekofio_migrations").await;
    run_to(11, pool).await;
}

/// Every migration that takes a database with agents, which 0027 does not.
async fn upgrade(pool: &PgPool) {
    run_to(26, pool).await;
}

fn old_root(name: &str) -> String {
    format!(
        "insert into geekofio.agent (uid, expires_at)
         values ('{}', now() + interval '1 day')",
        text(name)
    )
}

fn old_child(name: &str, parent: &str) -> String {
    format!(
        "insert into geekofio.agent (uid, parent_id, expires_at)
         select '{}', p.id, p.expires_at from geekofio.agent p where p.uid = '{}'",
        text(name),
        text(parent)
    )
}

fn account(name: &str, parent: Option<&str>) -> String {
    let parent = parent.map_or("null".to_owned(), |parent| id(&text(parent)));
    format!(
        "insert into geekofio.ledger_account (agent_uid, parent_id) values ('{}', {parent})",
        text(name)
    )
}

fn old(kind: &str, from: &str, to: &str, amount: i64) -> String {
    insert(kind, from, to, &amount.to_string()).replace("amount_micros", "amount_cents")
}

/// Rows of every kind in cents, under `boss` over `lead`. `second` over `hand` over `finger`,
/// and `lead`'s own `aide`, have no account yet.
async fn in_cents(pool: &PgPool) {
    before(pool).await;
    for name in ["boss", "second"] {
        ok(pool, old_root(name)).await;
    }
    for (name, parent) in [
        ("lead", "boss"),
        ("hand", "second"),
        ("finger", "hand"),
        ("aide", "lead"),
    ] {
        ok(pool, old_child(name, parent)).await;
        ok(pool, activation(name)).await;
    }
    ok(pool, account("boss", None)).await;
    ok(pool, account("lead", Some("boss"))).await;
    let (boss, lead) = (text("boss"), text("lead"));
    ok(
        pool,
        "insert into geekofio.spending_cap (cents) values (7), (0), (100)",
    )
    .await;
    ok(pool, old("fund", "funding", &boss, 1000)).await;
    ok(pool, old("delegate", &boss, &lead, 300)).await;
    ok(pool, old("return", &lead, &boss, 25)).await;
    ok(pool, old("cost", &lead, "cost", 33)).await;
    ok(pool, old("cost", &boss, "cost", 7)).await;
    ok(pool, old("simulated_pay", &boss, "simulated_pay", 11)).await;
}

async fn read(pool: &PgPool, sql: &'static str) -> Vec<(String, i64)> {
    sqlx::query_as(sql).fetch_all(pool).await.unwrap()
}

/// Every stored amount, by the names the columns had in cents.
async fn everything(pool: &PgPool) -> Vec<Vec<(String, i64)>> {
    let mut stored = Vec::new();
    for sql in [AMOUNTS, BALANCES, CAPS, TOTALS] {
        stored.push(read(pool, sql).await);
    }
    stored
}

async fn everything_now(pool: &PgPool) -> Vec<Vec<(String, i64)>> {
    let mut stored = Vec::new();
    for sql in [
        "select kind, amount_micros from geekofio.ledger_transaction order by id",
        "select coalesce(agent_uid, kind), balance_micros from geekofio.ledger_account order by id",
        "select 'cap', micros from geekofio.spending_cap order by id",
        "select 'cap', cap_micros from geekofio.spending_total
          union all select 'spent', total_micros from geekofio.spending_total",
    ] {
        stored.push(read(pool, sql).await);
    }
    stored
}

fn multiplied(stored: Vec<Vec<(String, i64)>>) -> Vec<Vec<(String, i64)>> {
    stored
        .into_iter()
        .map(|rows| {
            rows.into_iter()
                .map(|(name, held)| (name, held * 10_000))
                .collect()
        })
        .collect()
}

#[sqlx::test(migrations = false)]
async fn every_stored_amount_is_ten_thousand_times_what_it_was(pool: PgPool) {
    in_cents(&pool).await;
    let was = everything(&pool).await;
    assert_eq!(was.iter().map(Vec::len).collect::<Vec<_>>(), [6, 5, 3, 2]);

    upgrade(&pool).await;

    let mut now = everything_now(&pool).await;
    // The accounts that 0012 opened follow those that were there, all empty.
    let opened = now[1].split_off(was[1].len());
    let empty = ["second", "hand", "finger", "aide"].map(|name| (text(name), 0));
    assert_eq!(opened, empty);
    assert_eq!(now, multiplied(was));
    let parents: Vec<(String, Option<String>)> = sqlx::query_as(
        "select c.agent_uid, p.agent_uid from geekofio.ledger_account c
           left join geekofio.ledger_account p on p.id = c.parent_id
          where c.kind = 'agent' order by c.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let row = |name: &str, parent: Option<&str>| (text(name), parent.map(text));
    assert_eq!(
        parents,
        [
            row("boss", None),
            row("lead", Some("boss")),
            row("second", None),
            row("hand", Some("second")),
            row("finger", Some("hand")),
            row("aide", Some("lead")),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn the_month_total_and_the_cap_keep_their_real_amounts(pool: PgPool) {
    in_cents(&pool).await;

    upgrade(&pool).await;

    let gateway = session(&pool, AS_GATEWAY).await;
    let month: i64 = sqlx::query_scalar(
        "select sum(amount_micros)::int8 from geekofio.ledger_transaction
          where kind = 'cost' and recorded_at >= date_trunc('month', clock_timestamp(), 'UTC')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let spending = ledger::spending(&gateway).await.unwrap();
    assert_eq!(
        (spending.cap_micros, spending.spent_micros, month),
        (1_000_000, 400_000, 400_000)
    );
    // 100 cents of cap less 40 spent leaves 60 cents.
    let boss = text("boss");
    let over = ledger::record_cost(&gateway, &boss, micros(600_001), "").await;
    assert!(matches!(over, Err(LedgerError::CapExceeded)), "{over:?}");
    ledger::record_cost(&gateway, &boss, micros(600_000), "")
        .await
        .unwrap();
    assert_balanced(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_constraints_hold_and_a_statement_in_cents_is_refused(pool: PgPool) {
    in_cents(&pool).await;

    upgrade(&pool).await;

    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    let (boss, lead) = (text("boss"), text("lead"));
    let stale = old("delegate", &boss, &lead, 1);
    // undefined_column
    refused(&gateway, stale, "42703", None).await;
    let cap = "insert into geekofio.spending_cap (cents) values (1)";
    refused(&steward, cap, "42703", None).await;
    refused(
        &gateway,
        insert("delegate", &boss, &lead, "0"),
        CHECK_VIOLATION,
        Some("ledger_transaction_amount_positive"),
    )
    .await;
    refused(
        &steward,
        "insert into geekofio.spending_cap (micros) values (-1)",
        CHECK_VIOLATION,
        Some("spending_cap_not_negative"),
    )
    .await;
    refused(
        &pool,
        "update geekofio.ledger_account set balance_micros = -1 where kind = 'agent'",
        CHECK_VIOLATION,
        Some(OVERDRAW),
    )
    .await;
    ok(&gateway, insert("delegate", &boss, &lead, "1")).await;
}

/// Each column that holds money, and which rows of it to overwrite.
const COLUMNS: [(&str, &str, &str); 5] = [
    ("ledger_transaction", "amount_cents", "id = 4"),
    ("ledger_account", "balance", "kind = 'cost'"),
    ("spending_cap", "cents", "id = 1"),
    ("spending_total", "cap_cents", "true"),
    ("spending_total", "total_cents", "true"),
];

async fn set(pool: &PgPool, (table, column, rows): (&str, &str, &str), value: i64) {
    ok(
        pool,
        format!("update geekofio.{table} set {column} = {value} where {rows}"),
    )
    .await;
}

async fn assert_too_large(pool: &PgPool, what: &str) {
    let was = everything(pool).await;

    let error = geekofio_store::migrate(pool).await.unwrap_err();

    let StoreError::Migrate(MigrateError::ExecuteMigration(cause, 12)) = &error else {
        panic!("{what}: {error}");
    };
    // numeric_value_out_of_range
    assert_eq!(code(cause).as_deref(), Some("22003"), "{what}: {cause}");
    let message =
        format!("0012 cannot convert geekofio.{what}: it holds more than 922337203685477 cents");
    assert_eq!(
        cause.as_database_error().map(|e| e.message()),
        Some(message.as_str())
    );
    // The columns still have their names, and nothing was opened or multiplied.
    assert_eq!(everything(pool).await, was, "{what}");
}

#[sqlx::test(migrations = false)]
async fn an_amount_too_large_to_convert_stops_the_migration(pool: PgPool) {
    in_cents(&pool).await;
    let funding = ("ledger_account", "balance", "kind = 'funding'");
    let was = everything(&pool).await;

    for column in COLUMNS {
        let (table, name, rows) = column;
        let held: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select {name} from geekofio.{table} where {rows} limit 1"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        set(&pool, column, MOST + 1).await;
        assert_too_large(&pool, &format!("{table}.{name}")).await;
        set(&pool, column, held).await;
    }
    set(&pool, funding, -MOST - 1).await;
    assert_too_large(&pool, "ledger_account.balance").await;
    set(&pool, funding, -1000).await;
    assert_eq!(everything(&pool).await, was);
}

#[sqlx::test(migrations = false)]
async fn the_largest_amounts_that_fit_are_converted(pool: PgPool) {
    in_cents(&pool).await;
    for column in COLUMNS {
        set(&pool, column, MOST).await;
    }
    set(
        &pool,
        ("ledger_account", "balance", "kind = 'funding'"),
        -MOST,
    )
    .await;
    let was = everything(&pool).await;

    upgrade(&pool).await;

    let mut now = everything_now(&pool).await;
    now[1].truncate(was[1].len());
    assert_eq!(now, multiplied(was));
}
