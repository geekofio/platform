//! The finish line: every tier of charter 3.3, against the charter's own policies, with no
//! agents involved.

mod common;

use common::any::agents;
use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::{ApprovalRefusal, Call};
use geekofio_store::approval::RequestId;
use sqlx::PgPool;

/// Everything a decision could write besides the log.
async fn untouched(world: &World) -> [i64; 6] {
    let mut counts = [0; 6];
    for (count, table) in counts.iter_mut().zip([
        "geekofio.approval_request",
        "geekofio.approval_use",
        "geekofio.agent",
        "geekofio.agent_retirement",
        "geekofio.ledger_account",
        "geekofio.ledger_transaction",
    ]) {
        *count = world.count(table).await;
    }
    counts
}

fn chain_of(agent: &str) -> Vec<String> {
    let depth = THREE.iter().position(|name| *name == agent).unwrap();
    THREE[..=depth].iter().map(|name| text(name)).collect()
}

fn resource(call: &Call) -> String {
    format!("Geekofio::{}::\"x\"", call.resource_type())
}

fn action(call: &Call) -> String {
    format!("Geekofio::Action::\"{}\"", call.action())
}

/// How an entry names the approval it claims.
fn named(id: RequestId) -> String {
    format!(r#"["approvalRequest","long",{}]"#, id.0)
}

async fn assert_unclaimed(world: &World, id: RequestId, why: &str) {
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("unclaimed"), "{row:?}");
    assert_eq!(row.detail(), format!("request {}: {why}", id.0));
    assert!(row.context.contains(&named(id)));
}

#[sqlx::test(migrations = false)]
async fn every_forbidden_action_is_refused_and_logged(pool: PgPool) {
    let world = World::new(pool).await;
    let before = untouched(&world).await;
    for agent in THREE {
        for call in forbidden() {
            let reason = denied(world.call(agent, call.clone()).await);
            // A forbid, and no fault in the request: the root is the first it refuses.
            assert_eq!(
                reason,
                forbidden_for(agent, not_permitted("boss")),
                "{call:?}"
            );
            let row = world.last().await;
            assert_eq!(row.outcome, "deny", "{row:?}");
            assert_eq!(row.reason.as_deref(), Some("forbidden_action"));
            let (asked, root) = (text(agent), text("boss"));
            let detail = format!("asked by {asked}, refused as not_permitted: {root}");
            assert_eq!(row.detail(), detail);
            assert_eq!(row.chain, chain_of(agent));
            assert_eq!(row.action, action(&call));
            assert_eq!(row.resource, resource(&call));
        }
    }
    assert_eq!(untouched(&world).await, before);
    assert_eq!(world.entries().await, 18);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn every_free_action_is_permitted_and_logged(pool: PgPool) {
    let world = World::new(pool).await;
    let before = untouched(&world).await;
    for agent in THREE {
        for call in free() {
            let permit = permitted(world.call(agent, call.clone()).await);
            let row = world.last().await;
            assert_eq!(row.outcome, "allow", "{row:?}");
            assert_eq!(row.reason, None);
            assert_eq!(row.chain, chain_of(agent));
            assert_eq!(row.action, action(&call));
            assert_eq!(row.resource, resource(&call));
            // The permit names this entry and this call.
            assert_eq!(permit.sequence(), u64::try_from(row.sequence).unwrap());
            assert_eq!(permit.hash().to_vec(), row.hash);
            assert_eq!(permit.agent(), &uid(agent));
            assert_eq!(permit.call(), &call);
            let redeemed = permit.redeem(&world.gateway).await;
            assert_eq!(redeemed, Ok((uid(agent), call)));
        }
    }
    assert_eq!(untouched(&world).await, before);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn every_approval_action_is_held_and_claimed_once(pool: PgPool) {
    let world = World::new(pool).await;
    for agent in THREE {
        for call in approval_tier() {
            let id = held(world.call(agent, call.clone()).await);
            let row = world.last().await;
            assert_eq!(row.outcome, "needs_approval", "{row:?}");
            assert_eq!(row.chain, chain_of(agent));
            assert_eq!(row.action, action(&call));

            let filed = world.pending().await;
            let filed = filed.iter().find(|filed| filed.id == id).unwrap();
            assert_eq!(filed.chain, chain_of(agent));
            assert_eq!(filed.action, action(&call));
            assert_eq!(filed.resource, row.resource);
            let context = match call {
                Call::ProposeAmendment { .. } => r#"{"layer": 5}"#,
                _ => "{}",
            };
            assert_eq!(filed.context, context);

            let early = world.claim(agent, call.clone(), id).await;
            assert_eq!(unclaimed(early), ApprovalRefusal::Pending);
            assert_unclaimed(&world, id, "pending").await;
            world.answer(id, true).await;
            let permit = permitted(world.claim(agent, call.clone(), id).await);
            let log = world.log().await;
            let [.., verdict, row] = log.as_slice() else {
                panic!("{log:?}");
            };
            assert_eq!(verdict.outcome, "needs_approval");
            assert!(!verdict.context.contains("approvalRequest"));
            // The permit names the entry that says it was given, and for which approval.
            assert_eq!(row.outcome, "allow");
            assert!(row.context.contains(&named(id)), "{row:?}");
            assert_eq!(row.action, action(&call));
            assert_eq!(row.chain, chain_of(agent));
            assert_eq!(permit.sequence(), u64::try_from(row.sequence).unwrap());
            assert_eq!(permit.hash().to_vec(), row.hash);
            assert_eq!(permit.call(), &call);

            let again = world.claim(agent, call.clone(), id).await;
            assert_eq!(unclaimed(again), ApprovalRefusal::AlreadyUsed);
            assert_unclaimed(&world, id, "already used").await;

            let refused = held(world.call(agent, call.clone()).await);
            world.answer(refused, false).await;
            let outcome = world.claim(agent, call.clone(), refused).await;
            assert_eq!(unclaimed(outcome), ApprovalRefusal::Refused);
            assert_unclaimed(&world, refused, "refused").await;

            let late = held(world.call(agent, call.clone()).await);
            world.answer(late, true).await;
            world.expire_request(late).await;
            let outcome = world.claim(agent, call.clone(), late).await;
            assert_eq!(unclaimed(outcome), ApprovalRefusal::Expired);
            assert_unclaimed(&world, late, "expired").await;
        }
    }
    assert_eq!(world.count("geekofio.approval_use").await, 9);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_approval_is_for_one_agent_and_one_call(pool: PgPool) {
    let world = World::new(pool).await;
    let publish = |export: &str| Call::PublishExport {
        export: export.to_owned(),
    };
    let id = held(world.call("lead", publish("q3")).await);
    world.answer(id, true).await;
    for (agent, call) in [
        ("worker", publish("q3")),
        ("boss", publish("q3")),
        ("lead", publish("q4")),
    ] {
        let outcome = world.claim(agent, call, id).await;
        assert_eq!(unclaimed(outcome), ApprovalRefusal::Unknown);
    }
    let missing = geekofio_store::approval::RequestId(id.0 + 100);
    let outcome = world.claim("lead", publish("q3"), missing).await;
    assert_eq!(unclaimed(outcome), ApprovalRefusal::Unknown);
    assert_unclaimed(&world, missing, "unknown").await;
    allowed(world.claim("lead", publish("q3"), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn claiming_a_call_that_needs_no_approval_logs_no_allow(pool: PgPool) {
    let world = World::new(pool).await;
    let publish = Call::PublishExport {
        export: "q3".to_owned(),
    };
    let id = held(world.call("lead", publish).await);
    world.answer(id, true).await;
    for call in free()
        .into_iter()
        .chain([create("new", 1), fund("worker", 1)])
    {
        if matches!(call, Call::CreateSubordinate { .. }) {
            agents::propose_subordinate(&world.books, &uid("lead"), &uid("new"), soon())
                .await
                .unwrap();
        }
        let why = "the call needs no approval".to_owned();
        let reason = DenyReason::Unclaimed { request: id.0, why };
        assert_eq!(denied(world.claim("lead", call, id).await), reason);
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("unclaimed"), "{row:?}");
        assert!(row.context.contains(&named(id)));
    }
    let log = world.log().await;
    assert!(log.iter().all(|row| row.outcome != "allow"), "{log:?}");
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    // The call itself is what permits it.
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}
