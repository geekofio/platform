#![allow(dead_code)]

use geekofio_store::action::{self, ActionId, Begun, Caller, Key};
use sqlx::PgPool;

pub const DIGEST: [u8; 32] = [1; 32];
pub const OTHER: [u8; 32] = [2; 32];

pub fn key(text: &str) -> Key {
    Key::new(text).unwrap()
}

pub fn hold(action: i64, request: i64) -> String {
    format!("insert into geekofio.action_held (action_id, request_id) values ({action}, {request})")
}

pub fn allow(action: i64, sequence: i64) -> String {
    format!(
        "insert into geekofio.action_allowed (action_id, audit_sequence)
         values ({action}, {sequence})"
    )
}

pub fn end(action: i64, outcome: &str, sequence: i64, result: &str) -> String {
    format!(
        "insert into geekofio.action_end (action_id, outcome, audit_sequence, result)
         values ({action}, '{outcome}', {sequence}, {result})"
    )
}

/// Begins an action under a key that must be new.
pub async fn begun(pool: &PgPool, caller: Caller<'_>, text: &str) -> ActionId {
    match action::begin(pool, caller, &key(text), &DIGEST).await {
        Ok(Begun::New(id)) => id,
        other => panic!("{text}: {other:?}"),
    }
}
