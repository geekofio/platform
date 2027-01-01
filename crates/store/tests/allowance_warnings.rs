//! A settlement that cannot make the balances says so. The subscriber is the whole process's,
//! so this is a binary of its own with one test.

#[path = "common/allowance.rs"]
mod allowances;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod holds;

use std::fmt::Debug;
use std::sync::Mutex;

use allowances::*;
use books::ok;
use holds::{reserve, settle};
use sqlx::PgPool;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Keeps what the database warns of.
struct Notices;

struct Message(String);

impl Visit for Message {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.0);
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for Notices {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "sqlx::postgres::notice" && *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        WARNINGS.lock().unwrap().push(message.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

fn taken() -> Vec<String> {
    std::mem::take(&mut WARNINGS.lock().unwrap())
}

#[sqlx::test(migrations = false)]
async fn a_settlement_that_cannot_make_the_balances_warns_why(pool: PgPool) {
    tracing::subscriber::set_global_default(Notices).unwrap();
    let books = company(pool, 1000, &[("boss", None)]).await;
    top(&books, "boss", 100).await;
    let old = reserve(&books.gateway, "boss", 10).await.unwrap();
    let due = reserve(&books.gateway, "boss", 10).await.unwrap();
    ok(
        &books.owner,
        "alter table geekofio.agent_allowance rename to agent_allowance_gone",
    )
    .await;
    at(&books, FEBRUARY).await;
    taken();

    // The month is due and cannot be made.
    settle(&books.gateway, due, 4).await.unwrap();
    let warned = taken();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].starts_with("the month's balances were not made: "),
        "{warned:?}"
    );
    assert!(warned[0].contains("agent_allowance"), "{warned:?}");

    // The month is made, and the balances cannot be made again.
    ok(
        &books.owner,
        "update geekofio.spending_total set rolled = '2100-02-01+00'",
    )
    .await;
    settle(&books.gateway, old, 4).await.unwrap();
    let warned = taken();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].starts_with("balances were not made again after a settlement: "),
        "{warned:?}"
    );
}
