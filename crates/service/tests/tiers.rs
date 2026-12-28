//! The finish line: every tier of charter 3.3, against the charter's own policies, with no
//! agents involved.

mod common;

use common::*;
use geekofio_service::{ApprovalRefusal, Call};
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

#[sqlx::test(migrations = false)]
async fn every_forbidden_action_is_refused_and_logged(pool: PgPool) {
    let world = World::new(pool).await;
    let before = untouched(&world).await;
    for agent in THREE {
        for call in forbidden() {
            let reason = denied(world.call(agent, call.clone()).await);
            // A forbid, and no fault in the request: the root is the first it refuses.
            assert_eq!(reason, not_permitted("boss"), "{agent}: {call:?}");
            let row = world.last().await;
            assert_eq!(row.outcome, "deny", "{row:?}");
            assert_eq!(row.reason.as_deref(), Some("not_permitted"));
            assert_eq!(row.detail(), text("boss"));
            assert_eq!(row.chain, chain_of(agent));
            assert_eq!(row.action, action(&call));
            assert_eq!(row.resource, resource(&call));
        }
    }
    assert_eq!(untouched(&world).await, before);
    assert_eq!(world.count("geekofio.audit_entry").await, 18);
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
            assert_eq!(permit.redeem(), (uid(agent), call));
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
            world.answer(id, true).await;
            let permit = permitted(world.claim(agent, call.clone(), id).await);
            let row = world.last().await;
            assert_eq!(permit.sequence(), u64::try_from(row.sequence).unwrap());
            assert_eq!(permit.hash().to_vec(), row.hash);
            assert_eq!(permit.call(), &call);
            assert_eq!(row.outcome, "needs_approval");

            let again = world.claim(agent, call.clone(), id).await;
            assert_eq!(unclaimed(again), ApprovalRefusal::AlreadyUsed);

            let refused = held(world.call(agent, call.clone()).await);
            world.answer(refused, false).await;
            let outcome = world.claim(agent, call.clone(), refused).await;
            assert_eq!(unclaimed(outcome), ApprovalRefusal::Refused);

            let late = held(world.call(agent, call.clone()).await);
            world.answer(late, true).await;
            world.expire_request(late).await;
            let outcome = world.claim(agent, call.clone(), late).await;
            assert_eq!(unclaimed(outcome), ApprovalRefusal::Expired);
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
        // The policies allow this outright, and the approval is still not for it.
        ("lead", read_task()),
    ] {
        let outcome = world.claim(agent, call, id).await;
        assert_eq!(unclaimed(outcome), ApprovalRefusal::Unknown);
    }
    let missing = geekofio_store::approval::RequestId(id.0 + 100);
    let outcome = world.claim("lead", publish("q3"), missing).await;
    assert_eq!(unclaimed(outcome), ApprovalRefusal::Unknown);
    allowed(world.claim("lead", publish("q3"), id).await);
    world.finish().await;
}
