//! Two writers at once, where only one of them fits.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod held_for;

use books::*;
use geekofio_store::ledger;
use geekofio_store::reservation::{ReservationError, ReservationId};
use held_for::*;
use sqlx::{AssertSqlSafe, PgPool};

fn raw_reservation(agent: &str) -> String {
    format!(
        "insert into geekofio.model_reservation (account_id, token, amount_micros)
         values ({}, pg_catalog.decode('000102030405060708090a0b0c0d0e0f', 'hex'), 60)",
        id(agent)
    )
}

/// The second waits for the first and is judged on what it left.
async fn after(books: &Books, first: String) -> Result<ReservationId, ReservationError> {
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let mut held = callers.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(first))
        .execute(&mut *held)
        .await
        .unwrap();
    let second = reserve(&callers, "root", 60);
    let end = async {
        until_blocked(&books.owner).await;
        held.commit().await.unwrap();
    };
    tokio::join!(second, end).0
}

#[sqlx::test(migrations = false)]
async fn two_reservations_that_each_fit_do_not_both_land(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;

    let second = after(&books, raw_reservation("other")).await;

    assert_over_cap(second);
    assert_eq!(spent(&books).await, 60);
}

#[sqlx::test(migrations = false)]
async fn a_reservation_waits_for_money_that_is_leaving_the_account(pool: PgPool) {
    let books = two(tree(pool).await, 100, 1000).await;

    let second = after(&books, insert("delegate", "root", "a", "60")).await;

    assert_over_balance(second);
    assert_eq!(held(&books.gateway, "root").await, 40);
}

#[sqlx::test(migrations = false)]
async fn money_leaving_waits_for_a_reservation(pool: PgPool) {
    let books = two(tree(pool).await, 100, 1000).await;
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let mut first = callers.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(raw_reservation("root")))
        .execute(&mut *first)
        .await
        .unwrap();
    let second = ledger::delegate(&callers, "root", "a", micros(60), "", None);
    let end = async {
        until_blocked(&books.owner).await;
        first.commit().await.unwrap();
    };

    assert_overdraws(tokio::join!(second, end).0);
}
