//! What the operator is told. The settlement thread logs under the whole process's
//! subscriber, so this is a binary of its own with one test.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::model::{Answer, Server, reply, usage};
use common::*;
use geekofio_billing::Record;
use geekofio_store::reservation::Settled;
use sqlx::PgPool;
use tracing::field::{Field, Visit};

/// Each of this crate's events, as its level and fields.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<(tracing::Level, String)>>>);

struct Fields(String);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0 += &format!("{}={value:?};", field.name());
    }
}

impl Events {
    fn take(&self) -> Vec<(tracing::Level, String)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for Events {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("geekofio_billing")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        let level = *event.metadata().level();
        self.0.lock().unwrap().push((level, fields.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// How often a call was said to cost more than was held for it, since the last look.
fn over_room(events: &Events) -> usize {
    let logged = events.take();
    let about = "more than the room held";
    logged
        .iter()
        .filter(|(_, fields)| fields.contains(about))
        .count()
}

#[sqlx::test(migrations = false)]
async fn a_call_above_its_room_and_a_reservation_not_made_are_logged(pool: PgPool) {
    let events = Events::default();
    tracing::subscriber::set_global_default(events.clone()).unwrap();
    prepare(&pool).await;
    let server = Server::start().await;
    let billing = billing(&pool, &server).await;
    let worker = uid("worker");

    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    billing.ask(&worker, ask_for()).await.unwrap();
    assert_eq!(events.take(), []);

    server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))));
    billing.ask(&worker, ask_for()).await.unwrap();
    let logged = events.take();
    let [(level, fields)] = logged.as_slice() else {
        panic!("{logged:?}");
    };
    assert_eq!(*level, tracing::Level::ERROR);
    assert!(fields.contains("over_reservation=true;"), "{fields}");
    assert!(fields.contains("over_cap=false;"), "{fields}");

    cap(&pool, 1).await;
    billing.ask(&worker, ask_for()).await.unwrap_err();
    let logged = events.take();
    let [(level, fields)] = logged.as_slice() else {
        panic!("{logged:?}");
    };
    assert_eq!(*level, tracing::Level::WARN);
    let name = format!("agent={worker};");
    assert!(fields.contains(&name), "{fields}");
    let token: String =
        sqlx::query_scalar("select encode(token, 'hex') from geekofio.model_reservation limit 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    let shown = fields.split("token=").nth(1).unwrap();
    let shown = shown.split(';').next().unwrap();
    assert_eq!(shown.len(), token.len(), "{fields}");
    assert!(shown.bytes().all(|b| b.is_ascii_hexdigit()), "{fields}");

    // A call within its room says nothing, though another has left the month past its cap.
    cap(&pool, spent(&pool).await + 3 * bound(&server)).await;
    let second = Duration::from_secs(1);
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))).after(second));
    server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))));
    let sent = server.messages().len();
    let (within, above) = tokio::join!(billing.ask(&worker, ask_for()), async {
        until(async || server.messages().len() > sent).await;
        billing.ask(&worker, ask_for()).await
    });
    let past = Settled {
        over_cap: true,
        ..Settled::default()
    };
    assert_eq!(within.unwrap().record, Record::Settled(past));
    above.unwrap();
    assert_eq!(over_room(&events), 1);

    // Nor does one whose cost had been recorded by hand before it came back.
    cap(&pool, PLENTY).await;
    for (by_hand, said) in [(50_000_000, 0), (0, 1)] {
        server.answer(Answer::ok(&reply(MODEL, usage(10_000_000, 2))).after(second));
        let sent = server.messages().len();
        let closing = async {
            until(async || server.messages().len() > sent).await;
            let sql = format!(
                "insert into geekofio.model_settlement (reservation_id, amount_micros)
                 select id, {by_hand} from geekofio.model_reservation order by id desc limit 1"
            );
            run(&pool, sql).await;
        };
        let (answer, ()) = tokio::join!(billing.ask(&worker, ask_for()), closing);
        answer.unwrap();
        assert_eq!(over_room(&events), said, "settled by hand at {by_hand}");
    }

    // The pauses between tries grow from 100 ms, so only a few fit into a second and a half.
    cap(&pool, PLENTY).await;
    stop_writes(&pool).await;
    server.answer(Answer::ok(&reply(MODEL, usage(10, 2))));
    let billing = billing_with(&pool, &server, AS_GATEWAY, Duration::from_millis(100)).await;
    billing.ask(&worker, ask_for()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let tries = events
        .take()
        .iter()
        .filter(|(_, fields)| fields.contains("will be tried again"))
        .count();
    assert!((3..=6).contains(&tries), "{tries}");
    allow_writes(&pool).await;
}
