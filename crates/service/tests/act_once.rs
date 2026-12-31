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
        kind: any::kind(),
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
    // A conflict writes nothing and registers nobody.
    assert_eq!(world.count("geekofio.audit_entry").await, entries);
    assert_eq!(
        world.count("geekofio.agent where uid like '%other%'").await,
        0
    );
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 1);
    // Each agent has its own keys.
    done(act(&world, "boss", "f", fund("lead", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn two_actions_on_one_name_are_two_requests(pool: PgPool) {
    let world = World::new(pool).await;
    refusal(act(&world, "lead", "k", retire("x")).await);
    let read = Call::ReadTask {
        task: "x".to_owned(),
    };
    let error = try_act(&world, "lead", "k", read).await.unwrap_err();
    assert!(
        matches!(error, ServiceError::Action(ActionError::Conflict)),
        "{error}"
    );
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

/// Two processes, so that only the database keeps one from running beside the other.
#[sqlx::test(migrations = false)]
async fn two_gateways_under_one_key_make_one_effect(pool: PgPool) {
    let world = World::new(pool).await;
    let other = gateway_over(session(&world.owner, "set role geekofio_gateway", 2).await);
    for (name, call, held) in [
        ("a", create("new", 40), false),
        ("b", fund("worker", 40), false),
        ("c", retire("worker"), false),
        ("d", create("big", THRESHOLD + 1), true),
    ] {
        // The first has registered what it registers and has committed nothing else.
        let log = world.hold_log().await;
        let (first, ()) = tokio::join!(try_act(&world, "lead", name, call.clone()), async {
            world.until_waiting(1, LOG).await;
            let second = other.act(&uid("lead"), &key(name), call.clone()).await;
            assert!(
                matches!(second, Err(ServiceError::InFlight)),
                "{name}: {second:?}"
            );
            log.commit().await.unwrap();
        });
        let first = first.unwrap();
        if held {
            waiting(first);
        } else {
            done(first);
        }
        assert_eq!(act_on(&other, "lead", name, call).await, first, "{name}");
    }
    // The budget, the funding and the return.
    assert_eq!(movements(&world).await, 3);
    assert_eq!(world.count("geekofio.action_end").await, 3);
    assert_eq!(world.pending().await.len(), 1);
    assert!(proposed(&world, "big").await);
    let expected = ["allow", "done", "allow", "done", "allow", "done"];
    assert_eq!(outcomes(&world).await[..6], expected);
    assert_eq!(outcomes(&world).await[6..], ["needs_approval"]);
}

/// The forbidden call is refused, and the log has one more entry, which flags it.
async fn assert_flagged(world: &World, key: &str, call: Call) {
    let before = world.count("geekofio.audit_entry").await;
    let reason = refusal(act(world, "lead", key, call.clone()).await);
    assert_eq!(reason, ReasonCode::ForbiddenAction, "{call:?} under {key}");
    assert_eq!(world.count("geekofio.audit_entry").await, before + 1);
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("forbidden_action"));
    let action = format!("Geekofio::Action::\"{}\"", call.action());
    assert_eq!(row.action, action);
}

#[sqlx::test(migrations = false)]
async fn a_forbidden_call_is_flagged_under_a_used_key(pool: PgPool) {
    let world = World::new(pool).await;
    done(act(&world, "lead", "k", fund("worker", 1)).await);
    for call in forbidden() {
        assert_flagged(&world, "k", call.clone()).await;
        // And again, since no answer is kept for it.
        assert_flagged(&world, "k", call).await;
    }
    assert_eq!(world.count("geekofio.action").await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_forbidden_call_is_flagged_under_a_key_in_use(pool: PgPool) {
    let world = World::new(pool).await;
    for call in forbidden() {
        // Kept waiting at the ledger, before it takes the log.
        let ledger = world.hold_table("ledger_transaction", "share").await;
        let name = call.action();
        let (first, ()) = tokio::join!(try_act(&world, "lead", name, fund("worker", 1)), async {
            world.until_waiting(1, "ledger_transaction").await;
            assert_flagged(&world, name, call.clone()).await;
            ledger.commit().await.unwrap();
        });
        done(first.unwrap());
    }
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
