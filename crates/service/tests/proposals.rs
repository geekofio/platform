//! A subordinate registered for a decision, and the claim of an approval.

mod common;

use std::time::Duration;

use common::*;
use geekofio_gateway::{DenyReason, PolicyFiles};
use geekofio_service::{ApprovalRefusal, Call, ServiceError};
use geekofio_store::ledger::{self, Micros};
use geekofio_store::{agents, lease};
use sqlx::PgPool;

const BIG: i64 = THRESHOLD + 100;

/// Still registered and waiting to be activated.
async fn waits(world: &World, name: &str) -> bool {
    agents::proposal(&world.books, &uid(name)).await.is_ok()
}

async fn assert_never_starts(world: &World, name: &str) {
    agents::activate(&world.books, &uid(name))
        .await
        .unwrap_err();
    agents::chain(&world.books, &uid(name)).await.unwrap_err();
    assert!(!waits(world, name).await);
}

/// The registry's rows, which a refusal ahead of the proposal leaves as they are.
async fn registry(world: &World) -> [i64; 2] {
    [
        world.count("geekofio.agent").await,
        world.count("geekofio.agent_retirement").await,
    ]
}

#[sqlx::test(migrations = false)]
async fn a_lapsed_lease_or_an_overdrawn_budget_registers_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let before = registry(&world).await;
    let (micros, balance) = (WORKER_HOLDS + 1, WORKER_HOLDS);
    let outcome = world.call("worker", create("new", micros)).await;
    let over = DenyReason::OverBudget {
        micros,
        held: balance,
    };
    assert_eq!(denied(outcome), over);
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("over_budget"));
    assert!(
        row.context
            .contains(r#"["withinParentBudget","bool",false]"#)
    );

    lease::check_in(&world.steward, Duration::from_micros(1))
        .await
        .unwrap();
    let outcome = world.call("worker", create("new", 1)).await;
    assert_eq!(denied(outcome), DenyReason::LeaseLapsed);
    assert_eq!(registry(&world).await, before);

    lease::check_in(&world.steward, DAY).await.unwrap();
    held(world.call("worker", create("new", WORKER_HOLDS)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_refused_proposal_can_never_be_activated(pool: PgPool) {
    let world = World::new(pool).await;
    let strict = world.forbidding("createSubordinate").await;
    let outcome = strict.call(&uid("worker"), create("no", 1)).await.unwrap();
    assert_eq!(denied(outcome), not_permitted("boss"));
    world.tally(1).await;
    assert_never_starts(&world, "no").await;
    world.record(PolicyFiles::CARRIED).await;
    // The name is spent with it.
    let again = denied(world.call("worker", create("no", 1)).await);
    assert!(
        matches!(again, DenyReason::RegistryRefused { .. }),
        "{again:?}"
    );

    allowed(world.call("worker", create("fine", 1)).await);
    agents::activate(&world.books, &uid("fine")).await.unwrap();
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_held_subordinate_starts_only_on_an_approval(pool: PgPool) {
    let world = World::new(pool).await;
    let claimed = held(world.call("lead", create("yes", BIG)).await);
    let pending = world.claim("lead", create("yes", BIG), claimed).await;
    assert_eq!(unclaimed(pending), ApprovalRefusal::Pending);
    assert!(waits(&world, "yes").await);

    let filed = world.pending().await;
    let filed = &filed[0];
    assert_eq!(filed.resource, text("yes"));
    assert!(filed.context.contains(&format!("\"budgetMicros\": {BIG}")));
    assert!(filed.context.contains("\"expiresAtMicros\": "));

    world.answer(claimed, true).await;
    let permit = permitted(world.claim("lead", create("yes", BIG), claimed).await);
    let redeemed = permit.redeem(&world.gateway).await;
    assert_eq!(redeemed, Ok((uid("lead"), create("yes", BIG))));
    let again = world.claim("lead", create("yes", BIG), claimed).await;
    assert_eq!(unclaimed(again), ApprovalRefusal::AlreadyUsed);
    assert!(waits(&world, "yes").await);

    let refused = held(world.call("lead", create("no", BIG)).await);
    world.answer(refused, false).await;
    let outcome = world.claim("lead", create("no", BIG), refused).await;
    assert_eq!(unclaimed(outcome), ApprovalRefusal::Refused);
    assert_never_starts(&world, "no").await;
    let gone = world.claim("lead", create("no", BIG), refused).await;
    assert_eq!(denied(gone), DenyReason::RetiredAgent { agent: text("no") });

    let late = held(world.call("lead", create("late", BIG)).await);
    world.expire_request(late).await;
    let outcome = world.claim("lead", create("late", BIG), late).await;
    assert_eq!(unclaimed(outcome), ApprovalRefusal::Expired);
    assert_never_starts(&world, "late").await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_must_match_what_the_steward_was_shown(pool: PgPool) {
    let world = World::new(pool).await;
    let id = held(world.call("lead", create("new", BIG)).await);
    world.answer(id, true).await;
    let other_expiry = Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at: soon() - Duration::from_secs(1),
        budget_micros: BIG,
        kind: any::kind(),
    };
    for call in [create("new", BIG + 1), other_expiry] {
        let outcome = world.claim("lead", call, id).await;
        assert_eq!(unclaimed(outcome), ApprovalRefusal::Unknown);
        // A mistaken claim leaves the proposal for the right one.
        assert!(waits(&world, "new").await);
    }
    allowed(world.claim("lead", create("new", BIG), id).await);

    let id = held(world.call("lead", fund("worker", BIG)).await);
    world.answer(id, true).await;
    let outcome = world.claim("lead", fund("worker", BIG + 1), id).await;
    assert_eq!(unclaimed(outcome), ApprovalRefusal::Unknown);
    allowed(world.claim("lead", fund("worker", BIG), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_is_for_the_agents_own_live_proposal(pool: PgPool) {
    let world = World::new(pool).await;
    let id = held(world.call("lead", create("new", BIG)).await);
    world.answer(id, true).await;

    let outcome = world.claim("boss", create("new", BIG), id).await;
    let agent = text("new");
    assert_eq!(denied(outcome), DenyReason::ForeignSubordinate { agent });
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("foreign_subordinate"));
    assert!(row.context.contains(r#"["actorIsParent","bool",false]"#));
    assert_eq!(row.chain, [text("boss")]);
    assert!(waits(&world, "new").await);

    let outcome = world.claim("lead", create("ghost", BIG), id).await;
    let agent = text("ghost");
    assert_eq!(denied(outcome), DenyReason::UnknownAgent { agent });

    agents::activate(&world.books, &uid("new")).await.unwrap();
    let outcome = world.claim("lead", create("new", BIG), id).await;
    let reason = denied(outcome);
    assert!(
        matches!(reason, DenyReason::RegistryRefused { .. }),
        "{reason:?}"
    );
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_reads_and_decides_everything_again(pool: PgPool) {
    let world = World::new(pool).await;
    let publish = || Call::PublishExport {
        export: "q3".to_owned(),
    };
    let id = held(world.call("worker", publish()).await);
    let money = held(world.call("lead", fund("worker", BIG)).await);
    world.answer(id, true).await;
    world.answer(money, true).await;

    lease::check_in(&world.steward, Duration::from_micros(1))
        .await
        .unwrap();
    let outcome = world.claim("worker", publish(), id).await;
    assert_eq!(denied(outcome), DenyReason::LeaseLapsed);
    lease::check_in(&world.steward, DAY).await.unwrap();

    let micros = Micros::new(LEAD_HOLDS - BIG + 1).unwrap();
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
    let outcome = world.claim("lead", fund("worker", BIG), money).await;
    assert_eq!(denied(outcome), not_permitted("boss"));
    assert_eq!(world.count("geekofio.approval_use").await, 0);

    // Neither refusal used an approval up.
    allowed(world.claim("worker", publish(), id).await);

    let id = held(world.call("worker", publish()).await);
    world.answer(id, true).await;
    agents::retire(&world.books, &uid("lead")).await.unwrap();
    let outcome = world.claim("worker", publish(), id).await;
    let agent = text("lead");
    assert_eq!(denied(outcome), DenyReason::RetiredAgent { agent });
    assert_eq!(world.count("geekofio.approval_use").await, 1);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_approval_is_an_error_and_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let id = held(world.call("lead", create("new", BIG)).await);
    world.answer(id, true).await;
    world
        .sql("revoke select on geekofio.approval_decision from geekofio_gateway")
        .await;
    let error = world
        .gateway
        .claim(&uid("lead"), create("new", BIG), id)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ServiceError::Approval(cause)
            if cause.to_string().contains("permission denied")),
        "{error:?}"
    );
    world.tally(2).await;
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("unclaimed"));
    assert!(row.detail().contains("unreadable: "), "{}", row.detail());
    assert!(waits(&world, "new").await);
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    world
        .sql("grant select on geekofio.approval_decision to geekofio_gateway")
        .await;
    allowed(world.claim("lead", create("new", BIG), id).await);
    world.finish().await;
}
