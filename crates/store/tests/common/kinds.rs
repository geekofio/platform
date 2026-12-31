//! A registry with no kind in it, and what the tests of kinds name things with.

#![allow(dead_code)]

use std::sync::OnceLock;
use std::time::SystemTime;

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_store::kinds::Kind;
use sqlx::PgPool;

use crate::books::{AS_GATEWAY, AS_STEWARD, Books};
use crate::common::{DAY, approval, migrate, session};

pub async fn registry(pool: PgPool) -> Books {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, AS_STEWARD).await;
    Books {
        owner: pool,
        gateway,
        steward,
    }
}

pub fn kind(name: &str, actions: &[&str]) -> Kind {
    Kind::new(name, actions.iter().copied()).unwrap()
}

pub fn uid(name: &str) -> EntityUid {
    approval::uid("Agent", name)
}

/// The same for every subordinate, so that none outlives its parent.
pub fn soon() -> SystemTime {
    static SOON: OnceLock<SystemTime> = OnceLock::new();
    *SOON.get_or_init(|| SystemTime::now() + DAY / 2)
}
