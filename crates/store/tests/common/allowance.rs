//! A company with monthly allowances and a clock the test sets.

#![allow(dead_code)]

use geekofio_store::ledger::{self, LedgerError};
use sqlx::PgPool;

use crate::books::{AS_GATEWAY, AS_STEWARD, Books, cap, id, micros, ok};
use crate::common::any::{self, ID as ANY};
use crate::common::{migrate, session};

const CLOCK: &str = "
    create table public.fake_clock (at timestamptz not null);
    insert into public.fake_clock values ('2100-01-15 00:00:00+00');
    grant select on public.fake_clock to public;
    alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
    create function pg_catalog.clock_timestamp() returns timestamptz
      language sql as $$ select at from public.fake_clock $$
";

pub const FEBRUARY: &str = "2100-02-01 00:00:00+00";
pub const MARCH: &str = "2100-03-01 00:00:00+00";

/// Registers the agents in this order, each under its parent, to expire in 2200. It is then
/// 2100-01-15 and the cap is `limit`.
pub async fn company(pool: PgPool, limit: i64, agents: &[(&str, Option<&str>)]) -> Books {
    migrate(&pool).await;
    any::seed(&pool).await;
    for (agent, parent) in agents {
        hire(&pool, agent, *parent, "2200-01-01 00:00:00+00").await;
    }
    let books = Books {
        gateway: session(&pool, AS_GATEWAY).await,
        steward: session(&pool, AS_STEWARD).await,
        owner: pool,
    };
    ok(&books.owner, CLOCK).await;
    cap(&books, limit).await;
    books
}

pub async fn hire(owner: &PgPool, agent: &str, parent: Option<&str>, expires: &str) {
    let sql = match parent {
        None => format!(
            "insert into geekofio.agent (uid, expires_at, kind_id)
             values ('{agent}', '{expires}', {ANY})"
        ),
        Some(parent) => format!(
            "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
             select '{agent}', id, '{expires}', kind_id from geekofio.agent
              where uid = '{parent}';
             insert into geekofio.agent_activation (agent_id)
             select id from geekofio.agent where uid = '{agent}'"
        ),
    };
    ok(owner, sql).await;
}

pub async fn at(books: &Books, time: &str) {
    let sql = format!("update public.fake_clock set at = '{time}'");
    ok(&books.owner, sql).await;
}

/// A top-level agent's allowance, set by the steward.
pub async fn top(books: &Books, agent: &str, monthly: i64) {
    ledger::set_allowance(&books.steward, agent, monthly)
        .await
        .unwrap();
}

pub fn allowance_of(agent: &str, monthly: i64) -> String {
    format!(
        "insert into geekofio.agent_allowance (agent_id, monthly_micros)
         select id, {monthly} from geekofio.agent where uid = '{agent}'"
    )
}

/// A subordinate's allowance, written by the gateway, which moves no money.
pub async fn under(books: &Books, agent: &str, monthly: i64) {
    ok(&books.gateway, allowance_of(agent, monthly)).await;
}

/// What each agent has free.
pub async fn free<const N: usize>(books: &Books, agents: [&str; N]) -> [i64; N] {
    let mut held = [0; N];
    for (slot, agent) in held.iter_mut().zip(agents) {
        *slot = crate::books::held(&books.gateway, agent).await;
    }
    held
}

/// The first write of a month, or nothing.
pub async fn roll(books: &Books) {
    ledger::roll_month(&books.gateway).await.unwrap();
}

pub async fn spend(books: &Books, agent: &str, amount: i64) -> Result<(), LedgerError> {
    ledger::record_cost(&books.gateway, agent, micros(amount), "").await
}

pub async fn rows(books: &Books) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.ledger_transaction")
        .fetch_one(&books.owner)
        .await
        .unwrap()
}

/// What the account was last given by a month's allowances, to read a grant back.
pub async fn grants(books: &Books, agent: &str) -> i64 {
    let sql = format!(
        "select count(*) from geekofio.ledger_transaction
          where memo = 'monthly allowance' and to_account_id = {}",
        id(agent)
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(&books.owner)
        .await
        .unwrap()
}

pub async fn retired(books: &Books) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.agent_retirement")
        .fetch_one(&books.owner)
        .await
        .unwrap()
}
