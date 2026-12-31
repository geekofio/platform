//! `boss` over `lead` over `worker` over `leaf`, and `boss` over `peer`, with money in each,
//! beside `other` over `stranger`.

#![allow(dead_code)]

use geekofio_store::ledger;
use sqlx::PgPool;

use crate::agent::{join, org, text, uid};
use crate::books::{Books, assert_balanced, held, micros};

pub async fn deep(pool: PgPool) -> Books {
    let books = org(pool).await;
    join(&books.gateway, "worker", "leaf").await;
    ledger::set_cap(&books.steward, micros(i64::MAX))
        .await
        .unwrap();
    for (root, amount) in [("boss", 10_000), ("other", 500)] {
        ledger::fund(&books.steward, &text(root), micros(amount), "", None)
            .await
            .unwrap();
    }
    for (parent, child, amount) in [
        ("boss", "lead", 6_000),
        ("lead", "worker", 3_000),
        ("worker", "leaf", 1_000),
        ("boss", "peer", 1_000),
        ("other", "stranger", 200),
    ] {
        let (from, to) = (uid(parent).to_string(), uid(child).to_string());
        ledger::delegate(&books.gateway, &from, &to, micros(amount), "", None)
            .await
            .unwrap();
    }
    books
}

/// What each named agent has free.
pub async fn free<const N: usize>(books: &Books, names: [&str; N]) -> [i64; N] {
    let mut free = [0; N];
    for (place, name) in free.iter_mut().zip(names) {
        *place = held(&books.gateway, &text(name)).await;
    }
    assert_balanced(&books.owner).await;
    free
}

/// Each retired agent with the reason, in the order of registration.
pub async fn retired(books: &Books) -> Vec<(String, String)> {
    sqlx::query_as(
        r#"select pg_catalog.split_part(a.uid, '"', 2), r.reason
             from geekofio.agent_retirement r join geekofio.agent a on a.id = r.agent_id
            order by a.id"#,
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

pub fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(name, reason)| ((*name).to_owned(), (*reason).to_owned()))
        .collect()
}
