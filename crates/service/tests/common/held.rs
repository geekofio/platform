//! What the tests of a lease or an agent overtaken mid-call share.

use std::time::Duration;

use geekofio_gateway::DenyReason;
use geekofio_service::Call;
use geekofio_store::{agents, lease};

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
    agents::retire(&world.books, &uid(name)).await.unwrap();
}
