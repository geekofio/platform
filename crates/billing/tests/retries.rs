//! What let a call in is read again before the model client sends it again.

mod common;

use std::time::{Duration, SystemTime};

use common::model::{Answer, Server, Tokens, config};
use common::*;
use geekofio_billing::{Answer as Answered, Billing, Refusal};
use geekofio_model::ModelError;
use geekofio_store::{StoreError, agents, lease, ledger, stop};
use sqlx::PgPool;

/// Longer than anything a test does during the wait.
const BACKOFF: Duration = Duration::from_secs(4);

/// A billing whose model client retries, over a server that rate limits the first attempt.
async fn rate_limited(owner: &PgPool, patience: Duration) -> (Server, Billing) {
    prepare(owner).await;
    let server = Server::start().await;
    let wait = BACKOFF.as_millis().to_string();
    server.answer(Answer::error(429).header("retry-after-ms", wait));
    let mut config = config();
    config.max_retries = 2;
    let client = common::model::with(&server, config, Tokens::default());
    let pool = pool_as(owner, AS_GATEWAY).await;
    let settlement = settlement(owner, AS_GATEWAY, patience);
    let billing = Billing::start(pool, settlement, client).await.unwrap();
    (server, billing)
}

/// Asks as `agent`, and does `meanwhile` once the first attempt has been turned down.
async fn during_the_backoff(
    billing: &Billing,
    server: &Server,
    agent: &str,
    meanwhile: impl AsyncFnOnce(),
) -> Result<Answered, Box<Refusal>> {
    let agent = uid(agent);
    let changing = async {
        until(async || !server.messages().is_empty()).await;
        meanwhile().await;
    };
    let (answer, ()) = tokio::join!(billing.ask(&agent, ask_for()), changing);
    answer.map_err(Box::new)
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
    let ModelError::RetryRefused { after, .. } = error else {
        panic!("{error:?}");
    };
    assert!(
        matches!(*after, ModelError::RateLimited { .. }),
        "{after:?}"
    );
    assert_eq!(charged_micro_usd, 0);
    assert_eq!(server.messages().len(), 1);
    assert_eq!(reservations(pool).await, 1);
    until(async || charges(pool).await.0 == [0]).await;
    assert_eq!(charges(pool).await, (vec![0], vec![]));
    assert_eq!(spent(pool).await, 0);
    *why
}

#[sqlx::test(migrations = false)]
async fn a_retry_with_nothing_changed_is_sent_and_charged(pool: PgPool) {
    let (server, billing) = rate_limited(&pool, PATIENCE).await;

    let answer = during_the_backoff(&billing, &server, "worker", async || {}).await;

    assert_eq!(server.messages().len(), 2);
    let charged = i64::try_from(answer.unwrap().charged_micro_usd).unwrap();
    assert_eq!(charges(&pool).await, (vec![charged], vec![charged]));
}

#[sqlx::test(migrations = false)]
async fn a_stop_recorded_during_the_backoff_stops_the_retry(pool: PgPool) {
    let (server, billing) = rate_limited(&pool, PATIENCE).await;

    let answer = during_the_backoff(&billing, &server, "worker", async || {
        stop::stop(&pool, None).await.unwrap();
    })
    .await;

    let why = refused_retry(&pool, &server, answer).await;
    assert!(matches!(why, Refusal::Stopped(None)), "{why:?}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_resumed_during_the_backoff_still_stops_the_retry(pool: PgPool) {
    let (server, billing) = rate_limited(&pool, PATIENCE).await;
    let mut recorded = None;

    let answer = during_the_backoff(&billing, &server, "worker", async || {
        let id = stop::stop(&pool, None).await.unwrap();
        stop::resume(&pool, id, "drill").await.unwrap();
        lease::check_in(&pool, DAY).await.unwrap();
        recorded = Some(id);
    })
    .await;

    let why = refused_retry(&pool, &server, answer).await;
    assert!(
        matches!(why, Refusal::Stopped(id) if id == recorded),
        "{why:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_during_the_backoff_is_not_retried_for(pool: PgPool) {
    let (server, billing) = rate_limited(&pool, PATIENCE).await;
    // Past the first two readings, and well inside the backoff.
    let expires = SystemTime::now() + BACKOFF - Duration::from_secs(1);
    agents::propose_subordinate(&pool, &uid("boss"), &uid("brief"), expires)
        .await
        .unwrap();
    agents::activate(&pool, &uid("brief")).await.unwrap();
    let text = |name| uid(name).to_string();
    ledger::delegate(&pool, &text("boss"), &text("brief"), micros(PLENTY), "")
        .await
        .unwrap();

    let answer = during_the_backoff(&billing, &server, "brief", async || {}).await;

    let why = refused_retry(&pool, &server, answer).await;
    assert!(
        matches!(why, Refusal::AgentNotActive(StoreError::AgentExpired(_))),
        "{why:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_that_cannot_be_read_stops_the_retry(pool: PgPool) {
    let (server, billing) = rate_limited(&pool, PATIENCE).await;

    let answer = during_the_backoff(&billing, &server, "worker", async || {
        run(
            &pool,
            "revoke select on geekofio.steward_stop from geekofio_gateway",
        )
        .await;
    })
    .await;

    let why = refused_retry(&pool, &server, answer).await;
    assert!(matches!(why, Refusal::Unavailable(_)), "{why:?}");
}

/// Another call's charge fails to be written while this one waits to be retried.
#[sqlx::test(migrations = false)]
async fn a_ledger_left_short_during_the_backoff_stops_the_retry(pool: PgPool) {
    let (server, billing) = rate_limited(&pool, Duration::from_millis(200)).await;

    let answer = during_the_backoff(&billing, &server, "worker", async || {
        stop_writes(&pool).await;
        billing.ask(&uid("lead"), ask_for()).await.unwrap();
    })
    .await;

    let refusal = *answer.expect_err("the retry was not refused");
    let Refusal::RetryRefused { why, .. } = refusal else {
        panic!("the retry was not refused: {refusal:?}");
    };
    assert!(matches!(*why, Refusal::LedgerShort), "{why:?}");
    assert_eq!(server.messages().len(), 2);
    allow_writes(&pool).await;
    until(async || charges(&pool).await.0.len() == 2).await;
    assert_eq!(charges(&pool).await.0, [0, 1]);
}
