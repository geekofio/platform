//! The lease or an agent stops being current while a call or claim is being written down,
//! and what a permit that does issue is good until.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::{ApprovalRefusal, Call, Outcome, ServiceError};
use geekofio_store::approval::RequestId;
use geekofio_store::{agents, lease};
use sqlx::PgPool;

/// The word every statement that takes the log's lock has.
const LOG: &str = "pg_advisory_xact_lock";

fn overtaken(message: &str) -> DenyReason {
    DenyReason::Overtaken {
        message: message.to_owned(),
    }
}

fn lapsed() -> DenyReason {
    overtaken("the lease has lapsed")
}

fn retired(name: &str) -> DenyReason {
    overtaken(&format!("the agent {} is retired", text(name)))
}

fn publish() -> Call {
    Call::PublishExport {
        export: "q3".to_owned(),
    }
}

/// The outcomes of the log's last `entries` entries.
async fn last_outcomes(world: &World, entries: usize) -> Vec<String> {
    let log = world.log().await;
    let from = log.len() - entries;
    log[from..]
        .iter()
        .map(|row| row.reason.clone().unwrap_or_else(|| row.outcome.clone()))
        .collect()
}

async fn assert_never_starts(world: &World, name: &str) {
    agents::activate(&world.books, &uid(name))
        .await
        .unwrap_err();
}

/// Holds the log while `call` is decided, so that `change` lands before its entry does.
async fn call_around(
    world: &World,
    agent: &str,
    call: Call,
    change: impl Future<Output = ()>,
) -> Result<Outcome, ServiceError> {
    let held = world.hold_log().await;
    let agent = uid(agent);
    let (outcome, ()) = tokio::join!(world.gateway.call(&agent, call), async {
        world.until_waiting(1, LOG).await;
        change.await;
        held.commit().await.unwrap();
    });
    outcome
}

/// The steward's stop: a check-in that is over by the next read. No test waits for a lease.
async fn stop(world: &World) {
    lease::check_in(&world.steward, Duration::from_micros(1))
        .await
        .unwrap();
}

async fn retire_now(world: &World, name: &str) {
    agents::retire(&world.books, &uid(name)).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_lapses_while_the_log_is_held_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    for (call, name) in [(read_task(), None), (create("new", 1), Some("new"))] {
        lease::check_in(&world.steward, DAY).await.unwrap();
        let outcome = call_around(&world, "lead", call, stop(&world)).await;
        assert_eq!(denied(outcome.unwrap()), lapsed());
        world.tally(2).await;
        assert_eq!(last_outcomes(&world, 2).await, ["allow", "overtaken"]);
        if let Some(name) = name {
            assert_never_starts(&world, name).await;
        }
    }
    lease::check_in(&world.steward, DAY).await.unwrap();
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_lease_is_not_logged_as_lapsed(pool: PgPool) {
    let world = World::new(pool).await;
    let change = world.sql("revoke select on geekofio.steward_check_in from geekofio_gateway");
    let outcome = call_around(&world, "lead", read_task(), change).await;
    let reason = denied(outcome.unwrap());
    assert!(
        matches!(&reason, DenyReason::Overtaken { message }
            if message.starts_with("the lease could not be read: ")
                && message.contains("permission denied")),
        "{reason:?}"
    );
    world.tally(2).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_overtaken_entry_names_the_allow_it_cancels(pool: PgPool) {
    let world = World::new(pool).await;
    // Two calls the log cannot otherwise tell apart, and only the second is overtaken.
    allowed(world.call("lead", read_task()).await);
    let outcome = call_around(&world, "lead", read_task(), stop(&world)).await;
    assert_eq!(denied(outcome.unwrap()), lapsed());
    world.tally(2).await;
    let log = world.log().await;
    let [first, second, last] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!(first.context, second.context);
    assert!(cancels(last, second), "{last:?}");
    assert!(!cancels(last, first));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_retired_while_the_log_is_held_stops_the_permit(pool: PgPool) {
    let world = World::new(pool).await;
    // The subordinate the call is about.
    for (call, target) in [
        (fund("worker", 1), "worker"),
        (create("new", 1), "new"),
        (retire("peer"), "peer"),
    ] {
        let agent = if target == "peer" { "boss" } else { "lead" };
        let change = retire_now(&world, target);
        let outcome = call_around(&world, agent, call, change).await;
        assert_eq!(denied(outcome.unwrap()), retired(target));
        world.tally(2).await;
        assert_eq!(last_outcomes(&world, 2).await, ["allow", "overtaken"]);
    }
    // And one of the acting agent's own chain.
    let change = retire_now(&world, "boss");
    let outcome = call_around(&world, "lead", create("other", 1), change).await;
    assert_eq!(denied(outcome.unwrap()), retired("boss"));
    world.tally(2).await;
    // Retired with the call that registered it, whatever stopped it.
    assert_eq!(world.count("geekofio.agent_retirement").await, 5);
    world.finish().await;
}

/// Returns once the database's clock is past the agent's expiry.
async fn until_expired(world: &World, name: &str) {
    let past = format!(
        "geekofio.agent where uid = '{}' and expires_at < clock_timestamp()",
        text(name)
    );
    while world.count(&past).await == 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_before_the_lease_is_read_stops_the_permit(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql(format!(
            "alter table geekofio.agent disable trigger agent_is_final;
             update geekofio.agent set expires_at = clock_timestamp() + interval '4 seconds'
              where uid = '{}';
             alter table geekofio.agent enable always trigger agent_is_final",
            text("worker")
        ))
        .await;
    let log = world.hold_log().await;
    let worker = uid("worker");
    let (outcome, ()) = tokio::join!(world.gateway.call(&worker, read_task()), async {
        world.until_waiting(1, LOG).await;
        let lease = world
            .hold_table("steward_check_in", "access exclusive")
            .await;
        log.commit().await.unwrap();
        // The chain has been read again by now, and the lease has not.
        world.until_waiting(1, "steward_check_in").await;
        until_expired(&world, "worker").await;
        lease.commit().await.unwrap();
    });
    let reason = denied(outcome.unwrap());
    assert_eq!(
        reason,
        overtaken("an agent the call depends on has expired")
    );
    world.tally(2).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_refusal_that_cannot_be_logged_is_an_error(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql(
            "alter table geekofio.audit_entry
                add constraint no_denial check (outcome <> 'deny') not valid",
        )
        .await;
    let change = retire_now(&world, "boss");
    let error = call_around(&world, "lead", create("new", 1), change)
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Log(_)), "{error:?}");
    world.tally(1).await;
    assert_never_starts(&world, "new").await;
    let retirements = world.count("geekofio.agent_retirement").await;
    assert_eq!(retirements, 2);
    world.finish().await;
}

async fn expiry_of(world: &World, from: &str) -> SystemTime {
    let micros: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select (extract(epoch from expires_at) * 1000000)::int8 from {from}"
    )))
    .fetch_one(&world.owner)
    .await
    .unwrap();
    UNIX_EPOCH + Duration::from_micros(micros.try_into().unwrap())
}

#[sqlx::test(migrations = false)]
async fn a_permit_is_good_until_the_first_expiry_it_rests_on(pool: PgPool) {
    let world = World::new(pool).await;
    let lease_row = "geekofio.steward_check_in order by id desc limit 1";
    let agent_row = |name: &str| format!("geekofio.agent where uid = '{}'", text(name));

    // The agents expire half a day out, and the lease a day out.
    let permit = permitted(world.call("lead", read_task()).await);
    let lead = expiry_of(&world, &agent_row("lead")).await;
    let chain = expiry_of(&world, &agent_row("boss")).await.min(lead);
    assert_eq!(permit.valid_until(), chain);
    assert!(permit.good_at(chain - Duration::from_micros(1)));
    assert!(!permit.good_at(chain));

    // A subordinate that expires first bounds a call about it.
    let early = soon() - DAY / 4;
    agents::propose_subordinate(&world.books, &uid("lead"), &uid("brief"), early)
        .await
        .unwrap();
    agents::activate(&world.books, &uid("brief")).await.unwrap();
    for call in [retire("brief"), create("new", 1)] {
        let until = match call {
            Call::RetireSubordinate { .. } => expiry_of(&world, &agent_row("brief")).await,
            _ => chain,
        };
        let permit = permitted(world.call("lead", call).await);
        assert_eq!(permit.valid_until(), until);
    }

    lease::check_in(&world.steward, DAY / 24).await.unwrap();
    let permit = permitted(world.call("lead", read_task()).await);
    assert_eq!(permit.valid_until(), expiry_of(&world, lease_row).await);
    world.finish().await;
}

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

#[sqlx::test(migrations = false)]
async fn a_dropped_call_leaves_what_it_had_written(pool: PgPool) {
    let world = World::new(pool).await;
    let lead = uid("lead");

    // A decision with no request in the queue.
    let queue = world.hold_table("approval_request", "exclusive").await;
    tokio::select! {
        outcome = world.gateway.call(&lead, publish()) => panic!("{outcome:?}"),
        () = world.until_waiting(1, "approval_request") => {}
    }
    queue.commit().await.unwrap();
    world.tally(1).await;
    assert_eq!(world.last().await.outcome, "needs_approval");

    // A proposal with no decision.
    let log = world.hold_log().await;
    tokio::select! {
        outcome = world.gateway.call(&lead, create("new", 1)) => panic!("{outcome:?}"),
        () = world.until_waiting(1, LOG) => {}
    }
    log.commit().await.unwrap();
    assert!(agents::proposal(&world.books, &uid("new")).await.is_ok());

    allowed(world.call("lead", read_task()).await);
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    world.finish().await;
}
