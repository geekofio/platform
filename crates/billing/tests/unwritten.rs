//! A charge the ledger will not take is kept until it does, and nothing more is sent
//! meanwhile.

mod common;

use std::time::Duration;

use common::model::{Answer, Server, reply, usage};
use common::*;
use geekofio_billing::{Billing, Record, Refusal, Unwritten};
use geekofio_store::reservation;
use sqlx::PgPool;

const SHORT: Duration = Duration::from_millis(300);
/// Long enough for the fourth try to have failed.
const PAST_THREE_TRIES: Duration = Duration::from_millis(1500);

async fn open(pool: &PgPool) -> usize {
    reservation::open(pool, 10).await.unwrap().len()
}

async fn started(pool: &PgPool) -> (Server, Billing) {
    prepare(pool).await;
    let server = Server::start().await;
    let billing = billing_with(pool, &server, AS_GATEWAY, SHORT).await;
    (server, billing)
}

async fn settlements(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.model_settlement")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_charge_within_its_reservation_is_tried_until_written(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    stop_writes(&pool).await;

    let answer = billing.ask(&uid("worker"), ask_for()).await.unwrap();
    assert_eq!(answer.record, Record::Unconfirmed);
    tokio::time::sleep(PAST_THREE_TRIES).await;

    let one = Unwritten {
        calls: 1,
        above_reservation_micro_usd: 0,
    };
    assert_eq!(billing.unwritten(), one);
    assert_eq!(open(&pool).await, 1);
    let why = billing.ask(&uid("boss"), ask_for()).await.unwrap_err();
    assert!(matches!(why, Refusal::LedgerShort), "{why:?}");
    assert_eq!(server.messages().len(), 1);

    allow_writes(&pool).await;
    until(async || billing.unwritten() == Unwritten::default()).await;
    assert_eq!(charges(&pool).await, (vec![2], vec![2]));
    billing.ask(&uid("boss"), ask_for()).await.unwrap();
}

/// The reservation covers a release that is not written, so it stops nothing.
#[sqlx::test(migrations = false)]
async fn a_release_that_is_not_written_owes_nothing(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    server.answer(Answer::error(400));
    stop_writes(&pool).await;
    billing.ask(&uid("worker"), ask_for()).await.unwrap_err();
    tokio::time::sleep(PAST_THREE_TRIES).await;

    assert_eq!(billing.unwritten(), Unwritten::default());
    billing.ask(&uid("boss"), ask_for()).await.unwrap();

    assert_eq!(server.messages().len(), 2);
    allow_writes(&pool).await;
    until(async || open(&pool).await == 0).await;
}

#[sqlx::test(migrations = false)]
async fn a_charge_above_its_reservation_is_written_once_the_ledger_takes_it(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let bound = u64::try_from(bound(&server)).unwrap();
    server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))));
    stop_writes(&pool).await;

    let answer = billing.ask(&uid("worker"), ask_for()).await.unwrap();
    tokio::time::sleep(PAST_THREE_TRIES).await;

    let above = Unwritten {
        calls: 1,
        above_reservation_micro_usd: answer.charged_micro_usd - bound,
    };
    assert_eq!(billing.unwritten(), above);
    let why = billing.ask(&uid("boss"), ask_for()).await.unwrap_err();
    assert!(matches!(why, Refusal::LedgerShort), "{why:?}");

    allow_writes(&pool).await;
    until(async || billing.unwritten() == Unwritten::default()).await;
    let charged = i64::try_from(answer.charged_micro_usd).unwrap();
    assert_eq!(charges(&pool).await, (vec![charged], vec![charged]));
}

/// The second call is let in while the ledger is whole, and waits to reserve while the first
/// comes back above its reservation.
#[sqlx::test(migrations = false)]
async fn a_call_waiting_to_reserve_is_not_sent_once_a_cost_is_unwritten(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    let dear = Answer::ok(&reply(MODEL, usage(10_000_000, 2))).after(Duration::from_secs(2));
    server.answer(dear);
    let (worker, boss) = (uid("worker"), uid("boss"));

    let meanwhile = async {
        until(async || !server.messages().is_empty()).await;
        stop_writes(&pool).await;
        let held = hold_total(&pool).await;
        let letting_go = async {
            until(async || billing.unwritten().calls == 1).await;
            held.rollback().await.unwrap();
        };
        let (why, ()) = tokio::join!(billing.ask(&boss, ask_for()), letting_go);
        why
    };
    let (first, second) = tokio::join!(billing.ask(&worker, ask_for()), meanwhile);

    first.unwrap();
    assert!(matches!(second, Err(Refusal::LedgerShort)), "{second:?}");
    assert_eq!(server.messages().len(), 1);
    allow_writes(&pool).await;
    until(async || open(&pool).await == 0).await;
    let (settled, _) = charges(&pool).await;
    assert_eq!(settled.last(), Some(&0));
}

/// The reservation is released by hand between two tries of its settlement.
#[sqlx::test(migrations = false)]
async fn a_release_by_hand_between_tries_is_not_taken_for_the_settlement(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    stop_writes(&pool).await;
    billing.ask(&uid("worker"), ask_for()).await.unwrap();

    release_by_hand(&pool).await;
    assert_eq!(recorded(&pool).await, 0);
    allow_writes(&pool).await;

    until(async || billing.unwritten() == Unwritten::default()).await;
    assert_eq!(recorded(&pool).await, 2);
    assert_eq!(spent(&pool).await, 2);
    assert_eq!(settlements(&pool).await, 1);
}

/// A process that ends with a charge unwritten leaves its reservation, which holds the bound.
/// What the call cost above the bound is lost.
#[sqlx::test(migrations = false)]
async fn a_restart_counts_what_was_left_unwritten_at_its_reservation(pool: PgPool) {
    prepare(&pool).await;
    let server = Server::start().await;
    let bound = bound(&server);
    cap(&pool, bound + bound / 2).await;
    // This one never writes, as a process that dies does not.
    let first = billing_with(&pool, &server, "set role pg_monitor", SHORT).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))));
    let answer = first.ask(&uid("worker"), ask_for()).await.unwrap();
    assert!(i64::try_from(answer.charged_micro_usd).unwrap() > bound);
    drop(first);

    let second = billing(&pool, &server).await;
    let why = second.ask(&uid("boss"), ask_for()).await.unwrap_err();

    assert!(matches!(why, Refusal::NoRoomUnderCap), "{why:?}");
    assert_eq!(server.messages().len(), 1);
    assert_eq!(open(&pool).await, 1);
    assert_eq!(spent(&pool).await, bound);
}

/// A call whose caller has left, with the reply still to come.
async fn abandoned(pool: &PgPool) -> (Server, Billing) {
    let (server, billing) = started(pool).await;
    let slow = Answer::ok(&reply(MODEL, usage(10, 2))).after(Duration::from_secs(1));
    server.answer(slow);
    let worker = uid("worker");
    let call = billing.ask(&worker, ask_for());
    assert!(tokio::time::timeout(SHORT, call).await.is_err());
    (server, billing)
}

#[sqlx::test(migrations = false)]
async fn a_shutdown_waits_for_the_call_in_flight_and_its_charge(pool: PgPool) {
    let (_server, billing) = abandoned(&pool).await;

    let ended = billing.shutdown(PATIENCE).await;

    assert_eq!(ended, Ok(()));
    assert_eq!(charges(&pool).await, (vec![2], vec![2]));
}

#[sqlx::test(migrations = false)]
async fn a_shutdown_waits_for_a_write_that_has_to_be_tried_again(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    stop_writes(&pool).await;
    billing.ask(&uid("worker"), ask_for()).await.unwrap();

    let restoring = async {
        tokio::time::sleep(PAST_THREE_TRIES).await;
        assert_eq!(recorded(&pool).await, 0);
        allow_writes(&pool).await;
    };
    let (ended, ()) = tokio::join!(billing.shutdown(PATIENCE), restoring);

    assert_eq!(ended, Ok(()));
    assert_eq!(recorded(&pool).await, 2);
}

#[sqlx::test(migrations = false)]
async fn a_shutdown_that_cannot_write_says_what_is_left(pool: PgPool) {
    let (server, billing) = started(&pool).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    stop_writes(&pool).await;
    billing.ask(&uid("worker"), ask_for()).await.unwrap();

    let ended = billing.shutdown(PAST_THREE_TRIES).await;

    let left = Unwritten {
        calls: 1,
        above_reservation_micro_usd: 0,
    };
    assert_eq!(ended, Err(left));
    // The thread is still trying.
    allow_writes(&pool).await;
    until(async || recorded(&pool).await == 2).await;
}
