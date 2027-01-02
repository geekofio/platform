//! A call the gateway takes for another, or refuses for its kind, from agents and moments the
//! other tests leave out.

mod common;

use common::act::*;
use common::held::stop;
use common::kinds::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::DenyReason;
use geekofio_service::{MAX_CALLS_PER_AGENT, ServiceError};
use geekofio_store::approval::RequestId;
use geekofio_store::stop as halt;
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn a_renamed_call_is_flagged_with_no_place_left(pool: PgPool) {
    assert_eq!(MAX_CALLS_PER_AGENT, 2);
    let world = World::new(pool).await;
    let gateway = gateway_over(session(&world.owner, "set role geekofio_gateway", 6).await);
    let ledger = world.hold_table("ledger_transaction", "share").await;
    let mut renamed: Vec<_> = rerouted().into_iter().map(|(call, _)| call).collect();
    renamed.push(amend(1));

    let (first, second, ()) = tokio::join!(
        act_on(&gateway, "lead", "a", fund("worker", 1)),
        act_on(&gateway, "lead", "b", fund("worker", 1)),
        async {
            world.until_waiting(2, "ledger_transaction").await;
            let other = gateway.act(&uid("lead"), &key("c"), read_task()).await;
            assert!(matches!(other, Err(ServiceError::InFlight)), "{other:?}");
            for call in renamed {
                let third = act_on(&gateway, "lead", "c", call).await;
                assert_eq!(refusal(third), ReasonCode::ForbiddenAction);
            }
            ledger.commit().await.unwrap();
        }
    );

    done(first);
    done(second);
    // Four flagged, and an allow and a done for each fund.
    assert_eq!(world.entries().await, 8);
}

/// `top`, a root that may create and fund, over `middle` of its kind, over `child`, which may
/// do more than either.
async fn family(world: &World) {
    let parents = kind("parents", &["createSubordinate", "fundSubordinate"]);
    root(world, "top", &parents).await;
    join(world, "top", "middle", &parents).await;
    join(world, "middle", "child", &common::any::kind()).await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_call_below_the_root_is_refused_in_the_roots_name(pool: PgPool) {
    let world = World::new(pool).await;
    family(&world).await;
    let agents = world.count("geekofio.agent").await;
    let wider = |name| create_of(name, kind("wider", &["writeTask"]));

    // The last two name agents already in the line of the one asking.
    for call in [
        wider("new"),
        fund("child", 1),
        wider("middle"),
        wider("top"),
    ] {
        let reason = denied(world.call("middle", call.clone()).await);
        let expected = forbidden_for("middle", not_permitted("top"));
        assert_eq!(reason, expected, "{call:?}");
    }

    assert_eq!(world.count("geekofio.agent").await, agents);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_under_a_lapsed_lease_still_records_the_kinds_compared(pool: PgPool) {
    let world = World::new(pool).await;
    let big = || create("new", THRESHOLD + 1);
    let id = held(world.call("lead", big()).await);
    world.answer(id, true).await;
    stop(&world).await;

    let reason = denied(world.claim("lead", big(), id).await);

    assert_eq!(reason, DenyReason::LeaseLapsed);
    let row = world.last().await;
    assert!(has(&row, "kindWithinParentKind", true), "{}", row.context);
    assert_eq!(world.count("geekofio.approval_use").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_claim_of_a_wider_create_is_refused_for_the_lease_or_the_stop(pool: PgPool) {
    let world = World::new(pool).await;
    family(&world).await;
    let wider = || create_of("new", kind("wider", &["writeTask"]));
    // The policies are asked ahead of the queue, so the request need not exist.
    let id = RequestId(1);
    stop(&world).await;

    let reason = denied(world.claim("middle", wider(), id).await);
    assert_eq!(reason, forbidden_for("middle", DenyReason::LeaseLapsed));

    // Not `World::claim`, which counts entries: a stop writes one of its own.
    halt::stop(&world.steward, None).await.unwrap();
    let claimed = world.gateway.claim(&uid("middle"), wider(), id).await;
    let reason = denied(claimed.unwrap());
    assert_eq!(reason, forbidden_for("middle", DenyReason::Stopped));
}
