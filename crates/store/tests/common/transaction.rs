#![allow(dead_code)]

use std::time::Duration;

use crate::common::any::agents;
use geekofio_audit::{Entry, Outcome};
use geekofio_store::ledger::{self, Account};
use geekofio_store::{StoreError, Transaction, audit, transaction};
use sqlx::PgPool;

use crate::agent::{org, text, tomorrow, uid};
use crate::books::{Books, micros};
use crate::common::audit::case::Case;
use crate::common::audit::request;

/// `org`, with a cap set and money at the top.
pub async fn funded(pool: PgPool) -> Books {
    let books = org(pool).await;
    ledger::set_cap(&books.steward, micros(100)).await.unwrap();
    ledger::fund(&books.steward, &text("boss"), micros(100), "", None)
        .await
        .unwrap();
    books
}

pub async fn propose(books: &Books, name: &str) {
    let expires = tomorrow() - Duration::from_secs(60);
    agents::propose_subordinate(&books.gateway, &uid("boss"), &uid(name), expires)
        .await
        .unwrap();
}

pub async fn begin(pool: &PgPool) -> Transaction {
    transaction(pool).await.unwrap()
}

pub async fn done_in(open: &mut Transaction) -> Result<Entry, StoreError> {
    let case = Case::new(&["a"]);
    audit::append_in(open, &request(&case), &Outcome::Done).await
}

pub async fn held(books: &Books, name: &str) -> i64 {
    let name = text(name);
    ledger::balance(&books.owner, Account::Agent(&name))
        .await
        .unwrap()
}

pub async fn active(books: &Books, name: &str) -> bool {
    agents::chain(&books.owner, &uid(name)).await.is_ok()
}
