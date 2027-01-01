//! A stop against the pipeline: at the first decision, before a proposal is registered, and
//! between the decision's entry and the permit.

mod common;

use common::held::*;
use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::{ApprovalRefusal, Call, Outcome, RedeemRefusal, ServiceError};
use geekofio_store::{StoreError, agents, lease, stop};
use sqlx::PgPool;

fn stopped_midway() -> DenyReason {
    overtaken("the steward has stopped the system")
}

async fn halt(world: &World) {
    stop::stop(&world.steward, None).await.unwrap();
}

/// A stop that is over, under a lease renewed since.
async fn halt_and_resume(world: &World) {
    halt(world).await;
    resume(world).await;
    lease::check_in(&world.steward, DAY).await.unwrap();
}

async fn resume(world: &World) {
    let stopped = stop::latest(&world.steward).await.unwrap().unwrap();
    stop::resume(&world.steward, stopped.id, stopped.recorded, "drill over")
        .await
        .unwrap();
}

async fn restart(world: &World) {
    resume(world).await;
    lease::check_in(&world.steward, DAY).await.unwrap();
}

/// A call whose entries the caller accounts for, the stop's and the resume's among them.
async fn ask(world: &World, call: Call, entries: i64) -> Outcome {
    let outcome = world.gateway.call(&uid("lead"), call).await.unwrap();
    world.tally(entries).await;
    outcome
}

async fn actions(world: &World, entries: usize) -> Vec<String> {
    let log = world.log().await;
    let from = log.len() - entries;
    log[from..]
        .iter()
        .map(|row| row.action.rsplit('"').nth(1).unwrap().to_owned())
        .collect()
}

#[sqlx::test(migrations = false)]
async fn a_stopped_system_permits_holds_and_registers_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    halt(&world).await;
    let agents_before = world.count("geekofio.agent").await;

    // The first refusal comes behind the stop's own entry.
    for (call, entries) in [(read_task(), 2), (create("new", 1), 1), (publish(), 1)] {
        let outcome = ask(&world, call, entries).await;
        assert_eq!(denied(outcome), DenyReason::Stopped);
    }
    assert_eq!(world.count("geekofio.agent").await, agents_before);
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    assert_eq!(
        actions(&world, 4).await,
        [
            "stopSystem",
            "readTask",
            "createSubordinate",
            "publishExport"
        ]
    );
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("stopped"));

    resume(&world).await;
    let outcome = ask(&world, read_task(), 2).await;
    assert_eq!(denied(outcome), DenyReason::LeaseLapsed);
    lease::check_in(&world.steward, DAY).await.unwrap();
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

/// Holds the log while `call` is decided, so that `change` lands before its entry does.
async fn call_around(
    world: &World,
    call: Call,
    change: impl Future<Output = ()>,
) -> Result<Outcome, ServiceError> {
    let held = world.hold_log().await;
    let agent = uid("lead");
    let (outcome, ()) = tokio::join!(world.gateway.call(&agent, call), async {
        world.until_waiting(1, LOG).await;
        change.await;
        held.commit().await.unwrap();
    });
    outcome
}

#[sqlx::test(migrations = false)]
async fn a_stop_while_the_log_is_held_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    for (call, name) in [(read_task(), None), (create("new", 1), Some("new"))] {
        let outcome = call_around(&world, call, halt(&world)).await;
        assert_eq!(denied(outcome.unwrap()), stopped_midway());
        // The stop's entry, the call's, and the refusal that cancels the call's.
        world.tally(3).await;
        assert_eq!(
            last_outcomes(&world, 3).await,
            ["allow", "allow", "overtaken"]
        );
        assert_eq!(actions(&world, 3).await[0], "stopSystem");
        if let Some(name) = name {
            assert_never_starts(&world, name).await;
        }
        restart(&world).await;
        // The resume's entry comes with it.
        allowed(ask(&world, read_task(), 2).await);
    }
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_before_a_proposal_is_registered_registers_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let agents_before = world.count("geekofio.agent").await;
    // The registry is held before the lease is read ahead of the proposal.
    let held = world.hold_table("agent", "access exclusive").await;

    let lead = uid("lead");
    let (outcome, ()) = tokio::join!(world.gateway.call(&lead, create("new", 1)), async {
        world.until_waiting(1, "geekofio.agent").await;
        halt(&world).await;
        held.commit().await.unwrap();
    });

    assert_eq!(denied(outcome.unwrap()), DenyReason::Stopped);
    world.tally(2).await;
    assert_eq!(world.count("geekofio.agent").await, agents_before);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_on_a_stopped_system_uses_nothing_and_the_approval_is_void(pool: PgPool) {
    let world = World::new(pool).await;
    let id = held(world.call("lead", publish()).await);
    world.answer(id, true).await;
    halt(&world).await;

    let outcome = world.gateway.claim(&uid("lead"), publish(), id).await;

    assert_eq!(denied(outcome.unwrap()), DenyReason::Stopped);
    world.tally(2).await;
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    restart(&world).await;
    let outcome = world.gateway.claim(&uid("lead"), publish(), id).await;
    assert_eq!(unclaimed(outcome.unwrap()), ApprovalRefusal::Ended);
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    // The resume's entry and the claim's two.
    world.tally(3).await;
    world.finish().await;
}

/// Claims an approved request and stops the system while the claim's `entry`th write of the
/// log waits.
async fn stop_during_claim(world: &World, entry: usize) -> Outcome {
    let filed = world.gateway.call(&uid("lead"), publish()).await;
    let id = common::held(filed.unwrap());
    world.answer(id, true).await;
    let held = world.hold_log().await;
    let (lead, call) = (uid("lead"), publish());
    let (outcome, ()) = tokio::join!(world.gateway.claim(&lead, call, id), async {
        world.until_waiting(1, LOG).await;
        if entry == 0 {
            halt(world).await;
            held.commit().await.unwrap();
            return;
        }
        // Lets the first write through and holds the second.
        let next = world.hold_log();
        let (next, ()) = tokio::join!(next, async {
            world.until_waiting(2, LOG).await;
            held.commit().await.unwrap();
        });
        world.until_waiting(1, LOG).await;
        halt(world).await;
        next.commit().await.unwrap();
    });
    outcome.unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_stop_while_a_claim_is_logged_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    for entry in [0, 1] {
        let uses = world.count("geekofio.approval_use").await;
        let outcome = stop_during_claim(&world, entry).await;
        // A stop ahead of the claim of the queue leaves the approval unused.
        if entry == 0 {
            assert_eq!(unclaimed(outcome), ApprovalRefusal::Ended);
            assert_eq!(world.count("geekofio.approval_use").await, uses);
        } else {
            assert_eq!(denied(outcome), stopped_midway());
        }
        assert!(actions(&world, 3).await.contains(&"stopSystem".to_owned()));
        restart(&world).await;
        let outcome = world.gateway.call(&uid("lead"), read_task()).await;
        allowed(outcome.unwrap());
    }
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_stop_record_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke select on geekofio.steward_stop from geekofio_gateway")
        .await;
    let entries = world.entries().await;

    // The log cannot say what it holds of the stops, so it takes nothing.
    let refused = world.gateway.call(&uid("lead"), read_task()).await;

    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(world.entries().await, entries);
    agents::chain(&world.books, &uid("lead")).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_permit_from_before_a_stop_is_dead_after_the_resume(pool: PgPool) {
    let world = World::new(pool).await;
    let during = permitted(world.call("lead", read_task()).await);
    let resumed = permitted(world.call("lead", read_task()).await);
    let after = permitted(world.call("lead", read_task()).await);

    halt(&world).await;
    let redeemed = during.redeem(&world.gateway).await;
    assert_eq!(redeemed, Err(RedeemRefusal::Stopped));

    resume(&world).await;
    // A resume renews nothing.
    let redeemed = resumed.redeem(&world.gateway).await;
    assert_eq!(redeemed, Err(RedeemRefusal::LeaseLapsed));
    lease::check_in(&world.steward, DAY).await.unwrap();
    let redeemed = after.redeem(&world.gateway).await;
    assert_eq!(redeemed, Err(RedeemRefusal::Stopped));
}

#[sqlx::test(migrations = false)]
async fn a_stop_that_is_over_before_the_recheck_still_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;

    let outcome = call_around(&world, read_task(), async {
        halt(&world).await;
        restart(&world).await;
    })
    .await;

    assert_eq!(denied(outcome.unwrap()), stopped_midway());
    // The stop, the resume, the call and the refusal that cancels it.
    world.tally(4).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_ends_a_held_call_whether_or_not_it_was_approved(pool: PgPool) {
    let world = World::new(pool).await;
    let approved = held(world.call("lead", publish()).await);
    world.answer(approved, true).await;
    let undecided = held(world.call("lead", create("new", THRESHOLD + 1)).await);

    halt(&world).await;
    restart(&world).await;

    for (call, id) in [
        (publish(), approved),
        (create("new", THRESHOLD + 1), undecided),
    ] {
        let outcome = world.gateway.claim(&uid("lead"), call, id).await.unwrap();
        assert_eq!(unclaimed(outcome), ApprovalRefusal::Ended);
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("unclaimed"));
        let why = format!("request {}: ended by a stop", id.0);
        assert!(row.detail().contains(&why), "{}", row.detail());
    }
    assert_never_starts(&world, "new").await;
    assert!(agents::proposal(&world.books, &uid("new")).await.is_err());
    assert_eq!(world.count("geekofio.approval_use").await, 0);

    // Asked for again, it is approved and permitted.
    let again = held(world.gateway.call(&uid("lead"), publish()).await.unwrap());
    world.answer(again, true).await;
    let outcome = world.gateway.claim(&uid("lead"), publish(), again).await;
    allowed(outcome.unwrap());
}

#[sqlx::test(migrations = false)]
async fn a_stop_while_the_filing_waits_is_refused_by_the_database_and_logged(pool: PgPool) {
    let world = World::new(pool).await;
    // Holds the request's insert, which is ahead of the filing's own last look.
    let held = world.hold_table("approval_request", "exclusive").await;

    let lead = uid("lead");
    let (outcome, ()) = tokio::join!(world.gateway.call(&lead, create("new", 501)), async {
        world.until_waiting(1, "geekofio.approval_request").await;
        halt(&world).await;
        held.commit().await.unwrap();
    });

    assert!(
        matches!(outcome, Err(ServiceError::Approval(StoreError::Stopped))),
        "{outcome:?}"
    );
    // The call, the stop's entry and the refusal that cancels the call's.
    world.tally(3).await;
    assert_eq!(
        last_outcomes(&world, 3).await,
        ["needs_approval", "allow", "overtaken"]
    );
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    assert_never_starts(&world, "new").await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_while_a_held_call_is_logged_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;

    let outcome = call_around(&world, publish(), halt(&world)).await;

    assert_eq!(denied(outcome.unwrap()), stopped_midway());
    world.tally(3).await;
    assert_eq!(
        last_outcomes(&world, 2).await,
        ["needs_approval", "overtaken"]
    );
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    world.finish().await;
}

/// Redeems a fresh permit, with the charter read held back while `change` lands.
async fn redeem_around(
    world: &World,
    change: impl Future<Output = ()>,
) -> Result<(), RedeemRefusal> {
    let permit = permitted(world.gateway.call(&uid("lead"), read_task()).await.unwrap());
    let table = world
        .hold_table("charter_in_force", "access exclusive")
        .await;
    let (redeemed, ()) = tokio::join!(permit.redeem(&world.gateway), async {
        world.until_waiting(1, "geekofio.charter_in_force").await;
        change.await;
        table.commit().await.unwrap();
    });
    redeemed.map(|_| ())
}

#[sqlx::test(migrations = false)]
async fn a_stop_while_a_permit_is_redeemed_voids_it(pool: PgPool) {
    let world = World::new(pool).await;
    assert_eq!(redeem_around(&world, async {}).await, Ok(()));
    let stopped = redeem_around(&world, halt(&world)).await;
    assert_eq!(stopped, Err(RedeemRefusal::Stopped));
    resume(&world).await;
    lease::check_in(&world.steward, DAY).await.unwrap();
    // Over by the time the lease is read, and the permit is dead all the same.
    let over = redeem_around(&world, halt_and_resume(&world)).await;
    assert_eq!(over, Err(RedeemRefusal::Stopped));
}

#[sqlx::test(migrations = false)]
async fn a_lapse_while_a_permit_is_redeemed_voids_it(pool: PgPool) {
    let world = World::new(pool).await;
    let lapsed = redeem_around(&world, stop(&world)).await;
    assert_eq!(lapsed, Err(RedeemRefusal::LeaseLapsed));
}

#[sqlx::test(migrations = false)]
async fn a_stop_resumed_while_a_request_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let table = world.hold_table("approval_request", "exclusive").await;
    let lead = uid("lead");
    let (outcome, ()) = tokio::join!(world.gateway.call(&lead, publish()), async {
        world.until_waiting(1, "geekofio.approval_request").await;
        halt_and_resume(&world).await;
        table.commit().await.unwrap();
    });

    assert_eq!(denied(outcome.unwrap()), stopped_midway());
    assert_eq!(world.count("geekofio.approval_request").await, 0);
}
