//! An action above the threshold waits for the steward, and is carried out by the retry that
//! finds it approved.

mod common;

use std::time::Duration;

use common::act::*;
use common::held::LOG;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::Engine;
use geekofio_service::{Acted, Config, Gateway, ServiceError};
use geekofio_store::approval::RequestId;
use geekofio_store::ledger::{self, Micros};
use geekofio_store::{lease, stop};
use sqlx::PgPool;

const BIG: i64 = THRESHOLD + 100;

async fn uses(world: &World) -> i64 {
    world.count("geekofio.approval_use").await
}

async fn held_create(world: &World, key: &str, name: &str) -> RequestId {
    waiting(act(world, "lead", key, create(name, BIG)).await)
}

fn names(context: &str, request: RequestId) -> bool {
    context.contains(&format!(r#"["approvalRequest","long",{}]"#, request.0))
}

#[sqlx::test(migrations = false)]
async fn a_held_create_waits_and_then_starts_once(pool: PgPool) {
    let world = World::new(pool).await;
    let request = held_create(&world, "k", "new").await;
    assert_eq!(world.count("geekofio.action_held").await, 1);
    assert_eq!(outcomes(&world).await, ["needs_approval"]);

    // Asking again writes nothing while the steward has not decided.
    let again = act(&world, "lead", "k", create("new", BIG)).await;
    assert_eq!(again, Acted::Held(request));
    assert_eq!(world.count("geekofio.audit_entry").await, 1);
    assert!(proposed(&world, "new").await);
    assert_eq!(movements(&world).await, 0);

    world.answer(request, true).await;
    let first = act(&world, "lead", "k", create("new", BIG)).await;
    let sequence = done(first);
    assert!(active(&world, "new").await);
    assert_eq!(world.holds("new").await, BIG);
    assert_eq!(world.holds("lead").await, LEAD_HOLDS - BIG);
    assert_eq!(uses(&world).await, 1);
    assert_eq!(outcomes(&world).await, ["needs_approval", "allow", "done"]);
    assert_logged_before_and_after(&world, sequence).await;
    for row in &world.log().await[1..] {
        assert!(names(&row.context, request), "{}", row.context);
    }

    assert_eq!(act(&world, "lead", "k", create("new", BIG)).await, first);
    assert_eq!(movements(&world).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_held_fund_moves_the_money_once_approved(pool: PgPool) {
    let world = World::new(pool).await;
    let request = waiting(act(&world, "lead", "k", fund("worker", BIG)).await);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS);
    world.answer(request, true).await;

    done(act(&world, "lead", "k", fund("worker", BIG)).await);
    done(act(&world, "lead", "k", fund("worker", BIG)).await);

    assert_eq!(world.holds("worker").await, WORKER_HOLDS + BIG);
    assert_eq!(uses(&world).await, 1);
}

#[sqlx::test(migrations = false)]
async fn an_approval_that_can_no_longer_be_had_ends_the_action(pool: PgPool) {
    let world = World::new(pool).await;
    for (name, end, why) in [
        ("refused", 0, "refused"),
        ("expired", 1, "expired"),
        ("stopped", 2, "ended by a stop"),
        ("claimed", 3, "already used"),
    ] {
        let request = held_create(&world, name, name).await;
        match end {
            0 => world.answer(request, false).await,
            1 => world.expire_request(request).await,
            2 => {
                world.answer(request, true).await;
                let stopped = stop::stop(&world.steward, None).await.unwrap();
                stop::resume(&world.steward, stopped, "reviewed")
                    .await
                    .unwrap();
                lease::check_in(&world.steward, DAY).await.unwrap();
            }
            _ => {
                world.answer(request, true).await;
                let claimed = world
                    .gateway
                    .claim(&uid("lead"), create(name, BIG), request)
                    .await;
                allowed(claimed.unwrap());
            }
        }
        let first = act(&world, "lead", name, create(name, BIG)).await;
        assert_eq!(refusal(first), ReasonCode::Unclaimed, "{name}");
        let row = world.last().await;
        assert_eq!(row.detail(), format!("request {}: {why}", request.0));
        assert!(names(&row.context, request));
        assert!(retired(&world, name).await, "{name}");
        assert_eq!(act(&world, "lead", name, create(name, BIG)).await, first);
    }
    assert_eq!(movements(&world).await, 0);

    let request = held_create(&world, "k", "new").await;
    world.answer(request, true).await;
    done(act(&world, "lead", "k", create("new", BIG)).await);
}

#[sqlx::test(migrations = false)]
async fn a_held_fund_that_is_refused_retires_nobody(pool: PgPool) {
    let world = World::new(pool).await;
    let request = waiting(act(&world, "lead", "k", fund("worker", BIG)).await);
    world.answer(request, false).await;

    let reason = refusal(act(&world, "lead", "k", fund("worker", BIG)).await);

    assert_eq!(reason, ReasonCode::Unclaimed);
    assert!(active(&world, "worker").await);
    assert_eq!(world.holds("worker").await, WORKER_HOLDS);
}

#[sqlx::test(migrations = false)]
async fn an_approved_action_waits_for_the_lease_and_the_money(pool: PgPool) {
    let world = World::new(pool).await;
    let request = held_create(&world, "k", "new").await;
    world.answer(request, true).await;

    lease::check_in(&world.steward, Duration::from_micros(1))
        .await
        .unwrap();
    let acted = act(&world, "lead", "k", create("new", BIG)).await;
    assert_eq!(acted, Acted::Held(request));
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("lease_lapsed"));
    assert!(names(&row.context, request));
    lease::check_in(&world.steward, DAY).await.unwrap();

    let all = Micros::new(LEAD_HOLDS).unwrap();
    ledger::record_simulated_pay(&world.books, &text("lead"), all, "pay", None)
        .await
        .unwrap();
    let acted = act(&world, "lead", "k", create("new", BIG)).await;
    assert_eq!(acted, Acted::Held(request));
    assert_eq!(uses(&world).await, 0);
    assert!(proposed(&world, "new").await);
    assert_eq!(movements(&world).await, 0);

    let back = Micros::new(BIG).unwrap();
    ledger::delegate(&world.books, &text("boss"), &text("lead"), back, "m", None)
        .await
        .unwrap();
    done(act(&world, "lead", "k", create("new", BIG)).await);
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_lapses_while_an_approved_action_is_made_undoes_all_of_it(pool: PgPool) {
    let world = World::new(pool).await;
    let request = held_create(&world, "k", "new").await;
    world.answer(request, true).await;

    let held = world.hold_log().await;
    let (acted, ()) = tokio::join!(act(&world, "lead", "k", create("new", BIG)), async {
        world.until_waiting(1, LOG).await;
        lease::check_in(&world.steward, Duration::from_micros(1))
            .await
            .unwrap();
        held.commit().await.unwrap();
    });

    assert_eq!(acted, Acted::Held(request));
    assert_eq!(uses(&world).await, 0);
    assert_eq!(movements(&world).await, 0);
    assert!(proposed(&world, "new").await);
    assert_eq!(outcomes(&world).await, ["needs_approval", "overtaken"]);

    lease::check_in(&world.steward, DAY).await.unwrap();
    done(act(&world, "lead", "k", create("new", BIG)).await);
    assert_eq!(uses(&world).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_lease_that_lapses_while_a_request_is_filed_files_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    let held = world.hold_log().await;
    let (acted, ()) = tokio::join!(act(&world, "lead", "k", create("new", BIG)), async {
        world.until_waiting(1, LOG).await;
        lease::check_in(&world.steward, Duration::from_micros(1))
            .await
            .unwrap();
        held.commit().await.unwrap();
    });

    assert_eq!(refusal(acted), ReasonCode::Overtaken);
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    assert_eq!(world.count("geekofio.action_held").await, 0);
    assert!(retired(&world, "new").await);
    assert_eq!(outcomes(&world).await, ["overtaken"]);
}

#[sqlx::test(migrations = false)]
async fn a_request_the_log_cannot_take_is_not_filed(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke insert on geekofio.audit_entry from geekofio_gateway")
        .await;
    let error = try_act(&world, "lead", "k", create("new", BIG))
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Log(_)), "{error}");
    assert_eq!(world.count("geekofio.approval_request").await, 0);
    assert_eq!(world.count("geekofio.action_held").await, 0);
    assert!(retired(&world, "new").await);
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_queue_carries_nothing_out(pool: PgPool) {
    let world = World::new(pool).await;
    let request = held_create(&world, "k", "new").await;
    world.answer(request, true).await;
    world
        .sql("revoke select on geekofio.approval_decision from geekofio_gateway")
        .await;

    let error = try_act(&world, "lead", "k", create("new", BIG))
        .await
        .unwrap_err();

    assert!(matches!(error, ServiceError::Approval(_)), "{error}");
    assert_eq!(movements(&world).await, 0);
    assert!(proposed(&world, "new").await);
}

/// The request says which side of the threshold the amount was on when the steward saw it.
#[sqlx::test(migrations = false)]
async fn an_approval_ends_when_the_threshold_moves_past_its_amount(pool: PgPool) {
    let world = World::new(pool).await;
    let request = held_create(&world, "k", "new").await;
    world.answer(request, true).await;
    let config = Config {
        approval_threshold_micros: BIG,
        approval_wait: DAY,
    };
    let engine = charter::charter_engine();
    let moved = Gateway::new(engine, world.books.clone(), config);

    let acted = act_on(&moved, "lead", "k", create("new", BIG)).await;

    assert_eq!(refusal(acted), ReasonCode::Unclaimed);
    let detail = format!("request {}: unknown", request.0);
    assert_eq!(world.last().await.detail(), detail);
    assert_eq!(uses(&world).await, 0);
    assert!(retired(&world, "new").await);
}

/// The policies may come to need no approval for what the steward has already approved.
#[sqlx::test(migrations = false)]
async fn an_approved_action_that_became_free_is_carried_out_on_its_approval(pool: PgPool) {
    let world = World::new(pool).await;
    let request = held_create(&world, "k", "new").await;
    world.answer(request, true).await;
    let permitted = charter::charter_file("permitted.cedar");
    let engine = Engine::new(
        &charter::charter_file("schema.cedarschema"),
        &permitted,
        &permitted,
    )
    .unwrap();
    let config = Config {
        approval_threshold_micros: THRESHOLD,
        approval_wait: DAY,
    };
    let freer = Gateway::new(engine, world.books.clone(), config);

    done(act_on(&freer, "lead", "k", create("new", BIG)).await);

    assert_eq!(uses(&world).await, 1);
}
