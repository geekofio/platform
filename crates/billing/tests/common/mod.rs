//! A database with three agents and a billing over the model client's loopback server.

#![allow(dead_code)]

#[path = "../../../store/tests/common/any.rs"]
pub mod any;
#[path = "../../../model/tests/common/mod.rs"]
pub mod model;

use std::time::{Duration, SystemTime};

use any::agents;
use geekofio_billing::{Billing, Refusal, Settlement};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_model::{Client, Request};
use geekofio_store::lease;
use geekofio_store::ledger::{self, Micros};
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
    ledger::fund(owner, &text("boss"), micros(3 * PLENTY), "", None)
        .await
        .unwrap();
    ledger::delegate(
        owner,
        &text("boss"),
        &text("lead"),
        micros(2 * PLENTY),
        "",
        None,
    )
    .await
    .unwrap();
    ledger::delegate(
        owner,
        &text("lead"),
        &text("worker"),
        micros(PLENTY),
        "",
        None,
    )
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

/// An agent under `boss` that expires in half an hour, with money.
pub async fn brief(pool: &PgPool) {
    let soon = SystemTime::now() + Duration::from_secs(1800);
    let (boss, brief) = (uid("boss"), uid("brief"));
    agents::propose_subordinate(pool, &boss, &brief, soon)
        .await
        .unwrap();
    agents::activate(pool, &brief).await.unwrap();
    let (from, to) = (boss.to_string(), brief.to_string());
    ledger::delegate(pool, &from, &to, micros(PLENTY), "", None)
        .await
        .unwrap();
}

/// Starts a call and drops it once the server has its request.
pub async fn leave_once_sent(billing: &Billing, server: &Server) {
    let worker = uid("worker");
    tokio::select! {
        answer = billing.ask(&worker, ask_for()) => panic!("answered: {answer:?}"),
        () = until(async || !server.messages().is_empty()) => {}
    }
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

/// From here on no settlement is taken, as while a database fails over.
pub async fn stop_writes(owner: &PgPool) {
    run(
        owner,
        "revoke insert on geekofio.model_settlement from geekofio_gateway",
    )
    .await;
}

pub async fn allow_writes(owner: &PgPool) {
    run(
        owner,
        "grant insert (reservation_id, amount_micros, model, input_tokens, output_tokens,
             cache_read_tokens, cache_write_5m_tokens, cache_write_1h_tokens)
             on geekofio.model_settlement to geekofio_gateway",
    )
    .await;
}

/// Settles every open reservation at nothing, as the database's owner can by hand.
pub async fn release_by_hand(owner: &PgPool) {
    run(
        owner,
        "insert into geekofio.model_settlement (reservation_id, amount_micros)
         select r.id, 0 from geekofio.model_reservation r
          where not exists (select from geekofio.model_settlement s where s.reservation_id = r.id)",
    )
    .await;
}

/// The amount of each cost in the ledger, summed.
pub async fn recorded(owner: &PgPool) -> i64 {
    charges(owner).await.1.iter().sum()
}

pub async fn started(pool: &PgPool) -> (Server, Billing) {
    prepare(pool).await;
    let server = Server::start().await;
    let billing = billing(pool, &server).await;
    (server, billing)
}

pub async fn refused(billing: &Billing, agent: &str, request: Request) -> Refusal {
    billing.ask(&uid(agent), request).await.unwrap_err()
}

/// Nothing reached the server or the ledger.
pub async fn assert_untouched(pool: &PgPool, server: &Server) {
    assert_eq!(server.requests(), 0);
    assert_eq!(reservations(pool).await, 0);
    assert_eq!(charges(pool).await, (vec![], vec![]));
}

/// Nothing is sent, and the reservation that was made is released.
pub async fn assert_released(pool: &PgPool, server: &Server) {
    assert_eq!(server.requests(), 0);
    assert_eq!(reservations(pool).await, 1);
    assert_eq!(charges(pool).await, (vec![0], vec![]));
    assert_eq!(spent(pool).await, 0);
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
