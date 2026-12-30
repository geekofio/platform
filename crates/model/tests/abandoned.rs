//! A caller that stops waiting does not take the cost of its call with it.

mod common;

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use common::*;
use geekofio_model::{Abandoned, Client, ModelError, Recorded, StopReason, Unrecorded};

const MODEL: &str = "claude-haiku-5-5";
const LEAVES_AFTER: Duration = Duration::from_millis(300);
const ANSWERS_AFTER: Duration = Duration::from_millis(800);

/// Who was charged, and for what.
type Charge = (&'static str, Abandoned);

/// The callback of one agent's call: it charges that agent.
fn charge_to(
    agent: &'static str,
    ledger: &Sender<Charge>,
) -> impl FnOnce(Abandoned) -> Recorded + Send + 'static {
    let ledger = ledger.clone();
    move |call| {
        ledger.send((agent, call)).unwrap();
        Recorded::durably()
    }
}

/// Starts a call and drops it while the server is still working on it.
async fn leave(client: &Client, agent: &'static str, ledger: &Sender<Charge>) {
    let call = client.complete(request(MODEL), yes, charge_to(agent, ledger));
    let left = tokio::time::timeout(LEAVES_AFTER, call).await;
    assert!(left.is_err(), "the server answered too soon");
}

async fn charged(ledger: &Receiver<Charge>) -> Charge {
    for _ in 0..100 {
        if let Ok(charge) = ledger.try_recv() {
            return charge;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nobody was told what the call cost");
}

#[tokio::test]
async fn a_reply_nobody_waits_for_is_still_priced() {
    let server = Server::start().await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))).after(ANSWERS_AFTER));
    let client = client(&server);
    let (ledger, charges) = channel();
    leave(&client, "one", &ledger).await;
    let (agent, call) = charged(&charges).await;
    assert_eq!((agent, call.model.as_str()), ("one", MODEL));
    assert_eq!(call.charge_micro_usd, 2);
    assert_eq!(call.outcome.unwrap().stop_reason, StopReason::EndTurn);
}

#[tokio::test]
async fn of_two_agents_sharing_a_client_the_one_that_left_is_charged() {
    let server = Server::start().await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))).after(ANSWERS_AFTER));
    let client = client(&server);
    let (ledger, charges) = channel();
    leave(&client, "left", &ledger).await;
    client
        .complete(request(MODEL), yes, charge_to("stayed", &ledger))
        .await
        .unwrap();
    let (agent, call) = charged(&charges).await;
    assert_eq!((agent, call.charge_micro_usd), ("left", 2));
    assert!(charges.recv_timeout(Duration::from_millis(200)).is_err());
}

#[tokio::test]
async fn a_lost_reply_nobody_waits_for_is_charged_the_bound() {
    let server = Server::start().await;
    server.answer(Answer::hang_up().after(ANSWERS_AFTER));
    let client = client(&server);
    let bound = client.cost_bound(&request(MODEL)).unwrap();
    let (ledger, charges) = channel();
    leave(&client, "one", &ledger).await;
    let (_, call) = charged(&charges).await;
    assert_eq!(call.charge_micro_usd, bound);
    assert_eq!(
        call.outcome.unwrap_err(),
        ModelError::ConnectionLostMayHaveBilled
    );
}

#[tokio::test]
async fn an_abandoned_call_is_not_retried_and_costs_nothing_when_turned_down() {
    let server = Server::start().await;
    server.answer(
        Answer::error(529)
            .header("retry-after-ms", "1")
            .after(ANSWERS_AFTER),
    );
    let mut config = config();
    config.max_retries = 3;
    let client = with(&server, config, Tokens::default());
    let (ledger, charges) = channel();
    leave(&client, "one", &ledger).await;
    let (_, call) = charged(&charges).await;
    assert_eq!(call.charge_micro_usd, 0);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_caller_that_waits_is_not_charged_through_the_callback() {
    let server = Server::start().await;
    let client = client(&server);
    let (ledger, charges) = channel();
    client
        .complete(request(MODEL), yes, charge_to("one", &ledger))
        .await
        .unwrap();
    server.answer(Answer::error(500));
    client
        .complete(request(MODEL), yes, charge_to("one", &ledger))
        .await
        .unwrap_err();
    drop(client);
    assert!(charges.recv_timeout(Duration::from_millis(200)).is_err());
}

#[tokio::test]
async fn a_callback_that_panics_is_counted_as_money_unrecorded() {
    let server = Server::start().await;
    let client = client(&server);
    assert_eq!(client.unrecorded(), Unrecorded::default());
    for _ in 0..2 {
        server.answer(Answer::ok(&reply(MODEL, usage(10, 2))).after(ANSWERS_AFTER));
        let call = client.complete(request(MODEL), yes, |_| panic!("the ledger is down"));
        assert!(tokio::time::timeout(LEAVES_AFTER, call).await.is_err());
    }
    let lost = Unrecorded {
        calls: 2,
        micro_usd: 4,
    };
    for _ in 0..100 {
        if client.unrecorded() == lost {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(client.unrecorded(), lost);
}

/// A panic in the callback while the thread is already unwinding would otherwise abort.
#[test]
fn a_callback_that_panics_during_an_unwind_does_not_end_the_process() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(Server::start());
    server.answer(Answer::stall());
    let client = client(&server);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let caller = tokio::runtime::Runtime::new().unwrap();
        caller.block_on(async {
            let call = client.complete(request(MODEL), yes, |_| panic!("the ledger is down"));
            assert!(tokio::time::timeout(LEAVES_AFTER, call).await.is_err());
        });
        // Dropping the runtime as this unwinds is what runs the callback.
        panic!("the caller fails");
    }));
    assert!(unwound.is_err());
    assert_eq!(client.unrecorded().calls, 1);
}

#[test]
fn a_runtime_that_shuts_down_mid_call_still_charges_the_bound() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(Server::start());
    server.answer(Answer::stall());
    let client = client(&server);
    let bound = client.cost_bound(&request(MODEL)).unwrap();
    let (ledger, charges) = channel();
    let caller = tokio::runtime::Runtime::new().unwrap();
    caller.block_on(leave(&client, "one", &ledger));
    assert_eq!(server.messages().len(), 1);
    assert!(charges.try_recv().is_err());
    drop(caller);
    let (_, call) = charges.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(call.charge_micro_usd, bound);
}
