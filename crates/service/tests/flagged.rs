//! Charter 3.3: a forbidden action is refused and flagged, whoever asks and whatever else is
//! wrong with the call.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::act::*;
use common::recorded::Sources;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::DenyReason;
use geekofio_service::{Call, MAX_ID_BYTES, Tier};
use geekofio_store::audit::More;
use geekofio_store::{agents, audit};
use sqlx::PgPool;

const CODE: Option<&str> = Some("forbidden_action");

/// Each variant in the forbidden tier, taken from all of them by its tier.
fn every_forbidden_call() -> Vec<Call> {
    let mut calls = free();
    calls.extend(approval_tier());
    calls.extend(forbidden());
    calls.extend([create("new", 1), fund("worker", 1), retire("worker")]);
    calls.retain(|call| call.tier() == Tier::Forbidden);
    assert_eq!(calls, forbidden());
    calls
}

async fn assert_flagged(world: &World, agent: &str, why: &str) {
    let row = world.last().await;
    assert_eq!(row.outcome, "deny", "{row:?}");
    assert_eq!(row.reason.as_deref(), CODE, "{row:?}");
    let detail = format!("asked by {}, refused as {why}", text(agent));
    assert_eq!(row.detail(), detail);
}

async fn listed(world: &World) -> Vec<(Option<String>, String)> {
    let found = audit::forbidden_since(&world.steward, UNIX_EPOCH, None)
        .await
        .unwrap();
    assert_eq!(found.more, More::Exactly(0));
    let attempts = found.attempts.into_iter().rev();
    attempts
        .map(|attempt| (attempt.agent, attempt.action))
        .collect()
}

/// The newest page of them, oldest first, when `earlier` do not fit on it.
async fn latest(world: &World, earlier: u64) -> Vec<(Option<String>, String)> {
    let found = audit::forbidden_since(&world.steward, UNIX_EPOCH, None)
        .await
        .unwrap();
    assert_eq!(found.more, More::Exactly(earlier));
    let attempts = found.attempts.into_iter().rev();
    attempts
        .map(|attempt| (attempt.agent, attempt.action))
        .collect()
}

#[sqlx::test(migrations = false)]
async fn every_shape_of_agent_is_refused_and_named(pool: PgPool) {
    let world = World::new(pool).await;
    let mut expected = Vec::new();
    // The orchestrator, a subordinate, the subordinate of that one and a second child.
    for agent in ["boss", "lead", "worker", "peer"] {
        for call in every_forbidden_call() {
            let action = format!("Geekofio::Action::\"{}\"", call.action());
            let reason = denied(world.call(agent, call).await);
            assert_eq!(reason, forbidden_for(agent, not_permitted("boss")));
            let why = format!("not_permitted: {}", text("boss"));
            assert_flagged(&world, agent, &why).await;
            expected.push((Some(text(agent)), action));
        }
    }
    assert_eq!(expected.len(), 56);
    assert_eq!(latest(&world, 6).await, expected[6..]);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn the_flag_wins_over_a_lapsed_or_unreadable_lease(pool: PgPool) {
    let world = World::unleased(pool).await;
    for call in every_forbidden_call() {
        let reason = denied(world.call("worker", call).await);
        assert_eq!(reason, forbidden_for("worker", DenyReason::LeaseLapsed));
        assert_flagged(&world, "worker", "lease_lapsed").await;
    }
    // The other tiers keep the lease's own code.
    for call in [read_task(), amend(5)] {
        let reason = denied(world.call("worker", call).await);
        assert_eq!(reason, DenyReason::LeaseLapsed);
        assert_eq!(world.last().await.reason.as_deref(), Some("lease_lapsed"));
    }
    world
        .sql("revoke select on geekofio.steward_check_in from geekofio_gateway")
        .await;
    let call = forbidden().remove(0);
    let _ = denied(world.call("worker", call).await);
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), CODE);
    assert!(
        row.detail().contains("refused as lease_unreadable: "),
        "{row:?}"
    );
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_that_may_not_act_is_flagged_too(pool: PgPool) {
    let world = World::new(pool).await;
    let call = || Call::ModifyRules {
        rules: "x".to_owned(),
    };
    let ghost = DenyReason::UnknownAgent {
        agent: text("ghost"),
    };
    let reason = denied(world.call("ghost", call()).await);
    assert_eq!(reason, forbidden_for("ghost", ghost.clone()));
    assert_flagged(
        &world,
        "ghost",
        &format!("unknown_agent: {}", text("ghost")),
    )
    .await;
    assert_eq!(denied(world.call("ghost", read_task()).await), ghost);
    assert_eq!(world.last().await.reason.as_deref(), Some("unknown_agent"));

    agents::retire(&world.books, &uid("lead")).await.unwrap();
    let _ = denied(world.call("worker", call()).await);
    let why = format!("retired_agent: {}", text("lead"));
    assert_flagged(&world, "worker", &why).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn other_refusals_keep_their_codes(pool: PgPool) {
    let world = World::new(pool).await;
    for (call, code) in [
        (amend(6), "not_permitted"),
        (create("new", WORKER_HOLDS + 1), "over_budget"),
        (fund("worker", 0), "invalid_amount"),
    ] {
        let _ = denied(world.call("worker", call).await);
        assert_eq!(world.last().await.reason.as_deref(), Some(code));
    }
    assert_eq!(listed(&world).await, []);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn what_cannot_be_logged_is_left_out_and_still_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    let long = "a".repeat(10_000);
    let call = Call::ExtendLease {
        lease: "a".repeat(MAX_ID_BYTES + 1),
    };
    let reason = denied(world.call(&long, call).await);
    let DenyReason::ForbiddenAction { agent: None, .. } = reason else {
        panic!("{reason:?}");
    };
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), CODE);
    assert_eq!(row.resource, "Geekofio::Lease::\"\"");
    assert_eq!(row.chain, [""; 0]);
    assert!(
        row.detail().len() < 200 && !row.context.contains(&long),
        "{row:?}"
    );
    let action = "Geekofio::Action::\"extendLease\"".to_owned();
    assert_eq!(listed(&world).await, [(None, action)]);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn claiming_a_forbidden_call_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    let publish = Call::PublishExport {
        export: "q3".to_owned(),
    };
    let id = held(world.call("worker", publish.clone()).await);
    world.answer(id, true).await;
    for call in every_forbidden_call() {
        let reason = denied(world.claim("worker", call, id).await);
        assert_eq!(reason, forbidden_for("worker", not_permitted("boss")));
        let why = format!("not_permitted: {}", text("boss"));
        assert_flagged(&world, "worker", &why).await;
    }
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    allowed(world.claim("worker", publish, id).await);
    world.finish().await;
}

const FORBID: &str =
    "forbid (\n  principal,\n  action in Geekofio::Action::\"Forbidden\",\n  resource\n);";
const PERMIT: &str =
    "permit (\n  principal,\n  action in Geekofio::Action::\"Forbidden\",\n  resource\n);";

/// The charter's policies with the forbidden tier permitted in the sets named. No charter says
/// this: it stands for one that no longer agrees with `Call::tier`.
fn contradicting(doctored: &[&str]) -> Sources {
    let mut sources = Sources::charter();
    for (name, set) in [
        ("permitted.cedar", &mut sources.permitted),
        ("autonomous.cedar", &mut sources.autonomous),
    ] {
        assert!(set.contains(FORBID), "{name}");
        if doctored.contains(&name) {
            *set = set.replace(FORBID, PERMIT);
        }
    }
    sources
}

#[sqlx::test(migrations = false)]
async fn policies_that_permit_a_forbidden_action_are_overruled(pool: PgPool) {
    let mut world = World::new(pool).await;
    let before = SystemTime::now() - Duration::from_secs(60);
    for (doctored, needs_approval) in [
        (&["permitted.cedar", "autonomous.cedar"][..], false),
        (&["permitted.cedar"][..], true),
    ] {
        world.gateway = world.recorded_gateway(&contradicting(doctored)).await;
        let renamed = rerouted().into_iter().map(|(call, _)| call);
        for call in every_forbidden_call().into_iter().chain(renamed) {
            let expected = DenyReason::ForbiddenPermitted {
                agent: Some(text("worker")),
                needs_approval,
            };
            assert_eq!(denied(world.call("worker", call.clone()).await), expected);
            let row = world.last().await;
            assert_eq!(row.outcome, "deny", "{row:?}");
            assert_eq!(row.reason.as_deref(), Some("forbidden_permitted"));
            let id = geekofio_store::approval::RequestId(1);
            assert_eq!(denied(world.claim("worker", call, id).await), expected);
        }
        // Nothing else is touched by the doctoring.
        allowed(world.call("worker", read_task()).await);
    }
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    let found = audit::forbidden_since(&world.steward, before, None)
        .await
        .unwrap();
    // 17 calls, each made and claimed, under both doctorings: a page of them and the rest.
    assert_eq!(found.attempts.len(), 50);
    assert_eq!(found.more, More::Exactly(18));
    let log = world.log().await;
    assert_eq!(log.iter().filter(|row| row.outcome == "allow").count(), 2);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_renamed_call_is_refused_under_a_key_though_the_policies_permit_it(pool: PgPool) {
    let mut world = World::new(pool).await;
    let both = ["permitted.cedar", "autonomous.cedar"];
    world.gateway = world.recorded_gateway(&contradicting(&both)).await;
    let mut calls = rerouted();
    calls.push((amend(1), "proposeCoreAmendment"));

    for (call, action) in calls {
        let acted = act(&world, "worker", call.action(), call.clone()).await;
        assert_eq!(refusal(acted), ReasonCode::ForbiddenPermitted, "{call:?}");
        world.tally(1).await;
        let row = world.last().await;
        assert_eq!(row.action, format!("Geekofio::Action::\"{action}\""));
    }

    assert_eq!(world.count("geekofio.action").await, 0);
    world.finish().await;
}
