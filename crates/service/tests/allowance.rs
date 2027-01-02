//! A subordinate's budget is a monthly allowance, and the approval line is judged on all of it.

mod common;

use common::act::*;
use common::any;
use common::kinds::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::PolicyFiles;
use geekofio_service::{Acted, Call, Config, Gateway};
use geekofio_store::approval::RequestId;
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

    let acted = act(&world, "lead", "a", fund("worker", 1)).await;

    assert_eq!(refusal(acted), ReasonCode::LedgerUnreadable);
    assert_eq!(
        world.last().await.reason.as_deref(),
        Some("ledger_unreadable")
    );
    assert_eq!(movements(&world).await, 0);
}

/// A sum that takes the worker's allowance over the line after `PART`.
const LARGE: i64 = THRESHOLD;

/// `worker` has `PART` a month, and a fund of `LARGE` more is held and then approved.
async fn approved(world: &World) -> RequestId {
    done(act(world, "lead", "a", fund("worker", PART)).await);
    let request = waiting(act(world, "lead", "b", fund("worker", LARGE)).await);
    let filed = format!(r#"["allowanceAfterMicros","long",{}]"#, PART + LARGE);
    assert!(world.last().await.context.contains(&filed));
    world.answer(request, true).await;
    request
}

/// The gateway has no call that sets a subordinate's allowance, so the row is written as SQL.
fn allowed(to: i64) -> String {
    format!(
        "insert into geekofio.agent_allowance (agent_id, monthly_micros)
         select id, {to} from geekofio.agent where uid = '{}'",
        text("worker")
    )
}

/// The action ended with nothing moved and the approval not used.
async fn assert_not_carried_out(world: &World, acted: Acted, holds: i64) {
    assert_eq!(refusal(acted), ReasonCode::Overtaken);
    let detail = "the subordinate's allowance has changed since the request was filed";
    assert_eq!(world.last().await.detail(), detail);
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    assert_eq!(world.holds("worker").await, holds);
}

#[sqlx::test(migrations = false)]
async fn an_approval_is_not_used_once_more_was_funded_under_the_line(pool: PgPool) {
    let world = World::new(pool).await;
    approved(&world).await;
    done(act(&world, "lead", "c", fund("worker", THRESHOLD - PART)).await);

    let acted = act(&world, "lead", "b", fund("worker", LARGE)).await;

    assert_not_carried_out(&world, acted, WORKER_HOLDS + THRESHOLD).await;
    assert_eq!(allowance(&world, "worker").await, THRESHOLD);
    // Asked again, the person is shown the new figure.
    waiting(act(&world, "lead", "d", fund("worker", LARGE)).await);
    let filed = format!(r#"["allowanceAfterMicros","long",{}]"#, THRESHOLD + LARGE);
    assert!(world.last().await.context.contains(&filed));
}

#[sqlx::test(migrations = false)]
async fn an_approval_is_not_used_once_the_allowance_was_lowered(pool: PgPool) {
    let world = World::new(pool).await;
    approved(&world).await;
    world.sql(allowed(1)).await;

    let acted = act(&world, "lead", "b", fund("worker", LARGE)).await;

    assert_not_carried_out(&world, acted, WORKER_HOLDS + PART).await;
}

#[sqlx::test(migrations = false)]
async fn an_allowance_that_moves_under_the_approved_action_stops_it(pool: PgPool) {
    let world = World::new(pool).await;
    approved(&world).await;
    // The action is judged, and then waits here to move the money.
    let held = world
        .hold("select from geekofio.ledger_account for update".to_owned())
        .await;

    let (acted, ()) = tokio::join!(act(&world, "lead", "b", fund("worker", LARGE)), async {
        world.until_waiting(1, "ledger_transaction").await;
        world.sql(allowed(1)).await;
        held.commit().await.unwrap();
    });

    assert_not_carried_out(&world, acted, WORKER_HOLDS + PART).await;
}

#[sqlx::test(migrations = false)]
async fn an_allowance_raised_under_the_approved_action_stops_it(pool: PgPool) {
    let world = World::new(pool).await;
    approved(&world).await;
    let held = world
        .hold("select from geekofio.ledger_account for update".to_owned())
        .await;

    let (acted, ()) = tokio::join!(act(&world, "lead", "b", fund("worker", LARGE)), async {
        world.until_waiting(1, "ledger_transaction").await;
        world.sql(allowed(PART + 100)).await;
        held.commit().await.unwrap();
    });

    assert_not_carried_out(&world, acted, WORKER_HOLDS + PART).await;
}

/// Puts `body` in place of the month's roll, with the month due.
async fn roll_that(world: &World, body: &str) {
    world
        .sql(format!(
            "create sequence public.rolls;
             grant usage on sequence public.rolls to public;
             create or replace function geekofio.month_roll() returns void
                 language plpgsql as $$ begin {body} end $$;
             update geekofio.spending_total set rolled = '-infinity'"
        ))
        .await;
}

const BUSY: &str = "raise exception using errcode = 'lock_not_available';";

#[sqlx::test(migrations = false)]
async fn a_busy_roll_is_tried_again(pool: PgPool) {
    let world = World::new(pool).await;
    let once = format!("if nextval('public.rolls') = 1 then {BUSY} end if;");
    roll_that(&world, &once).await;

    done(act(&world, "lead", "a", fund("worker", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn a_roll_that_stays_busy_refuses_after_four_tries(pool: PgPool) {
    let world = World::new(pool).await;
    let always = format!("perform nextval('public.rolls'); {BUSY}");
    roll_that(&world, &always).await;

    let acted = act(&world, "lead", "a", fund("worker", 1)).await;

    assert_eq!(refusal(acted), ReasonCode::LedgerUnreadable);
    assert_eq!(movements(&world).await, 0);
    // A sequence keeps what a rolled back transaction took.
    let tries: i64 = sqlx::query_scalar("select last_value from public.rolls")
        .fetch_one(&world.owner)
        .await
        .unwrap();
    assert_eq!(tries, 4);
}

#[sqlx::test(migrations = false)]
async fn a_month_that_cannot_be_made_refuses(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql(
            "revoke execute on function geekofio.month_roll() from geekofio_gateway;
             update geekofio.spending_total set rolled = '-infinity'",
        )
        .await;

    let acted = act(&world, "lead", "a", fund("worker", 1)).await;

    assert_eq!(refusal(acted), ReasonCode::LedgerUnreadable);
    assert_eq!(movements(&world).await, 0);
}

#[sqlx::test(migrations = false)]
async fn an_approval_ends_when_the_threshold_moves_past_the_allowance(pool: PgPool) {
    let world = World::new(pool).await;
    approved(&world).await;
    let config = Config {
        approval_threshold_micros: PART + LARGE,
        ..common::config()
    };
    let moved = Gateway::new(PolicyFiles::CARRIED, world.books.clone(), config).unwrap();

    let acted = act_on(&moved, "lead", "b", fund("worker", LARGE)).await;

    assert_eq!(refusal(acted), ReasonCode::Unclaimed);
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + PART);
}

const PARENTS: [&str; 3] = ["createSubordinate", "fundSubordinate", "readTask"];

/// `top` with an allowance of 100, its `child` of a wider kind with one of 40, and the month
/// due.
async fn wider_family(world: &World) {
    root(world, "top", &kind("parents", &PARENTS)).await;
    join(world, "top", "child", &any::kind()).await;
    ledger::set_cap(&world.steward, ledger::Micros::new(100_000).unwrap())
        .await
        .unwrap();
    world
        .sql(format!(
            "insert into geekofio.agent_allowance (agent_id, monthly_micros)
             select id, 40 from geekofio.agent where uid = '{}'",
            text("child")
        ))
        .await;
    ledger::set_allowance(&world.steward, &text("top"), 100)
        .await
        .unwrap();
    world
        .sql("update geekofio.spending_total set rolled = '-infinity'")
        .await;
}

/// The allowance rows, what every account holds, and the month made.
async fn budgets(world: &World) -> (Vec<String>, Vec<String>, String) {
    let rows = |sql: &'static str| sqlx::query_scalar(sql).fetch_all(&world.owner);
    let allowances = rows(
        "select concat_ws(' ', id, agent_id, monthly_micros) from geekofio.agent_allowance
          order by id",
    )
    .await
    .unwrap();
    let accounts = rows(
        "select concat_ws(' ', id, balance_micros, reserved_micros) from geekofio.ledger_account
          order by id",
    )
    .await
    .unwrap();
    let rolled = sqlx::query_scalar("select rolled::text from geekofio.spending_total")
        .fetch_one(&world.owner)
        .await
        .unwrap();
    (allowances, accounts, rolled)
}

/// `call` is flagged as `action` on every path, for the kind, and reaches neither the budgets
/// nor the approval line.
async fn assert_flagged_untouched(world: &World, call: Call, action: &str) {
    let before = budgets(world).await;
    let assert_unjudged = async || {
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("forbidden_action"));
        assert_eq!(row.action, format!("Geekofio::Action::\"{action}\""));
        assert!(has(&row, "kindWithinParentKind", false), "{}", row.context);
        for fact in ["aboveApprovalBudget", "allowanceAfterMicros"] {
            assert!(!row.context.contains(fact), "{}", row.context);
        }
        assert_eq!(budgets(world).await, before);
    };

    // Not `World::call`, which counts entries: the steward's act is logged ahead of the first.
    let outcome = world.gateway.call(&uid("top"), call.clone()).await;
    denied(outcome.unwrap());
    assert_unjudged().await;
    let acted = act(world, "top", "k", call.clone()).await;
    assert_eq!(refusal(acted), ReasonCode::ForbiddenAction);
    assert_unjudged().await;
    let claimed = world.gateway.claim(&uid("top"), call, RequestId(1)).await;
    denied(claimed.unwrap());
    assert_unjudged().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_fund_is_flagged_without_the_month_or_an_allowance(pool: PgPool) {
    let world = World::new(pool).await;
    wider_family(&world).await;

    assert_flagged_untouched(&world, fund("child", 1), "fundWiderSubordinate").await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_create_is_flagged_without_the_month_or_an_allowance(pool: PgPool) {
    let world = World::new(pool).await;
    wider_family(&world).await;

    let call = create_of("new", kind("wider", &["writeTask"]));

    assert_flagged_untouched(&world, call, "createWiderSubordinate").await;
}
