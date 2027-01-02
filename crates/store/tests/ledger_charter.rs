//! The ledger's balances, judged by the engine and the pinned charter.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, SystemTime};

use books::*;
use common::charter::charter_engine;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason};
use geekofio_store::ledger::{self, Account, Micros};
use serde_json::json;
use sqlx::PgPool;

fn uid(kind: &str, id: &str) -> EntityUid {
    format!(r#"Geekofio::{kind}::"{id}""#).parse().unwrap()
}

/// The charter's answer to `parent` funding `child`, with both money flags taken from the ledger.
async fn request_funding(
    pool: &PgPool,
    parent: &str,
    child: &str,
    amount: Micros,
    threshold: Micros,
) -> Decision {
    let (parent_uid, child_uid) = (uid("Agent", parent), uid("Agent", child));
    let holds = ledger::balance(pool, Account::Agent(&parent_uid.to_string()))
        .await
        .unwrap();
    let context = Context::from_json_value(
        json!({
            "withinParentBudget": amount.get() <= holds,
            "aboveApprovalBudget": amount.get() > threshold.get(),
            "actorIsParent": true,
            "kindApproved": true,
            "kindWithinParentKind": true,
        }),
        None,
    )
    .unwrap();
    let agent = |id: &str, parents: &[&str]| {
        let parents: Vec<_> = parents
            .iter()
            .map(|id| json!({ "type": "Geekofio::Agent", "id": id }))
            .collect();
        json!({
            "uid": { "type": "Geekofio::Agent", "id": id },
            "attrs": { "orchestrator": false },
            "parents": parents,
        })
    };
    let entities =
        Entities::from_json_value(json!([agent(parent, &[]), agent(child, &[parent])]), None)
            .unwrap();
    let now = SystemTime::now();
    charter_engine().decide(&ActionRequest {
        chain: std::slice::from_ref(&parent_uid),
        action: &uid("Action", "fundSubordinate"),
        resource: &child_uid,
        context: &context,
        entities: &entities,
        now,
        lease_expires_at: now + Duration::from_secs(60),
    })
}

#[sqlx::test(migrations = false)]
async fn funding_is_allowed_while_the_ledger_says_the_parent_holds_it(pool: PgPool) {
    let books = tree(pool).await;
    let gateway = &books.gateway;
    let parent = uid("Agent", "lead").to_string();
    let child = uid("Agent", "worker").to_string();
    register(&books.owner, &parent, None).await;
    register(&books.owner, &child, Some(&parent)).await;
    ledger::fund(&books.owner, &parent, micros(100), "month", None)
        .await
        .unwrap();
    let (amount, threshold) = (micros(60), micros(80));
    let ask = || request_funding(gateway, "lead", "worker", amount, threshold);

    assert_eq!(ask().await, Decision::Allow);
    assert_eq!(
        request_funding(gateway, "lead", "worker", amount, micros(59)).await,
        Decision::NeedsApproval
    );
    ledger::delegate(gateway, &parent, &child, amount, "", None)
        .await
        .unwrap();
    assert_eq!(held(gateway, &parent).await, 40);
    assert_eq!(held(gateway, &child).await, 60);

    ledger::record_cost(gateway, &parent, micros(40), "")
        .await
        .unwrap();
    assert_eq!(
        ask().await,
        Decision::Deny(DenyReason::NotPermitted {
            principal: uid("Agent", "lead")
        })
    );
    assert_overdraws(ledger::delegate(gateway, &parent, &child, amount, "", None).await);
}
