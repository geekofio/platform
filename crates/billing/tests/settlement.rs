//! A caller that leaves is still charged, and a charge that cannot be written stays held.

mod common;

use std::time::{Duration, Instant};

use common::model::{Answer, Server, reply, usage};
use common::*;
use geekofio_billing::{Billing, Record, Refusal, Shortfall};
use geekofio_store::reservation::{self, Settled};
use sqlx::PgPool;

const AFTER: Duration = Duration::from_millis(800);
const LEAVES: Duration = Duration::from_millis(300);
/// A role that can write nothing of the ledger's.
const NO_WRITES: &str = "set role pg_monitor";

fn slow(input: i64) -> Answer {
    Answer::ok(&reply(MODEL, usage(input, 2))).after(AFTER)
}

/// Starts a call and drops it while the server is still working on it.
async fn leave(billing: &Billing) {
    let worker = uid("worker");
    let call = billing.ask(&worker, ask_for());
    let left = tokio::time::timeout(LEAVES, call).await;
    assert!(left.is_err(), "the server answered too soon");
}

async fn open(pool: &PgPool) -> usize {
    reservation::open(pool, 10).await.unwrap().len()
}

#[sqlx::test(migrations = false)]
async fn a_caller_that_leaves_mid_call_is_charged_once(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(slow(10));

    leave(&billing).await;

    assert_eq!(open(&pool).await, 1);
    until(async || open(&pool).await == 0).await;
    assert_eq!(charges(&pool).await, (vec![2], vec![2]));
    assert_eq!(spent(&pool).await, 2);
    let model: String = sqlx::query_scalar("select model from geekofio.model_settlement")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(model, MODEL);
}

/// The callback runs inside the drop of a runtime, and returns only once the charge is
/// written.
#[sqlx::test(migrations = false)]
async fn a_runtime_shut_down_mid_call_waits_for_the_write(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(Answer::stall());
    let bound = bound(&server);
    let caller = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(leave(&billing));
        runtime
    });
    until(async || caller.is_finished()).await;
    let runtime = caller.join().unwrap();
    let held = hold_total(&pool).await;

    let shutting = std::thread::spawn(move || drop(runtime));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!shutting.is_finished(), "nothing waited for the write");
    held.rollback().await.unwrap();
    shutting.join().unwrap();

    assert_eq!(charges(&pool).await, (vec![bound], vec![bound]));
}

/// The wait has an end, and the write is still made.
#[sqlx::test(migrations = false)]
async fn a_slow_write_is_not_waited_for_past_its_patience(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let patience = Duration::from_millis(200);
    let billing = billing_with(&pool, &server, AS_GATEWAY, patience).await;
    server.answer(slow(10));
    let worker = uid("worker");

    let holding = async {
        until(async || !server.messages().is_empty()).await;
        hold_total(&pool).await
    };
    let started = Instant::now();
    let (answer, held) = tokio::join!(billing.ask(&worker, ask_for()), holding);

    assert_eq!(answer.unwrap().record, Record::Unconfirmed);
    assert!(started.elapsed() < Duration::from_secs(4));
    held.rollback().await.unwrap();
    until(async || open(&pool).await == 0).await;
    assert_eq!(billing.shortfall(), Shortfall::default());
}

/// One try ends at the lock timeout of five seconds, and another is made.
#[sqlx::test(migrations = false)]
async fn a_write_that_times_out_is_tried_again(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(slow(10));
    let worker = uid("worker");

    let holding = async {
        until(async || !server.messages().is_empty()).await;
        let held = hold_total(&pool).await;
        tokio::time::sleep(Duration::from_secs(7)).await;
        held.rollback().await.unwrap();
    };
    let (answer, ()) = tokio::join!(billing.ask(&worker, ask_for()), holding);

    assert_eq!(answer.unwrap().record, Record::Settled(Settled::default()));
    assert_eq!(charges(&pool).await, (vec![2], vec![2]));
}

#[sqlx::test(migrations = false)]
async fn a_write_that_fails_leaves_the_reservation_open_and_counted(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing_with(&pool, &server, NO_WRITES, PATIENCE).await;
    let bound = bound(&server);
    server.answer(slow(10));
    server.answer(slow(10));

    let answer = billing.ask(&uid("worker"), ask_for()).await.unwrap();
    assert_eq!(answer.record, Record::Unconfirmed);
    leave(&billing).await;
    // The callback's own write fails too.
    tokio::time::sleep(Duration::from_secs(2)).await;

    assert_eq!(open(&pool).await, 2);
    assert_eq!(spent(&pool).await, 2 * bound);
    assert_eq!(charges(&pool).await, (vec![], vec![]));
    // The reservations cover what was charged, so the ledger is not short.
    assert_eq!(billing.shortfall(), Shortfall::default());
    billing.ask(&uid("worker"), ask_for()).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_charge_above_its_reservation_that_is_not_written_stops_every_call(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing_with(&pool, &server, NO_WRITES, PATIENCE).await;
    let bound = u64::try_from(bound(&server)).unwrap();
    server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))));

    let answer = billing.ask(&uid("worker"), ask_for()).await.unwrap();

    let short = Shortfall {
        calls: 1,
        micro_usd: answer.charged_micro_usd - bound,
    };
    assert_eq!(billing.shortfall(), short);
    let why = billing.ask(&uid("boss"), ask_for()).await.unwrap_err();
    assert!(matches!(why, Refusal::LedgerShort), "{why:?}");
    assert_eq!(server.messages().len(), 1);
}

/// Someone else closed the reservation, so what this call cost is not in the ledger.
#[sqlx::test(migrations = false)]
async fn a_reservation_settled_elsewhere_is_not_taken_as_written(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(slow(10));
    let worker = uid("worker");

    let closing = async {
        until(async || !server.messages().is_empty()).await;
        run(
            &pool,
            "insert into geekofio.model_settlement (reservation_id, amount_micros)
             select id, 0 from geekofio.model_reservation",
        )
        .await;
    };
    let (answer, ()) = tokio::join!(billing.ask(&worker, ask_for()), closing);

    assert_eq!(answer.unwrap().record, Record::Unconfirmed);
}

/// A new process sees what the old one left held.
#[sqlx::test(migrations = false)]
async fn what_was_left_open_is_counted_after_a_restart(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let bound = bound(&server);
    cap(&pool, bound + bound / 2).await;
    let first = billing_with(&pool, &server, NO_WRITES, PATIENCE).await;
    server.answer(Answer::hang_up());
    first.ask(&uid("worker"), ask_for()).await.unwrap_err();
    drop(first);

    let second = billing(&pool, &server).await;
    let why = second.ask(&uid("boss"), ask_for()).await.unwrap_err();

    assert!(matches!(why, Refusal::NoRoomUnderCap), "{why:?}");
    assert_eq!(server.messages().len(), 1);
    assert_eq!(open(&pool).await, 1);
    assert_eq!(spent(&pool).await, bound);
}

/// A subscriber that panics takes the callback down, and the client counts the charge lost.
struct Broken;

impl tracing::Subscriber for Broken {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("geekofio_billing")
            && metadata.fields().field("above_reservation").is_none()
            && *metadata.level() == tracing::Level::ERROR
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {
        panic!("the subscriber is broken");
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[sqlx::test(migrations = false)]
async fn a_charge_the_client_counts_lost_stops_every_call(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing_with(&pool, &server, NO_WRITES, PATIENCE).await;
    server.answer(slow(10));
    let _broken = tracing::subscriber::set_default(Broken);

    leave(&billing).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let why = billing.ask(&uid("worker"), ask_for()).await.unwrap_err();

    assert!(matches!(why, Refusal::LedgerShort), "{why:?}");
    assert_eq!(billing.shortfall(), Shortfall::default());
}
