//! What comes of a claim: overtaken, lost on the way into the log, or made twice.

mod common;

use common::held::*;
use common::*;
use geekofio_service::{ApprovalRefusal, Call, Outcome, ServiceError};
use geekofio_store::StoreError;
use geekofio_store::approval::RequestId;
use geekofio_store::lease;
use sqlx::PgPool;

/// An approved request, with its row held so that the claim of it waits.
async fn approved(world: &World, agent: &str, call: Call) -> RequestId {
    let id = held(world.call(agent, call).await);
    world.answer(id, true).await;
    id
}

fn row_of(id: RequestId) -> String {
    format!(
        "select 1 from geekofio.approval_request where id = {} for update",
        id.0
    )
}

/// Claims while the request's row is held, so that `change` lands before the approval is used.
async fn claim_around(
    world: &World,
    agent: &str,
    call: Call,
    id: RequestId,
    change: impl Future<Output = ()>,
) -> Outcome {
    let held = world.hold(row_of(id)).await;
    let agent = uid(agent);
    let (outcome, ()) = tokio::join!(world.gateway.claim(&agent, call, id), async {
        world.until_waiting(1, "approval_use").await;
        change.await;
        held.commit().await.unwrap();
    });
    outcome.unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_claim_that_waits_past_the_lease_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let big = THRESHOLD + 1;
    let id = approved(&world, "lead", create("new", big)).await;
    let change = stop(&world);
    let outcome = claim_around(&world, "lead", create("new", big), id, change).await;
    assert_eq!(denied(outcome), lapsed());
    world.tally(2).await;
    assert_eq!(
        last_outcomes(&world, 2).await,
        ["needs_approval", "overtaken"]
    );
    let named = format!(r#"["approvalRequest","long",{}]"#, id.0);
    let last = world.last().await.context;
    assert!(last.contains(&named));
    assert!(!last.contains("cancels"), "{last}");
    // The approval is spent, so the proposal goes with it.
    assert_eq!(world.count("geekofio.approval_use").await, 1);
    assert_never_starts(&world, "new").await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_retired_while_a_claim_waits_stops_the_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved(&world, "worker", publish()).await;
    let change = retire_now(&world, "lead");
    let outcome = claim_around(&world, "worker", publish(), id, change).await;
    assert_eq!(denied(outcome), retired("lead"));
    world.tally(2).await;
    assert_eq!(
        last_outcomes(&world, 2).await,
        ["needs_approval", "overtaken"]
    );
    world.finish().await;
}

/// Claims an approved request and stops the lease between the claim's two entries.
async fn stopped_between_entries(world: &World, agent: &str, call: Call) -> (RequestId, Outcome) {
    let id = approved(world, agent, call.clone()).await;
    let row = world.hold(row_of(id)).await;
    let agent = uid(agent);
    let (outcome, ()) = tokio::join!(world.gateway.claim(&agent, call, id), async {
        world.until_waiting(1, "approval_use").await;
        // Taken between the claim's two entries.
        let log = world.hold_log().await;
        row.commit().await.unwrap();
        world.until_waiting(1, LOG).await;
        stop(world).await;
        log.commit().await.unwrap();
    });
    (id, outcome.unwrap())
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_lapses_while_the_claim_is_logged_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let (id, outcome) = stopped_between_entries(&world, "worker", publish()).await;
    assert_eq!(denied(outcome), lapsed());
    world.tally(3).await;
    assert_eq!(
        last_outcomes(&world, 3).await,
        ["needs_approval", "allow", "overtaken"]
    );
    let log = world.log().await;
    let [.., claimed, last] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert!(cancels(last, claimed), "{last:?}");
    // The approval went with it.
    lease::check_in(&world.steward, DAY).await.unwrap();
    let again = world.claim("worker", publish(), id).await;
    assert_eq!(unclaimed(again), ApprovalRefusal::AlreadyUsed);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_create_overtaken_while_its_claim_is_logged_never_starts(pool: PgPool) {
    let world = World::new(pool).await;
    let call = create("new", THRESHOLD + 1);
    let (_, outcome) = stopped_between_entries(&world, "lead", call).await;
    assert_eq!(denied(outcome), lapsed());
    world.tally(3).await;
    assert_never_starts(&world, "new").await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_that_cannot_be_logged_spends_the_approval_and_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let big = THRESHOLD + 1;
    let id = approved(&world, "lead", create("new", big)).await;
    world
        .sql(
            "alter table geekofio.audit_entry
                add constraint no_permit check (outcome <> 'allow') not valid",
        )
        .await;
    let error = world
        .gateway
        .claim(&uid("lead"), create("new", big), id)
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Log(_)), "{error:?}");
    world.tally(1).await;
    assert_eq!(world.count("geekofio.approval_use").await, 1);
    assert_never_starts(&world, "new").await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_result_that_cannot_be_logged_is_an_error(pool: PgPool) {
    let world = World::new(pool).await;
    let id = held(world.call("worker", publish()).await);
    world
        .sql(
            "alter table geekofio.audit_entry
                add constraint no_denial check (outcome <> 'deny') not valid",
        )
        .await;
    let error = world
        .gateway
        .claim(&uid("worker"), publish(), id)
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Log(_)), "{error:?}");
    world.tally(1).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_lost_entry_is_reported_ahead_of_a_failed_retirement(pool: PgPool) {
    let world = World::new(pool).await;
    let call = create("new", THRESHOLD + 1);
    let id = held(world.call("lead", call.clone()).await);
    world.answer(id, false).await;
    world
        .sql(
            "alter table geekofio.audit_entry
                add constraint no_denial check (outcome <> 'deny') not valid;
             revoke insert on geekofio.agent_retirement from geekofio_gateway",
        )
        .await;
    let claimed = world.gateway.claim(&uid("lead"), call, id).await;
    let error = claimed.unwrap_err();
    assert!(matches!(error, ServiceError::Log(_)), "{error:?}");
    world.tally(1).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_refused_proposal_is_retired_though_its_claim_cannot_be_logged(pool: PgPool) {
    let world = World::new(pool).await;
    let call = create("new", THRESHOLD + 1);
    let id = held(world.call("lead", call.clone()).await);
    world.answer(id, false).await;
    world
        .sql(
            "alter table geekofio.audit_entry
                add constraint no_denial check (outcome <> 'deny') not valid",
        )
        .await;
    let claimed = world.gateway.claim(&uid("lead"), call, id).await;
    let error = claimed.unwrap_err();
    assert!(matches!(error, ServiceError::Log(_)), "{error:?}");
    world.tally(1).await;
    assert_never_starts(&world, "new").await;
    world.finish().await;
}

// Takes the store's whole wait for the queue, 15 seconds.
#[sqlx::test(migrations = false)]
async fn a_claim_the_queue_gives_up_on_is_an_error(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved(&world, "worker", publish()).await;
    let row = world.hold(row_of(id)).await;
    let claimed = world.gateway.claim(&uid("worker"), publish(), id).await;
    let error = claimed.unwrap_err();
    assert!(
        matches!(error, ServiceError::Approval(StoreError::ApprovalBusy)),
        "{error:?}"
    );
    world.tally(2).await;
    assert_eq!(world.last().await.reason.as_deref(), Some("unclaimed"));
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    row.commit().await.unwrap();
    allowed(world.claim("worker", publish(), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn two_claims_of_one_approval_give_one_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved(&world, "worker", publish()).await;
    let row = world.hold(row_of(id)).await;
    let worker = uid("worker");
    let (first, second, ()) = tokio::join!(
        world.gateway.claim(&worker, publish(), id),
        world.gateway.claim(&worker, publish(), id),
        async {
            world.until_waiting(2, "approval_use").await;
            row.commit().await.unwrap();
        }
    );
    let outcomes = [first.unwrap(), second.unwrap()];
    let permits = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Outcome::Permitted(_)))
        .count();
    assert_eq!(permits, 1, "{outcomes:?}");
    world.tally(4).await;
    assert_eq!(world.count("geekofio.approval_use").await, 1);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn two_claims_of_a_refused_create_both_answer(pool: PgPool) {
    let world = World::new(pool).await;
    let big = THRESHOLD + 1;
    let id = held(world.call("lead", create("new", big)).await);
    world.answer(id, false).await;
    let queue = world
        .hold_table("approval_decision", "access exclusive")
        .await;
    let lead = uid("lead");
    let (first, second, ()) = tokio::join!(
        world.gateway.claim(&lead, create("new", big), id),
        world.gateway.claim(&lead, create("new", big), id),
        async {
            world.until_waiting(2, "approval_decision").await;
            queue.commit().await.unwrap();
        }
    );
    for outcome in [first, second] {
        let refusal = unclaimed(outcome.unwrap());
        assert_eq!(refusal, ApprovalRefusal::Refused);
    }
    world.tally(4).await;
    assert_never_starts(&world, "new").await;
    world.finish().await;
}
