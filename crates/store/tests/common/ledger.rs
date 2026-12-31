#![allow(dead_code)]

use geekofio_store::ledger::{self, Account, LedgerError, Micros};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};

use crate::common::any::{self, ID as ANY};
use crate::common::{code, migrate, session};

pub const AS_GATEWAY: &str = "set role geekofio_gateway";
pub const AS_STEWARD: &str = "set role geekofio_steward";

pub const CHECK_VIOLATION: &str = "23514";
pub const NOT_NULL_VIOLATION: &str = "23502";
pub const FOREIGN_KEY_VIOLATION: &str = "23503";
pub const UNIQUE_VIOLATION: &str = "23505";
pub const PERMISSION_DENIED: &str = "42501";
pub const OUT_OF_RANGE: &str = "22003";

pub const ROUTE: &str = "ledger_transaction_route";
pub const OVERDRAW: &str = "ledger_account_balance_not_negative";

/// The agents `tree` registers: `root` over `a` and `c`, `a` over `b`, and a second root `other`.
pub const AGENTS: [&str; 5] = ["root", "a", "b", "c", "other"];
pub const SYSTEM: [&str; 3] = ["funding", "cost", "simulated_pay"];

pub struct Books {
    pub owner: PgPool,
    pub gateway: PgPool,
    pub steward: PgPool,
}

pub fn micros(amount: i64) -> Micros {
    Micros::new(amount).unwrap()
}

/// Migrates, registers the agents, all empty, and sets a cap that no test reaches by accident.
pub async fn tree(pool: PgPool) -> Books {
    let books = uncapped(pool).await;
    ledger::set_cap(&books.steward, micros(i64::MAX))
        .await
        .unwrap();
    books
}

/// `tree` with no cap set.
pub async fn uncapped(pool: PgPool) -> Books {
    migrate(&pool).await;
    any::seed(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    for (agent, parent) in [
        ("root", None),
        ("a", Some("root")),
        ("b", Some("a")),
        ("c", Some("root")),
        ("other", None),
    ] {
        register(&pool, agent, parent).await;
    }
    Books {
        owner: pool,
        gateway,
        steward,
    }
}

/// Registers an active agent under a registered one, as the database's owner.
pub async fn register(owner: &PgPool, agent: &str, parent: Option<&str>) {
    let expires = "now() + interval '1 day'";
    let Some(parent) = parent else {
        let root = format!(
            "insert into geekofio.agent (uid, expires_at, kind_id)
                 values ('{agent}', {expires}, {ANY})"
        );
        return ok(owner, root).await;
    };
    // A child of the same transaction time cannot outlive its parent.
    let child = format!(
        "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
         select '{agent}', id, expires_at, kind_id from geekofio.agent where uid = '{parent}';
         insert into geekofio.agent_activation (agent_id)
         select id from geekofio.agent where uid = '{agent}'"
    );
    ok(owner, child).await;
}

/// Runs `sql` with no account opened for an agent it registers, which only the owner can arrange.
pub async fn unopened(owner: &PgPool, sql: impl Into<String>) {
    let (off, on) = ("disable", "enable always");
    let trigger = "trigger agent_open_account";
    ok(owner, format!("alter table geekofio.agent {off} {trigger}")).await;
    ok(owner, sql).await;
    ok(owner, format!("alter table geekofio.agent {on} {trigger}")).await;
}

/// `tree`, with 100 millionths held by `root`.
pub async fn funded(pool: PgPool) -> Books {
    let books = tree(pool).await;
    ledger::fund(&books.steward, "root", micros(100), "month", None)
        .await
        .unwrap();
    books
}

/// The id of an account named by agent uid or system kind.
pub fn id(name: &str) -> String {
    format!(
        "(select x.id from geekofio.ledger_account x where coalesce(x.agent_uid, x.kind) = '{name}')"
    )
}

pub fn insert(kind: &str, from: &str, to: &str, amount: &str) -> String {
    format!(
        "insert into geekofio.ledger_transaction
             (kind, from_account_id, to_account_id, amount_micros, memo)
         values ('{kind}', {}, {}, {amount}, 'raw')",
        id(from),
        id(to)
    )
}

pub async fn execute(pool: &PgPool, sql: impl Into<String>) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(AssertSqlSafe(sql.into()))
        .execute(pool)
        .await
        .map(drop)
}

pub async fn ok(pool: &PgPool, sql: impl Into<String>) {
    let sql = sql.into();
    execute(pool, sql.clone()).await.expect(&sql);
}

/// The statement fails with this SQLSTATE and, if one is named, this constraint.
pub async fn refused(pool: &PgPool, sql: impl Into<String>, state: &str, constraint: Option<&str>) {
    let sql = sql.into();
    let error = execute(pool, sql.clone()).await.expect_err(&sql);
    assert_eq!(code(&error).as_deref(), Some(state), "{sql}: {error}");
    if let Some(constraint) = constraint {
        let named = error.as_database_error().and_then(|e| e.constraint());
        assert_eq!(named, Some(constraint), "{sql}: {error}");
    }
}

pub async fn denied(pool: &PgPool, sql: impl Into<String>) {
    refused(pool, sql, PERMISSION_DENIED, None).await;
}

pub async fn held(pool: &PgPool, name: &str) -> i64 {
    let account = match name {
        "funding" => Account::Funding,
        "cost" => Account::Cost,
        "simulated_pay" => Account::SimulatedPay,
        agent => Account::Agent(agent),
    };
    ledger::balance(pool, account).await.unwrap()
}

/// Every balance equals its history, and all of them sum to zero. Returns the transaction count.
pub async fn assert_balanced(pool: &PgPool) -> i64 {
    let (wrong, total, rows): (i64, i64, i64) = sqlx::query_as(
        "select
            (select count(*) from geekofio.ledger_account a
              where a.balance_micros <>
                    coalesce((select sum(amount_micros) from geekofio.ledger_transaction
                               where to_account_id = a.id), 0)
                  - coalesce((select sum(amount_micros) from geekofio.ledger_transaction
                               where from_account_id = a.id), 0)),
            (select sum(balance_micros)::int8 from geekofio.ledger_account),
            (select count(*) from geekofio.ledger_transaction)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!((wrong, total), (0, 0));
    rows
}

pub async fn pool_of(pool: &PgPool, setup: &'static str, connections: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(connections)
        .min_connections(connections)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::raw_sql(setup).execute(connection).await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap()
}

/// Returns once a session in this database waits for a lock.
pub async fn until_blocked(pool: &PgPool) {
    for _ in 0..1000 {
        let waiting: bool = sqlx::query_scalar(
            // A wait for a stop in flight polls, and sleeps between looks.
            "select exists (select from pg_stat_activity
              where datname = current_database()
                and (wait_event_type = 'Lock' or wait_event = 'PgSleep'))",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting {
            return;
        }
        execute(pool, "select pg_sleep(0.01)").await.unwrap();
    }
    panic!("nothing waited for a lock");
}

pub fn assert_overdraws<T: std::fmt::Debug>(result: Result<T, LedgerError>) {
    assert!(
        matches!(result, Err(LedgerError::WouldOverdraw)),
        "{result:?}"
    );
}

/// Sets a cap with the steward's own insert, which unlike `set_cap` can say zero.
pub async fn cap(books: &Books, amount: i64) {
    let sql = format!("insert into geekofio.spending_cap (micros) values ({amount})");
    ok(&books.steward, sql).await;
}

/// What the current month has spent, by the gateway's reader.
pub async fn spent(books: &Books) -> i64 {
    ledger::spending(&books.gateway).await.unwrap().spent_micros
}

/// Keeps balances across months, for tests about what else a new month does.
pub async fn keep_balances(owner: &PgPool) {
    ok(
        owner,
        "create or replace function geekofio.month_roll() returns void
           language sql as 'select'",
    )
    .await;
}
