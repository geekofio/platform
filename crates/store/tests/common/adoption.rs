#![allow(dead_code)]

use geekofio_store::charter::Release;
use sqlx::PgPool;

use crate::common::{migrate, run};
use crate::record::raw;

/// Lets the owner plant a row the trigger would have stamped or refused.
pub const BY_HAND: &str = "alter table geekofio.charter_in_force
    disable trigger charter_in_force_allowed";

pub const COMMIT: &str = "decode(repeat('ab', 20), 'hex')";
pub const POLICIES: &str = "decode(repeat('cd', 32), 'hex')";

pub fn release(version: &str) -> Release {
    Release {
        version: version.to_owned(),
        commit: [0xab; 20],
        policies: [0xcd; 32],
    }
}

/// A row as SQL values, which only the owner can write once [`BY_HAND`] has run.
pub async fn by_hand(owner: &PgPool, version: &str, commit: &str, policies: &str) {
    let sql = format!(
        "insert into geekofio.charter_in_force
            (recorded_at, recorded_by, charter_version, charter_commit, policies_sha256)
         values (now(), 'x', {version}, {commit}, {policies})"
    );
    raw(owner, &sql).await.unwrap();
}

/// A row that only a broken schema can hold.
pub async fn broken_row(
    owner: &PgPool,
    breaking: &str,
    version: &str,
    commit: &str,
    policies: &str,
) {
    migrate(owner).await;
    run(owner, BY_HAND).await;
    raw(owner, breaking).await.unwrap();
    by_hand(owner, version, commit, policies).await;
}

/// Each way a column can be other than the schema holds it: what breaks the schema, then the
/// row's version, commit and hash.
pub const BROKEN: [[&str; 4]; 6] = [
    [
        "alter table geekofio.charter_in_force drop constraint charter_in_force_version",
        "'main'",
        COMMIT,
        POLICIES,
    ],
    [
        "alter table geekofio.charter_in_force alter column charter_version drop not null",
        "null",
        COMMIT,
        POLICIES,
    ],
    [
        "alter table geekofio.charter_in_force drop constraint charter_in_force_commit",
        "'v1.2.3'",
        "decode(repeat('ab', 19), 'hex')",
        POLICIES,
    ],
    [
        "alter table geekofio.charter_in_force alter column charter_commit drop not null",
        "'v1.2.3'",
        "null",
        POLICIES,
    ],
    [
        "alter table geekofio.charter_in_force drop constraint charter_in_force_policies",
        "'v1.2.3'",
        COMMIT,
        "decode(repeat('cd', 33), 'hex')",
    ],
    [
        "alter table geekofio.charter_in_force alter column policies_sha256 drop not null",
        "'v1.2.3'",
        COMMIT,
        "null",
    ],
];
