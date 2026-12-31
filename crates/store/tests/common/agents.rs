#![allow(dead_code)]

use std::time::SystemTime;

use geekofio_gateway::cedar_policy::EntityUid;
use sqlx::PgPool;

use crate::books::{AS_GATEWAY, AS_STEWARD, Books, ok};
use crate::common::any::{self, ID as ANY, agents};
use crate::common::{DAY, migrate, session};

pub fn uid(name: &str) -> EntityUid {
    format!(r#"Geekofio::Agent::"{name}""#).parse().unwrap()
}

pub fn tomorrow() -> SystemTime {
    SystemTime::now() + DAY
}

pub async fn empty(pool: PgPool) -> Books {
    migrate(&pool).await;
    any::seed(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    Books {
        owner: pool,
        gateway,
        steward,
    }
}

/// The orchestrator `boss` over `lead` over `worker`, `boss` over `peer`, and a second root
/// `other` over `stranger`.
pub async fn org(pool: PgPool) -> Books {
    let books = empty(pool).await;
    for (root, orchestrator) in [("boss", true), ("other", false)] {
        agents::create_root(&books.steward, &uid(root), orchestrator, tomorrow())
            .await
            .unwrap();
    }
    for (agent, parent) in [
        ("lead", "boss"),
        ("worker", "lead"),
        ("peer", "boss"),
        ("stranger", "other"),
    ] {
        join(&books.gateway, parent, agent).await;
    }
    books
}

/// Proposes and activates a subordinate that expires with its parent.
pub async fn join(gateway: &PgPool, parent: &str, agent: &str) {
    ok(gateway, child(agent, parent)).await;
    ok(gateway, activation(agent)).await;
}

/// The uid as SQL text holds it.
pub fn text(name: &str) -> String {
    format!(r#"Geekofio::Agent::"{name}""#)
}

pub fn agent_id(name: &str) -> String {
    format!(
        "(select x.id from geekofio.agent x where x.uid = '{}')",
        text(name)
    )
}

pub fn root(name: &str, orchestrator: bool, expires: &str) -> String {
    format!(
        "insert into geekofio.agent (uid, orchestrator, expires_at, kind_id)
         values ('{}', {orchestrator}, {expires}, {ANY})",
        text(name)
    )
}

/// A subordinate that expires `after` its parent does, such as `'-1 second'`.
pub fn child_after(name: &str, parent: &str, after: &str) -> String {
    format!(
        "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
         select '{}', p.id, p.expires_at + interval {after}, {ANY} from geekofio.agent p
          where p.uid = '{}'",
        text(name),
        text(parent)
    )
}

pub fn child(name: &str, parent: &str) -> String {
    child_after(name, parent, "'0'")
}

/// A subordinate under a literal parent id, which need not exist.
pub fn child_of_id(name: &str, parent: &str) -> String {
    format!(
        "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
         values ('{}', {parent}, now() + interval '1 hour', {ANY})",
        text(name)
    )
}

pub fn activation(name: &str) -> String {
    format!(
        "insert into geekofio.agent_activation (agent_id) values ({})",
        agent_id(name)
    )
}

pub fn retirement(name: &str) -> String {
    format!(
        "insert into geekofio.agent_retirement (agent_id) values ({})",
        agent_id(name)
    )
}

/// Changes the registry as only its owner can, with its triggers off meanwhile.
pub async fn tamper(owner: &PgPool, sql: &str) {
    let mut off = String::new();
    let mut on = String::new();
    for (table, trigger) in TRIGGERS {
        off += &format!("alter table geekofio.{table} disable trigger {trigger};");
        on += &format!("alter table geekofio.{table} enable always trigger {trigger};");
    }
    // As a replica, so that no foreign key holds the change back.
    let replica = "set local session_replication_role = replica;";
    ok(owner, format!("{replica} {off} {sql}; {on}")).await;
}

/// Puts an agent's expiry in the past, without a test having to outrun a short one.
pub async fn expire(owner: &PgPool, name: &str) {
    let sql = format!(
        "update geekofio.agent set expires_at = created_at + interval '1 microsecond'
          where id = {}",
        agent_id(name)
    );
    tamper(owner, &sql).await;
}

/// Every trigger on the registry's own tables.
pub const TRIGGERS: [(&str, &str); 18] = [
    ("agent", "agent_authorise"),
    ("agent", "agent_is_final"),
    ("agent", "agent_kind_in_use"),
    ("agent", "agent_kind_within_parent"),
    ("agent", "agent_open_account"),
    ("agent", "agent_serialise"),
    ("agent_activation", "agent_activation_allowed"),
    ("agent_activation", "agent_is_final"),
    ("agent_activation", "agent_kind_approval_awaits_stop"),
    ("agent_activation", "agent_kind_approved"),
    ("agent_activation", "agent_kind_commit_awaits_stop"),
    ("agent_activation", "agent_kind_in_use"),
    ("agent_activation", "agent_kind_still_approved"),
    ("agent_activation", "agent_serialise"),
    ("agent_retirement", "agent_is_final"),
    ("agent_retirement", "agent_retirement_allowed"),
    ("agent_retirement", "agent_retirement_cascade"),
    ("agent_retirement", "agent_serialise"),
];
