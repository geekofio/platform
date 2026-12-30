//! The gateway carries out what it permits on a subordinate, and refuses what it cannot.

mod common;

use common::act::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_service::{Acted, Call};
use geekofio_store::ledger::{self, Micros};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

#[sqlx::test(migrations = false)]
async fn a_create_starts_the_subordinate_with_its_budget(pool: PgPool) {
    let world = World::new(pool).await;
    let sequence = done(act(&world, "lead", "k", create("new", 40)).await);

    assert!(active(&world, "new").await);
    assert_eq!(world.holds("new").await, 40);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS - 40);
    assert_eq!(movements(&world).await, 1);
    assert_eq!(
        world
            .count("geekofio.action_end where outcome = 'done'")
            .await,
        1
    );
    assert_eq!(outcomes(&world).await, ["allow", "done"]);
    assert_logged_before_and_after(&world, sequence).await;
    assert!(
        world
            .last()
            .await
            .context
            .contains(r#"["actorIsParent","bool",true]"#)
    );
    // It may act, and on its own money.
    done(act(&world, "new", "k", create("below", 40)).await);
    assert_eq!(world.holds("new").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_fund_moves_the_money_once(pool: PgPool) {
    let world = World::new(pool).await;
    let sequence = done(act(&world, "lead", "k", fund("worker", THRESHOLD)).await);

    assert_eq!(world.holds("worker").await, WORKER_HOLDS + THRESHOLD);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS - THRESHOLD);
    assert_eq!(movements(&world).await, 1);
    assert_eq!(outcomes(&world).await, ["allow", "done"]);
    assert_logged_before_and_after(&world, sequence).await;
}

#[sqlx::test(migrations = false)]
async fn a_retirement_returns_what_is_free(pool: PgPool) {
    let world = World::new(pool).await;
    let sequence = done(act(&world, "lead", "k", retire("worker")).await);

    assert!(retired(&world, "worker").await);
    assert_eq!(world.holds("worker").await, 0);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS + WORKER_HOLDS);
    let returned = "geekofio.ledger_transaction where kind = 'return' and action_id is not null";
    assert_eq!(world.count(returned).await, 1);
    assert_eq!(outcomes(&world).await, ["allow", "done"]);
    assert_logged_before_and_after(&world, sequence).await;
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_with_nothing_is_retired_and_nothing_moves(pool: PgPool) {
    let world = World::new(pool).await;
    let all = Micros::new(WORKER_HOLDS).unwrap();
    ledger::record_simulated_pay(&world.books, &text("worker"), all, "pay", None)
        .await
        .unwrap();

    done(act(&world, "lead", "k", retire("worker")).await);

    assert!(retired(&world, "worker").await);
    assert_eq!(movements(&world).await, 0);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS);
}

#[sqlx::test(migrations = false)]
async fn only_an_own_child_is_funded_or_retired(pool: PgPool) {
    let world = World::new(pool).await;
    for (name, agent, call) in [
        // A grandchild.
        ("a", "boss", retire("worker")),
        ("b", "boss", fund("worker", 1)),
        // A sibling's child, the parent and the agent itself.
        ("c", "peer", retire("worker")),
        ("d", "worker", retire("lead")),
        ("e", "lead", retire("lead")),
    ] {
        let reason = refusal(act(&world, agent, name, call).await);
        assert_eq!(reason, ReasonCode::ForeignSubordinate, "{name}");
        let row = world.last().await;
        assert!(row.context.contains(r#"["actorIsParent","bool",false]"#));
    }
    assert_eq!(movements(&world).await, 0);
    assert_eq!(world.count("geekofio.agent_retirement").await, 0);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS);
    assert_eq!(
        world.holds("boss").await,
        10_000 - LEAD_HOLDS - WORKER_HOLDS
    );
    assert_eq!(outcomes(&world).await, ["foreign_subordinate"; 5]);

    done(act(&world, "boss", "f", fund("lead", 1)).await);
    done(act(&world, "boss", "g", retire("lead")).await);
}

#[sqlx::test(migrations = false)]
async fn a_create_that_is_refused_leaves_no_subordinate(pool: PgPool) {
    let world = World::new(pool).await;

    let over = act(&world, "worker", "a", create("new", WORKER_HOLDS + 1)).await;
    assert_eq!(refusal(over), ReasonCode::OverBudget);
    let taken = act(&world, "lead", "b", create("peer", 1)).await;
    assert_eq!(refusal(taken), ReasonCode::RegistryRefused);
    assert!(active(&world, "peer").await);
    // Refused by a policy, after the name was registered.
    let forbidding = gateway_forbidding(world.books.clone(), "createSubordinate");
    let denied = act_on(&forbidding, "lead", "c", create("new", 1)).await;
    assert_eq!(refusal(denied), ReasonCode::NotPermitted);
    assert!(retired(&world, "new").await);
    assert_eq!(movements(&world).await, 0);

    done(act(&world, "lead", "d", create("other", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn what_cannot_be_carried_out_is_refused_and_nothing_is_filed(pool: PgPool) {
    let world = World::new(pool).await;
    for (name, call) in [("a", read_task()), ("b", amend(5))] {
        let reason = refusal(act(&world, "lead", name, call).await);
        assert_eq!(reason, ReasonCode::NoExecutor);
    }
    let detail = world.last().await.detail();
    assert_eq!(detail, "proposeAmendment");
    assert_eq!(world.count("geekofio.approval_request").await, 0);

    // A forbidden action is still flagged as one, and a policy's refusal is still its own.
    let rules = forbidden().remove(0);
    let reason = refusal(act(&world, "lead", "c", rules).await);
    assert_eq!(reason, ReasonCode::ForbiddenAction);
    let reason = refusal(act(&world, "lead", "d", amend(1)).await);
    assert_eq!(reason, ReasonCode::NotPermitted);
}

#[sqlx::test(migrations = false)]
async fn a_name_that_is_no_agent_is_refused_under_no_key(pool: PgPool) {
    let world = World::new(pool).await;
    let page = r#"Geekofio::PublicPage::"lead""#.parse().unwrap();
    for _ in 0..2 {
        let acted = world
            .gateway
            .act(&page, &key("k"), fund("worker", 1))
            .await
            .unwrap();
        assert_eq!(refusal(acted), ReasonCode::InvalidIdentifier);
    }
    assert_eq!(world.count("geekofio.action").await, 0);
    assert_eq!(world.count("geekofio.audit_entry").await, 2);
}

#[sqlx::test(migrations = false)]
async fn one_connection_is_enough(pool: PgPool) {
    let world = World::new(pool).await;
    let one = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::raw_sql("set role geekofio_gateway")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(world.owner.connect_options().as_ref().clone())
        .await
        .unwrap();
    let gateway = gateway_over(one);

    done(act_on(&gateway, "lead", "a", create("new", 1)).await);
    done(act_on(&gateway, "lead", "b", fund("new", 1)).await);
    done(act_on(&gateway, "lead", "c", retire("new")).await);
    let held = act_on(&gateway, "lead", "d", fund("worker", THRESHOLD + 1)).await;
    let request = waiting(held);
    assert_eq!(
        act_on(&gateway, "lead", "d", fund("worker", THRESHOLD + 1)).await,
        Acted::Held(request)
    );
    world.answer(request, true).await;
    done(act_on(&gateway, "lead", "d", fund("worker", THRESHOLD + 1)).await);
    let call = Call::ReadTask {
        task: "t".to_owned(),
    };
    refusal(act_on(&gateway, "lead", "e", call).await);
}
