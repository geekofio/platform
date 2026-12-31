//! A retirement through the gateway takes the line with it, and an expired subordinate's money
//! is back with its parent at the next call by anyone.

mod common;

use common::act::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::{DenyReason, PolicyFiles};
use geekofio_service::{Acted, Call, Outcome};
use geekofio_store::{audit, lease, ledger};
use sqlx::PgPool;

const RETIREMENT: &str = r#"'Geekofio::Action::"retireAgent"'"#;

/// Each retirement in the log: the agent, the reason and the sequence. The log verifies.
async fn retirements(world: &World) -> Vec<(String, String, i64)> {
    let head = audit::head(&world.books).await.unwrap();
    audit::verify(&world.books, &head).await.unwrap();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        r#"select pg_catalog.split_part(resource, '"', 2),
                  (pg_catalog.regexp_match(context::text, '"reason","string","([a-z_]+)"'))[1],
                  sequence
             from geekofio.audit_entry where action = {RETIREMENT} order by sequence"#
    )))
    .fetch_all(&world.owner)
    .await
    .unwrap()
}

/// A call that is not tallied, since an act's entries are not.
async fn ask(world: &World, agent: &str, call: Call) -> Outcome {
    world.gateway.call(&uid(agent), call).await.unwrap()
}

async fn reasons(world: &World) -> Vec<(String, String)> {
    let logged = retirements(world).await.into_iter();
    logged.map(|(agent, reason, _)| (agent, reason)).collect()
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(a, r): &(&str, &str)| ((*a).to_owned(), (*r).to_owned());
    expected.iter().map(owned).collect()
}

#[sqlx::test(migrations = false)]
async fn an_expired_subordinates_money_is_back_at_the_next_call_by_anyone(pool: PgPool) {
    let world = World::new(pool).await;
    world.join("lead", "two").await;
    let away = ledger::Micros::new(LEAD_HOLDS - 100).unwrap();
    ledger::delegate(&world.books, &text("lead"), &text("two"), away, "", None)
        .await
        .unwrap();
    let short = denied(ask(&world, "lead", fund("two", 400)).await);
    assert_eq!(
        short,
        not_permitted("boss"),
        "funding past what `lead` holds"
    );
    assert_eq!(retirements(&world).await, []);
    world.expire_agent("worker").await;

    allowed(ask(&world, "peer", read_task()).await);

    assert_eq!(world.holds("worker").await, 0);
    assert_eq!(world.holds("lead").await, 100 + WORKER_HOLDS);
    assert_eq!(reasons(&world).await, pairs(&[("worker", "expired")]));
    let entry = world.last().await.sequence;
    assert!(retirements(&world).await[0].2 < entry);
    allowed(ask(&world, "lead", fund("two", 400)).await);
    assert_eq!(retirements(&world).await.len(), 1);
}

#[sqlx::test(migrations = false)]
async fn retiring_an_expired_or_retired_subordinate_is_refused_as_such(pool: PgPool) {
    let world = World::new(pool).await;
    world.join("lead", "two").await;
    world.expire_agent("worker").await;

    let expired = act(&world, "lead", "a", retire("worker")).await;

    assert_eq!(refusal(expired), ReasonCode::ExpiredAgent);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS + WORKER_HOLDS);
    done(act(&world, "lead", "b", retire("two")).await);
    let again = act(&world, "lead", "c", retire("two")).await;
    assert_eq!(refusal(again), ReasonCode::RetiredAgent);
    assert_eq!(
        reasons(&world).await,
        pairs(&[("worker", "expired"), ("two", "parent")])
    );
}

#[sqlx::test(migrations = false)]
async fn a_parents_retirement_takes_the_line_and_logs_each_once(pool: PgPool) {
    let world = World::new(pool).await;
    let boss = world.holds("boss").await;

    let sequence = done(act(&world, "boss", "k", retire("lead")).await);

    assert_eq!(world.holds("boss").await, boss + LEAD_HOLDS + WORKER_HOLDS);
    assert_eq!(world.holds("lead").await, 0);
    assert_eq!(world.holds("worker").await, 0);
    let expected = pairs(&[("lead", "parent"), ("worker", "ancestor")]);
    assert_eq!(reasons(&world).await, expected);
    assert_logged_before_and_after(&world, sequence).await;
    allowed(ask(&world, "peer", read_task()).await);
    assert_eq!(reasons(&world).await, expected);
}

#[sqlx::test(migrations = false)]
async fn a_retirement_is_refused_with_no_matching_record_of_the_charter(pool: PgPool) {
    let world = World::unrecorded(pool).await;
    lease::check_in(&world.steward, DAY).await.unwrap();

    let acted = act(&world, "lead", "a", retire("worker")).await;

    assert_eq!(refusal(acted), ReasonCode::NoCharterInForce);
    assert!(active(&world, "worker").await);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS);

    world.record(PolicyFiles::CARRIED).await;
    done(act(&world, "lead", "b", retire("worker")).await);
}

#[sqlx::test(migrations = false)]
async fn two_acts_that_retire_one_subordinate_at_once_return_the_money_once(pool: PgPool) {
    let world = World::new(pool).await;
    let log = world.hold_log().await;
    let (first, second, ()) = tokio::join!(
        try_act(&world, "lead", "a", retire("worker")),
        try_act(&world, "lead", "b", retire("worker")),
        async {
            // One at the log, and the other behind it at the registry.
            world.until_waiting(2, "").await;
            log.commit().await.unwrap();
        }
    );

    let acted = [first.unwrap(), second.unwrap()];
    let made = acted.iter().filter(|a| matches!(a, Acted::Done { .. }));
    assert_eq!(made.count(), 1, "{acted:?}");
    assert_eq!(world.holds("lead").await, LEAD_HOLDS + WORKER_HOLDS);
    allowed(ask(&world, "peer", read_task()).await);
    assert_eq!(reasons(&world).await, pairs(&[("worker", "parent")]));
}

/// The sweep waits for the row another session holds, gives up, and the call goes on.
#[sqlx::test(migrations = false)]
async fn a_sweep_that_cannot_finish_fails_no_one_elses_call(pool: PgPool) {
    let world = World::new(pool).await;
    world.expire_agent("worker").await;
    let held = world
        .hold(format!(
            "select from geekofio.ledger_account where agent_uid = '{}' for no key update",
            text("worker")
        ))
        .await;

    allowed(ask(&world, "peer", read_task()).await);

    assert_eq!(retirements(&world).await, []);
    let gone = denied(ask(&world, "worker", read_task()).await);
    assert!(matches!(gone, DenyReason::ExpiredAgent { .. }), "{gone:?}");
    held.commit().await.unwrap();
    allowed(ask(&world, "peer", read_task()).await);
    assert_eq!(reasons(&world).await, pairs(&[("worker", "expired")]));
}

#[sqlx::test(migrations = false)]
async fn a_refused_proposal_is_logged_as_withdrawn(pool: PgPool) {
    let world = World::new(pool).await;
    plant(&world, &raise("ledger_account_balance_not_negative")).await;

    let acted = act(&world, "lead", "a", create("new", 1)).await;

    assert_eq!(refusal(acted), ReasonCode::EffectFailed);
    allowed(ask(&world, "peer", read_task()).await);
    assert_eq!(reasons(&world).await, pairs(&[("new", "withdrawn")]));
}
