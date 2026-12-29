//! A database with three agents and a billing over the model client's loopback server.

#![allow(dead_code)]

#[path = "../../../model/tests/common/mod.rs"]
pub mod model;

use std::time::{Duration, SystemTime};

use geekofio_billing::{Billing, Settlement};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_model::{Client, Request};
use geekofio_store::ledger::{self, Micros};
use geekofio_store::{agents, lease};
use model::{Server, Tokens, config, request};
use sqlx::postgres::{PgPoolOptions, Postgres};
use sqlx::{AssertSqlSafe, PgPool, Transaction};

pub const MODEL: &str = "claude-haiku-5-5";
pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);
pub const PATIENCE: Duration = Duration::from_secs(30);
pub const PLENTY: i64 = 100_000_000;
pub const AS_GATEWAY: &str = "set role geekofio_gateway";

pub fn uid(name: &str) -> EntityUid {
    format!(r#"Geekofio::Agent::"{name}""#).parse().unwrap()
}

pub fn micros(amount: i64) -> Micros {
    Micros::new(amount).unwrap()
}

pub fn role(setup: &'static str) -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::raw_sql(setup).execute(connection).await?;
                Ok(())
            })
        })
}

pub async fn pool_as(owner: &PgPool, setup: &'static str) -> PgPool {
    role(setup)
        .connect_with(owner.connect_options().as_ref().clone())
        .await
        .unwrap()
}

/// `boss` over `lead` over `worker`, each holding `PLENTY`, under a cap of `PLENTY`, with a
/// lease that is current.
pub async fn prepare(owner: &PgPool) {
    geekofio_store::migrate(owner).await.unwrap();
    let expires = SystemTime::now() + DAY;
    agents::create_root(owner, &uid("boss"), true, expires)
        .await
        .unwrap();
    for (agent, parent) in [("lead", "boss"), ("worker", "lead")] {
        let soon = expires - Duration::from_secs(60 + u64::from(agent == "worker"));
        agents::propose_subordinate(owner, &uid(parent), &uid(agent), soon)
            .await
            .unwrap();
        agents::activate(owner, &uid(agent)).await.unwrap();
    }
    ledger::set_cap(owner, micros(PLENTY)).await.unwrap();
    let text = |name| uid(name).to_string();
    ledger::fund(owner, &text("boss"), micros(3 * PLENTY), "")
        .await
        .unwrap();
    ledger::delegate(owner, &text("boss"), &text("lead"), micros(2 * PLENTY), "")
        .await
        .unwrap();
    ledger::delegate(owner, &text("lead"), &text("worker"), micros(PLENTY), "")
        .await
        .unwrap();
    lease::check_in(owner, DAY).await.unwrap();
}

pub fn client(server: &Server) -> Client {
    model::with(server, config(), Tokens::default())
}

/// What the server's one model call can cost at most.
pub fn bound(server: &Server) -> i64 {
    i64::try_from(client(server).cost_bound(&ask_for()).unwrap()).unwrap()
}

pub fn ask_for() -> Request {
    request(MODEL)
}

pub fn settlement(owner: &PgPool, setup: &'static str, patience: Duration) -> Settlement {
    Settlement {
        pool: role(setup),
        connect: owner.connect_options().as_ref().clone(),
        patience,
    }
}

/// A billing whose settlements are written by a connection set up with `setup`.
pub async fn billing_with(
    owner: &PgPool,
    server: &Server,
    setup: &'static str,
    patience: Duration,
) -> Billing {
    let pool = pool_as(owner, AS_GATEWAY).await;
    let settlement = settlement(owner, setup, patience);
    Billing::start(pool, settlement, client(server))
        .await
        .unwrap()
}

pub async fn billing(owner: &PgPool, server: &Server) -> Billing {
    billing_with(owner, server, AS_GATEWAY, PATIENCE).await
}

pub async fn run(owner: &PgPool, sql: impl Into<String>) {
    sqlx::raw_sql(AssertSqlSafe(sql.into()))
        .execute(owner)
        .await
        .unwrap();
}

pub async fn cap(owner: &PgPool, amount: i64) {
    ledger::set_cap(owner, micros(amount)).await.unwrap();
}

pub async fn spent(owner: &PgPool) -> i64 {
    ledger::spending(owner).await.unwrap().spent_micros
}

/// The amount of each settlement, and of each cost in the ledger.
pub async fn charges(owner: &PgPool) -> (Vec<i64>, Vec<i64>) {
    let settled = sqlx::query_scalar(
        "select amount_micros from geekofio.model_settlement order by reservation_id",
    )
    .fetch_all(owner)
    .await
    .unwrap();
    let cost = sqlx::query_scalar(
        "select amount_micros from geekofio.ledger_transaction where kind = 'cost' order by id",
    )
    .fetch_all(owner)
    .await
    .unwrap();
    (settled, cost)
}

pub async fn reservations(owner: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.model_reservation")
        .fetch_one(owner)
        .await
        .unwrap()
}

/// Returns once `ready` says so.
pub async fn until(mut ready: impl AsyncFnMut() -> bool) {
    for _ in 0..600 {
        if ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("it did not happen");
}

/// Holds the month's total, so that no settlement can be written.
pub async fn hold_total(owner: &PgPool) -> Transaction<'static, Postgres> {
    let mut held = owner.begin().await.unwrap();
    sqlx::query("select from geekofio.spending_total for update")
        .execute(&mut *held)
        .await
        .unwrap();
    held
}
