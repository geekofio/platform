//! The lease or an agent stops being current while a call is being written down, and what a
//! permit that does issue is good until.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::any::agents;
use common::held::*;
use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::{Call, Outcome, RedeemRefusal, ServiceError};
use geekofio_store::{StoreError, lease};
use sqlx::PgPool;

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
    // Every agent under `boss`, and each proposal, retired with the call that registered it or
    // with those above.
    assert_eq!(world.count("geekofio.agent_retirement").await, 6);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_before_the_lease_is_read_stops_the_permit(pool: PgPool) {
    let world = World::new(pool).await;
    expires_in(&world, "worker", 8).await;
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
    // `boss`, the three below it and the proposal.
    let retirements = world.count("geekofio.agent_retirement").await;
    assert_eq!(retirements, 5);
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

#[sqlx::test(migrations = false)]
async fn a_permit_is_not_good_past_an_expiry_it_rests_on(pool: PgPool) {
    let world = World::new(pool).await;
    expires_in(&world, "worker", 3).await;
    let early = permitted(world.call("worker", read_task()).await);
    let late = permitted(world.call("worker", read_task()).await);
    assert!(early.redeem(&world.gateway).await.is_ok());

    until_expired(&world, "worker").await;
    // The lease and the record still hold.
    let redeemed = late.redeem(&world.gateway).await;
    let expired = StoreError::AgentExpired(text("worker")).to_string();
    assert_eq!(redeemed, Err(RedeemRefusal::Agent(expired)));
    world.finish().await;
}

/// Holds the request's insert, past the look ahead of it, while `change` lands.
async fn filing_around(
    world: &World,
    agent: &str,
    call: Call,
    change: impl Future<Output = ()>,
) -> Outcome {
    let table = world.hold_table("approval_request", "exclusive").await;
    let agent = uid(agent);
    let (outcome, ()) = tokio::join!(world.gateway.call(&agent, call), async {
        world.until_waiting(1, "geekofio.approval_request").await;
        change.await;
        table.commit().await.unwrap();
    });
    outcome.unwrap()
}

/// The call's `needs_approval` entry is cancelled and no request is filed.
async fn assert_nothing_filed(world: &World) {
    world.tally(2).await;
    let log = world.log().await;
    let [.., filed, last] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!(filed.outcome, "needs_approval");
    assert!(cancels(last, filed), "{last:?}");
    assert_eq!(world.count("geekofio.approval_request").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_lapses_while_a_request_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let outcome = filing_around(&world, "lead", publish(), stop(&world)).await;
    assert_eq!(denied(outcome), lapsed());
    assert_nothing_filed(&world).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_retired_while_a_request_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let change = retire_now(&world, "lead");
    let outcome = filing_around(&world, "worker", publish(), change).await;
    assert_eq!(denied(outcome), retired("lead"));
    assert_nothing_filed(&world).await;
    world.finish().await;
}

/// Holds the request's insert and then the charter read after it, so that `name` expires
/// between the last look's reads of the agents and of the lease.
async fn expires_between_the_reads(world: &World, agent: &str, call: Call, name: &str) -> Outcome {
    let requests = world.hold_table("approval_request", "exclusive").await;
    let agent = uid(agent);
    let (outcome, ()) = tokio::join!(world.gateway.call(&agent, call), async {
        world.until_waiting(1, "geekofio.approval_request").await;
        let record = world
            .hold_table("charter_in_force", "access exclusive")
            .await;
        requests.commit().await.unwrap();
        world.until_waiting(1, "geekofio.charter_in_force").await;
        until_expired(world, name).await;
        record.commit().await.unwrap();
    });
    outcome.unwrap()
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_expires_while_a_request_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    expires_in(&world, "worker", 4).await;
    let outcome = expires_between_the_reads(&world, "worker", publish(), "worker").await;
    let expired = overtaken("an agent the call depends on has expired");
    assert_eq!(denied(outcome), expired);
    assert_nothing_filed(&world).await;
    world.finish().await;
}

/// Its own read found it unexpired, so only the bound it sets can refuse.
#[sqlx::test(migrations = false)]
async fn a_subordinate_that_expires_while_its_request_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let brief = Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at: SystemTime::now() + Duration::from_secs(4),
        budget_micros: THRESHOLD + 1,
        kind: common::any::kind(),
    };
    let outcome = expires_between_the_reads(&world, "lead", brief, "new").await;
    let expired = overtaken("an agent the call depends on has expired");
    assert_eq!(denied(outcome), expired);
    assert_nothing_filed(&world).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_request_is_filed_with_the_approval_queues_patience(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql(
            "create table public.seen (lock_wait text, idle text, whole text);
             create function public.note() returns trigger language plpgsql
                 security definer as $$
                 begin
                     insert into public.seen values (
                         current_setting('lock_timeout'),
                         current_setting('idle_in_transaction_session_timeout'),
                         current_setting('transaction_timeout'));
                     return new;
                 end $$;
             create trigger note before insert on geekofio.approval_request
                 for each row execute function public.note()",
        )
        .await;

    held(world.call("lead", publish()).await);

    let seen: (String, String, String) = sqlx::query_as("select * from public.seen")
        .fetch_one(&world.owner)
        .await
        .unwrap();
    assert_eq!(seen, ("15s".into(), "3s".into(), "0".into()));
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
