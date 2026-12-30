#![allow(dead_code)]

use geekofio_store::pilot::Confirmations;
use sqlx::{AssertSqlSafe, PgPool};

use crate::common::{migrate, run, session};

pub const AS_GATEWAY: &str = "set role geekofio_gateway";
pub const AS_STEWARD: &str = "set role geekofio_steward";
pub const PERMISSION_DENIED: &str = "42501";

pub const ALL: Confirmations = Confirmations {
    legal_entity_exists: true,
    insured: true,
    may_lawfully_employ: true,
    pass_measures_met: true,
};

/// Lets the owner plant a row the trigger would have stamped or refused.
pub const BY_HAND: &str = "alter table geekofio.pilot_end disable trigger pilot_end_allowed";

pub struct Roles {
    pub owner: PgPool,
    pub gateway: PgPool,
    pub steward: PgPool,
}

pub async fn roles(owner: PgPool) -> Roles {
    migrate(&owner).await;
    let gateway = session(&owner, AS_GATEWAY).await;
    let steward = session(&owner, AS_STEWARD).await;
    Roles {
        owner,
        gateway,
        steward,
    }
}

pub async fn raw(pool: &PgPool, sql: &str) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .map(drop)
}

pub fn constraint(error: &sqlx::Error) -> Option<&str> {
    error.as_database_error().and_then(|e| e.constraint())
}

/// A row that only a broken schema can hold.
pub async fn broken_row(owner: &PgPool, breaking: &str, at: &str, entity: &str) {
    migrate(owner).await;
    run(owner, BY_HAND).await;
    raw(owner, breaking).await.unwrap();
    let sql = format!(
        "insert into geekofio.pilot_end
            (ended_at, ended_by, legal_entity_exists, insured, may_lawfully_employ,
             pass_measures_met)
         values ({at}, 'x', {entity}, true, true, true)"
    );
    raw(owner, &sql).await.unwrap();
}
