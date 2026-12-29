#![allow(dead_code)]

use geekofio_store::action::{self, ActionId, Begun, Caller, Key};
use sqlx::PgPool;

pub const DIGEST: [u8; 32] = [1; 32];
pub const OTHER: [u8; 32] = [2; 32];

pub fn key(text: &str) -> Key {
    Key::new(text).unwrap()
}

/// Begins an action under a key that must be new.
pub async fn begun(pool: &PgPool, caller: Caller<'_>, text: &str) -> ActionId {
    match action::begin(pool, caller, &key(text), &DIGEST).await {
        Ok(Begun::New(id)) => id,
        other => panic!("{text}: {other:?}"),
    }
}
