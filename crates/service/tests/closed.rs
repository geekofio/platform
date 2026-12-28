//! Who may not act: no lease, or an agent that is not an active member of a live chain.

mod common;

use std::time::Duration;

use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::Outcome;
use geekofio_store::{agents, lease};
use sqlx::{PgPool, Postgres, Transaction};

#[sqlx::test(migrations = false)]
async fn without_a_current_lease_nothing_is_permitted(pool: PgPool) {
    let world = World::unleased(pool).await;
    let none = denied(world.call("worker", read_task()).await);
    assert_eq!(none, DenyReason::LeaseLapsed);
    assert_eq!(world.last().await.reason.as_deref(), Some("lease_lapsed"));

    lease::check_in(&world.steward, DAY).await.unwrap();
    allowed(world.call("worker", read_task()).await);

    lease::check_in(&world.steward, Duration::from_micros(1))
        .await
        .unwrap();
    for call in [read_task(), amend(5)] {
        let lapsed = denied(world.call("worker", call).await);
        assert_eq!(lapsed, DenyReason::LeaseLapsed);
    }
    assert_eq!(world.count("geekofio.approval_request").await, 0);

    lease::check_in(&world.steward, DAY).await.unwrap();
    world
        .sql("revoke select on geekofio.steward_check_in from geekofio_gateway")
        .await;
    let unread = denied(world.call("worker", read_task()).await);
    assert_eq!(unread, DenyReason::LeaseLapsed);
    world.finish().await;
}

/// Refused for `reason`, with `chain` in the log.
async fn assert_refused(world: &World, agent: &str, reason: DenyReason, chain: &[&str]) {
    let code = match reason {
        DenyReason::UnknownAgent { .. } => "unknown_agent",
        DenyReason::ProposedAgent { .. } => "proposed_agent",
        DenyReason::RetiredAgent { .. } => "retired_agent",
        DenyReason::ExpiredAgent { .. } => "expired_agent",
        ref other => panic!("{other:?}"),
    };
    assert_eq!(denied(world.call(agent, read_task()).await), reason);
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some(code));
    let logged: Vec<_> = chain.iter().map(|name| text(name)).collect();
    assert_eq!(row.chain, logged);
    assert_eq!(row.action, "Geekofio::Action::\"readTask\"");
    assert_eq!(row.resource, "Geekofio::Task::\"t\"");
}

#[sqlx::test(migrations = false)]
async fn an_unknown_or_proposed_agent_is_refused(pool: PgPool) {
    let world = World::new(pool).await;
    // The log names the agent the caller claimed, there being no chain.
    let agent = text("ghost");
    let unknown = DenyReason::UnknownAgent { agent };
    assert_refused(&world, "ghost", unknown, &["ghost"]).await;

    agents::propose_subordinate(&world.books, &uid("worker"), &uid("new"), soon())
        .await
        .unwrap();
    let proposed = DenyReason::ProposedAgent { agent: text("new") };
    let chain = ["boss", "lead", "worker", "new"];
    assert_refused(&world, "new", proposed, &chain).await;
    agents::activate(&world.books, &uid("new")).await.unwrap();
    allowed(world.call("new", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_retired_agent_or_ancestor_is_refused(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("worker", read_task()).await);
    agents::retire(&world.books, &uid("worker")).await.unwrap();
    let agent = text("worker");
    let gone = DenyReason::RetiredAgent { agent };
    assert_refused(&world, "worker", gone, &THREE).await;

    allowed(world.call("lead", read_task()).await);
    agents::retire(&world.books, &uid("boss")).await.unwrap();
    let agent = text("boss");
    let gone = DenyReason::RetiredAgent { agent };
    assert_refused(&world, "lead", gone, &["boss", "lead"]).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_expired_agent_or_ancestor_is_refused(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("worker", read_task()).await);
    world.expire_agent("worker").await;
    let agent = text("worker");
    let old = DenyReason::ExpiredAgent { agent };
    assert_refused(&world, "worker", old, &THREE).await;

    allowed(world.call("lead", read_task()).await);
    world.expire_agent("boss").await;
    let agent = text("boss");
    let old = DenyReason::ExpiredAgent { agent };
    assert_refused(&world, "lead", old, &["boss", "lead"]).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_that_may_not_act_is_not_funded_or_retired(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("lead", fund("worker", 1)).await);
    agents::propose_subordinate(&world.books, &uid("lead"), &uid("new"), soon())
        .await
        .unwrap();
    world.join("lead", "old").await;
    world.expire_agent("old").await;
    agents::retire(&world.books, &uid("worker")).await.unwrap();
    let agent = text;
    for (name, reason) in [
        (
            "ghost",
            DenyReason::UnknownAgent {
                agent: agent("ghost"),
            },
        ),
        (
            "new",
            DenyReason::ProposedAgent {
                agent: agent("new"),
            },
        ),
        (
            "old",
            DenyReason::ExpiredAgent {
                agent: agent("old"),
            },
        ),
        (
            "worker",
            DenyReason::RetiredAgent {
                agent: agent("worker"),
            },
        ),
    ] {
        for call in [fund(name, 1), retire(name)] {
            assert_eq!(denied(world.call("lead", call).await), reason);
            assert_eq!(world.last().await.chain, [text("boss"), text("lead")]);
        }
    }
    world.finish().await;
}

/// Holds the lease's table, which the pipeline reads after the chain.
async fn hold_the_lease(world: &World) -> Transaction<'static, Postgres> {
    let mut held = world.owner.begin().await.unwrap();
    sqlx::query("lock table geekofio.steward_check_in in access exclusive mode")
        .execute(&mut *held)
        .await
        .unwrap();
    held
}

async fn until_the_pipeline_waits(world: &World) {
    for _ in 0..300 {
        let waits = world
            .count(
                "pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'",
            )
            .await;
        if waits > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nothing waited for the lock");
}

/// Changes the registry once the pipeline has read the chain and before it decides.
async fn call_around(world: &World, change: impl Future<Output = ()>) -> Outcome {
    let held = hold_the_lease(world).await;
    let (outcome, ()) = tokio::join!(world.call("worker", read_task()), async {
        until_the_pipeline_waits(world).await;
        change.await;
        held.commit().await.unwrap();
    });
    outcome
}

#[sqlx::test(migrations = false)]
async fn a_retirement_during_a_call_is_seen(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(call_around(&world, async {}).await);
    let outcome = call_around(&world, async {
        agents::retire(&world.books, &uid("lead")).await.unwrap();
    })
    .await;
    let agent = text("lead");
    assert_eq!(denied(outcome), DenyReason::RetiredAgent { agent });
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_expiry_during_a_call_is_seen(pool: PgPool) {
    let world = World::new(pool).await;
    let outcome = call_around(&world, world.expire_agent("lead")).await;
    let agent = text("lead");
    assert_eq!(denied(outcome), DenyReason::ExpiredAgent { agent });
    world.finish().await;
}
