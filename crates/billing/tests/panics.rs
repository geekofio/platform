//! A panic while a charge is being written does not lose it. The subscriber is the whole
//! process's, so this is a binary of its own with one test.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};

use common::model::{Answer, Server, reply, usage};
use common::*;
use geekofio_billing::{Record, Unwritten};
use geekofio_store::reservation::Settled;
use sqlx::PgPool;
use tracing::field::{Field, Visit};

static PANICKED: AtomicBool = AtomicBool::new(false);

/// Whether an event of the database library is about the settlement.
struct Settling(bool);

impl Visit for Settling {
    fn record_debug(&mut self, _: &Field, value: &dyn std::fmt::Debug) {
        self.0 |= format!("{value:?}").contains("model_settlement");
    }
}

/// Panics once, on the settlement thread, between the settlement's insert and its commit.
struct Once;

impl tracing::Subscriber for Once {
    // The answer depends on the thread, so it must not be kept from the first one that asked.
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("sqlx") && std::thread::current().name() == Some("settlement")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut about = Settling(false);
        event.record(&mut about);
        if about.0 && !PANICKED.swap(true, Ordering::SeqCst) {
            panic!("the write fails part way");
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[sqlx::test(migrations = false)]
async fn a_write_that_panics_is_tried_again(pool: PgPool) {
    tracing::subscriber::set_global_default(Once).unwrap();
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));

    let answer = billing.ask(&uid("worker"), ask_for()).await.unwrap();

    assert!(PANICKED.load(Ordering::SeqCst), "nothing panicked");
    assert_eq!(answer.record, Record::Settled(Settled::default()));
    assert_eq!(charges(&pool).await, (vec![2], vec![2]));
    assert_eq!(billing.unwritten(), Unwritten::default());
}
