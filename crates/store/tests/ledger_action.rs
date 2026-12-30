//! What the database holds a ledger row's action id to.

#[path = "common/action.rs"]
mod acts;
#[path = "common/ledger.rs"]
mod books;
mod common;

use acts::*;
use books::*;
use common::audit::append;
use common::session;
use geekofio_store::action::{ActionId, Caller};
use sqlx::PgPool;

const AGENT: Caller<'_> = Caller::Agent("root");
const ONCE: &str = "ledger_transaction_action_once";

fn under(kind: &str, from: &str, to: &str, action: ActionId) -> String {
    format!(
        "insert into geekofio.ledger_transaction
             (kind, from_account_id, to_account_id, amount_micros, memo, action_id)
         values ('{kind}', {}, {}, 1, '', {})",
        id(from),
        id(to),
        action.0
    )
}

#[sqlx::test(migrations = false)]
async fn the_database_holds_an_action_to_one_movement_out_of_an_account(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    let action = begun(gateway, AGENT, "k").await;
    ok(gateway, under("delegate", "root", "a", action)).await;

    for sql in [
        under("delegate", "root", "a", action),
        under("delegate", "root", "c", action),
        under("cost", "root", "cost", action),
    ] {
        refused(gateway, sql, UNIQUE_VIOLATION, Some(ONCE)).await;
    }
    ok(gateway, under("delegate", "a", "b", action)).await;

    // Another action pays from the first account again.
    let next = begun(gateway, AGENT, "l").await;
    ok(gateway, under("delegate", "root", "a", next)).await;
    assert_eq!(assert_balanced(&books.owner).await, 4);
}

#[sqlx::test(migrations = false)]
async fn the_stewards_funding_is_held_to_it_too(pool: PgPool) {
    let books = funded(pool).await;
    let action = begun(&books.steward, Caller::Steward, "k").await;
    let fund = under("fund", "funding", "root", action);

    ok(&books.steward, fund.clone()).await;
    refused(&books.steward, fund, UNIQUE_VIOLATION, Some(ONCE)).await;
}

#[sqlx::test(migrations = false)]
async fn a_row_cannot_name_an_action_that_does_not_exist(pool: PgPool) {
    let books = funded(pool).await;

    refused(
        &books.gateway,
        under("delegate", "root", "a", ActionId(99)),
        FOREIGN_KEY_VIOLATION,
        Some("ledger_transaction_of_an_action"),
    )
    .await;

    assert_eq!(assert_balanced(&books.owner).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_replica_session_cannot_name_one_either(pool: PgPool) {
    let books = funded(pool).await;
    let replica = "set session_replication_role = replica; set role geekofio_gateway";
    let replica = session(&books.owner, replica).await;
    let unknown = under("delegate", "root", "a", ActionId(99));
    let named = Some("ledger_transaction_of_an_action");

    refused(&replica, unknown.clone(), FOREIGN_KEY_VIOLATION, named).await;
    ok(&replica, insert("delegate", "root", "a", "1")).await;

    // The foreign key holds without the trigger.
    ok(
        &books.owner,
        "alter table geekofio.ledger_transaction disable trigger action_of_a_movement",
    )
    .await;
    refused(&books.gateway, unknown, FOREIGN_KEY_VIOLATION, named).await;
}

/// An allow locks the action's row until it commits, and the ledger's foreign key shares its key.
#[sqlx::test(migrations = false)]
async fn a_movement_does_not_wait_for_an_allow_in_flight(pool: PgPool) {
    let books = funded(pool).await;
    append(&books.gateway).await;
    let action = begun(&books.gateway, AGENT, "k").await;
    let mut holder = books.gateway.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(allow(action.0, 0)))
        .execute(&mut *holder)
        .await
        .unwrap();

    let hurried = "set role geekofio_gateway; set lock_timeout = '2s'";
    let other = session(&books.owner, hurried).await;
    ok(&other, under("delegate", "root", "a", action)).await;

    holder.commit().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn rows_with_no_action_repeat_freely(pool: PgPool) {
    let books = funded(pool).await;

    for _ in 0..2 {
        ok(&books.gateway, insert("delegate", "root", "a", "1")).await;
    }

    let unnamed: i64 = sqlx::query_scalar(
        "select count(*) from geekofio.ledger_transaction where action_id is null",
    )
    .fetch_one(&books.owner)
    .await
    .unwrap();
    assert_eq!((unnamed, held(&books.gateway, "a").await), (3, 2));
}
