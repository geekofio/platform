//! A permit gives its call only while what it rests on still holds.

mod common;

use std::time::Duration;

use common::held::*;
use common::recorded::*;
use common::*;
use geekofio_gateway::PolicyFiles;
use geekofio_service::{Call, Gateway, Permit, RedeemRefusal};
use geekofio_store::{StoreError, agents, lease};
use sqlx::PgPool;

async fn permit(world: &World, agent: &str, call: Call) -> Permit {
    permitted(world.call(agent, call).await)
}

async fn refusal(world: &World, permit: Permit) -> RedeemRefusal {
    permit.redeem(&world.gateway).await.unwrap_err()
}

fn retired(name: &str) -> RedeemRefusal {
    let agent = text(name);
    RedeemRefusal::Agent(StoreError::AgentRetired(agent).to_string())
}

#[sqlx::test(migrations = false)]
async fn a_permit_that_holds_gives_its_call(pool: PgPool) {
    let world = World::new(pool).await;
    world.join("lead", "brief").await;
    for call in [
        read_task(),
        fund("worker", 1),
        retire("brief"),
        create("new", 1),
    ] {
        let permit = permit(&world, "lead", call.clone()).await;
        let redeemed = permit.redeem(&world.gateway).await;
        assert_eq!(redeemed, Ok((uid("lead"), call)));
    }
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_lapsed_lease_voids_a_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "lead", read_task()).await;

    stop(&world).await;

    assert_eq!(refusal(&world, permit).await, RedeemRefusal::LeaseLapsed);
    world.finish().await;
}

/// The lease it was given under has run out, and a later check-in does not stretch it.
#[sqlx::test(migrations = false)]
async fn a_permit_is_void_past_its_time(pool: PgPool) {
    let world = World::new(pool).await;
    lease::check_in(&world.steward, Duration::from_secs(3))
        .await
        .unwrap();
    let permit = permit(&world, "lead", read_task()).await;
    lease::check_in(&world.steward, DAY).await.unwrap();

    while lease::read(&world.books).await.now < permit.valid_until() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(refusal(&world, permit).await, RedeemRefusal::PastValidUntil);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn another_record_of_the_charter_voids_a_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let same_files = permit(&world, "lead", read_task()).await;
    world.record(PolicyFiles::CARRIED).await;
    assert_eq!(
        refusal(&world, same_files).await,
        RedeemRefusal::CharterReplaced
    );

    let other_files = permit(&world, "lead", read_task()).await;
    world.record_hash(one_byte_off()).await;
    let refused = refusal(&world, other_files).await;
    assert!(matches!(refused, RedeemRefusal::Charter(_)), "{refused:?}");
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_gateway_with_other_policy_files_gets_no_call(pool: PgPool) {
    let world = World::new(pool).await;
    let mut sources = Sources::charter();
    sources.permitted.push('\n');
    let other = Gateway::new(sources.files(), world.books.clone(), config()).unwrap();
    let permit = permit(&world, "lead", read_task()).await;

    let refused = permit.redeem(&other).await.unwrap_err();

    let why = no_match(&differs(own(), sources.files().sha256()));
    assert_eq!(refused, RedeemRefusal::Charter(why));
    world.finish().await;
}

fn no_match(why: &str) -> String {
    format!("no matching charter is in force: {why}")
}

#[sqlx::test(migrations = false)]
async fn a_retired_agent_voids_its_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "worker", read_task()).await;

    retire_now(&world, "worker").await;

    assert_eq!(refusal(&world, permit).await, retired("worker"));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_retired_ancestor_voids_a_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "worker", read_task()).await;

    retire_now(&world, "boss").await;

    assert_eq!(refusal(&world, permit).await, retired("boss"));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_retired_subordinate_voids_a_permit_about_it(pool: PgPool) {
    let world = World::new(pool).await;
    let funding = permit(&world, "lead", fund("worker", 1)).await;
    let creating = permit(&world, "lead", create("new", 1)).await;

    retire_now(&world, "worker").await;
    retire_now(&world, "new").await;

    assert_eq!(refusal(&world, funding).await, retired("worker"));
    assert_eq!(refusal(&world, creating).await, retired("new"));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_expired_agent_voids_a_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "worker", read_task()).await;

    world.expire_agent("worker").await;

    let expired = StoreError::AgentExpired(text("worker"));
    let why = RedeemRefusal::Agent(expired.to_string());
    assert_eq!(refusal(&world, permit).await, why);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_unreachable_database_gives_no_call(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "lead", read_task()).await;

    world.books.close().await;

    let why = StoreError::from(sqlx::Error::PoolClosed).to_string();
    let refused = refusal(&world, permit).await;
    assert_eq!(refused, RedeemRefusal::Unreadable(why));
}

#[sqlx::test(migrations = false)]
async fn a_table_that_cannot_be_read_gives_no_call(pool: PgPool) {
    let world = World::new(pool).await;
    for table in ["agent", "charter_in_force", "steward_check_in"] {
        let permit = permit(&world, "lead", read_task()).await;
        world
            .sql(format!(
                "revoke select on geekofio.{table} from geekofio_gateway"
            ))
            .await;

        let refused = refusal(&world, permit).await;

        assert!(
            matches!(&refused, RedeemRefusal::Unreadable(why) if why.contains("permission denied")),
            "{table}: {refused:?}"
        );
        world
            .sql(format!(
                "grant select on geekofio.{table} to geekofio_gateway"
            ))
            .await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_permit_prints_without_its_call(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "lead", read_task()).await;

    let printed = format!("{permit:?}");

    let (sequence, agent) = (permit.sequence(), uid("lead"));
    let expected = format!("Permit {{ sequence: {sequence}, agent: {agent:?}, .. }}");
    assert_eq!(printed, expected);
}

#[sqlx::test(migrations = false)]
async fn a_lease_with_no_check_in_voids_a_permit(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "lead", read_task()).await;

    world.sql("delete from geekofio.steward_check_in").await;

    assert_eq!(refusal(&world, permit).await, RedeemRefusal::NeverCheckedIn);
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_activated_before_redeeming_voids_its_create(pool: PgPool) {
    let world = World::new(pool).await;
    let permit = permit(&world, "lead", create("new", 1)).await;

    agents::activate(&world.books, &uid("new")).await.unwrap();

    let why = StoreError::AgentNotProposed(text("new")).to_string();
    assert_eq!(refusal(&world, permit).await, RedeemRefusal::Agent(why));
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_registry_that_makes_no_sense_gives_no_call(pool: PgPool) {
    let world = World::new(pool).await;
    let misspelt = permit(&world, "worker", read_task()).await;
    let no_kind = permit(&world, "worker", read_task()).await;
    let spelling = r#"Geekofio :: Agent :: "boss""#;

    world
        .sql(format!(
            "alter table geekofio.ledger_account
                 drop constraint ledger_account_agent_is_registered;
             alter table geekofio.agent disable trigger agent_is_final;
             update geekofio.agent set uid = '{spelling}' where uid = '{}';
             alter table geekofio.agent enable always trigger agent_is_final",
            text("boss")
        ))
        .await;
    let why = StoreError::AgentUid(spelling.to_owned()).to_string();
    let refused = refusal(&world, misspelt).await;
    assert_eq!(refused, RedeemRefusal::Unreadable(why));

    world
        .sql(
            "alter table geekofio.agent_kind_action disable trigger agent_kind_is_final;
             delete from geekofio.agent_kind_action",
        )
        .await;
    world
        .sql(format!(
            "alter table geekofio.agent disable trigger agent_is_final;
             update geekofio.agent set uid = '{}' where uid = '{spelling}';
             alter table geekofio.agent enable always trigger agent_is_final",
            text("boss")
        ))
        .await;
    let why = StoreError::KindUnreadable(text("boss")).to_string();
    let refused = refusal(&world, no_kind).await;
    assert_eq!(refused, RedeemRefusal::Unreadable(why));
}
