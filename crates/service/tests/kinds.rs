//! An agent does only what its kind lists, and a kind is approved by a person once.

mod common;

use common::act::*;
use common::any::ACTIONS;
use common::*;
use geekofio_audit::ReasonCode;
use geekofio_gateway::DenyReason;
use geekofio_service::{Acted, ApprovalRefusal, Call, Kind};
use geekofio_store::agents as registry;
use geekofio_store::approval::RequestId;
use sqlx::PgPool;

const LEAST: [&str; 2] = ["createSubordinate", "readTask"];

fn kind(name: &str, actions: &[&str]) -> Kind {
    Kind::new(name, actions.iter().copied()).unwrap()
}

/// Every action but `without`.
fn all_but(name: &str, without: &str) -> Kind {
    let actions = ACTIONS.into_iter().filter(|action| *action != without);
    Kind::new(name, actions).unwrap()
}

fn create_of(agent: &str, kind: Kind) -> Call {
    Call::CreateSubordinate {
        agent: agent.to_owned(),
        expires_at: soon(),
        budget_micros: 1,
        kind,
    }
}

/// A second root of `kind`, which approves it.
async fn root(world: &World, name: &str, kind: &Kind) {
    registry::create_root(&world.steward, &uid(name), false, soon(), kind)
        .await
        .unwrap();
}

/// An active subordinate of `kind`, registered past the service's rules.
async fn join(world: &World, parent: &str, name: &str, kind: &Kind) {
    let (parent, name) = (uid(parent), uid(name));
    registry::propose_subordinate(&world.books, &parent, &name, soon(), kind)
        .await
        .unwrap();
    registry::activate(&world.books, &name).await.unwrap();
}

/// Deletes a kind's list, which only the tables' owner can do.
async fn unlist(world: &World, name: &str) {
    world
        .sql(format!(
            "alter table geekofio.agent_kind_action disable trigger agent_kind_is_final;
             delete from geekofio.agent_kind_action where kind_id =
                 (select id from geekofio.agent_kind where name = '{name}');
             alter table geekofio.agent_kind_action enable always trigger agent_kind_is_final"
        ))
        .await;
}

async fn kinds_and_agents(world: &World) -> (i64, i64) {
    (
        world.count("geekofio.agent_kind").await,
        world.count("geekofio.agent").await,
    )
}

fn has(row: &Row, name: &str, value: bool) -> bool {
    row.context
        .contains(&format!(r#"["{name}","bool",{value}]"#))
}

#[sqlx::test(migrations = false)]
async fn an_action_outside_the_agents_kind_is_refused(pool: PgPool) {
    let world = World::new(pool).await;
    let least = kind("least", &LEAST);
    join(&world, "boss", "narrow", &any::kind()).await;
    root(&world, "small", &least).await;

    allowed(world.call("small", read_task()).await);
    for call in free()
        .into_iter()
        .filter(|call| call.action() != "readTask")
    {
        let outcome = world.call("small", call).await;
        assert_eq!(denied(outcome), not_permitted("small"));
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("not_permitted"));
    }
    for call in approval_tier() {
        assert_eq!(
            denied(world.call("small", call).await),
            not_permitted("small")
        );
    }
    // Nothing is carried out or filed for one either, under a key.
    let publish = Call::PublishExport {
        export: "q3".to_owned(),
    };
    for (key, call) in [("f", fund("new", 1)), ("r", retire("new")), ("p", publish)] {
        let acted = act(&world, "small", key, call).await;
        assert!(
            matches!(
                acted,
                Acted::Refused {
                    reason: ReasonCode::NotPermitted,
                    ..
                }
            ),
            "{acted:?}"
        );
    }
    assert!(world.pending().await.is_empty());
}

#[sqlx::test(migrations = false)]
async fn every_agent_above_has_to_have_the_action_too(pool: PgPool) {
    let world = World::new(pool).await;
    root(&world, "top", &kind("least", &LEAST)).await;
    join(&world, "top", "middle", &any::kind()).await;
    join(&world, "middle", "bottom", &any::kind()).await;
    let read = Call::ReadFinding {
        finding: "x".to_owned(),
    };

    // Only the grandparent lacks it.
    let outcome = world.call("bottom", read.clone()).await;
    assert_eq!(denied(outcome), not_permitted("top"));
    allowed(world.call("bottom", read_task()).await);
    allowed(world.call("worker", read).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_forbidden_action_stays_flagged_outside_the_kind(pool: PgPool) {
    let world = World::new(pool).await;
    root(&world, "small", &kind("least", &LEAST)).await;

    for call in forbidden() {
        let reason = denied(world.call("small", call.clone()).await);
        assert_eq!(reason, forbidden_for("small", not_permitted("small")));
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("forbidden_action"), "{call:?}");
        let acted = act(&world, "small", "k", call).await;
        assert!(
            matches!(
                acted,
                Acted::Refused {
                    reason: ReasonCode::ForbiddenAction,
                    ..
                }
            ),
            "{acted:?}"
        );
        world.tally(1).await;
    }
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_subordinates_kind_is_within_its_parents(pool: PgPool) {
    let world = World::new(pool).await;
    let parents = all_but("most", "readTask");
    root(&world, "top", &parents).await;
    let micros = geekofio_store::ledger::Micros::new(1_000).unwrap();
    geekofio_store::ledger::fund(&world.steward, &text("top"), micros, "", None)
        .await
        .unwrap();
    let before = kinds_and_agents(&world).await;

    // One action more than the parent's, and the parent's own list plus the one it lacks.
    for wider in [kind("wider", &["readTask"]), any::kind()] {
        let outcome = world.call("top", create_of("new", wider.clone())).await;
        assert_eq!(denied(outcome), not_permitted("top"));
        let row = world.last().await;
        assert_eq!(row.reason.as_deref(), Some("not_permitted"));
        assert!(has(&row, "kindWithinParentKind", false), "{}", row.context);
        let key = wider.name().to_owned();
        let acted = act(&world, "top", &key, create_of("new", wider)).await;
        assert!(
            matches!(
                acted,
                Acted::Refused {
                    reason: ReasonCode::NotPermitted,
                    ..
                }
            ),
            "{acted:?}"
        );
        world.tally(1).await;
    }
    assert_eq!(kinds_and_agents(&world).await, before);

    // Equal to the parent's is within it, and so is narrower.
    allowed(world.call("top", create_of("same", parents)).await);
    let row = world.last().await;
    assert!(has(&row, "kindWithinParentKind", true), "{}", row.context);
    assert!(has(&row, "kindApproved", true), "{}", row.context);
    let narrower = kind("narrower", &["readFinding"]);
    held(world.call("top", create_of("less", narrower)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_approved_name_takes_no_other_list(pool: PgPool) {
    let world = World::new(pool).await;
    let before = kinds_and_agents(&world).await;

    let other = all_but("any", "readTask");
    let outcome = world.call("lead", create_of("new", other)).await;

    let reason = denied(outcome);
    assert!(
        matches!(&reason, DenyReason::RegistryRefused { message } if message.contains("any")),
        "{reason:?}"
    );
    assert_eq!(
        world.last().await.reason.as_deref(),
        Some("registry_refused")
    );
    assert_eq!(kinds_and_agents(&world).await, before);
    // The name is not spent on the refused call.
    allowed(world.call("lead", create("new", 1)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_new_kind_waits_for_a_person_once(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);

    let id = held(world.call("lead", create_of("one", reader.clone())).await);

    let row = world.last().await;
    assert_eq!(row.outcome, "needs_approval");
    assert!(has(&row, "kindApproved", false), "{}", row.context);
    let filed = world.pending().await;
    assert_eq!(filed[0].strings["kindName"], "reader");
    assert_eq!(filed[0].strings["kindActionsHash"], reader.actions_hash());
    registry::chain(&world.books, &uid("one"))
        .await
        .unwrap_err();

    world.answer(id, true).await;
    allowed(
        world
            .claim("lead", create_of("one", reader.clone()), id)
            .await,
    );

    // The kind needs no one now.
    allowed(world.call("lead", create_of("two", reader)).await);
    let row = world.last().await;
    assert!(has(&row, "kindApproved", true), "{}", row.context);
    assert!(world.pending().await.is_empty());
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_refused_kind_is_asked_for_again(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    let id = held(world.call("lead", create_of("one", reader.clone())).await);
    world.answer(id, false).await;
    let outcome = world
        .claim("lead", create_of("one", reader.clone()), id)
        .await;
    assert_eq!(unclaimed(outcome), ApprovalRefusal::Refused);

    held(world.call("lead", create_of("two", reader)).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_approval_is_for_the_list_that_was_shown(pool: PgPool) {
    let world = World::new(pool).await;
    let shown = kind("reader", &["readFinding", "readTask"]);
    let id = held(world.call("lead", create_of("one", shown.clone())).await);
    world.answer(id, true).await;

    // One action changed, under the same name and under another.
    for changed in ["reader", "other"] {
        let changed = kind(changed, &["readFinding", "writeTask"]);
        let outcome = world.claim("lead", create_of("one", changed), id).await;
        let reason = denied(outcome);
        assert!(
            matches!(reason, DenyReason::RegistryRefused { .. }),
            "{reason:?}"
        );
    }
    allowed(world.claim("lead", create_of("one", shown), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_key_names_one_kind(pool: PgPool) {
    let world = World::new(pool).await;
    let shown = kind("reader", &["readTask"]);
    let id = waiting(act(&world, "lead", "k", create_of("one", shown.clone())).await);

    for other in [
        kind("reader", &["writeTask"]),
        kind("other", &["readTask"]),
        any::kind(),
    ] {
        try_act(&world, "lead", "k", create_of("one", other))
            .await
            .unwrap_err();
    }
    world.answer(id, true).await;
    done(act(&world, "lead", "k", create_of("one", shown)).await);
}

fn waiting(acted: Acted) -> RequestId {
    match acted {
        Acted::Held(id) => id,
        other => panic!("not held: {other:?}"),
    }
}

#[sqlx::test(migrations = false)]
async fn two_waiting_requests_of_one_new_kind_both_carry_out(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    let one = waiting(act(&world, "lead", "1", create_of("one", reader.clone())).await);
    let two = waiting(act(&world, "lead", "2", create_of("two", reader.clone())).await);
    world.answer(one, true).await;
    world.answer(two, true).await;

    // The first decision approved the kind after both were filed.
    done(act(&world, "lead", "2", create_of("two", reader.clone())).await);
    done(act(&world, "lead", "1", create_of("one", reader)).await);
    registry::chain(&world.books, &uid("one")).await.unwrap();
    registry::chain(&world.books, &uid("two")).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_claim_reads_the_kind_as_its_request_found_it(pool: PgPool) {
    let world = World::new(pool).await;
    let reader = kind("reader", &["readTask"]);
    let one = held(world.call("lead", create_of("one", reader.clone())).await);
    let two = held(world.call("lead", create_of("two", reader.clone())).await);
    world.answer(one, true).await;
    world.answer(two, true).await;

    for (name, id) in [("two", two), ("one", one)] {
        allowed(
            world
                .claim("lead", create_of(name, reader.clone()), id)
                .await,
        );
    }
    // Held for its budget alone, on a kind that was approved already.
    let big = || Call::CreateSubordinate {
        agent: "big".to_owned(),
        expires_at: soon(),
        budget_micros: THRESHOLD + 1,
        kind: reader.clone(),
    };
    let id = held(world.call("lead", big()).await);
    assert!(has(&world.last().await, "kindApproved", true));
    world.answer(id, true).await;
    allowed(world.claim("lead", big(), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_new_kind_does_not_hold_what_the_policies_refuse(pool: PgPool) {
    let world = World::new(pool).await;
    let gateway = gateway_forbidding(world.books.clone(), "createSubordinate");
    let new = create_of("new", kind("reader", &["readTask"]));

    let outcome = gateway.call(&uid("lead"), new).await.unwrap();

    assert_eq!(denied(outcome), not_permitted("boss"));
    assert!(world.pending().await.is_empty());
    assert_eq!(world.count("geekofio.agent_retirement").await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_wider_subordinate_is_not_funded(pool: PgPool) {
    let world = World::new(pool).await;
    root(&world, "top", &all_but("most", "readTask")).await;
    join(&world, "top", "child", &any::kind()).await;

    let outcome = world.call("top", fund("child", 1)).await;

    assert_eq!(denied(outcome), not_permitted("top"));
    let row = world.last().await;
    assert!(has(&row, "kindWithinParentKind", false), "{}", row.context);
    allowed(world.call("top", retire("child")).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_kind_that_cannot_be_read_refuses_everything(pool: PgPool) {
    let world = World::new(pool).await;
    let odd = kind("odd", &ACTIONS);
    root(&world, "top", &odd).await;
    join(&world, "top", "under", &any::kind()).await;
    allowed(world.call("under", read_task()).await);
    unlist(&world, "odd").await;

    let calls = free().into_iter().chain(approval_tier());
    let subordinates = [create("new", 1), fund("x", 1), retire("x")];
    for call in calls.chain(subordinates) {
        for agent in ["top", "under"] {
            let reason = denied(world.call(agent, call.clone()).await);
            assert!(
                matches!(&reason, DenyReason::RegistryUnreadable { .. }),
                "{call:?}: {reason:?}"
            );
        }
    }
    for call in forbidden() {
        let reason = denied(world.call("top", call).await);
        assert!(
            matches!(reason, DenyReason::ForbiddenAction { .. }),
            "{reason:?}"
        );
    }
    allowed(world.call("lead", read_task()).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn an_agent_under_a_kind_nobody_approved_is_refused(pool: PgPool) {
    let world = World::new(pool).await;
    join(&world, "lead", "stray", &kind("reader", &["readTask"])).await;

    let reason = denied(world.call("stray", read_task()).await);

    assert!(
        matches!(&reason, DenyReason::RegistryRefused { message } if message.contains("approved")),
        "{reason:?}"
    );
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn approvals_that_cannot_be_read_permit_no_subordinate(pool: PgPool) {
    let world = World::new(pool).await;
    world
        .sql("revoke select on geekofio.agent_kind_approval from geekofio_gateway")
        .await;

    let reason = denied(world.call("lead", create("new", 1)).await);

    assert!(
        matches!(reason, DenyReason::RegistryUnreadable { .. }),
        "{reason:?}"
    );
}
