//! The charter in force where it meets kinds: a create under a kind, and the claim of a held
//! one.

mod common;

use common::act::*;
use common::held::*;
use common::kinds::*;
use common::recorded::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::PolicyFiles;
use geekofio_service::{Call, Outcome};
use geekofio_store::approval::RequestId;
use sqlx::PgPool;

/// The registry's rows that a create could add to.
async fn registered(world: &World) -> [i64; 4] {
    [
        world.count("geekofio.agent").await,
        world.count("geekofio.agent_kind").await,
        world.count("geekofio.agent_kind_action").await,
        world.count("geekofio.agent_kind_approval").await,
    ]
}

/// The kind is approved, so only the charter stands between the call and the subordinate.
#[sqlx::test(migrations = false)]
async fn with_no_record_a_create_under_an_approved_kind_registers_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    world.sql(FORGET).await;
    let before = registered(&world).await;

    let reason = denied(world.call("lead", create("new", 1)).await);
    assert_eq!(reason, no_charter(NONE), "nothing is recorded");
    let acted = act(&world, "lead", "a", create("other", 1)).await;
    assert_eq!(refusal(acted), ReasonCode::NoCharterInForce);
    assert_eq!(registered(&world).await, before);

    world.record(PolicyFiles::CARRIED).await;
    allowed(
        world
            .gateway
            .call(&uid("lead"), create("new", 1))
            .await
            .unwrap(),
    );
    done(act(&world, "lead", "b", create("other", 1)).await);
    let [agents, ..] = registered(&world).await;
    assert_eq!(agents, before[0] + 2);
}

/// A name and a list of actions that nobody has registered.
fn unseen(agent: &str) -> Call {
    create_of(agent, kind("reader", &["readTask"]))
}

#[sqlx::test(migrations = false)]
async fn with_no_record_a_create_under_a_new_kind_registers_no_kind(pool: PgPool) {
    let world = World::new(pool).await;
    world.sql(FORGET).await;
    let before = registered(&world).await;

    let reason = denied(world.call("lead", unseen("new")).await);
    assert_eq!(reason, no_charter(NONE), "nothing is recorded");
    let acted = act(&world, "lead", "a", unseen("other")).await;
    assert_eq!(refusal(acted), ReasonCode::NoCharterInForce);
    assert_eq!(registered(&world).await, before);

    world.record(PolicyFiles::CARRIED).await;
    held(
        world
            .gateway
            .call(&uid("lead"), unseen("new"))
            .await
            .unwrap(),
    );
    waiting(act(&world, "lead", "b", unseen("other")).await);
    let [agents, kinds, actions, approvals] = registered(&world).await;
    let [had_agents, had_kinds, had_actions, had_approvals] = before;
    assert_eq!(
        [agents, kinds, actions, approvals],
        [
            had_agents + 2,
            had_kinds + 1,
            had_actions + 1,
            had_approvals
        ]
    );
}

/// A create under a new kind, filed while the record matched and approved by the steward.
async fn approved_kind_request(world: &World) -> RequestId {
    approved(world, "lead", unseen("new")).await
}

/// No permit and no activation, the name is retired, and the log gives the case. The kind stays
/// as the steward approved it.
async fn assert_claim_came_to_nothing(world: &World, outcome: Outcome) {
    let case = differs(one_byte_off(), own());
    assert_eq!(denied(outcome), overtaken_by(&case), "no permit");
    let last = world.last().await;
    assert_eq!(last.reason.as_deref(), Some("overtaken"));
    assert_eq!(
        last.detail(),
        format!("no matching charter is in force: {case}")
    );
    assert_eq!(world.count("geekofio.approval_use").await, 1);
    assert_never_starts(world, "new").await;
    assert!(common::act::retired(world, "new").await);
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_before_a_new_kinds_claim_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved_kind_request(&world).await;
    let change = world.record_hash(one_byte_off());

    let outcome = claim_around(&world, "lead", unseen("new"), id, change).await;

    world.tally(2).await;
    assert_eq!(
        last_outcomes(&world, 2).await,
        ["needs_approval", "overtaken"]
    );
    assert_claim_came_to_nothing(&world, outcome).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_record_changed_while_a_new_kinds_claim_is_logged_cancels_the_allow(pool: PgPool) {
    let world = World::new(pool).await;
    let id = approved_kind_request(&world).await;
    let row = world.hold(row_of(id)).await;
    let lead = uid("lead");

    let (outcome, ()) = tokio::join!(world.gateway.claim(&lead, unseen("new"), id), async {
        world.until_waiting(1, "approval_use").await;
        // Recorded between the claim's two entries.
        let log = world.hold_log().await;
        row.commit().await.unwrap();
        world.until_waiting(1, LOG).await;
        world.record_hash(one_byte_off()).await;
        log.commit().await.unwrap();
    });

    world.tally(3).await;
    let log = world.log().await;
    let [.., allow, last] = log.as_slice() else {
        panic!("{log:?}");
    };
    assert_eq!(allow.outcome, "allow");
    assert!(cancels(last, allow), "{last:?}");
    assert_claim_came_to_nothing(&world, outcome.unwrap()).await;
    world.finish().await;
}
