//! The caller is asked before every request after the first, and only a yes sends it.

mod common;

use std::future::{Ready, pending, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use geekofio_model::{Abandoned, Client, ModelError, Recorded, Reply, charge};
use tokio::sync::{mpsc, oneshot};
use tracing::field::{Field, Visit};
use tracing::span;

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

fn no() -> Ready<Result<(), String>> {
    ready(Err("stopped".to_owned()))
}

/// The reason and the failure it followed, having checked that the refusal costs nothing.
fn refused(outcome: Result<Reply, ModelError>) -> (String, ModelError) {
    assert_eq!(charge(&outcome, 100), 0);
    let error = outcome.unwrap_err();
    assert!(!error.may_have_been_billed());
    let ModelError::RetryRefused { reason, after } = error else {
        panic!("not refused: {error:?}");
    };
    (reason, *after)
}

/// The reason, for a refusal that followed a rate limit.
fn refusal(outcome: Result<Reply, ModelError>) -> String {
    let (reason, after) = refused(outcome);
    assert!(matches!(after, ModelError::RateLimited { .. }), "{after:?}");
    reason
}

#[tokio::test]
async fn a_no_sends_nothing_more() {
    let server = Server::start().await;
    server.answer(limited());
    let outcome = call(&retrying(&server), no).await;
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

/// The SDK renews a rejected token and sends the request again inside one attempt.
#[tokio::test]
async fn the_resend_after_a_401_is_asked_about_once_the_new_token_is_in_hand() {
    let server = Arc::new(Server::start().await);
    server.answer(Answer::error(401));
    let seen = server.clone();
    let exchanged = Arc::new(Mutex::new(Vec::new()));
    let at = exchanged.clone();
    let check = move || {
        at.lock().unwrap().push(seen.exchanges().len());
        no()
    };
    let outcome = call(&client(&server), check).await;
    let (reason, after) = refused(outcome);
    assert_eq!(reason, "stopped");
    assert_eq!(after, ModelError::Unauthorized { request_id: None });
    assert_eq!(*exchanged.lock().unwrap(), [2]);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_resend_after_a_401_goes_on_a_yes() {
    let server = Server::start().await;
    server.answer(Answer::error(401));
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let check = move || {
        count.fetch_add(1, Ordering::SeqCst);
        yes()
    };
    call(&client(&server), check).await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(server.messages().len(), 2);
}

/// Only the call's first request goes unasked, not the first of a later attempt.
#[tokio::test]
async fn a_retry_of_an_attempt_that_sent_nothing_is_asked_about() {
    let server = Server::start().await;
    server.answer_exchange(Answer::error(429));
    let outcome = call(&retrying(&server), no).await;
    assert_eq!(refusal(outcome), "stopped");
    assert_eq!(server.messages().len(), 0);
}

#[tokio::test]
async fn nothing_is_asked_when_there_is_no_request_to_send_again() {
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

/// A client whose attempts are short enough to wait out, and long enough to answer in.
fn impatient(server: &Server) -> Client {
    let mut config = config();
    config.max_retries = 1;
    config.request_timeout = Duration::from_secs(3);
    with(server, config, Tokens::default())
}

#[tokio::test]
async fn a_check_that_does_not_answer_is_a_no() {
    let server = Server::start().await;
    server.answer(limited());
    let outcome = call(&impatient(&server), pending::<Result<(), String>>).await;
    assert_eq!(refusal(outcome), "the check did not answer in time");
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn an_unanswered_check_on_the_resend_after_a_401_is_a_no() {
    let server = Server::start().await;
    server.answer(Answer::error(401));
    let outcome = call(&impatient(&server), pending::<Result<(), String>>).await;
    let (reason, after) = refused(outcome);
    assert_eq!(reason, "the check did not answer in time");
    assert_eq!(after, ModelError::Unauthorized { request_id: None });
    assert_eq!(server.messages().len(), 1);
}

/// A callback that says what each call it is given was charged.
fn charged() -> (
    impl FnOnce(Abandoned) -> Recorded + Send + 'static,
    mpsc::UnboundedReceiver<u64>,
) {
    let (charged, charges) = mpsc::unbounded_channel();
    let on_abandoned = move |call: Abandoned| {
        charged.send(call.charge_micro_usd).unwrap();
        Recorded::durably()
    };
    (on_abandoned, charges)
}

#[tokio::test]
async fn a_caller_that_leaves_during_the_check_gets_no_retry() {
    let server = Server::start().await;
    server.answer(limited());
    let (asking, asked) = oneshot::channel();
    let (answer, answered) = oneshot::channel::<()>();
    let mut ends = Some((asking, answered));
    let held = move || {
        let (asking, answered) = ends.take().unwrap();
        async move {
            asking.send(()).unwrap();
            answered.await.map_err(|error| error.to_string())
        }
    };
    let (on_abandoned, mut charges) = charged();
    let client = retrying(&server);
    tokio::select! {
        outcome = client.complete(request(MODEL), held, on_abandoned) => {
            panic!("answered: {outcome:?}")
        }
        asked = asked => asked.unwrap(),
    }
    answer.send(()).unwrap();
    // The channel closes after the one call of the callback.
    assert_eq!(charges.recv().await, Some(0));
    assert_eq!(charges.recv().await, None);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_caller_that_leaves_during_the_backoff_is_not_asked_about() {
    let server = Server::start().await;
    server.answer(Answer::error(429).header("retry-after", "2"));
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let check = move || {
        count.fetch_add(1, Ordering::SeqCst);
        yes()
    };
    let (on_abandoned, mut charges) = charged();
    let client = retrying(&server);
    let turned_down = async {
        while server.messages().is_empty() {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        outcome = client.complete(request(MODEL), check, on_abandoned) => {
            panic!("answered: {outcome:?}")
        }
        () = turned_down => {}
    }
    assert_eq!(charges.recv().await, Some(0));
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    assert_eq!(server.messages().len(), 1);
}

/// Keeps what each event says.
#[derive(Default)]
struct Events(Arc<Mutex<Vec<String>>>);

struct Said<'a>(&'a mut String);

impl Visit for Said<'_> {
    fn record_debug(&mut self, _: &Field, value: &dyn std::fmt::Debug) {
        *self.0 += &format!("{value:?}");
    }
}

impl tracing::Subscriber for Events {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut said = String::new();
        event.record(&mut Said(&mut said));
        self.0.lock().unwrap().push(said);
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// An attempt runs with no subscriber, and the check is not part of what that keeps quiet.
#[tokio::test]
async fn the_check_logs_to_the_callers_subscriber() {
    let server = Server::start().await;
    server.answer(limited());
    let events = Events::default();
    let seen = events.0.clone();
    let _guard = tracing::subscriber::set_default(events);
    let check = || async {
        tracing::error!("from the check");
        Ok(())
    };
    call(&retrying(&server), check).await.unwrap();
    let logged = seen.lock().unwrap();
    assert!(logged.iter().any(|event| event.contains("from the check")));
}
