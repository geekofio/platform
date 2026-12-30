//! An action that is overtaken, or whose effect fails, leaves nothing made, and the log says
//! no more than happened.

mod common;

use std::time::Duration;

use common::act::*;
use common::held::LOG;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_service::{Acted, Call, ServiceError};
use geekofio_store::{lease, stop};
use sqlx::PgPool;

/// Holds the log while the action is under way, so that `change` lands before it commits.
async fn act_around(world: &World, call: Call, change: impl Future<Output = ()>) -> Acted {
    let held = world.hold_log().await;
    let (acted, ()) = tokio::join!(act(world, "lead", "k", call), async {
        world.until_waiting(1, LOG).await;
        change.await;
        held.commit().await.unwrap();
    });
    acted
}

async fn lapse(world: &World) {
    lease::check_in(&world.steward, Duration::from_micros(1))
        .await
        .unwrap();
}

/// Nothing of any of the three is made.
async fn assert_untouched(world: &World) {
    assert_eq!(movements(world).await, 0);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS);
    assert!(!active(world, "new").await);
    assert!(active(world, "worker").await);
}

async fn assert_a_lapse_makes_nothing(pool: PgPool, call: Call) {
    let world = World::new(pool).await;

    let acted = act_around(&world, call.clone(), lapse(&world)).await;

    assert_eq!(refusal(acted), ReasonCode::Overtaken, "{call:?}");
    assert_untouched(&world).await;
    assert_eq!(outcomes(&world).await, ["overtaken"]);
    let new = matches!(call, Call::CreateSubordinate { .. });
    assert_eq!(retired(&world, "new").await, new);
    lease::check_in(&world.steward, DAY).await.unwrap();
    assert_eq!(act(&world, "lead", "k", call).await, acted);
}

#[sqlx::test(migrations = false)]
async fn a_lapse_during_a_create_starts_nobody(pool: PgPool) {
    assert_a_lapse_makes_nothing(pool, create("new", 1)).await;
}

#[sqlx::test(migrations = false)]
async fn a_lapse_during_a_fund_moves_nothing(pool: PgPool) {
    assert_a_lapse_makes_nothing(pool, fund("worker", 1)).await;
}

#[sqlx::test(migrations = false)]
async fn a_lapse_during_a_retirement_retires_nobody(pool: PgPool) {
    assert_a_lapse_makes_nothing(pool, retire("worker")).await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_and_resume_between_the_decision_and_the_commit_makes_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let acted = act_around(&world, fund("worker", 1), async {
        let stopped = stop::stop(&world.steward, None).await.unwrap();
        stop::resume(&world.steward, stopped, "reviewed")
            .await
            .unwrap();
        lease::check_in(&world.steward, DAY).await.unwrap();
    })
    .await;

    assert_eq!(refusal(acted), ReasonCode::Overtaken);
    assert_untouched(&world).await;
    // The stop and the resume are logged ahead of the next entry.
    assert_eq!(world.last().await.reason.as_deref(), Some("overtaken"));
    assert_eq!(
        world
            .count("geekofio.audit_entry where outcome = 'done'")
            .await,
        0
    );
    done(act(&world, "lead", "l", fund("worker", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn records_that_cannot_be_read_deny(pool: PgPool) {
    let world = World::new(pool).await;
    for (table, call, reason) in [
        (
            "steward_check_in",
            fund("worker", 1),
            ReasonCode::LeaseUnreadable,
        ),
        ("agent", retire("worker"), ReasonCode::RegistryUnreadable),
        (
            "ledger_account",
            fund("worker", 1),
            ReasonCode::LedgerUnreadable,
        ),
    ] {
        world
            .sql(format!(
                "revoke select on geekofio.{table} from geekofio_gateway"
            ))
            .await;
        assert_eq!(refusal(act(&world, "lead", table, call).await), reason);
        world
            .sql(format!(
                "grant select on geekofio.{table} to geekofio_gateway"
            ))
            .await;
    }
    assert_untouched(&world).await;
    done(act(&world, "lead", "k", fund("worker", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn a_log_that_takes_no_entry_makes_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke insert on geekofio.audit_entry from geekofio_gateway")
        .await;
    for (name, call) in [
        ("a", create("new", 1)),
        ("b", fund("worker", 1)),
        ("c", retire("worker")),
    ] {
        let error = try_act(&world, "lead", name, call).await.unwrap_err();
        assert!(matches!(error, ServiceError::Log(_)), "{error}");
    }
    assert_untouched(&world).await;
    assert!(retired(&world, "new").await);
    assert_eq!(world.count("geekofio.action_end").await, 0);

    // Only the failing log stood in the way.
    world
        .sql("grant insert on geekofio.audit_entry to geekofio_gateway")
        .await;
    done(act(&world, "lead", "b", fund("worker", 1)).await);
}

#[sqlx::test(migrations = false)]
async fn an_effect_that_a_rule_turns_down_is_rolled_back_and_logged_as_failed(pool: PgPool) {
    let world = World::new(pool).await;
    plant(&world, &raise("ledger_account_balance_not_negative")).await;

    // Each has changed the registry by the time the ledger refuses.
    let created = act(&world, "lead", "a", create("new", 1)).await;
    assert_eq!(refusal(created), ReasonCode::EffectFailed);
    let retirement = act(&world, "lead", "b", retire("worker")).await;
    assert_eq!(refusal(retirement), ReasonCode::EffectFailed);
    let funding = act(&world, "lead", "c", fund("worker", 1)).await;
    assert_eq!(refusal(funding), ReasonCode::EffectFailed);

    assert_untouched(&world).await;
    assert!(retired(&world, "new").await);
    assert_eq!(world.count("geekofio.agent_activation").await, 3);
    assert_eq!(outcomes(&world).await, ["effect_failed"; 3]);
    let row = world.last().await;
    assert_eq!(row.outcome, "failed");
    assert_eq!(row.detail(), "the account does not hold enough");
    assert_eq!(
        world
            .count("geekofio.action_end where outcome = 'failed'")
            .await,
        3
    );

    unplant(&world).await;
    assert_eq!(act(&world, "lead", "b", retire("worker")).await, retirement);
    done(act(&world, "lead", "d", retire("worker")).await);
}

#[sqlx::test(migrations = false)]
async fn an_approved_action_that_fails_leaves_the_approval_unused(pool: PgPool) {
    let world = World::new(pool).await;
    let call = create("new", THRESHOLD + 1);
    let request = waiting(act(&world, "lead", "k", call.clone()).await);
    world.answer(request, true).await;
    plant(&world, &raise("ledger_account_balance_not_negative")).await;

    let acted = act(&world, "lead", "k", call).await;

    assert_eq!(refusal(acted), ReasonCode::EffectFailed);
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    assert!(retired(&world, "new").await);
    assert_untouched(&world).await;
}

#[sqlx::test(migrations = false)]
async fn a_commit_that_fails_makes_nothing_and_retires_nobody(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql(
            "create function public.late() returns trigger language plpgsql as
                 $$ begin raise exception 'late'; end $$;
             create constraint trigger late after insert on geekofio.ledger_transaction
                 deferrable initially deferred for each row execute function public.late();",
        )
        .await;

    let error = try_act(&world, "lead", "k", create("new", 1))
        .await
        .unwrap_err();

    assert!(matches!(error, ServiceError::Log(_)), "{error}");
    assert_untouched(&world).await;
    // A commit whose answer is lost may have started it, so it is left as it is.
    assert!(proposed(&world, "new").await);
    assert_eq!(world.count("geekofio.audit_entry").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_busy_registry_is_tried_again(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("create sequence public.tries; grant usage on sequence public.tries to public")
        .await;
    // What the ledger raises while another session writes the registry.
    let busy = |first: u32| {
        format!(
            "if nextval('public.tries') <= {first} then
                 raise exception using errcode = 'lock_not_available';
             end if;"
        )
    };
    plant(&world, &busy(3)).await;
    done(act(&world, "lead", "a", fund("worker", 1)).await);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 1);
    assert_eq!(outcomes(&world).await, ["allow", "done"]);

    unplant(&world).await;
    world.sql("alter sequence public.tries restart").await;
    plant(&world, &busy(4)).await;
    let error = try_act(&world, "lead", "b", fund("worker", 1))
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Effect(_)), "{error}");
    assert_eq!(world.holds("worker").await, WORKER_HOLDS + 1);
    assert_eq!(world.count("geekofio.audit_entry").await, 2);
    // The next try finds the registry free.
    done(act(&world, "lead", "b", fund("worker", 1)).await);
}
