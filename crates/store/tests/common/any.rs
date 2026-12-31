//! One kind that may do everything, for tests that are about something else.

#![allow(dead_code, unused_imports)]

use geekofio_store::kinds::Kind;
use sqlx::{AssertSqlSafe, PgPool};

/// Every action a call can name.
pub const ACTIONS: [&str; 19] = [
    "accessCredential",
    "changeWorkerProfile",
    "contactOutsideParty",
    "createOutsideAccount",
    "createSubordinate",
    "extendLease",
    "fundSubordinate",
    "makeRealPayment",
    "modifyRules",
    "proposeAmendment",
    "publishExport",
    "readFinding",
    "readLedgerEntry",
    "readPublicPage",
    "readTask",
    "recordSimulatedLedgerEntry",
    "retireSubordinate",
    "writeFinding",
    "writeTask",
];

/// The kind's id, for a row written as raw SQL.
pub const ID: &str = "(select k.id from geekofio.agent_kind k where k.name = 'any')";

pub fn kind() -> Kind {
    Kind::new("any", ACTIONS).unwrap()
}

/// Registers the kind as approved, which only the tables' owner can do with no agent yet, for
/// rows written as raw SQL.
pub async fn seed(owner: &PgPool) {
    let actions = ACTIONS.join("','");
    let sql = format!(
        "alter table geekofio.agent_kind_approval disable trigger agent_kind_approval_allowed;
         insert into geekofio.agent_kind (name) values ('any');
         insert into geekofio.agent_kind_action (kind_id, action)
         select {ID}, a from pg_catalog.unnest(array['{actions}']) as listed (a);
         insert into geekofio.agent_kind_approval (kind_id) values ({ID});
         alter table geekofio.agent_kind_approval
             enable always trigger agent_kind_approval_allowed"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(owner)
        .await
        .unwrap();
}

/// The registry, with every agent of the one kind.
pub mod agents {
    use std::time::SystemTime;

    use geekofio_gateway::cedar_policy::EntityUid;
    use geekofio_store::StoreError;
    pub use geekofio_store::agents::*;
    use sqlx::PgPool;

    pub async fn create_root(
        pool: &PgPool,
        agent: &EntityUid,
        orchestrator: bool,
        expires_at: SystemTime,
    ) -> Result<(), StoreError> {
        let kind = super::kind();
        geekofio_store::agents::create_root(pool, agent, orchestrator, expires_at, &kind).await
    }

    pub async fn propose_subordinate(
        pool: &PgPool,
        parent: &EntityUid,
        agent: &EntityUid,
        expires_at: SystemTime,
    ) -> Result<(), StoreError> {
        let kind = super::kind();
        geekofio_store::agents::propose_subordinate(pool, parent, agent, expires_at, &kind).await
    }
}
