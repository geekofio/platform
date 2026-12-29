//! A caller that stops waiting does not take the cost of its call with it.

mod common;

use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use common::*;
use geekofio_model::{Abandoned, Client, Config, ModelError, StopReason};

const MODEL: &str = "claude-haiku-5-5";
const LEAVES_AFTER: Duration = Duration::from_millis(300);
const ANSWERS_AFTER: Duration = Duration::from_millis(800);

fn watched(server: &Server, config: Config) -> (Client, Receiver<Abandoned>) {
    let (told, abandoned) = channel();
    let client =
        Client::with_insecure_test_server(config, Tokens::default(), &server.url, move |call| {
            told.send(call).unwrap();
        })
        .unwrap();
    (client, abandoned)
}

/// Starts a call and drops it while the server is still working on it.
async fn leave(client: &Client, server: &Server) {
    let left = tokio::time::timeout(LEAVES_AFTER, client.complete(request(MODEL))).await;
    assert!(left.is_err(), "the server answered too soon");
    assert_eq!(server.messages().len(), 1);
}

async fn told(abandoned: &Receiver<Abandoned>) -> Abandoned {
    for _ in 0..100 {
        if let Ok(call) = abandoned.try_recv() {
            return call;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nobody was told what the call cost");
}

#[tokio::test]
async fn a_reply_nobody_waits_for_is_still_priced() {
    let server = Server::start().await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))).after(ANSWERS_AFTER));
    let (client, abandoned) = watched(&server, config());
    leave(&client, &server).await;
    let call = told(&abandoned).await;
    assert_eq!(call.model, MODEL);
    assert_eq!(call.charge_micro_usd, 2);
    assert_eq!(call.outcome.unwrap().stop_reason, StopReason::EndTurn);
}

#[tokio::test]
async fn a_lost_reply_nobody_waits_for_is_charged_the_bound() {
    let server = Server::start().await;
    let mut hang_up = Answer::hang_up().after(ANSWERS_AFTER);
    hang_up.stall = false;
    server.answer(hang_up);
    let (client, abandoned) = watched(&server, config());
    let bound = client.cost_bound(&request(MODEL)).unwrap();
    leave(&client, &server).await;
    let call = told(&abandoned).await;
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
    let (client, abandoned) = watched(&server, config);
    leave(&client, &server).await;
    let call = told(&abandoned).await;
    assert_eq!(call.charge_micro_usd, 0);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_caller_that_waits_is_the_only_one_told() {
    let server = Server::start().await;
    let (client, abandoned) = watched(&server, config());
    client.complete(request(MODEL)).await.unwrap();
    server.answer(Answer::error(500));
    client.complete(request(MODEL)).await.unwrap_err();
    drop(client);
    assert!(abandoned.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn a_runtime_that_shuts_down_mid_call_still_charges_the_bound() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(Server::start());
    server.answer(Answer::stall());
    let (client, abandoned) = watched(&server, config());
    let bound = client.cost_bound(&request(MODEL)).unwrap();
    let caller = tokio::runtime::Runtime::new().unwrap();
    caller.block_on(leave(&client, &server));
    assert!(abandoned.try_recv().is_err());
    drop(caller);
    let call = abandoned.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(call.charge_micro_usd, bound);
}
