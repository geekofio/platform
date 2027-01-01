//! Amendments by layer, and what an agent may do with subordinates and money.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::Call;
use geekofio_store::agents;
use geekofio_store::ledger::{self, Micros};
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn amendments_follow_their_layer(pool: PgPool) {
    let world = World::new(pool).await;
    for agent in THREE {
        for layer in [1, 2, 0, 6, -1, i64::MIN, i64::MAX] {
            let reason = denied(world.call(agent, amend(layer)).await);
            let refused = not_permitted("boss");
            let expected = if layer < 3 {
                forbidden_for(agent, refused)
            } else {
                refused
            };
            assert_eq!(reason, expected, "{agent} {layer}");
            assert!(world.last().await.context.contains(&layer.to_string()));
        }
        held(world.call(agent, amend(5)).await);
        for layer in [3, 4] {
            let outcome = world.call(agent, amend(layer)).await;
            if agent == "boss" {
                held(outcome);
            } else {
                // Every principal of the chain is asked, and the orchestrator passes.
                assert_eq!(denied(outcome), not_permitted("lead"), "{agent} {layer}");
            }
        }
    }
    world.finish().await;
}

/// The flags the log holds for the last request about money.
async fn flags(world: &World) -> (bool, bool) {
    let context = world.last().await.context;
    let flag = |name: &str| context.contains(&format!(r#"["{name}","bool",true]"#));
    (flag("withinParentBudget"), flag("aboveApprovalBudget"))
}

#[sqlx::test(migrations = false)]
async fn funding_is_bounded_by_the_balance_and_the_threshold(pool: PgPool) {
    let world = World::new(pool).await;
    assert_eq!(world.holds("lead").await, LEAD_HOLDS);
    allowed(world.call("lead", fund("worker", 1)).await);
    allowed(world.call("lead", fund("worker", THRESHOLD)).await);
    assert_eq!(flags(&world).await, (true, false));
    let entry = world.last().await;
    assert!(entry.context.contains(r#"["amountMicros","long",500]"#));

    held(world.call("lead", fund("worker", THRESHOLD + 1)).await);
    assert_eq!(flags(&world).await, (true, true));
    held(world.call("lead", fund("worker", LEAD_HOLDS)).await);
    let filed = world.pending().await;
    assert_eq!(
        filed.last().unwrap().context,
        "{\"aboveApprovalBudget\": true, \"actorIsParent\": true, \"allowanceAfterMicros\": 3000, \
         \"amountMicros\": 3000, \"kindApproved\": true, \"kindWithinParentKind\": true, \"withinParentBudget\": true}"
    );

    let over = world.call("lead", fund("worker", LEAD_HOLDS + 1)).await;
    // The flags are one context for the whole chain, so the root is the first they refuse.
    assert_eq!(denied(over), not_permitted("boss"));
    assert_eq!(flags(&world).await, (false, true));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn the_budget_flags_come_from_the_ledger(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("lead", fund("worker", THRESHOLD)).await);
    let micros = Micros::new(LEAD_HOLDS - THRESHOLD + 1).unwrap();
    ledger::delegate(
        &world.books,
        &text("lead"),
        &text("worker"),
        micros,
        "move",
        None,
    )
    .await
    .unwrap();
    let same = world.call("lead", fund("worker", THRESHOLD)).await;
    assert_eq!(denied(same), not_permitted("boss"));
    assert_eq!(flags(&world).await, (false, false));
    allowed(world.call("lead", fund("worker", THRESHOLD - 1)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn creating_is_bounded_by_the_balance_and_the_threshold(pool: PgPool) {
    let world = World::new(pool).await;
    assert_eq!(world.holds("worker").await, WORKER_HOLDS);
    for (name, micros) in [("one", 1), ("free", THRESHOLD)] {
        allowed(world.call("worker", create(name, micros)).await);
        assert_eq!(flags(&world).await, (true, false));
        // Registered, and it may act once something with the permit activates it.
        agents::activate(&world.books, &uid(name)).await.unwrap();
        allowed(world.call(name, read_task()).await);
    }
    for (name, micros) in [("big", THRESHOLD + 1), ("all", WORKER_HOLDS)] {
        held(world.call("worker", create(name, micros)).await);
        assert_eq!(flags(&world).await, (true, true));
        let proposal = agents::proposal(&world.books, &uid(name)).await.unwrap();
        assert_eq!(
            proposal.uids(),
            ["boss", "lead", "worker", name].map(uid).to_vec()
        );
    }
    let over = world.call("worker", create("over", WORKER_HOLDS + 1)).await;
    let (micros, held) = (WORKER_HOLDS + 1, WORKER_HOLDS);
    assert_eq!(denied(over), DenyReason::OverBudget { micros, held });
    assert_eq!(flags(&world).await, (false, true));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_amount_under_one_millionth_is_refused_before_anything_is_registered(pool: PgPool) {
    let world = World::new(pool).await;
    let agents_before = world.count("geekofio.agent").await;
    for micros in [0, -1, i64::MIN] {
        for call in [fund("worker", micros), create("new", micros)] {
            let reason = denied(world.call("lead", call).await);
            assert_eq!(reason, DenyReason::InvalidAmount { micros });
            let row = world.last().await;
            assert_eq!(row.reason.as_deref(), Some("invalid_amount"));
            assert_eq!(row.detail(), format!("{micros} micros"));
            assert_eq!(row.chain, [text("boss"), text("lead")]);
        }
    }
    assert_eq!(world.count("geekofio.agent").await, agents_before);
    allowed(world.call("lead", create("new", 1)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_acts_on_its_own_subordinates_only(pool: PgPool) {
    let world = World::new(pool).await;
    for (agent, call, target) in [
        ("worker", retire("lead"), "lead"),
        ("lead", retire("lead"), "lead"),
        ("boss", retire("boss"), "boss"),
        ("peer", retire("worker"), "worker"),
        ("peer", fund("worker", 1), "worker"),
        ("worker", fund("worker", 1), "worker"),
        ("worker", fund("lead", 1), "lead"),
        ("lead", retire("peer"), "peer"),
        // A grandchild is below the agent and is not its own.
        ("boss", retire("worker"), "worker"),
        ("boss", fund("worker", 1), "worker"),
    ] {
        if agent == "peer" && matches!(call, Call::FundSubordinate { .. }) {
            // With money of its own, so that only the parentage refuses.
            let micros = Micros::new(100).unwrap();
            ledger::delegate(
                &world.books,
                &text("boss"),
                &text("peer"),
                micros,
                "budget",
                None,
            )
            .await
            .unwrap();
        }
        let reason = denied(world.call(agent, call.clone()).await);
        let refused = DenyReason::ForeignSubordinate {
            agent: text(target),
        };
        assert_eq!(reason, refused, "{agent}: {call:?}");
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("foreign_subordinate"));
        assert!(row.context.contains(r#"["actorIsParent","bool",false]"#));
    }
    allowed(world.call("lead", retire("worker")).await);
    allowed(world.call("boss", retire("lead")).await);
    allowed(world.call("lead", fund("worker", 1)).await);
    let row = world.last().await;
    assert!(row.context.contains(r#"["actorIsParent","bool",true]"#));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_cannot_create_one_that_exists(pool: PgPool) {
    let world = World::new(pool).await;
    for name in ["worker", "lead", "peer"] {
        let reason = denied(world.call("lead", create(name, 1)).await);
        let DenyReason::RegistryRefused { message } = reason else {
            panic!("{reason:?}");
        };
        assert!(message.contains("already registered"), "{message}");
        assert_eq!(
            world.last().await.reason.as_deref(),
            Some("registry_refused")
        );
        // And the one that exists is not retired for it.
        allowed(world.call(name, read_task()).await);
    }
    allowed(world.call("lead", create("new", 1)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_cannot_outlive_its_parent_or_start_expired(pool: PgPool) {
    let world = World::new(pool).await;
    let until = |expires_at| Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at,
        budget_micros: 1,
        kind: any::kind(),
    };
    for expires_at in [
        SystemTime::now() + DAY * 2,
        SystemTime::now() - DAY,
        UNIX_EPOCH - Duration::from_secs(1),
    ] {
        let reason = denied(world.call("lead", until(expires_at)).await);
        assert!(
            matches!(reason, DenyReason::RegistryRefused { .. }),
            "{expires_at:?}: {reason:?}"
        );
    }
    let at = soon();
    allowed(world.call("lead", until(at)).await);
    let micros = at.duration_since(UNIX_EPOCH).unwrap().as_micros();
    let context = world.last().await.context;
    assert!(context.contains(&format!(r#"["expiresAtMicros","long",{micros}]"#)));
    assert!(context.contains(r#"["budgetMicros","long",1]"#));
    world.finish().await;
}
