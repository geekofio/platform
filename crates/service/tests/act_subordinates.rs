//! The gateway carries out what it permits on a subordinate, and refuses what it cannot.

mod common;

use common::act::*;
use common::any::agents;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::PolicyFiles;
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
    let returned = "geekofio.ledger_transaction where kind = 'return'";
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
async fn another_agents_child_is_foreign_whatever_state_it_is_in(pool: PgPool) {
    let world = World::new(pool).await;
    agents::propose_subordinate(&world.books, &uid("boss"), &uid("proposed"), soon())
        .await
        .unwrap();
    world.join("boss", "old").await;
    world.expire_agent("old").await;
    agents::retire(&world.books, &uid("peer")).await.unwrap();
    for name in ["peer", "proposed", "old"] {
        for (key, call) in [("f", fund(name, 1)), ("r", retire(name))] {
            let acted = act(&world, "lead", &format!("{key}-{name}"), call).await;
            assert_eq!(refusal(acted), ReasonCode::ForeignSubordinate, "{name}");
            let row = world.last().await;
            assert!(row.context.contains(r#"["actorIsParent","bool",false]"#));
        }
    }
    // To its own parent each is what it is.
    let acted = act(&world, "boss", "own", retire("peer")).await;
    assert_eq!(refusal(acted), ReasonCode::RetiredAgent);
}

/// The cost is made and not yet committed when the retirement reads what is free.
#[sqlx::test(migrations = false)]
async fn a_cost_that_lands_during_a_retirement_is_not_returned(pool: PgPool) {
    let world = World::new(pool).await;
    ledger::set_cap(&world.steward, Micros::new(10_000).unwrap())
        .await
        .unwrap();
    let mut spending = geekofio_store::transaction(&world.books).await.unwrap();
    let cost = Micros::new(100).unwrap();
    ledger::record_cost_in(&mut spending, &text("worker"), cost, "call")
        .await
        .unwrap();

    let (acted, ()) = tokio::join!(act(&world, "lead", "k", retire("worker")), async {
        world.until_waiting(1, "").await;
        spending.commit().await.unwrap();
    });

    done(acted);
    assert_eq!(world.holds("worker").await, 0);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS + WORKER_HOLDS - 100);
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
    let forbidding = world.forbidding("createSubordinate").await;
    let denied = act_on(&forbidding, "lead", "c", create("new", 1)).await;
    assert_eq!(refusal(denied), ReasonCode::NotPermitted);
    assert!(retired(&world, "new").await);
    assert_eq!(movements(&world).await, 0);

    world.record(PolicyFiles::CARRIED).await;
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
    assert_eq!(reason, ReasonCode::ForbiddenAction);
    let reason = refusal(act(&world, "lead", "e", amend(6)).await);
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
    assert_eq!(world.entries().await, 2);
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
