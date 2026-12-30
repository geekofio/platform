//! The caller is asked before every request, and only a yes sends it.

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
    may_send: impl FnMut() -> F + Send + 'static,
) -> Result<Reply, ModelError>
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    client
        .complete(request(MODEL), may_send, |_| Recorded::durably())
        .await
}

fn no() -> Ready<Result<(), String>> {
    ready(Err("stopped".to_owned()))
}

/// Says yes `times` times and then no, counting what it is asked.
fn yes_for(
    times: usize,
    asked: &Arc<AtomicUsize>,
) -> impl FnMut() -> Ready<Result<(), String>> + Send + 'static {
    let asked = asked.clone();
    move || {
        if asked.fetch_add(1, Ordering::SeqCst) < times {
            ready(Ok(()))
        } else {
            no()
        }
    }
}

/// The reason and the failure it followed, having checked that the refusal costs nothing.
fn refused(outcome: Result<Reply, ModelError>) -> (String, Option<ModelError>) {
    assert_eq!(charge(&outcome, 100), 0);
    let error = outcome.unwrap_err();
    assert!(!error.may_have_been_billed());
    let ModelError::SendRefused { reason, after } = error else {
        panic!("not refused: {error:?}");
    };
    (reason, after.map(|after| *after))
}

/// The reason, for a refusal that followed a rate limit.
fn refusal(outcome: Result<Reply, ModelError>) -> String {
    let (reason, after) = refused(outcome);
    assert!(
        matches!(after, Some(ModelError::RateLimited { .. })),
        "{after:?}"
    );
    reason
}

#[tokio::test]
async fn a_no_to_the_first_send_sends_nothing() {
    let server = Server::start().await;
    let outcome = call(&retrying(&server), no).await;
    assert_eq!(refused(outcome), ("stopped".to_owned(), None));
    assert_eq!(server.messages().len(), 0);
}

#[tokio::test]
async fn a_no_to_a_retry_sends_nothing_more() {
    let server = Server::start().await;
    server.answer(limited());
    let asked = Arc::default();
    let outcome = call(&retrying(&server), yes_for(1, &asked)).await;
    assert_eq!(refusal(outcome), "stopped");
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn the_first_send_and_every_retry_are_asked_about() {
    let server = Server::start().await;
    server.answer(limited());
    server.answer(limited());
    let asked = Arc::default();
    let outcome = call(&retrying(&server), yes_for(2, &asked)).await;
    assert_eq!(refusal(outcome), "stopped");
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    assert_eq!(server.messages().len(), 2);
}

/// A check made before the token was got would not see what changed during the exchange.
#[tokio::test]
async fn the_first_send_is_asked_about_with_the_token_in_hand() {
    let server = Arc::new(Server::start().await);
    let seen = server.clone();
    let at = Arc::new(Mutex::new(Vec::new()));
    let record = at.clone();
    let check = move || {
        let counts = (seen.exchanges().len(), seen.messages().len());
        record.lock().unwrap().push(counts);
        no()
    };
    let outcome = call(&client(&server), check).await;
    assert_eq!(refused(outcome).1, None);
    assert_eq!(*at.lock().unwrap(), [(1, 0)]);
    assert_eq!(server.messages().len(), 0);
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
    assert_eq!(asked.len(), 3);
    // Half a second, then a second.
    assert!(asked[1] >= Duration::from_millis(500), "{asked:?}");
    assert!(asked[2] >= Duration::from_millis(1_500), "{asked:?}");
    // The longest backoff is eight seconds, and these two add to one and a half.
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// The SDK renews a rejected token and sends the request again inside one attempt.
#[tokio::test]
async fn the_resend_after_a_401_is_asked_about_once_the_new_token_is_in_hand() {
    let server = Arc::new(Server::start().await);
    server.answer(Answer::error(401));
    let seen = server.clone();
    let exchanged = Arc::new(Mutex::new(Vec::new()));
    let at = exchanged.clone();
    let asked = Arc::default();
    let mut answer = yes_for(1, &asked);
    let check = move || {
        at.lock().unwrap().push(seen.exchanges().len());
        answer()
    };
    let outcome = call(&client(&server), check).await;
    let (reason, after) = refused(outcome);
    assert_eq!(reason, "stopped");
    assert_eq!(after, Some(ModelError::Unauthorized { request_id: None }));
    assert_eq!(*exchanged.lock().unwrap(), [1, 2]);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_resend_after_a_401_goes_on_a_yes() {
    let server = Server::start().await;
    server.answer(Answer::error(401));
    let asked = Arc::default();
    call(&client(&server), yes_for(2, &asked)).await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert_eq!(server.messages().len(), 2);
}

/// The failed exchange is not reported as what the refusal followed, since nothing was sent.
#[tokio::test]
async fn a_refusal_after_an_attempt_that_sent_nothing_says_so() {
    let server = Server::start().await;
    server.answer_exchange(Answer::error(429));
    let outcome = call(&retrying(&server), no).await;
    assert_eq!(refused(outcome), ("stopped".to_owned(), None));
    assert_eq!(server.messages().len(), 0);
}

#[tokio::test]
async fn nothing_is_asked_but_before_a_request() {
    for (answers, sent) in [
        (vec![], 1),
        (vec![Answer::error(500)], 1),
        (vec![limited(), limited(), limited()], 3),
    ] {
        let server = Server::start().await;
        for answer in answers {
            server.answer(answer);
        }
        let asked = Arc::default();
        let _ = call(&retrying(&server), yes_for(usize::MAX, &asked)).await;
        assert_eq!(server.messages().len(), sent);
        assert_eq!(asked.load(Ordering::SeqCst), sent);
    }
}

#[tokio::test]
async fn a_check_that_panics_is_a_no() {
    let server = Server::start().await;
    let before_its_future = || -> Ready<Result<(), String>> { panic!("broken") };
    let outcome = call(&retrying(&server), before_its_future).await;
    assert_eq!(refused(outcome).0, "the check panicked");

    let inside_its_future = || async {
        tokio::task::yield_now().await;
        panic!("broken")
    };
    let outcome = call(&retrying(&server), inside_its_future).await;
    assert_eq!(refused(outcome).0, "the check panicked");
    assert_eq!(server.messages().len(), 0);
}

/// A client whose attempts are short enough to wait out, and long enough to answer in.
fn impatient(server: &Server) -> Client {
    let mut config = config();
    config.max_retries = 1;
    config.request_timeout = Duration::from_secs(10);
    with(server, config, Tokens::default())
}

/// Says yes once `spent` of the attempt's time has passed on a clock moved by hand.
async fn yes_after(spent: Duration) -> Result<(), String> {
    tokio::time::pause();
    tokio::time::advance(spent).await;
    tokio::time::resume();
    Ok(())
}

#[tokio::test]
async fn a_yes_with_less_than_a_tenth_of_the_time_left_sends_nothing() {
    for (spent, sent) in [(45, 1), (55, 0)] {
        let server = Server::start().await;
        let mut config = config();
        config.request_timeout = Duration::from_secs(60);
        let client = with(&server, config, Tokens::default());
        let outcome = call(&client, move || yes_after(Duration::from_secs(spent))).await;
        if sent == 0 {
            let late = "too little of the attempt's time was left to send".to_owned();
            assert_eq!(refused(outcome), (late, None));
        } else {
            outcome.unwrap();
        }
        assert_eq!(server.messages().len(), sent);
    }
}

/// Nothing is marked as sent until the check has said yes.
#[test]
fn a_runtime_shut_down_while_a_check_waits_is_charged_nothing() {
    let server_runtime = tokio::runtime::Runtime::new().unwrap();
    let server = server_runtime.block_on(Server::start());
    let client = client(&server);
    let (asking, asked) = oneshot::channel();
    let mut asking = Some(asking);
    let held = move || {
        asking.take().unwrap().send(()).unwrap();
        pending::<Result<(), String>>()
    };
    let (on_abandoned, mut charges) = charged();
    let caller = tokio::runtime::Runtime::new().unwrap();
    caller.block_on(async {
        tokio::select! {
            outcome = client.complete(request(MODEL), held, on_abandoned) => {
                panic!("answered: {outcome:?}")
            }
            asked = asked => asked.unwrap(),
        }
    });
    drop(caller);
    assert_eq!(charges.blocking_recv(), Some(0));
    assert_eq!(server.messages().len(), 0);
}

#[tokio::test]
async fn a_check_that_does_not_answer_is_a_no() {
    let server = Server::start().await;
    let outcome = call(&impatient(&server), pending::<Result<(), String>>).await;
    let unanswered = "the check did not answer in time".to_owned();
    assert_eq!(refused(outcome), (unanswered, None));
    assert_eq!(server.messages().len(), 0);
}

#[tokio::test]
async fn an_unanswered_check_on_the_resend_after_a_401_is_a_no() {
    let server = Server::start().await;
    server.answer(Answer::error(401));
    let mut first = true;
    let check = move || {
        let answers = std::mem::take(&mut first);
        async move {
            if !answers {
                pending::<()>().await;
            }
            Ok(())
        }
    };
    let outcome = call(&impatient(&server), check).await;
    let (reason, after) = refused(outcome);
    assert_eq!(reason, "the check did not answer in time");
    assert_eq!(after, Some(ModelError::Unauthorized { request_id: None }));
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

/// Drops the caller while the check numbered `held` waits, lets the check say yes, and gives
/// what the one call of the callback was charged.
async fn leave_during_check(server: &Server, held: usize) -> u64 {
    let (asking, asked) = oneshot::channel();
    let (answer, answered) = oneshot::channel::<()>();
    let mut ends = Some((asking, answered));
    let mut number = 0;
    let check = move || {
        number += 1;
        let ends = (number == held).then(|| ends.take().unwrap());
        async move {
            let Some((asking, answered)) = ends else {
                return Ok(());
            };
            asking.send(()).unwrap();
            answered.await.map_err(|error| error.to_string())
        }
    };
    let (on_abandoned, mut charges) = charged();
    let client = retrying(server);
    tokio::select! {
        outcome = client.complete(request(MODEL), check, on_abandoned) => {
            panic!("answered: {outcome:?}")
        }
        asked = asked => asked.unwrap(),
    }
    answer.send(()).unwrap();
    let charge = charges.recv().await.unwrap();
    // The channel closes once the callback has run.
    assert_eq!(charges.recv().await, None);
    charge
}

#[tokio::test]
async fn a_caller_that_leaves_during_the_check_of_a_retry_gets_none() {
    let server = Server::start().await;
    server.answer(limited());
    assert_eq!(leave_during_check(&server, 2).await, 0);
    assert_eq!(server.messages().len(), 1);
}

/// A call already on its way is still sent.
#[tokio::test]
async fn a_caller_that_leaves_during_the_first_check_is_sent_for_and_charged() {
    let server = Server::start().await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    assert_eq!(leave_during_check(&server, 1).await, 2);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_caller_that_leaves_during_the_check_of_a_resend_gets_none() {
    let server = Server::start().await;
    server.answer(Answer::error(401));
    assert_eq!(leave_during_check(&server, 2).await, 0);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_caller_that_leaves_a_retry_of_an_attempt_that_sent_nothing_gets_none() {
    let server = Server::start().await;
    server.answer_exchange(Answer::error(429));
    assert_eq!(leave_during_check(&server, 1).await, 0);
    assert_eq!(server.messages().len(), 0);
}

#[tokio::test]
async fn a_caller_that_leaves_during_the_backoff_is_not_asked_about() {
    let server = Server::start().await;
    server.answer(Answer::error(429).header("retry-after", "2"));
    let asked = Arc::default();
    let (on_abandoned, mut charges) = charged();
    let client = retrying(&server);
    let turned_down = async {
        while server.messages().is_empty() {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        outcome = client.complete(request(MODEL), yes_for(usize::MAX, &asked), on_abandoned) => {
            panic!("answered: {outcome:?}")
        }
        () = turned_down => {}
    }
    assert_eq!(charges.recv().await, Some(0));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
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
