//! A stop that has been begun and not committed, even one that writes no row, stops the
//! agents, and they go on when it is gone.

mod common;

use common::act::*;
use common::held::*;
use common::kinds::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::DenyReason;
use geekofio_service::{Acted, Call, Outcome, ServiceError};
use sqlx::{PgPool, Postgres, Transaction};

const BIG: i64 = THRESHOLD + 100;

async fn hold(world: &World, role: &str) -> Transaction<'static, Postgres> {
    world
        .hold(format!(
            "set local role {role};
             insert into geekofio.steward_stop (text_id) select 1 where false;
             set local idle_in_transaction_session_timeout = 0;
             set local transaction_timeout = 0"
        ))
        .await
}

/// Beside `act`, whose entries the world's own count does not follow.
async fn call(world: &World, call: Call) -> Outcome {
    world.gateway.call(&uid("lead"), call).await.unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_stop_in_flight_refuses_every_agent_and_nothing_is_done(pool: PgPool) {
    let world = World::new(pool).await;
    let claimed = approved(&world, "lead", publish()).await;
    let queued = waiting(act(&world, "lead", "kept", create("kept", BIG)).await);
    world.answer(queued, true).await;
    let agents = world.count("geekofio.agent").await;
    let money = movements(&world).await;
    let why = || overtaken("a stop is being written");

    for (role, name) in [("geekofio_role_holder", "one"), ("geekofio_steward", "two")] {
        let open = hold(&world, role).await;

        assert_eq!(denied(call(&world, read_task()).await), why());
        assert_eq!(denied(call(&world, create(name, 1)).await), why());
        let acted = act(&world, "lead", name, create(name, 1)).await;
        assert_eq!(refusal(acted), ReasonCode::Overtaken);
        let outcome = world.gateway.claim(&uid("lead"), publish(), claimed).await;
        assert_eq!(denied(outcome.unwrap()), why());
        // The held action stays held, and its approval unused.
        let acted = act(&world, "lead", "kept", create("kept", BIG)).await;
        assert_eq!(acted, Acted::Held(queued));

        assert_eq!(world.count("geekofio.agent").await, agents);
        assert_eq!(world.count("geekofio.approval_use").await, 0);
        assert_eq!(movements(&world).await, money);
        open.rollback().await.unwrap();
    }

    assert_eq!(world.count("geekofio.steward_stop").await, 0);
    allowed(call(&world, read_task()).await);
    let outcome = world.gateway.claim(&uid("lead"), publish(), claimed).await;
    allowed(outcome.unwrap());
    done(act(&world, "lead", "kept", create("kept", BIG)).await);
    done(act(&world, "lead", "after", create("one", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn a_stop_begun_while_a_call_is_logged_overtakes_it(pool: PgPool) {
    let world = World::new(pool).await;
    let log = world.hold_log().await;
    let lead = uid("lead");

    let (outcome, open) = tokio::join!(world.gateway.call(&lead, read_task()), async {
        world.until_waiting(1, LOG).await;
        let open = hold(&world, "geekofio_role_holder").await;
        log.commit().await.unwrap();
        open
    });

    assert_eq!(
        denied(outcome.unwrap()),
        overtaken("a stop is being written")
    );
    open.rollback().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_stop_begun_after_an_approval_is_used_overtakes_the_claim(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved(&world, "lead", publish()).await;
    let log = world.hold_log().await;
    let lead = uid("lead");

    let (outcome, open) = tokio::join!(world.gateway.claim(&lead, publish(), id), async {
        world.until_waiting(1, LOG).await;
        // Lets the decision's entry through, and holds the permit's.
        let next = world.hold_log();
        let (next, ()) = tokio::join!(next, async {
            world.until_waiting(2, LOG).await;
            log.commit().await.unwrap();
        });
        world.until_waiting(1, LOG).await;
        let open = hold(&world, "geekofio_role_holder").await;
        next.commit().await.unwrap();
        open
    });

    assert_eq!(
        denied(outcome.unwrap()),
        overtaken("a stop is being written")
    );
    assert_eq!(world.count("geekofio.approval_use").await, 1);
    open.rollback().await.unwrap();
}

/// A second root whose kind allows less than its child's.
async fn narrow_over_wide(world: &World) {
    let parents = kind("parents", &["createSubordinate", "fundSubordinate"]);
    root(world, "top", &parents).await;
    join(world, "top", "child", &common::any::kind()).await;
}

fn wider_calls() -> [(Call, &'static str); 2] {
    let create = create_of("new", kind("wider", &["writeTask"]));
    [
        (create, "createWiderSubordinate"),
        (fund("child", 1), "fundWiderSubordinate"),
    ]
}

#[sqlx::test(migrations = false)]
async fn a_wider_kind_is_refused_and_flagged_while_a_stop_is_in_flight(pool: PgPool) {
    let world = World::new(pool).await;
    narrow_over_wide(&world).await;
    let agents = world.count("geekofio.agent").await;
    let open = hold(&world, "geekofio_role_holder").await;
    let refused = forbidden_for("top", overtaken("a stop is being written"));

    for (number, (call, action)) in wider_calls().into_iter().enumerate() {
        let outcome = world.gateway.call(&uid("top"), call.clone()).await;
        assert_eq!(denied(outcome.unwrap()), refused, "{action}");
        let acted = act(&world, "top", &number.to_string(), call).await;
        assert_eq!(refusal(acted), ReasonCode::ForbiddenAction);
        let row = world.last().await;
        assert_eq!(row.action, format!("Geekofio::Action::\"{action}\""));
        assert_eq!(row.reason.as_deref(), Some("forbidden_action"));
    }

    assert_eq!(world.count("geekofio.agent").await, agents);
    assert_eq!(world.count("geekofio.action").await, 0);
    open.rollback().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_kind_that_cannot_be_read_is_logged_while_a_stop_is_in_flight(pool: PgPool) {
    let world = World::new(pool).await;
    narrow_over_wide(&world).await;
    world
        .sql("revoke select on geekofio.agent_kind_action from geekofio_gateway")
        .await;
    let open = hold(&world, "geekofio_role_holder").await;

    for (call, _) in wider_calls() {
        let action = format!("Geekofio::Action::\"{}\"", call.action());
        let failed = try_act(&world, "top", "k", call).await;
        assert!(
            matches!(failed, Err(ServiceError::Registry(_))),
            "{failed:?}"
        );
        let row = world.last().await;
        assert_eq!(row.outcome, "deny");
        assert_eq!(row.reason.as_deref(), Some("registry_unreadable"));
        // Nothing was compared, so it keeps the name it was asked under.
        assert_eq!(row.action, action);
    }
    let reason = denied(call(&world, create("one", 1)).await);
    assert!(
        matches!(reason, DenyReason::RegistryUnreadable { .. }),
        "{reason:?}"
    );

    assert_eq!(world.count("geekofio.action").await, 0);
    open.rollback().await.unwrap();
}
