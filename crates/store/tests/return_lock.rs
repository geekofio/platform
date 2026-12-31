//! A return holds the subordinate's account and its parent's, in the order every movement
//! takes them.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::Duration;

use books::*;
use common::session;
use geekofio_store::ledger::{self, Account, LedgerError};
use geekofio_store::transaction;
use sqlx::{PgConnection, PgPool};

// A plan that reads the table from its start, so that only the ordering decides which of the
// two accounts is locked first.
const IN_TABLE_ORDER: &str = "set role geekofio_gateway;
    set enable_indexscan = off;
    set enable_bitmapscan = off";

async fn lock(holder: &mut PgConnection, agent: &str, wait: &str) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "select id from geekofio.ledger_account where agent_uid = '{agent}'
            for no key update {wait}"
    )))
    .fetch_one(holder)
    .await?;
    Ok(())
}

async fn until_one_waits(pool: &PgPool) {
    for _ in 0..1000 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity
              where datname = current_database() and wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the return did not wait");
}

#[sqlx::test(migrations = false)]
async fn a_return_is_told_what_the_child_has_free(pool: PgPool) {
    let books = tree(pool).await;
    ledger::fund(&books.steward, "root", micros(1_000), "", None)
        .await
        .unwrap();
    for (child, held) in [("a", 250), ("c", 90)] {
        ledger::delegate(&books.gateway, "root", child, micros(held), "", None)
            .await
            .unwrap();

        let mut open = transaction(&books.gateway).await.unwrap();
        let free = ledger::hold_return_in(&mut open, child).await.unwrap();
        assert_eq!(free, held, "{child}");
        ledger::give_back_in(&mut open, child, "root", micros(free), "", None)
            .await
            .unwrap();
        open.commit().await.unwrap();

        for (agent, left) in [("root", 1_000), (child, 0)] {
            let balance = ledger::balance(&books.gateway, Account::Agent(agent)).await;
            assert_eq!(balance.unwrap(), left, "{agent}");
        }
    }

    let mut open = transaction(&books.gateway).await.unwrap();
    let unknown = ledger::hold_return_in(&mut open, "nobody").await;
    assert!(
        matches!(unknown, Err(LedgerError::UnknownAccount)),
        "{unknown:?}"
    );
}

/// A delegation holds the parent's account and then asks for the child's. A return that held
/// the child's while it waited for the parent's would deadlock with it, and one that locked
/// the child's alone would not wait here at all.
#[sqlx::test(migrations = false)]
async fn a_return_waits_for_the_parent_before_it_holds_the_child(pool: PgPool) {
    let books = tree(pool).await;
    // Rewritten, the parent's row now lies after the child's.
    ok(
        &books.owner,
        "update geekofio.ledger_account set balance_micros = balance_micros
          where agent_uid = 'root'",
    )
    .await;
    let gateway = session(&books.owner, IN_TABLE_ORDER).await;
    let mut delegation = books.owner.begin().await.unwrap();
    lock(&mut delegation, "root", "").await.unwrap();

    let ((), free) = tokio::join!(
        async {
            until_one_waits(&books.owner).await;
            lock(&mut delegation, "a", "nowait").await.unwrap();
            delegation.commit().await.unwrap();
        },
        async {
            let mut open = transaction(&gateway).await.unwrap();
            let free = ledger::hold_return_in(&mut open, "a").await;
            open.commit().await.unwrap();
            free
        }
    );

    assert_eq!(free.unwrap(), 0);
}
