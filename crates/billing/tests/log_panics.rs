//! A subscriber that panics at everything the settlement thread says does not end it, and
//! leaves nothing that was written waiting. The subscriber is the whole process's, so this is a
//! binary of its own with one test.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::model::{Answer, Server, reply, usage};
use common::*;
use geekofio_billing::{Record, Unwritten};
use sqlx::PgPool;

static PANICS: AtomicUsize = AtomicUsize::new(0);

struct Always;

impl tracing::Subscriber for Always {
    // The answer depends on the thread, so it must not be kept from the first one that asked.
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("geekofio_billing")
            && std::thread::current().name() == Some("settlement")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {
        PANICS.fetch_add(1, Ordering::SeqCst);
        panic!("the subscriber is broken");
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[sqlx::test(migrations = false)]
async fn a_log_that_panics_neither_ends_the_thread_nor_holds_a_written_charge(pool: PgPool) {
    tracing::subscriber::set_global_default(Always).unwrap();
    prepare(&pool).await;
    let server = Server::start().await;
    let patience = Duration::from_secs(3);
    let billing = billing_with(&pool, &server, AS_GATEWAY, patience).await;
    let worker = uid("worker");

    // Each failed try is logged.
    stop_writes(&pool).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    let answer = billing.ask(&worker, ask_for()).await.unwrap();
    assert_eq!(answer.record, Record::Unconfirmed);
    assert!(PANICS.load(Ordering::SeqCst) > 1);
    allow_writes(&pool).await;
    until(async || billing.unwritten() == Unwritten::default()).await;

    // So is a write above its reservation, once it has been made.
    let before = PANICS.load(Ordering::SeqCst);
    server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))));
    let answer = billing.ask(&worker, ask_for()).await.unwrap();

    assert!(PANICS.load(Ordering::SeqCst) > before, "nothing panicked");
    assert!(matches!(answer.record, Record::Settled(_)), "{answer:?}");
    assert_eq!(billing.unwritten(), Unwritten::default());
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    billing.ask(&worker, ask_for()).await.unwrap();
    assert_eq!(charges(&pool).await.1.len(), 3);
}
