//! The caller is asked before every retry, and only a yes sends it.

mod common;

use std::future::{Ready, pending, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use geekofio_model::{Client, ModelError, Recorded, Reply, charge};

const MODEL: &str = "claude-haiku-5-5";

/// A rate limit that asks for a wait of a millisecond.
fn limited() -> Answer {
    Answer::error(429).header("retry-after-ms", "1")
}

fn retrying(server: &Server) -> Client {
    let mut config = config();
    config.max_retries = 2;
    with(server, config, Tokens::default())
}

async fn call<F>(
    client: &Client,
    may_retry: impl FnMut() -> F + Send + 'static,
) -> Result<Reply, ModelError>
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    client
        .complete(request(MODEL), may_retry, |_| Recorded::durably())
        .await
}

/// The reason, having checked that the refusal followed a rate limit and costs nothing.
fn refusal(outcome: Result<Reply, ModelError>) -> String {
    assert_eq!(charge(&outcome, 100), 0);
    let error = outcome.unwrap_err();
    assert!(!error.may_have_been_billed());
    let ModelError::RetryRefused { reason, after } = error else {
        panic!("not refused: {error:?}");
    };
    assert!(
        matches!(*after, ModelError::RateLimited { .. }),
        "{after:?}"
    );
    reason
}

#[tokio::test]
async fn a_no_sends_nothing_more() {
    let server = Server::start().await;
    server.answer(limited());
    let outcome = call(&retrying(&server), || ready(Err("stopped".to_owned()))).await;
    assert_eq!(refusal(outcome), "stopped");
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn every_retry_is_asked_about() {
    let server = Server::start().await;
    server.answer(limited());
    server.answer(limited());
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let once = move || {
        let first = count.fetch_add(1, Ordering::SeqCst) == 0;
        ready(first.then_some(()).ok_or_else(|| "no".to_owned()))
    };
    let outcome = call(&retrying(&server), once).await;
    assert_eq!(refusal(outcome), "no");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert_eq!(server.messages().len(), 2);
}

#[tokio::test]
async fn a_yes_keeps_the_attempts_and_the_backoff_and_is_asked_after_each_wait() {
    let server = Server::start().await;
    server.answer(Answer::error(429));
    server.answer(Answer::error(429));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let times = asked.clone();
    let started = Instant::now();
    let check = move || {
        times.lock().unwrap().push(started.elapsed());
        yes()
    };
    call(&retrying(&server), check).await.unwrap();
    assert_eq!(server.messages().len(), 3);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    // Half a second, then a second.
    assert!(asked[0] >= Duration::from_millis(500), "{asked:?}");
    assert!(asked[1] >= Duration::from_millis(1_500), "{asked:?}");
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn nothing_is_asked_when_there_is_no_retry_to_send() {
    let asked = Arc::new(AtomicUsize::new(0));
    for (answers, sent) in [
        (vec![], 1),
        (vec![Answer::error(500)], 1),
        (vec![limited(), limited(), limited()], 3),
    ] {
        let server = Server::start().await;
        for answer in answers {
            server.answer(answer);
        }
        let count = asked.clone();
        let before = asked.load(Ordering::SeqCst);
        let check = move || {
            count.fetch_add(1, Ordering::SeqCst);
            yes()
        };
        let _ = call(&retrying(&server), check).await;
        assert_eq!(server.messages().len(), sent);
        assert_eq!(asked.load(Ordering::SeqCst) - before, sent - 1);
    }
}

#[tokio::test]
async fn a_check_that_panics_is_a_no() {
    let server = Server::start().await;
    server.answer(limited());
    let before_its_future = || -> Ready<Result<(), String>> { panic!("broken") };
    let outcome = call(&retrying(&server), before_its_future).await;
    assert_eq!(refusal(outcome), "the check panicked");
    assert_eq!(server.messages().len(), 1);

    server.answer(limited());
    let inside_its_future = || async {
        tokio::task::yield_now().await;
        panic!("broken")
    };
    let outcome = call(&retrying(&server), inside_its_future).await;
    assert_eq!(refusal(outcome), "the check panicked");
    assert_eq!(server.messages().len(), 2);
}

#[tokio::test]
async fn a_check_that_does_not_answer_is_a_no() {
    let server = Server::start().await;
    server.answer(limited());
    let mut config = config();
    config.max_retries = 1;
    config.request_timeout = Duration::from_millis(300);
    let client = with(&server, config, Tokens::default());
    let outcome = call(&client, pending::<Result<(), String>>).await;
    assert_eq!(refusal(outcome), "the check did not answer in time");
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_caller_that_leaves_during_the_check_gets_no_retry() {
    let server = Server::start().await;
    server.answer(limited());
    let slow = || async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        Ok(())
    };
    let client = retrying(&server);
    let left = tokio::time::timeout(Duration::from_millis(300), call(&client, slow)).await;
    assert!(left.is_err(), "the check answered too soon");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(server.messages().len(), 1);
}
