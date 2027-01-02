//! What a stop and a retirement do to a kind, as an agent meets them.

mod common;

use common::act::*;
use common::kinds::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::{DenyReason, PolicyFiles};
use geekofio_service::{Acted, ApprovalRefusal, Call, Config, Gateway, Kind};
use geekofio_store::{agents, approval, kinds, lease, stop};
use sqlx::PgPool;

fn reader() -> Kind {
    kind("reader", &["readTask"])
}

/// A stop, reviewed, resumed and checked in after.
async fn halt(world: &World) {
    let stopped = stop::stop(&world.steward, None).await.unwrap();
    let seen = stop::latest(&world.steward)
        .await
        .unwrap()
        .unwrap()
        .recorded;
    stop::resume(&world.steward, stopped.id, seen, "reviewed")
        .await
        .unwrap();
    lease::check_in(&world.steward, DAY).await.unwrap();
}

async fn stands(world: &World) -> bool {
    kinds::approved(&world.books, "reader").await.unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_stop_voids_a_kind_no_agent_has(pool: PgPool) {
    let world = World::new(pool).await;
    let first = queued(act(&world, "lead", "1", create_of("one", reader())).await);
    world.answer(first, true).await;
    assert!(stands(&world).await);

    halt(&world).await;

    let ended = act(&world, "lead", "1", create_of("one", reader())).await;
    assert!(
        matches!(
            ended,
            Acted::Refused {
                reason: ReasonCode::Unclaimed,
                ..
            }
        ),
        "{ended:?}"
    );
    let again = queued(act(&world, "lead", "2", create_of("two", reader())).await);
    let row = world.last().await;
    assert!(has(&row, "kindApproved", false), "{}", row.context);
    world.answer(again, true).await;
    done(act(&world, "lead", "2", create_of("two", reader())).await);

    // An agent has the kind now, and no stop takes its approval.
    halt(&world).await;
    done(act(&world, "lead", "3", create_of("three", reader())).await);
    assert!(world.pending().await.is_empty());
}

#[sqlx::test(migrations = false)]
async fn a_claim_after_a_stop_says_the_request_ended(pool: PgPool) {
    let world = World::new(pool).await;
    let first = held(world.call("lead", create_of("one", reader())).await);
    // Approved, and no agent is made of it.
    world.answer(first, true).await;
    let big = || Call::CreateSubordinate {
        agent: "big".to_owned(),
        expires_at: soon(),
        budget_micros: THRESHOLD + 1,
        kind: reader(),
    };
    // Held for its budget, and filed saying that the kind is approved.
    let second = held(world.call("lead", big()).await);
    assert!(has(&world.last().await, "kindApproved", true));
    world.answer(second, true).await;

    halt(&world).await;

    let claims = [
        ("one", create_of("one", reader()), first),
        ("big", big(), second),
    ];
    for (name, call, id) in claims {
        let outcome = world.gateway.claim(&uid("lead"), call, id).await.unwrap();
        assert_eq!(unclaimed(outcome), ApprovalRefusal::Ended, "{name}");
        // The proposal is retired with its request.
        agents::proposal(&world.books, &uid(name))
            .await
            .unwrap_err();
    }
    assert_eq!(world.count("geekofio.agent_retirement").await, 2);
}

#[sqlx::test(migrations = false)]
async fn nothing_is_created_under_a_retired_kind(pool: PgPool) {
    let world = World::new(pool).await;
    let approved = queued(act(&world, "lead", "1", create_of("one", reader())).await);
    let waiting = queued(act(&world, "lead", "2", create_of("two", reader())).await);
    world.answer(approved, true).await;

    kinds::retire(&world.steward, "reader").await.unwrap();

    let agents = world.count("geekofio.agent").await;
    let lead = uid("lead");
    let outcome = world.gateway.call(&lead, create_of("new", reader()));
    let reason = denied(outcome.await.unwrap());
    assert!(
        matches!(&reason, DenyReason::RegistryRefused { message } if message.contains("retired")),
        "{reason:?}"
    );
    assert_eq!(world.count("geekofio.agent").await, agents);
    // Approved before the retirement, and never started.
    let held = act(&world, "lead", "1", create_of("one", reader())).await;
    assert_eq!(held, Acted::Held(approved));
    assert_eq!(
        world.last().await.reason.as_deref(),
        Some("registry_refused")
    );
    // And what waits can be approved no more.
    let digest = world.pending().await[0].digest;
    let refused = approval::decide(&world.steward, waiting, true, &digest).await;
    assert!(refused.is_err(), "{refused:?}");
    approval::decide(&world.steward, waiting, false, &digest)
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_filed_word_that_a_kind_was_approved_is_not_told_to_the_policies(pool: PgPool) {
    let world = World::new(pool).await;
    let first = held(world.call("lead", create_of("one", reader())).await);
    // Approved, and no agent is made of it.
    world.answer(first, true).await;
    let big = || Call::CreateSubordinate {
        agent: "big".to_owned(),
        expires_at: soon(),
        budget_micros: THRESHOLD + 1,
        kind: reader(),
    };
    // Held for its budget, and filed saying that the kind is approved.
    let filed = held(world.call("lead", big()).await);
    halt(&world).await;
    // With the line moved past the budget, only the kind can hold the call for a person.
    let raised = Config {
        approval_threshold_micros: THRESHOLD * 2,
        ..config()
    };
    let gateway = Gateway::new(PolicyFiles::CARRIED, world.books.clone(), raised).unwrap();

    let outcome = gateway.claim(&uid("lead"), big(), filed).await.unwrap();

    unclaimed(outcome);
    let log = world.log().await;
    let [.., verdict, _] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!(verdict.outcome, "needs_approval", "{verdict:?}");
    assert!(has(verdict, "kindApproved", true), "{}", verdict.context);
}
