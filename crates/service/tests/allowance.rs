//! A subordinate's budget is a monthly allowance, and the approval line is judged on all of it.

mod common;

use common::act::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_service::Acted;
use geekofio_store::ledger;
use sqlx::PgPool;

/// Above half of `THRESHOLD`, so two of them pass it.
const PART: i64 = 300;

async fn allowance(world: &World, agent: &str) -> i64 {
    ledger::allowance(&world.books, &text(agent)).await.unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_second_fund_that_takes_the_allowance_over_the_line_is_held(pool: PgPool) {
    let world = World::new(pool).await;
    done(act(&world, "lead", "a", fund("worker", PART)).await);
    assert_eq!(allowance(&world, "worker").await, PART);

    let request = waiting(act(&world, "lead", "b", fund("worker", PART)).await);
    assert_eq!(allowance(&world, "worker").await, PART);
    assert!(
        world
            .last()
            .await
            .context
            .contains(r#"["aboveApprovalBudget","bool",true]"#)
    );

    world.answer(request, true).await;
    done(act(&world, "lead", "b", fund("worker", PART)).await);
    assert_eq!(allowance(&world, "worker").await, 2 * PART);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 2 * PART);
}

#[sqlx::test(migrations = false)]
async fn a_new_subordinates_budget_is_its_allowance(pool: PgPool) {
    let world = World::new(pool).await;
    done(act(&world, "lead", "a", create("new", PART)).await);
    assert_eq!(allowance(&world, "new").await, PART);

    let rest = THRESHOLD - PART;
    done(act(&world, "lead", "b", fund("new", rest)).await);
    assert_eq!(allowance(&world, "new").await, THRESHOLD);
    waiting(act(&world, "lead", "c", fund("new", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn two_funds_at_once_cannot_both_pass_under_the_line(pool: PgPool) {
    let world = World::new(pool).await;
    // Both are judged, and then wait here to move the money.
    let held = world
        .hold("select from geekofio.ledger_account for update".to_owned())
        .await;

    let (first, second, ()) = tokio::join!(
        act(&world, "lead", "a", fund("worker", PART)),
        act(&world, "lead", "b", fund("worker", PART)),
        async {
            world.until_waiting(2, "ledger_transaction").await;
            held.commit().await.unwrap();
        }
    );

    let done = |acted: &Acted| matches!(acted, Acted::Done { .. });
    let refused = |acted: &Acted| {
        matches!(
            acted,
            Acted::Refused {
                reason: ReasonCode::Overtaken,
                ..
            }
        )
    };
    assert!(done(&first) != done(&second), "{first:?} {second:?}");
    assert!(refused(&first) != refused(&second), "{first:?} {second:?}");
    assert_eq!(allowance(&world, "worker").await, PART);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + PART);
}

#[sqlx::test(migrations = false)]
async fn a_balance_is_read_only_after_the_months_allowances_are_made(pool: PgPool) {
    let world = World::new(pool).await;
    ledger::set_cap(&world.steward, ledger::Micros::new(100_000).unwrap())
        .await
        .unwrap();
    world
        .sql(format!(
            "insert into geekofio.agent_allowance (agent_id, monthly_micros)
             select id, 4000 from geekofio.agent where uid = '{}'",
            text("lead")
        ))
        .await;
    ledger::set_allowance(&world.steward, &text("boss"), 6000)
        .await
        .unwrap();
    let most = ledger::Micros::new(3900).unwrap();
    ledger::delegate(&world.books, &text("lead"), &text("worker"), most, "", None)
        .await
        .unwrap();
    // As on the first call of a new month, the balances are not made yet.
    world
        .sql("update geekofio.spending_total set rolled = '-infinity'")
        .await;

    done(act(&world, "lead", "a", create("new", PART)).await);

    assert_eq!(world.holds("lead").await, 4000 - PART);
    assert_eq!(world.holds("new").await, PART);
}

#[sqlx::test(migrations = false)]
async fn an_allowance_that_cannot_be_read_refuses(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke select on geekofio.agent_allowance from geekofio_gateway")
        .await;

    // The log reads the table too, for the steward's acts, so not even the refusal is written.
    let acted = try_act(&world, "lead", "a", fund("worker", 1)).await;

    assert!(acted.is_err(), "{acted:?}");
    assert_eq!(movements(&world).await, 0);
}
