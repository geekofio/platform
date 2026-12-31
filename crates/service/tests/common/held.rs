//! What the tests of a lease or an agent overtaken mid-call share.

use std::time::Duration;

use geekofio_gateway::DenyReason;
use geekofio_service::{Call, Outcome, ServiceError};
use geekofio_store::approval::RequestId;
use geekofio_store::lease;

use super::*;

/// The word every statement that takes the log's lock has.
pub const LOG: &str = "pg_advisory_xact_lock";

pub fn overtaken(message: &str) -> DenyReason {
    DenyReason::Overtaken {
        message: message.to_owned(),
    }
}

pub fn lapsed() -> DenyReason {
    overtaken("the lease has lapsed")
}

pub fn retired(name: &str) -> DenyReason {
    overtaken(&format!("the agent {} is retired", text(name)))
}

pub fn publish() -> Call {
    Call::PublishExport {
        export: "q3".to_owned(),
    }
}

/// The outcomes of the log's last `entries` entries.
pub async fn last_outcomes(world: &World, entries: usize) -> Vec<String> {
    let log = world.log().await;
    let from = log.len() - entries;
    log[from..]
        .iter()
        .map(|row| row.reason.clone().unwrap_or_else(|| row.outcome.clone()))
        .collect()
}

pub async fn assert_never_starts(world: &World, name: &str) {
    agents::activate(&world.books, &uid(name))
        .await
        .unwrap_err();
}

/// The steward's stop: a check-in that is over by the next read. No test waits for a lease.
pub async fn stop(world: &World) {
    lease::check_in(&world.steward, Duration::from_micros(1))
        .await
        .unwrap();
}

pub async fn retire_now(world: &World, name: &str) {
    // The steward retires the top-level agent, and the gateway any other.
    let role = match name {
        "boss" => &world.steward,
        _ => &world.books,
    };
    agents::retire(role, &uid(name)).await.unwrap();
}

/// Holds the log while `call` is decided, so that `change` lands before its entry does.
pub async fn call_around(
    world: &World,
    agent: &str,
    call: Call,
    change: impl Future<Output = ()>,
) -> Result<Outcome, ServiceError> {
    let held = world.hold_log().await;
    let agent = uid(agent);
    let (outcome, ()) = tokio::join!(world.gateway.call(&agent, call), async {
        world.until_waiting(1, LOG).await;
        change.await;
        held.commit().await.unwrap();
    });
    outcome
}

/// An approved request, with its row held so that the claim of it waits.
pub async fn approved(world: &World, agent: &str, call: Call) -> RequestId {
    let id = held(world.call(agent, call).await);
    world.answer(id, true).await;
    id
}

pub fn row_of(id: RequestId) -> String {
    format!(
        "select 1 from geekofio.approval_request where id = {} for update",
        id.0
    )
}

/// Claims while the request's row is held, so that `change` lands before the approval is used.
pub async fn claim_around(
    world: &World,
    agent: &str,
    call: Call,
    id: RequestId,
    change: impl Future<Output = ()>,
) -> Outcome {
    let held = world.hold(row_of(id)).await;
    let agent = uid(agent);
    let (outcome, ()) = tokio::join!(world.gateway.claim(&agent, call, id), async {
        world.until_waiting(1, "approval_use").await;
        change.await;
        held.commit().await.unwrap();
    });
    outcome.unwrap()
}

/// Moves the agent's expiry close, which only the tables' owner can do.
pub async fn expires_in(world: &World, name: &str, seconds: u32) {
    world
        .sql(format!(
            "alter table geekofio.agent disable trigger agent_is_final;
             update geekofio.agent
                set expires_at = clock_timestamp() + interval '{seconds} seconds'
              where uid = '{}';
             alter table geekofio.agent enable always trigger agent_is_final",
            text(name)
        ))
        .await;
}

/// Returns once the database's clock is past the agent's expiry.
pub async fn until_expired(world: &World, name: &str) {
    let past = format!(
        "geekofio.agent where uid = '{}' and expires_at < clock_timestamp()",
        text(name)
    );
    while world.count(&past).await == 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
