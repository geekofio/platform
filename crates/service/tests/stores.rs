//! A store that will not answer, or will not take a write.

mod common;

use common::*;
use geekofio_gateway::DenyReason;
use geekofio_service::{Call, ServiceError};
use geekofio_store::StoreError;
use sqlx::PgPool;

async fn fails(world: &World, agent: &str, call: Call) -> ServiceError {
    world.gateway.call(&uid(agent), call).await.unwrap_err()
}

async fn retired(world: &World, name: &str) -> bool {
    let retirements = format!(
        "geekofio.agent_retirement r join geekofio.agent a on a.id = r.agent_id
          where a.uid = '{}'",
        text(name)
    );
    world.count(&retirements).await == 1
}

async fn registered(world: &World, name: &str) -> bool {
    let rows = format!("geekofio.agent where uid = '{}'", text(name));
    world.count(&rows).await == 1
}

/// What a call of each kind of outcome would be.
fn one_of_each() -> [(&'static str, Call); 4] {
    [
        ("lead", read_task()),
        ("lead", amend(5)),
        ("lead", create("new", THRESHOLD + 1)),
        ("lead", create("small", 1)),
    ]
}

async fn assert_nothing_is_logged_or_done(world: &World, is: fn(&StoreError) -> bool) {
    let entries = world.entries().await;
    for (agent, call) in one_of_each() {
        let error = fails(world, agent, call).await;
        assert!(
            matches!(&error, ServiceError::Log(cause) if is(cause)),
            "{error:?}"
        );
    }
    assert_eq!(world.entries().await, entries);
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    // What was registered for the decision does not stay.
    assert!(retired(world, "new").await);
    assert!(retired(world, "small").await);
}

#[sqlx::test(migrations = false)]
async fn a_log_another_session_holds_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("lead", read_task()).await);
    let mut holder = world.owner.acquire().await.unwrap();
    sqlx::query("select pg_advisory_lock(7450479463790048372)")
        .execute(&mut *holder)
        .await
        .unwrap();
    let error = fails(&world, "lead", create("new", 1)).await;
    assert!(
        matches!(error, ServiceError::Log(StoreError::Busy)),
        "{error:?}"
    );
    assert!(retired(&world, "new").await);
    sqlx::query("select pg_advisory_unlock(7450479463790048372)")
        .execute(&mut *holder)
        .await
        .unwrap();
    drop(holder);
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_log_that_takes_no_insert_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("lead", read_task()).await);
    world
        .sql("revoke insert on geekofio.audit_entry from geekofio_gateway")
        .await;
    assert_nothing_is_logged_or_done(&world, |cause| {
        cause.to_string().contains("permission denied")
    })
    .await;
}

#[sqlx::test(migrations = false)]
async fn a_broken_chain_permits_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("lead", read_task()).await);
    world
        .sql(
            "insert into geekofio.audit_entry
                (sequence, time_micros, chain, action, resource, context, outcome,
                 previous_hash, hash)
             select sequence + 1, time_micros, chain, action, resource, context, outcome,
                    hash, hash
               from geekofio.audit_entry order by sequence desc limit 1",
        )
        .await;
    assert_nothing_is_logged_or_done(&world, |cause| matches!(cause, StoreError::Audit(_))).await;
}

#[sqlx::test(migrations = false)]
async fn an_unwritable_approval_queue_holds_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    held(world.call("lead", amend(5)).await);
    world
        .sql("revoke insert on geekofio.approval_request from geekofio_gateway")
        .await;
    for call in [amend(5), create("new", THRESHOLD + 1)] {
        let error = fails(&world, "lead", call).await;
        assert!(matches!(error, ServiceError::Approval(_)), "{error:?}");
        // The decision was logged before the queue was asked.
        world.tally(1).await;
        assert_eq!(world.last().await.outcome, "needs_approval");
    }
    assert!(retired(&world, "new").await);
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_proposal_that_cannot_be_retired_is_reported(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke insert on geekofio.agent_retirement from geekofio_gateway")
        .await;
    let strict = world.forbidding("createSubordinate").await;
    let error = strict
        .call(&uid("lead"), create("new", 1))
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Retire(_)), "{error:?}");
    world.tally(1).await;
    assert_eq!(world.last().await.reason.as_deref(), Some("not_permitted"));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_registry_is_a_logged_refusal(pool: PgPool) {
    let world = World::new(pool).await;
    allowed(world.call("worker", read_task()).await);
    // The log still reads the id and uid, to name what was retired.
    world
        .sql(
            "revoke select on geekofio.agent from geekofio_gateway;
             grant select (id, uid) on geekofio.agent to geekofio_gateway",
        )
        .await;
    let reason = denied(world.call("worker", read_task()).await);
    assert!(
        matches!(&reason, DenyReason::RegistryUnreadable { message }
            if message.contains("permission denied")),
        "{reason:?}"
    );
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("registry_unreadable"));
    assert_eq!(row.chain, [text("worker")]);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_registry_that_takes_no_proposal_refuses(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke insert on geekofio.agent from geekofio_gateway")
        .await;
    let reason = denied(world.call("lead", create("new", 1)).await);
    assert!(
        matches!(&reason, DenyReason::RegistryRefused { message }
            if message.contains("permission denied")),
        "{reason:?}"
    );
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_ledger_refuses(pool: PgPool) {
    let world = World::new(pool).await;
    // Only the tables' owner can leave an agent without an account.
    let opening = "trigger agent_open_account";
    world
        .sql(format!("alter table geekofio.agent disable {opening}"))
        .await;
    world.join("lead", "bare").await;
    world
        .sql(format!(
            "alter table geekofio.agent enable always {opening}"
        ))
        .await;
    let reason = denied(world.call("bare", create("under-bare", 1)).await);
    assert!(
        matches!(&reason, DenyReason::LedgerUnreadable { message }
            if message == "no such account"),
        "{reason:?}"
    );
    assert!(!registered(&world, "under-bare").await);

    allowed(world.call("lead", fund("worker", 1)).await);
    world
        .sql("revoke select on geekofio.ledger_account from geekofio_gateway")
        .await;
    for call in [fund("worker", 1), create("new", 1)] {
        let reason = denied(world.call("lead", call).await);
        assert!(
            matches!(reason, DenyReason::LedgerUnreadable { .. }),
            "{reason:?}"
        );
        assert_eq!(
            world.last().await.reason.as_deref(),
            Some("ledger_unreadable")
        );
    }
    assert!(!registered(&world, "new").await);
    // Calls that are not about money do not read it.
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}
