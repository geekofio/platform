//! A caller that leaves is still charged, and every write is waited for no longer than the
//! patience given.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::model::{Answer, Server, reply, usage};
use common::*;
use geekofio_billing::{Record, Refusal, Unwritten};
use geekofio_store::reservation::{self, Settled};
use sqlx::PgPool;

const AFTER: Duration = Duration::from_millis(800);

fn slow(input: i64) -> Answer {
    Answer::ok(&reply(MODEL, usage(input, 2))).after(AFTER)
}

async fn open(pool: &PgPool) -> usize {
    reservation::open(pool, 10).await.unwrap().len()
}

#[sqlx::test(migrations = false)]
async fn a_caller_that_leaves_mid_call_is_charged_once(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    let release = Arc::default();
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))).held(&release));

    leave_once_sent(&billing, &server).await;

    assert_eq!(open(&pool).await, 1);
    release.notify_one();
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
        runtime.block_on(leave_once_sent(&billing, &server));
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
    assert_eq!(billing.unwritten(), Unwritten::default());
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

/// Settled by hand at nothing while the call was in flight, and billed within what was held.
#[sqlx::test(migrations = false)]
async fn a_call_released_by_hand_in_flight_is_still_charged(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    let bound = bound(&server);
    server.answer(slow(10));
    let worker = uid("worker");

    let closing = async {
        until(async || !server.messages().is_empty()).await;
        release_by_hand(&pool).await;
    };
    let (answer, ()) = tokio::join!(billing.ask(&worker, ask_for()), closing);

    let answer = answer.unwrap();
    assert_eq!(answer.record, Record::Settled(Settled::default()));
    assert_eq!(recorded(&pool).await, 2);
    assert_eq!(spent(&pool).await, 2);
    // What is now spent leaves one millionth too little for the next call.
    cap(&pool, bound + 1).await;
    let why = billing.ask(&worker, ask_for()).await.unwrap_err();
    assert!(matches!(why, Refusal::NoRoomUnderCap), "{why:?}");
    assert_eq!(server.messages().len(), 1);
}

/// A subscriber that panics takes the callback down, and the client counts the charge lost.
struct Broken;

impl tracing::Subscriber for Broken {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("geekofio_billing")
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
    // With no patience the callback logs that it has not heard, and the subscriber panics.
    let billing = billing_with(&pool, &server, AS_GATEWAY, Duration::ZERO).await;
    let release = Arc::default();
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))).held(&release));
    let _broken = tracing::subscriber::set_default(Broken);

    leave_once_sent(&billing, &server).await;
    release.notify_one();
    until(async || open(&pool).await == 0).await;
    until(async || billing.unwritten() == Unwritten::default()).await;
    let why = billing.ask(&uid("worker"), ask_for()).await.unwrap_err();

    assert!(matches!(why, Refusal::LedgerShort), "{why:?}");
    assert_eq!(server.messages().len(), 1);
}
