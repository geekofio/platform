//! Requests with the context the gateway wrote under charter 0.3.0, claimed under the policies
//! it carries.

mod common;

use common::*;
use geekofio_gateway::cedar_policy::{Context, EntityUid, RestrictedExpression};
use geekofio_service::Call;
use geekofio_store::approval::{self, Proposal, RequestId};
use sqlx::PgPool;

/// Files `lead`'s request with this context, as the gateway's own role.
async fn file(
    world: &World,
    action: &str,
    resource: &str,
    context: Vec<(&str, RestrictedExpression)>,
) -> RequestId {
    let action: EntityUid = format!("Geekofio::Action::{action:?}").parse().unwrap();
    let pairs = context
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value));
    let proposal = Proposal {
        chain: &[uid("boss"), uid("lead")],
        action: &action,
        resource: &resource.parse().unwrap(),
        context: &Context::from_pairs(pairs).unwrap(),
    };
    approval::request(&world.books, &proposal, DAY)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_funding_filed_before_is_still_claimed(pool: PgPool) {
    let world = World::new(pool).await;
    let long = RestrictedExpression::new_long;
    let flag = RestrictedExpression::new_bool;
    let sum = THRESHOLD + 1;
    let filed = vec![
        ("amountMicros", long(sum)),
        ("kindWithinParentKind", flag(true)),
        ("kindApproved", flag(true)),
        ("withinParentBudget", flag(true)),
        ("aboveApprovalBudget", flag(true)),
        ("allowanceAfterMicros", long(sum)),
        ("actorIsParent", flag(true)),
    ];
    let id = file(&world, "fundSubordinate", &text("worker"), filed).await;
    world.answer(id, true).await;

    allowed(world.claim("lead", fund("worker", sum), id).await);
    world.finish().await;
}

#[sqlx::test(migrations = false)]
async fn a_profile_change_filed_before_is_refused_at_its_claim(pool: PgPool) {
    let world = World::new(pool).await;
    let resource = r#"Geekofio::WorkerProfile::"x""#;
    let id = file(&world, "changeWorkerProfile", resource, Vec::new()).await;
    world.answer(id, true).await;
    let change = Call::ChangeWorkerProfile {
        profile: "x".to_owned(),
    };

    let reason = denied(world.claim("lead", change, id).await);

    assert_eq!(reason, not_permitted("boss"));
    assert_eq!(world.count("geekofio.approval_use").await, 0);
    world.finish().await;
}
