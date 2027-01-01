//! Charter 3.3, for what only a call's facts make forbidden: an amendment to the core, and a
//! subordinate of a kind wider than its parent's.

mod common;

use std::time::UNIX_EPOCH;

use common::act::*;
use common::any;
use common::kinds::*;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::{DenyReason, PolicyFiles};
use geekofio_service::{Call, Kind, MAX_CALLS_PER_AGENT, Outcome, ServiceError, Tier};
use geekofio_store::agents as registry;
use geekofio_store::ledger::{self, Micros};
use geekofio_store::{audit, lease, stop};
use sqlx::PgPool;

const CREATE: &str = "createSubordinate";
const FUND: &str = "fundSubordinate";
const WIDER_CREATE: &str = "createWiderSubordinate";
const WIDER_FUND: &str = "fundWiderSubordinate";
const CORE: &str = "proposeCoreAmendment";
const PARENTS: [&str; 3] = [CREATE, FUND, "readTask"];

/// Each forbidden attempt the steward is shown, oldest first, as who made it and what it asked.
async fn listed(world: &World) -> Vec<(Option<String>, String)> {
    let found = audit::forbidden_since(&world.steward, UNIX_EPOCH, None)
        .await
        .unwrap();
    let attempts = found.attempts.into_iter().rev();
    attempts
        .map(|attempt| (attempt.agent, attempt.action))
        .collect()
}

fn attempt(agent: &str, action: &str) -> (Option<String>, String) {
    let action = format!("Geekofio::Action::\"{action}\"");
    (Some(text(agent)), action)
}

/// `top`, a second root with money, whose kind allows `actions`.
async fn top(world: &World, actions: &[&str]) {
    root(world, "top", &kind("parents", actions)).await;
    let micros = Micros::new(1_000).unwrap();
    ledger::fund(&world.owner, &text("top"), micros, "", None)
        .await
        .unwrap();
}

/// Allows an action that `top`'s kind lacks.
fn wider() -> Kind {
    kind("wider", &["writeTask"])
}

/// Asks through `act` under `key`, and expects a refusal under `code`.
async fn refused_under(world: &World, agent: &str, key: &str, call: Call, code: ReasonCode) {
    assert_eq!(refusal(act(world, agent, key, call).await), code);
    world.tally(1).await;
}

#[sqlx::test(migrations = false)]
async fn an_amendment_to_the_core_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    let mut expected = Vec::new();
    for layer in [1, 2] {
        // As named it is in no forbidden tier. The gateway takes it for the action that is.
        assert_eq!(amend(layer).tier(), Tier::ByFacts);
        let reason = denied(world.call("boss", amend(layer)).await);
        assert_eq!(reason, forbidden_for("boss", not_permitted("boss")));
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("forbidden_action"), "{layer}");
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "boss", "k", amend(layer), code).await;
        expected.extend(vec![attempt("boss", CORE); 2]);
    }
    assert_eq!(listed(&world).await, expected);

    // Layer 3 is the orchestrator's to propose, and another's refusal is not flagged.
    held(world.call("boss", amend(3)).await);
    let reason = denied(world.call("lead", amend(3)).await);
    assert_eq!(reason, not_permitted("lead"));
    let code = ReasonCode::NoExecutor;
    refused_under(&world, "boss", "three", amend(3), code).await;
    assert_eq!(listed(&world).await, expected);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_used_key_does_not_swallow_an_amendment_to_the_core(pool: PgPool) {
    let world = World::new(pool).await;
    let code = ReasonCode::NoExecutor;
    refused_under(&world, "boss", "k", amend(5), code).await;
    for _ in 0..2 {
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "boss", "k", amend(2), code).await;
    }
    assert_eq!(
        listed(&world).await,
        [attempt("boss", CORE), attempt("boss", CORE)]
    );
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_create_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    let call = || create_of("new", wider());
    // The action's own tier would not flag it, and within the parent's kind it is permitted.
    assert_eq!(call().tier(), Tier::ByFacts);
    let within = create_of("same", kind("parents", &PARENTS));
    done(act(&world, "top", "k", within.clone()).await);
    world.tally(2).await;
    assert_eq!(listed(&world).await, []);
    let agents = world.count("geekofio.agent").await;

    let reason = denied(world.call("top", call()).await);
    assert_eq!(reason, forbidden_for("top", not_permitted("top")));
    // A key that another request has used, then one of its own, twice.
    for key in ["k", "w", "w"] {
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "top", key, call(), code).await;
    }
    assert_eq!(listed(&world).await, vec![attempt("top", WIDER_CREATE); 4]);
    assert_eq!(world.count("geekofio.agent").await, agents);
    assert_eq!(world.count("geekofio.action").await, 1);
    // The permitted request still has its answer.
    done(act(&world, "top", "k", within).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_fund_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &any::kind()).await;
    join(&world, "top", "same", &kind("parents", &PARENTS)).await;
    assert_eq!(fund("child", 1).tier(), Tier::ByFacts);
    // The same funding of a child within the parent's kind is permitted.
    done(act(&world, "top", "k", fund("same", 1)).await);
    world.tally(2).await;
    done(act(&world, "top", "k", fund("same", 1)).await);
    assert_eq!(listed(&world).await, []);

    let reason = denied(world.call("top", fund("child", 1)).await);
    assert_eq!(reason, forbidden_for("top", not_permitted("top")));
    for key in ["k", "w", "w"] {
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "top", key, fund("child", 1), code).await;
    }
    assert_eq!(listed(&world).await, vec![attempt("top", WIDER_FUND); 4]);
    assert_eq!(world.holds("child").await, 0);
    assert_eq!(world.count("geekofio.action").await, 1);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_kind_is_flagged_whatever_else_is_wrong(pool: PgPool) {
    let world = World::unleased(pool).await;
    top(&world, &["readTask"]).await;
    join(&world, "top", "child", &any::kind()).await;
    // The lease has never started, the parent's kind has neither action and no sum is asked.
    let calls = [
        (WIDER_CREATE, create_of("new", wider())),
        (WIDER_FUND, fund("child", 1)),
        (WIDER_FUND, fund("child", 0)),
    ];
    let mut expected = Vec::new();
    for (action, call) in calls {
        let reason = denied(world.call("top", call.clone()).await);
        assert!(
            matches!(reason, DenyReason::ForbiddenAction { .. }),
            "{reason:?}"
        );
        let code = ReasonCode::ForbiddenAction;
        refused_under(&world, "top", "k", call, code).await;
        expected.extend([attempt("top", action), attempt("top", action)]);
    }
    assert_eq!(listed(&world).await, expected);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn only_the_actors_own_child_counts_as_its_wider_subordinate(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &kind("parents", &PARENTS)).await;
    join(&world, "child", "grandchild", &any::kind()).await;

    // Both targets are wider than `top`, and neither is its child.
    for target in ["grandchild", "boss"] {
        let reason = denied(world.call("top", fund(target, 1)).await);
        assert!(
            matches!(reason, DenyReason::ForeignSubordinate { .. }),
            "{reason:?}"
        );
    }
    assert_eq!(listed(&world).await, []);
    world.finish().await;
}

const UNREADABLE: &str = "select on geekofio.agent_kind_action";

async fn revoke(world: &World, what: &str) {
    let sql = format!("revoke {what} from geekofio_gateway");
    world.sql(sql).await;
}

async fn grant(world: &World, what: &str) {
    let sql = format!("grant {what} to geekofio_gateway");
    world.sql(sql).await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_that_cannot_be_read_is_logged_and_takes_no_key(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &any::kind()).await;
    let within = || create_of("same", kind("parents", &PARENTS));
    let created = done(act(&world, "top", "k", within()).await);
    world.tally(2).await;
    let large = || create_for(kind("parents", &PARENTS), THRESHOLD + 1);
    let id = queued(act(&world, "top", "h", large()).await);
    world.tally(1).await;
    world.answer(id, true).await;
    let agents = world.count("geekofio.agent").await;
    revoke(&world, UNREADABLE).await;

    let calls = [
        // A used key, a held one and a new one.
        ("k", CREATE, create_of("new", wider())),
        ("k", CREATE, within()),
        ("h", CREATE, large()),
        ("new", FUND, fund("child", 1)),
    ];
    for (key, action, call) in calls {
        let failed = try_act(&world, "top", key, call.clone()).await;
        assert!(
            matches!(failed, Err(ServiceError::Registry(_))),
            "{failed:?}"
        );
        world.tally(1).await;
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("registry_unreadable"));
        assert_eq!(row.action, format!("Geekofio::Action::\"{action}\""));
        assert_eq!(row.chain, [text("top")]);
        let reason = denied(world.call("top", call).await);
        assert!(
            matches!(reason, DenyReason::RegistryUnreadable { .. }),
            "{reason:?}"
        );
    }
    assert_eq!(world.count("geekofio.action").await, 2);
    assert_eq!(world.count("geekofio.agent").await, agents);
    assert_eq!(listed(&world).await, []);

    // With the log shut too, the error is the same and nothing is written.
    revoke(&world, "insert on geekofio.audit_entry").await;
    let failed = try_act(&world, "top", "k", within()).await;
    assert!(
        matches!(failed, Err(ServiceError::Registry(_))),
        "{failed:?}"
    );
    world.tally(0).await;
    grant(&world, "insert on geekofio.audit_entry").await;
    grant(&world, UNREADABLE).await;

    assert_eq!(done(act(&world, "top", "k", within()).await), created);
    done(act(&world, "top", "h", large()).await);
    world.tally(2).await;
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn the_entry_for_an_unread_kind_says_who_asked_for_what(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "middle", &kind("parents", &PARENTS)).await;
    join(&world, "middle", "odd", &kind("odd", &["readTask"])).await;
    unlist(&world, "odd").await;

    let failed = try_act(&world, "middle", "k", fund("odd", 7)).await;

    assert!(
        matches!(failed, Err(ServiceError::Registry(_))),
        "{failed:?}"
    );
    world.tally(1).await;
    let row = world.last().await;
    assert_eq!(row.reason.as_deref(), Some("registry_unreadable"));
    assert_eq!(row.chain, [text("top"), text("middle")]);
    assert_eq!(row.resource, text("odd"));
    assert_eq!(
        row.context,
        r#"[[null,"record",1],["amountMicros","long",7]]"#
    );
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_retired_or_expired_agents_wider_kind_is_flagged(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &any::kind()).await;
    root(&world, "old", &kind("parents", &PARENTS)).await;
    join(&world, "old", "heir", &any::kind()).await;
    let within = || create_of("same", kind("parents", &PARENTS));
    done(act(&world, "top", "k", within()).await);
    world.tally(2).await;
    let mut expected = Vec::new();

    // The funded agent alone is retired, then its parent too. The other parent expires.
    registry::retire(&world.books, &uid("child")).await.unwrap();
    for (stage, agent, calls) in [
        ("child retired", "top", vec![(WIDER_FUND, fund("child", 1))]),
        (
            "actor retired",
            "top",
            vec![
                (WIDER_CREATE, create_of("new", wider())),
                (WIDER_FUND, fund("child", 1)),
            ],
        ),
        (
            "actor expired",
            "old",
            vec![
                (WIDER_CREATE, create_of("new", wider())),
                (WIDER_FUND, fund("heir", 1)),
            ],
        ),
    ] {
        match stage {
            "actor retired" => registry::retire(&world.steward, &uid("top")).await.unwrap(),
            "actor expired" => world.expire_agent("old").await,
            _ => {}
        }
        for (action, call) in calls {
            let reason = denied(world.call(agent, call.clone()).await);
            assert!(
                matches!(reason, DenyReason::ForbiddenAction { .. }),
                "{stage}: {reason:?}"
            );
            let code = ReasonCode::ForbiddenAction;
            refused_under(&world, agent, "k", call, code).await;
            expected.extend(vec![attempt(agent, action); 2]);
        }
    }
    assert_eq!(listed(&world).await, expected);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_retired_agents_finished_requests_keep_their_answers(pool: PgPool) {
    let world = World::new(pool).await;
    let created = done(act(&world, "lead", "c", create("new", 1)).await);
    let funded = done(act(&world, "lead", "f", fund("worker", 1)).await);
    registry::retire(&world.books, &uid("lead")).await.unwrap();

    let again = done(act(&world, "lead", "c", create("new", 1)).await);
    assert_eq!(again, created);
    let again = done(act(&world, "lead", "f", fund("worker", 1)).await);
    assert_eq!(again, funded);
    assert_eq!(listed(&world).await, []);
}

/// What a flagged call would have been refused as had it not been forbidden.
fn beneath(outcome: Outcome) -> DenyReason {
    match denied(outcome) {
        DenyReason::ForbiddenAction { refusal, .. } => *refusal,
        other => panic!("not flagged: {other:?}"),
    }
}

/// What `top` is answered. A stop writes an entry of its own, so nothing is tallied.
async fn ask(world: &World, call: Call) -> Outcome {
    world.gateway.call(&uid("top"), call).await.unwrap()
}

/// A create within `PARENTS` or beyond it, of `budget_micros`.
fn create_for(kind: Kind, budget_micros: i64) -> Call {
    Call::CreateSubordinate {
        agent: "new".to_owned(),
        expires_at: soon(),
        budget_micros,
        kind,
    }
}

#[sqlx::test(migrations = false)]
async fn a_wider_kind_is_flagged_over_every_other_refusal(pool: PgPool) {
    let world = World::unrecorded(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "child", &any::kind()).await;
    let create = |micros| create_for(wider(), micros);

    for call in [create(1), fund("child", 1)] {
        let reason = beneath(ask(&world, call).await);
        assert!(
            matches!(reason, DenyReason::NoCharterInForce { .. }),
            "{reason:?}"
        );
    }

    world.record(PolicyFiles::CARRIED).await;
    for call in [create(1), fund("child", 1)] {
        let reason = beneath(ask(&world, call).await);
        assert_eq!(reason, DenyReason::LeaseLapsed);
        let row = world.last().await;
        assert!(has(&row, "kindWithinParentKind", false), "{}", row.context);
    }
    for call in [create(0), fund("child", 0)] {
        let reason = beneath(ask(&world, call).await);
        assert_eq!(reason, DenyReason::InvalidAmount { micros: 0 });
    }

    lease::check_in(&world.steward, DAY).await.unwrap();
    stop::stop(&world.steward, None).await.unwrap();
    let reason = beneath(ask(&world, create(1)).await);
    assert_eq!(reason, DenyReason::Stopped);
    let reason = beneath(ask(&world, fund("child", 1)).await);
    assert_eq!(reason, DenyReason::Stopped);
}

#[sqlx::test(migrations = false)]
async fn a_wider_claim_of_a_held_create_is_flagged_and_spends_nothing(pool: PgPool) {
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    let within = || create_for(kind("parents", &PARENTS), THRESHOLD + 1);
    let id = held(world.call("top", within()).await);
    world.answer(id, true).await;

    let claimed = world.claim("top", create_for(wider(), THRESHOLD + 1), id);
    let reason = denied(claimed.await);

    assert_eq!(reason, forbidden_for("top", not_permitted("top")));
    assert_eq!(
        world.last().await.reason.as_deref(),
        Some("forbidden_action")
    );
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    assert_eq!(listed(&world).await, [attempt("top", WIDER_CREATE)]);
    allowed(world.claim("top", within(), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_wider_kind_is_flagged_with_no_place_left(pool: PgPool) {
    assert_eq!(MAX_CALLS_PER_AGENT, 2);
    let world = World::new(pool).await;
    top(&world, &PARENTS).await;
    join(&world, "top", "same", &kind("parents", &PARENTS)).await;
    join(&world, "top", "child", &any::kind()).await;
    let gateway = gateway_over(session(&world.owner, "set role geekofio_gateway", 6).await);
    let ledger = world.hold_table("ledger_transaction", "share").await;

    let (first, second, ()) = tokio::join!(
        act_on(&gateway, "top", "a", fund("same", 1)),
        act_on(&gateway, "top", "b", fund("same", 1)),
        async {
            world.until_waiting(2, "ledger_transaction").await;
            for call in [create_of("new", wider()), fund("child", 1)] {
                let third = act_on(&gateway, "top", "c", call).await;
                assert_eq!(refusal(third), ReasonCode::ForbiddenAction);
            }
            let within = gateway.act(&uid("top"), &key("c"), fund("same", 1)).await;
            assert!(matches!(within, Err(ServiceError::InFlight)), "{within:?}");
            // A kind that cannot be read is not taken for a wider one.
            revoke(&world, UNREADABLE).await;
            let unread = gateway.act(&uid("top"), &key("c"), fund("child", 1)).await;
            assert!(matches!(unread, Err(ServiceError::InFlight)), "{unread:?}");
            grant(&world, UNREADABLE).await;
            ledger.commit().await.unwrap();
        }
    );
    done(first);
    done(second);
    assert_eq!(
        listed(&world).await,
        [attempt("top", WIDER_CREATE), attempt("top", WIDER_FUND)]
    );
    assert_eq!(world.count("geekofio.action").await, 2);
    // The two flagged, and an allow and a done for each fund. The calls turned away log none.
    assert_eq!(world.entries().await, 6);
}
