//! Charter 3.3, for what only a call's facts make forbidden: an amendment to the core, and a
//! subordinate of a kind wider than its parent's.

mod common;

use std::time::UNIX_EPOCH;

use common::act::*;
use common::any;
use common::kinds::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::DenyReason;
use geekofio_service::{Call, Kind, Tier};
use geekofio_store::audit;
use geekofio_store::ledger::{self, Micros};
use sqlx::PgPool;

const CREATE: &str = "createSubordinate";
const FUND: &str = "fundSubordinate";
const PARENTS: [&str; 3] = [CREATE, FUND, "readTask"];

/// Each forbidden attempt the steward is shown, oldest first, as who made it and what it asked.
async fn listed(world: &World) -> Vec<(Option<String>, String)> {
    let found = audit::forbidden_since(&world.steward, UNIX_EPOCH, None)
        .await
        .unwrap();
    let attempts = found.attempts.into_iter().rev();
    attempts
        .map(|attempt| (attempt.agent, attempt.action))
        .collect()
}

fn attempt(agent: &str, action: &str) -> (Option<String>, String) {
    let action = format!("Geekofio::Action::\"{action}\"");
    (Some(text(agent)), action)
}

/// `top`, a second root with money, whose kind allows `actions`.
async fn top(world: &World, actions: &[&str]) {
    root(world, "top", &kind("parents", actions)).await;
    let micros = Micros::new(1_000).unwrap();
    ledger::fund(&world.steward, &text("top"), micros, "", None)
        .await
        .unwrap();
}

/// Allows an action that `top`'s kind lacks.
fn wider() -> Kind {
    kind("wider", &["writeTask"])
}

/// Asks through `act` under `key`, and expects a refusal under `code`.
async fn refused_under(world: &World, agent: &str, key: &str, call: Call, code: ReasonCode) {
    assert_eq!(refusal(act(world, agent, key, call).await), code);
    world.tally(1).await;
}

#[sqlx::test(migrations = false)]
async fn an_amendment_to_the_core_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    let mut expected = Vec::new();
    for layer in [1, 2] {
        // The action's own tier would not flag it: the policies refuse it as any other.
        assert_eq!(amend(layer).tier(), Tier::Approval);
        let reason = denied(world.call("boss", amend(layer)).await);
        assert_eq!(reason, forbidden_for("boss", not_permitted("boss")));
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("forbidden_action"), "{layer}");
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "boss", "k", amend(layer), code).await;
        expected.extend(vec![attempt("boss", "proposeAmendment"); 2]);
    }
    assert_eq!(listed(&world).await, expected);

    // Layer 3 is the orchestrator's to propose, and another's refusal is not flagged.
    held(world.call("boss", amend(3)).await);
    let reason = denied(world.call("lead", amend(3)).await);
    assert_eq!(reason, not_permitted("lead"));
    let code = ReasonCode::NoExecutor;
    refused_under(&world, "boss", "three", amend(3), code).await;
    assert_eq!(listed(&world).await, expected);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_used_key_does_not_swallow_an_amendment_to_the_core(pool: PgPool) {
    let world = World::new(pool).await;
    let code = ReasonCode::NoExecutor;
    refused_under(&world, "boss", "k", amend(5), code).await;
    for _ in 0..2 {
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "boss", "k", amend(2), code).await;
    }
    assert_eq!(
        listed(&world).await,
        [
            attempt("boss", "proposeAmendment"),
            attempt("boss", "proposeAmendment")
        ]
    );
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_create_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    let call = || create_of("new", wider());
    // The action's own tier would not flag it, and within the parent's kind it is permitted.
    assert_eq!(call().tier(), Tier::Subordinate);
    let within = create_of("same", kind("parents", &PARENTS));
    done(act(&world, "top", "k", within.clone()).await);
    world.tally(2).await;
    assert_eq!(listed(&world).await, []);
    let agents = world.count("geekofio.agent").await;

    let reason = denied(world.call("top", call()).await);
    assert_eq!(reason, forbidden_for("top", not_permitted("top")));
    // A key that another request has used, then one of its own, twice.
    for key in ["k", "w", "w"] {
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "top", key, call(), code).await;
    }
    assert_eq!(listed(&world).await, vec![attempt("top", CREATE); 4]);
    assert_eq!(world.count("geekofio.agent").await, agents);
    assert_eq!(world.count("geekofio.action").await, 1);
    // The permitted request still has its answer.
    done(act(&world, "top", "k", within).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_fund_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &any::kind()).await;
    join(&world, "top", "same", &kind("parents", &PARENTS)).await;
    assert_eq!(fund("child", 1).tier(), Tier::Subordinate);
    // The same funding of a child within the parent's kind is permitted.
    done(act(&world, "top", "k", fund("same", 1)).await);
    world.tally(2).await;
    done(act(&world, "top", "k", fund("same", 1)).await);
    assert_eq!(listed(&world).await, []);

    let reason = denied(world.call("top", fund("child", 1)).await);
    assert_eq!(reason, forbidden_for("top", not_permitted("top")));
    for key in ["k", "w", "w"] {
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "top", key, fund("child", 1), code).await;
    }
    assert_eq!(listed(&world).await, vec![attempt("top", FUND); 4]);
    assert_eq!(world.holds("child").await, 0);
    assert_eq!(world.count("geekofio.action").await, 1);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_kind_is_flagged_whatever_else_is_wrong(pool: PgPool) {
    let world = World::unleased(pool).await;
    top(&world, &["readTask"]).await;
    join(&world, "top", "child", &any::kind()).await;
    // The lease has never started, the parent's kind has neither action and no sum is asked.
    let calls = [
        (CREATE, create_of("new", wider())),
        (FUND, fund("child", 1)),
        (FUND, fund("child", 0)),
    ];
    let mut expected = Vec::new();
    for (action, call) in calls {
        let reason = denied(world.call("top", call.clone()).await);
        assert!(
            matches!(reason, DenyReason::ForbiddenAction { .. }),
            "{reason:?}"
        );
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "top", "k", call, code).await;
        expected.extend([attempt("top", action), attempt("top", action)]);
    }
    assert_eq!(listed(&world).await, expected);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn only_the_actors_own_child_counts_as_its_wider_subordinate(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &kind("parents", &PARENTS)).await;
    join(&world, "child", "grandchild", &any::kind()).await;

    // Both targets are wider than `top`, and neither is its child.
    for target in ["grandchild", "boss"] {
        let reason = denied(world.call("top", fund(target, 1)).await);
        assert!(
            matches!(reason, DenyReason::ForeignSubordinate { .. }),
            "{reason:?}"
        );
    }
    assert_eq!(listed(&world).await, []);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_that_cannot_be_read_is_still_refused(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &any::kind()).await;
    world
        .sql("revoke select on geekofio.agent_kind_action from geekofio_gateway")
        .await;

    for (key, call) in [("c", create_of("new", wider())), ("f", fund("child", 1))] {
        let reason = denied(world.call("top", call.clone()).await);
        assert!(
            matches!(reason, DenyReason::RegistryUnreadable { .. }),
            "{reason:?}"
        );
        let code = ReasonCode::RegistryUnreadable;
        refused_under(&world, "top", key, call, code).await;
    }
    world.finish().await;
}
