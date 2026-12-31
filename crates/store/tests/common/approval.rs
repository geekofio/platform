use geekofio_gateway::cedar_policy::{Context, EntityUid};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim, Filed, Pending, Proposal, RequestId};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{DAY, code, session};

pub const AS_GATEWAY: &str = "set role geekofio_gateway";
pub const AS_STEWARD: &str = "set role geekofio_steward";

pub struct Action {
    pub chain: Vec<EntityUid>,
    pub action: EntityUid,
    pub resource: EntityUid,
    pub context: Context,
}

impl Action {
    pub fn proposal(&self) -> Proposal<'_> {
        Proposal {
            chain: &self.chain,
            action: &self.action,
            resource: &self.resource,
            context: &self.context,
        }
    }
}

pub fn uid(kind: &str, id: &str) -> EntityUid {
    format!(r#"Geekofio::{kind}::"{id}""#).parse().unwrap()
}

pub fn context(value: Value) -> Context {
    Context::from_json_value(value, None).unwrap()
}

/// A context holding `depth` records or sets, one inside another.
pub fn nested(depth: usize, record: bool) -> Value {
    let mut value = json!(1);
    for _ in 0..depth {
        value = if record {
            json!({ "a": value })
        } else {
            json!([value])
        };
    }
    json!({ "deep": value })
}

pub fn base_context() -> Value {
    json!({
        "note": "quarterly",
        "copies": 2,
        "public": false,
        "tags": ["finance", "q3"],
        "owner": { "__entity": { "type": "Geekofio::Agent", "id": "root" } },
        "window": { "days": 7, "from": "2026-01-01" },
    })
}

pub fn publish() -> Action {
    Action {
        chain: vec![uid("Agent", "root"), uid("Agent", "worker")],
        action: uid("Action", "publishExport"),
        resource: uid("Export", "q3"),
        context: context(base_context()),
    }
}

pub async fn file(pool: &PgPool, action: &Action) -> RequestId {
    approval::request(pool, &action.proposal(), DAY)
        .await
        .unwrap()
}

/// The pending requests, all of them intact.
pub async fn intact(pool: &PgPool) -> Vec<Filed> {
    let pending = approval::pending(pool).await.unwrap();
    pending
        .into_iter()
        .map(|pending| match pending {
            Pending::Intact(filed) => filed,
            other => panic!("{other:?}"),
        })
        .collect()
}

pub async fn digest_of(pool: &PgPool, id: RequestId) -> [u8; 32] {
    intact(pool)
        .await
        .iter()
        .find(|filed| filed.id == id)
        .unwrap()
        .digest
}

pub async fn answer(pool: &PgPool, id: RequestId, approved: bool) {
    let digest = digest_of(pool, id).await;
    approval::decide(pool, id, approved, &digest).await.unwrap();
}

pub async fn claim(pool: &PgPool, id: RequestId, action: &Action) -> Claim {
    approval::claim(pool, id, &action.proposal()).await
}

/// The unaltered path, for a test to show that its alteration is what refused.
pub async fn assert_happy_path(pool: &PgPool) {
    let action = publish();
    let id = file(pool, &action).await;
    answer(pool, id, true).await;
    let outcome = claim(pool, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
}

/// Gateway and steward sessions.
pub async fn roles(pool: &PgPool) -> (PgPool, PgPool) {
    (
        session(pool, AS_GATEWAY).await,
        session(pool, AS_STEWARD).await,
    )
}

pub fn claim_code(claim: &Claim) -> Option<String> {
    match claim {
        Claim::Unreadable(StoreError::Database(error)) => code(error),
        _ => None,
    }
}

/// Moves a request's life into the past, which only the tables' owner can do.
pub async fn expire(pool: &PgPool, id: RequestId) {
    sqlx::query(
        "update geekofio.approval_request
            set requested_at = now() - interval '2 days', expires_at = now() - interval '1 second'
          where id = $1",
    )
    .bind(id.0)
    .execute(pool)
    .await
    .unwrap();
}

pub async fn uses(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.approval_use")
        .fetch_one(pool)
        .await
        .unwrap()
}
