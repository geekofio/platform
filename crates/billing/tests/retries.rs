//! What let a call in is read again before each time the model client sends it.
//!
//! Each change is made inside the gateway pool's hand-out of the connection that one of those
//! checks reads with, so none of them races a send or a backoff.

mod common;

use std::future::pending;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::model::{Answer, Server, Tokens, config};
use common::*;
use geekofio_billing::{Answer as Answered, Billing, Refusal};
use geekofio_model::ModelError;
use geekofio_store::{StoreError, lease, stop};
use sqlx::PgPool;
use tokio::sync::{mpsc, oneshot};

/// The gateway takes a connection to check on entry, to reserve and to check again. Then the
/// model client has it check before the first send, and before the retry.
const FIRST_SEND_CHECK: usize = 5;
const RETRY_CHECK: usize = 6;

type Hook = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A billing whose model client retries, over a server that rate limits the first attempt.
/// `hook` runs as the check numbered `at` is handed its connection.
async fn rate_limited(
    owner: &PgPool,
    patience: Duration,
    request_timeout: Duration,
    at: usize,
    hook: impl Fn() -> Hook + Send + Sync + 'static,
) -> (Server, Billing) {
    prepare(owner).await;
    let server = Server::start().await;
    server.answer(Answer::error(429).header("retry-after-ms", "1"));
    let mut config = config();
    config.max_retries = 2;
    config.request_timeout = request_timeout;
    let client = common::model::with(&server, config, Tokens::default());
    let taken = Arc::new(AtomicUsize::new(0));
    let connecting = taken.clone();
    let pool = role(AS_GATEWAY)
        .min_connections(4)
        .before_acquire(move |_, _| {
            let ours = taken.fetch_add(1, Ordering::SeqCst) + 1 == at;
            let hook = ours.then(&hook);
            Box::pin(async move {
                if let Some(hook) = hook {
                    hook.await;
                }
                Ok(true)
            })
        })
        .connect_with(owner.connect_options().as_ref().clone())
        .await
        .unwrap();
    let settlement = settlement(owner, AS_GATEWAY, patience);
    let billing = Billing::start(pool, settlement, client).await.unwrap();
    // Connecting takes connections of its own.
    connecting.store(0, Ordering::SeqCst);
    (server, billing)
}

/// A billing one of whose checks waits until the test lets it go.
struct Paused {
    server: Server,
    billing: Billing,
    reached: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    /// How many requests have been sent when that check is made.
    sent_before: usize,
}

async fn paused(owner: &PgPool, patience: Duration) -> Paused {
    paused_at(owner, patience, RETRY_CHECK).await
}

async fn paused_at(owner: &PgPool, patience: Duration, at: usize) -> Paused {
    let (reach, reached) = mpsc::unbounded_channel();
    let hook = move || -> Hook {
        let (resume, resumed) = oneshot::channel();
        reach.send(resume).unwrap();
        Box::pin(async { resumed.await.unwrap() })
    };
    let (server, billing) = rate_limited(owner, patience, PATIENCE, at, hook).await;
    Paused {
        server,
        billing,
        reached,
        sent_before: usize::from(at == RETRY_CHECK),
    }
}

impl Paused {
    /// Asks as `agent`, and does `meanwhile` while the check waits.
    async fn ask(
        &mut self,
        agent: &str,
        meanwhile: impl AsyncFnOnce(&Billing),
    ) -> Result<Answered, Box<Refusal>> {
        let agent = uid(agent);
        let changing = async {
            let resume = self.reached.recv().await.unwrap();
            assert_eq!(self.server.messages().len(), self.sent_before);
            meanwhile(&self.billing).await;
            resume.send(()).unwrap();
        };
        let both = async { tokio::join!(self.billing.ask(&agent, ask_for()), changing) };
        let (answer, ()) = tokio::time::timeout(PATIENCE, both)
            .await
            .expect("the check was not made");
        answer.map_err(Box::new)
    }
}

/// Why the retry was refused, having checked that only the first attempt was sent and that its
/// reservation is settled at nothing.
async fn refused_retry(
    pool: &PgPool,
    server: &Server,
    answer: Result<Answered, Box<Refusal>>,
) -> Refusal {
    let refusal = *answer.expect_err("the retry was not refused");
    let Refusal::RetryRefused {
        why,
        error,
        charged_micro_usd,
        ..
    } = refusal
    else {
        panic!("the retry was not refused: {refusal:?}");
    };
    let ModelError::SendRefused {
        after: Some(after), ..
    } = error
    else {
        panic!("{error:?}");
    };
    assert!(
        matches!(*after, ModelError::RateLimited { .. }),
        "{after:?}"
    );
    assert_eq!(charged_micro_usd, 0);
    assert_eq!(server.messages().len(), 1);
    assert_eq!(reservations(pool).await, 1);
    until(async || !charges(pool).await.0.is_empty()).await;
    assert_eq!(charges(pool).await, (vec![0], vec![]));
    assert_eq!(spent(pool).await, 0);
    *why
}

#[sqlx::test(migrations = false)]
async fn a_retry_with_nothing_changed_is_sent_and_charged(pool: PgPool) {
    let mut paused = paused(&pool, PATIENCE).await;

    let answer = paused.ask("worker", async |_| {}).await;

    assert_eq!(paused.server.messages().len(), 2);
    let charged = i64::try_from(answer.unwrap().charged_micro_usd).unwrap();
    assert_eq!(charges(&pool).await, (vec![charged], vec![charged]));
}

/// Nothing reached the provider, and the one reservation is settled once, at nothing.
async fn assert_never_sent(pool: &PgPool, server: &Server, billing: &Billing) {
    assert_eq!(server.messages().len(), 0);
    assert_eq!(reservations(pool).await, 1);
    assert_eq!(charges(pool).await, (vec![0], vec![]));
    assert_eq!(spent(pool).await, 0);
    assert_eq!(billing.unwritten().calls, 0);
}

#[sqlx::test(migrations = false)]
async fn a_stop_recorded_before_the_first_send_stops_the_call(pool: PgPool) {
    let mut paused = paused_at(&pool, PATIENCE, FIRST_SEND_CHECK).await;

    let answer = paused
        .ask("worker", async |_| {
            stop::stop(&pool, None).await.unwrap();
        })
        .await;

    let why = *answer.expect_err("the call was not refused");
    assert!(matches!(why, Refusal::Stopped(None)), "{why:?}");
    assert_never_sent(&pool, &paused.server, &paused.billing).await;
}

#[sqlx::test(migrations = false)]
async fn a_caller_gone_when_the_first_send_is_refused_is_settled_once(pool: PgPool) {
    let mut paused = paused_at(&pool, PATIENCE, FIRST_SEND_CHECK).await;
    let worker = uid("worker");

    let resume = tokio::select! {
        answer = paused.billing.ask(&worker, ask_for()) => panic!("answered: {answer:?}"),
        resume = paused.reached.recv() => resume.unwrap(),
    };
    stop::stop(&pool, None).await.unwrap();
    resume.send(()).unwrap();

    until(async || !charges(&pool).await.0.is_empty()).await;
    assert_never_sent(&pool, &paused.server, &paused.billing).await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_recorded_before_the_retry_stops_it(pool: PgPool) {
    let mut paused = paused(&pool, PATIENCE).await;

    let answer = paused
        .ask("worker", async |_| {
            stop::stop(&pool, None).await.unwrap();
        })
        .await;

    let why = refused_retry(&pool, &paused.server, answer).await;
    assert!(matches!(why, Refusal::Stopped(None)), "{why:?}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_resumed_before_the_retry_still_stops_it(pool: PgPool) {
    let mut paused = paused(&pool, PATIENCE).await;
    let mut recorded = None;

    let answer = paused
        .ask("worker", async |_| {
            let id = stop::stop(&pool, None).await.unwrap().id;
            let seen = stop::latest(&pool).await.unwrap().unwrap().recorded;
            stop::resume(&pool, id, seen, "drill").await.unwrap();
            lease::check_in(&pool, DAY).await.unwrap();
            recorded = Some(id);
        })
        .await;

    let why = refused_retry(&pool, &paused.server, answer).await;
    assert!(
        matches!(why, Refusal::Stopped(id) if id == recorded),
        "{why:?}"
    );
}

/// A clock the test can set ahead. A connection that has read the built-in one keeps to it, so
/// this goes in before any does.
const CLOCK: &str = "
    create table public.clock_ahead (by interval not null);
    insert into public.clock_ahead values ('0');
    grant select on public.clock_ahead to public;
    alter function pg_catalog.clock_timestamp() rename to clock_timestamp_built_in;
    create function pg_catalog.clock_timestamp() returns timestamptz
      language sql volatile security definer as
      $$ select pg_catalog.clock_timestamp_built_in() + by from public.clock_ahead $$
";

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_before_the_retry_is_not_retried_for(pool: PgPool) {
    run(&pool, CLOCK).await;
    let mut paused = paused(&pool, PATIENCE).await;
    brief(&pool).await;

    let answer = paused
        .ask("brief", async |_| {
            run(
                &pool,
                "update public.clock_ahead set by = interval '1 hour'",
            )
            .await;
        })
        .await;

    let why = refused_retry(&pool, &paused.server, answer).await;
    assert!(
        matches!(why, Refusal::AgentNotActive(StoreError::AgentExpired(_))),
        "{why:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_that_cannot_be_read_stops_the_retry(pool: PgPool) {
    let mut paused = paused(&pool, PATIENCE).await;

    let answer = paused
        .ask("worker", async |_| {
            run(
                &pool,
                "revoke select on geekofio.steward_stop from geekofio_gateway",
            )
            .await;
        })
        .await;

    let why = refused_retry(&pool, &paused.server, answer).await;
    assert!(matches!(why, Refusal::Unavailable(_)), "{why:?}");
}

/// Another call's charge fails to be written while this one waits to be retried.
#[sqlx::test(migrations = false)]
async fn a_ledger_left_short_before_the_retry_stops_it(pool: PgPool) {
    let mut paused = paused(&pool, Duration::from_millis(200)).await;

    let answer = paused
        .ask("worker", async |billing| {
            stop_writes(&pool).await;
            billing.ask(&uid("lead"), ask_for()).await.unwrap();
            until(async || billing.unwritten().calls > 0).await;
        })
        .await;

    let refusal = *answer.expect_err("the retry was not refused");
    let Refusal::RetryRefused { why, .. } = refusal else {
        panic!("the retry was not refused: {refusal:?}");
    };
    assert!(matches!(*why, Refusal::LedgerShort), "{why:?}");
    // The first attempt, and the other call's.
    assert_eq!(paused.server.messages().len(), 2);
    allow_writes(&pool).await;
    until(async || charges(&pool).await.0.len() == 2).await;
    assert_eq!(charges(&pool).await.0, [0, 1]);
}

#[sqlx::test(migrations = false)]
async fn a_check_that_panics_refuses_the_retry_as_unavailable(pool: PgPool) {
    let hook = || -> Hook { Box::pin(async { panic!("the check breaks") }) };
    let (server, billing) = rate_limited(&pool, PATIENCE, PATIENCE, RETRY_CHECK, hook).await;

    let answer = billing.ask(&uid("worker"), ask_for()).await;

    let why = refused_retry(&pool, &server, answer.map_err(Box::new)).await;
    assert!(
        matches!(&why, Refusal::Unavailable(reason) if reason == "the check panicked"),
        "{why:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_check_that_never_answers_refuses_the_retry_as_unavailable(pool: PgPool) {
    let hook = || -> Hook { Box::pin(pending()) };
    // Waited out in full, after a first attempt that must finish inside it.
    let timeout = Duration::from_secs(20);
    let (server, billing) = rate_limited(&pool, PATIENCE, timeout, RETRY_CHECK, hook).await;

    let answer = billing.ask(&uid("worker"), ask_for()).await;

    let why = refused_retry(&pool, &server, answer.map_err(Box::new)).await;
    assert!(
        matches!(&why, Refusal::Unavailable(reason) if reason == "the check did not answer in time"),
        "{why:?}"
    );
}
