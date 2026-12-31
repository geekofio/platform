//! A sweep that cannot finish gives up soon, says so and fails no call. The subscriber is the
//! whole process's, so this is a binary of its own with one test.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use geekofio_gateway::DenyReason;
use sqlx::PgPool;
use tracing::field::{Field, Visit};

/// The fields of each of the service's warnings.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

struct Fields(String);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0 += &format!("{}={value:?};", field.name());
    }
}

impl Warnings {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("geekofio_service")
            && *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The sweep waits 250ms for a lock. The rest is room for a stalled machine, and well short
/// of the 5s an ordinary write waits.
const SOON: Duration = Duration::from_secs(4);

#[sqlx::test(migrations = false)]
async fn a_sweep_that_cannot_finish_gives_up_soon_and_fails_no_one_elses_call(pool: PgPool) {
    let warnings = Warnings::default();
    tracing::subscriber::set_global_default(warnings.clone()).unwrap();
    let world = World::new(pool).await;
    let ask = async |name: &str| world.gateway.call(&uid(name), read_task()).await.unwrap();
    let retired = async || world.count("geekofio.agent_retirement").await;
    world.expire_agent("worker").await;
    let row = format!(
        "select from geekofio.ledger_account where agent_uid = '{}' for no key update",
        text("worker")
    );
    let registry = "select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))";

    // A row of the expired line, and then the registry.
    for lock in [row, registry.to_owned()] {
        let held = world.hold(lock).await;
        let asked = Instant::now();

        allowed(ask("peer").await);

        assert!(asked.elapsed() < SOON, "{:?}", asked.elapsed());
        let [warning] = warnings.take().try_into().unwrap();
        assert!(
            warning.contains("expired agents were not retired"),
            "{warning}"
        );
        assert_eq!(retired().await, 0);
        held.commit().await.unwrap();
    }
    let gone = denied(ask("worker").await);
    assert!(matches!(gone, DenyReason::ExpiredAgent { .. }), "{gone:?}");

    assert_eq!(warnings.take(), [""; 0]);
    assert_eq!(retired().await, 1);
}
