//! The registry's chains, judged by the engine and the pinned charter.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, SystemTime};

use agent::*;
use common::any::agents;
use common::charter_engine;
use geekofio_gateway::cedar_policy::{Context, Entities, Entity, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason};
use geekofio_store::StoreError;
use geekofio_store::agents::Chain;
use serde_json::json;
use sqlx::PgPool;

/// The charter's answer, with every agent entity taken from the registry's chains.
fn judge(
    actor: &Chain,
    action: &str,
    resource: &EntityUid,
    about: Vec<Entity>,
    other: Option<Entity>,
    context: serde_json::Value,
) -> Decision {
    let mut entities = actor.entities().unwrap();
    entities.extend(about);
    entities.extend(other);
    let entities = Entities::from_entities(entities, None).unwrap();
    let now = SystemTime::now();
    charter_engine().decide(&ActionRequest {
        chain: &actor.uids(),
        action: &format!(r#"Geekofio::Action::"{action}""#).parse().unwrap(),
        resource,
        context: &Context::from_json_value(context, None).unwrap(),
        entities: &entities,
        now,
        lease_expires_at: now + Duration::from_secs(60),
    })
}

fn amend(actor: &Chain) -> Decision {
    let amendment: EntityUid = r#"Geekofio::Amendment::"a""#.parse().unwrap();
    let entity = Entity::new_no_attrs(amendment.clone(), Default::default());
    judge(
        actor,
        "proposeAmendment",
        &amendment,
        vec![],
        Some(entity),
        json!({ "layer": 4 }),
    )
}

fn denied_at(name: &str) -> Decision {
    Decision::Deny(DenyReason::NotPermitted {
        principal: uid(name),
    })
}

#[sqlx::test(migrations = false)]
async fn the_charter_judges_the_registrys_chains(pool: PgPool) {
    let books = empty(pool).await;
    let gateway = &books.gateway;
    let (boss, sub, other) = (uid("boss"), uid("sub"), uid("other"));
    agents::create_root(&books.steward, &boss, true, tomorrow())
        .await
        .unwrap();
    agents::create_root(&books.steward, &other, false, tomorrow())
        .await
        .unwrap();
    let expires = tomorrow() - Duration::from_secs(60);
    let flags = json!({
        "withinParentBudget": true,
        "aboveApprovalBudget": false,
        "actorIsParent": true,
        "kindApproved": true,
        "kindWithinParentKind": true,
    });

    // A proposal is the resource of the request that asks whether it may exist.
    agents::propose_subordinate(gateway, &boss, &sub, expires)
        .await
        .unwrap();
    let boss_chain = agents::chain(gateway, &boss).await.unwrap();
    let proposed = agents::proposal(gateway, &sub).await.unwrap();
    let create = |actor: &Chain| {
        judge(
            actor,
            "createSubordinate",
            &sub,
            proposed.entities().unwrap(),
            None,
            flags.clone(),
        )
    };
    assert_eq!(create(&boss_chain), Decision::Allow);
    let other_chain = agents::chain(gateway, &other).await.unwrap();
    assert_eq!(create(&other_chain), denied_at("other"));
    agents::activate(gateway, &sub).await.unwrap();

    let sub_chain = agents::chain(gateway, &sub).await.unwrap();
    assert_eq!(amend(&boss_chain), Decision::NeedsApproval);
    assert_eq!(amend(&sub_chain), denied_at("sub"));
    assert_eq!(amend(&other_chain), denied_at("other"));

    let retire = |actor: &Chain| {
        judge(
            actor,
            "retireSubordinate",
            &sub,
            sub_chain.entities().unwrap(),
            None,
            json!({ "actorIsParent": true }),
        )
    };
    assert_eq!(retire(&boss_chain), Decision::Allow);
    assert_eq!(retire(&other_chain), denied_at("other"));
    assert_eq!(retire(&sub_chain), denied_at("sub"));

    agents::retire(gateway, &sub).await.unwrap();
    let gone = agents::chain(gateway, &sub).await;
    assert!(matches!(gone, Err(StoreError::AgentRetired(_))), "{gone:?}");
}
