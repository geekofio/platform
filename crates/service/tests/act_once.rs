//! One caller's key has one effect and one answer.

mod common;

use std::time::Duration;

use common::act::*;
use common::held::LOG;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_service::{Acted, Call, ServiceError};
use geekofio_store::action::ActionError;
use geekofio_store::ledger::{self, Micros};
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn a_retry_gets_the_same_answer_and_no_second_effect(pool: PgPool) {
    let world = World::new(pool).await;
    for (name, call) in [
        ("a", create("new", 40)),
        ("b", fund("worker", 40)),
        ("c", retire("new")),
    ] {
        let first = act(&world, "lead", name, call.clone()).await;
        done(first);
        let entries = world.count("geekofio.audit_entry").await;
        let moved = movements(&world).await;

        assert_eq!(act(&world, "lead", name, call).await, first);

        assert_eq!(world.count("geekofio.audit_entry").await, entries);
        assert_eq!(movements(&world).await, moved);
    }
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 40);
}

#[sqlx::test(migrations = false)]
async fn a_refusal_stands_for_its_key(pool: PgPool) {
    let world = World::new(pool).await;
    let call = fund("worker", LEAD_HOLDS + 1);
    let first = act(&world, "lead", "k", call.clone()).await;
    assert_eq!(refusal(first), ReasonCode::NotPermitted);

    let more = Micros::new(1).unwrap();
    ledger::delegate(&world.books, &text("boss"), &text("lead"), more, "m", None)
        .await
        .unwrap();

    assert_eq!(act(&world, "lead", "k", call.clone()).await, first);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS);
    assert_eq!(world.count("geekofio.audit_entry").await, 1);
    // Under another key it is judged afresh, and waits for the steward.
    waiting(act(&world, "lead", "l", call).await);
}

#[sqlx::test(migrations = false)]
async fn a_key_names_one_request(pool: PgPool) {
    let world = World::new(pool).await;
    let base = create("new", 40);
    done(act(&world, "lead", "k", base).await);
    done(act(&world, "lead", "f", fund("worker", 1)).await);
    let entries = world.count("geekofio.audit_entry").await;
    let later = Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at: soon() - Duration::from_micros(1),
        budget_micros: 40,
    };

    for (name, call) in [
        ("k", create("new", 41)),
        ("k", create("other", 40)),
        ("k", later),
        ("f", fund("worker", 2)),
        ("f", fund("new", 1)),
        ("f", retire("worker")),
    ] {
        let error = try_act(&world, "lead", name, call.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ServiceError::Action(ActionError::Conflict)),
            "{name} {call:?}: {error}"
        );
    }
    assert_eq!(world.count("geekofio.audit_entry").await, entries);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 1);
    // Each agent has its own keys.
    done(act(&world, "boss", "f", fund("lead", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn a_retry_beside_the_first_try_is_turned_away(pool: PgPool) {
    let world = World::new(pool).await;
    let held = world.hold_log().await;
    let (first, ()) = tokio::join!(try_act(&world, "lead", "k", create("new", 1)), async {
        world.until_waiting(1, LOG).await;
        let error = try_act(&world, "lead", "k", create("new", 1))
            .await
            .unwrap_err();
        assert!(matches!(error, ServiceError::InFlight), "{error}");
        held.commit().await.unwrap();
    });
    let first = first.unwrap();
    done(first);
    assert_eq!(act(&world, "lead", "k", create("new", 1)).await, first);
}

/// Two processes, so that only the database keeps the effect single.
#[sqlx::test(migrations = false)]
async fn two_gateways_under_one_key_make_one_effect(pool: PgPool) {
    let world = World::new(pool).await;
    let other = gateway_over(session(&world.owner, "set role geekofio_gateway", 2).await);
    for (name, call) in [("a", fund("worker", 40)), ("b", retire("worker"))] {
        let held = world.hold_log().await;
        let (first, second, ()) = tokio::join!(
            try_act(&world, "lead", name, call.clone()),
            async {
                world.until_waiting(1, LOG).await;
                act_on(&other, "lead", name, call.clone()).await
            },
            async {
                world.until_waiting(2, "").await;
                held.commit().await.unwrap();
            }
        );
        let first = first.unwrap();
        done(first);
        assert_eq!(second, first, "{name}");
    }
    assert_eq!(movements(&world).await, 2);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS + WORKER_HOLDS);
    assert_eq!(outcomes(&world).await, ["allow", "done", "allow", "done"]);
}

#[sqlx::test(migrations = false)]
async fn a_try_that_wrote_nothing_is_carried_on(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke insert (kind) on geekofio.ledger_transaction from geekofio_gateway")
        .await;
    let error = try_act(&world, "lead", "k", fund("worker", 1))
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Effect(_)), "{error}");
    assert_eq!(world.count("geekofio.audit_entry").await, 0);
    assert_eq!(world.count("geekofio.action_end").await, 0);

    world
        .sql("grant insert (kind) on geekofio.ledger_transaction to geekofio_gateway")
        .await;
    let first = act(&world, "lead", "k", fund("worker", 1)).await;
    done(first);
    assert_eq!(act(&world, "lead", "k", fund("worker", 1)).await, first);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 1);
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_action_is_not_taken_as_new(pool: PgPool) {
    let world = World::new(pool).await;
    let first = act(&world, "lead", "k", fund("worker", 1)).await;
    world
        .sql("revoke select on geekofio.action_end from geekofio_gateway")
        .await;
    let error = try_act(&world, "lead", "k", fund("worker", 1))
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Action(_)), "{error}");
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 1);
    assert!(matches!(first, Acted::Done { .. }));
}
