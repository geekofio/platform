//! No agent's budget goes below zero, one transaction at a time or many at once.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::{code, session};
use geekofio_store::ledger::{self, LedgerError};
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn one_millionth_over_is_refused_on_every_way_out(pool: PgPool) {
    let books = funded(pool).await;
    ok(&books.gateway, insert("delegate", "root", "a", "40")).await;

    for (kind, from, to, holds) in [
        ("delegate", "root", "c", 60),
        ("cost", "root", "cost", 60),
        ("simulated_pay", "root", "simulated_pay", 60),
        ("return", "a", "root", 40),
    ] {
        for amount in [holds + 1, i64::MAX] {
            refused(
                &books.gateway,
                insert(kind, from, to, &amount.to_string()),
                CHECK_VIOLATION,
                Some(OVERDRAW),
            )
            .await;
        }
        let mut transaction = books.gateway.begin().await.unwrap();
        let all = insert(kind, from, to, &holds.to_string());
        sqlx::raw_sql(sqlx::AssertSqlSafe(all))
            .execute(&mut *transaction)
            .await
            .unwrap();
        transaction.rollback().await.unwrap();
    }
    assert_eq!(assert_balanced(&books.owner).await, 2);
}

#[sqlx::test(migrations = false)]
async fn a_grandchild_is_bounded_by_what_its_parent_was_given(pool: PgPool) {
    let books = funded(pool).await;
    let pool = &books.gateway;

    assert_overdraws(ledger::delegate(pool, "root", "a", micros(101), "", None).await);
    ledger::delegate(pool, "root", "a", micros(60), "", None)
        .await
        .unwrap();
    assert_overdraws(ledger::delegate(pool, "a", "b", micros(61), "", None).await);
    ledger::delegate(pool, "a", "b", micros(40), "", None)
        .await
        .unwrap();

    assert_overdraws(ledger::record_cost(pool, "b", micros(41), "").await);
    assert_overdraws(ledger::record_simulated_pay(pool, "b", micros(41), "", None).await);
    assert_overdraws(ledger::give_back(pool, "b", "a", micros(41), "", None).await);
    assert_overdraws(ledger::delegate(pool, "a", "b", micros(21), "", None).await);
    assert_overdraws(ledger::record_cost(pool, "a", micros(21), "").await);
    ledger::record_cost(pool, "b", micros(40), "")
        .await
        .unwrap();
    ledger::record_cost(pool, "a", micros(20), "")
        .await
        .unwrap();

    assert_eq!(held(pool, "root").await, 40);
    assert_eq!(held(pool, "cost").await, 60);
    assert_balanced(&books.owner).await;
}

// Costs queue on the month's total before they reach an account, so these spend simulated pay.
#[sqlx::test(migrations = false)]
async fn a_second_spend_waits_for_the_first_and_then_overdraws(pool: PgPool) {
    let books = funded(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;

    let mut first = spenders.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(insert(
        "simulated_pay",
        "root",
        "simulated_pay",
        "60",
    )))
    .execute(&mut *first)
    .await
    .unwrap();
    let commit = async {
        until_blocked(&books.owner).await;
        first.commit().await.unwrap();
    };
    let second = ledger::record_simulated_pay(&spenders, "root", micros(60), "", None);
    let (second, ()) = tokio::join!(second, commit);

    assert_overdraws(second);
    assert_eq!(held(&books.owner, "root").await, 40);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_serializable_default_still_lets_one_of_two_spends_through(pool: PgPool) {
    let books = funded(pool).await;
    let strict = "set role geekofio_gateway; set default_transaction_isolation = serializable";
    let spenders = pool_of(&books.owner, strict, 2).await;

    let mut first = spenders
        .begin_with("begin isolation level read committed")
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(insert(
        "simulated_pay",
        "root",
        "simulated_pay",
        "60",
    )))
    .execute(&mut *first)
    .await
    .unwrap();
    let commit = async {
        until_blocked(&books.owner).await;
        first.commit().await.unwrap();
    };
    let second = ledger::record_simulated_pay(&spenders, "root", micros(60), "", None);
    let (second, ()) = tokio::join!(second, commit);

    // Not a failure to serialize, which would say nothing about the budget.
    assert_overdraws(second);
    assert_eq!(held(&books.owner, "root").await, 40);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_stricter_isolation_level_refuses_the_second_spend_too(pool: PgPool) {
    let books = funded(pool).await;

    for level in ["repeatable read", "serializable"] {
        let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;
        let begin = format!("begin isolation level {level}");
        let spend = insert("simulated_pay", "root", "simulated_pay", "30");
        let mut first = spenders
            .begin_with(sqlx::AssertSqlSafe(begin.clone()))
            .await
            .unwrap();
        let mut second = spenders
            .begin_with(sqlx::AssertSqlSafe(begin))
            .await
            .unwrap();
        for transaction in [&mut first, &mut second] {
            sqlx::raw_sql("select count(*) from geekofio.ledger_account")
                .execute(&mut **transaction)
                .await
                .unwrap();
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(spend.clone()))
            .execute(&mut *first)
            .await
            .unwrap();
        let commit = async {
            until_blocked(&books.owner).await;
            first.commit().await.unwrap();
        };
        let blocked = sqlx::raw_sql(sqlx::AssertSqlSafe(spend)).execute(&mut *second);
        let (refusal, ()) = tokio::join!(blocked, commit);

        // serialization_failure
        assert_eq!(
            code(&refusal.unwrap_err()).as_deref(),
            Some("40001"),
            "{level}"
        );
    }
    assert_eq!(held(&books.owner, "root").await, 40);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn exactly_one_of_two_racing_spends_commits(pool: PgPool) {
    let books = tree(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;

    for round in 0..200 {
        ledger::fund(&books.steward, "root", micros(100), "", None)
            .await
            .unwrap();

        let (first, second) = tokio::join!(
            ledger::record_cost(&spenders, "root", micros(60), ""),
            async {
                ledger::delegate(&spenders, "root", "a", micros(60), "", None)
                    .await
                    .map(drop)
            },
        );

        let (won, lost) = if first.is_ok() {
            (first, second)
        } else {
            (second, first)
        };
        assert!(won.is_ok(), "round {round}: {won:?}");
        assert_overdraws(lost);
        assert_eq!(held(&books.owner, "root").await, 40, "round {round}");
        ledger::record_cost(&spenders, "root", micros(40), "")
            .await
            .unwrap();
    }
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_crowd_of_spends_takes_only_what_is_there(pool: PgPool) {
    let books = funded(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 8).await;
    let spend = || ledger::record_simulated_pay(&spenders, "root", micros(30), "", None);

    let results = tokio::join!(
        spend(),
        spend(),
        spend(),
        spend(),
        spend(),
        spend(),
        spend(),
        spend()
    );
    let results = [
        results.0, results.1, results.2, results.3, results.4, results.5, results.6, results.7,
    ];

    let won = results.iter().filter(|r| r.is_ok()).count();
    let lost = results
        .iter()
        .filter(|r| matches!(r, Err(LedgerError::WouldOverdraw)))
        .count();
    assert_eq!((won, lost), (3, 5), "{results:?}");
    assert_eq!(held(&books.owner, "root").await, 10);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_return_locks_the_older_account_first(pool: PgPool) {
    let books = funded(pool).await;
    ok(&books.gateway, insert("delegate", "root", "a", "40")).await;
    // Rewrites `root` after `a`, so heap order and id order differ.
    ok(&books.gateway, insert("cost", "root", "cost", "1")).await;
    let after: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select (select ctid from geekofio.ledger_account where id = {})
              > (select ctid from geekofio.ledger_account where id = {})",
        id("root"),
        id("a")
    )))
    .fetch_one(&books.owner)
    .await
    .unwrap();
    assert!(after);
    // A sequential scan reads in heap order, where an index would read in id order.
    let scanning = session(
        &books.owner,
        "set role geekofio_gateway; set enable_indexscan = off; set enable_bitmapscan = off",
    )
    .await;
    let lock = |name: &str, wait: &str| {
        sqlx::AssertSqlSafe(format!(
            "select 1 from geekofio.ledger_account where id = {} for no key update {wait}",
            id(name)
        ))
    };

    let mut holder = books.owner.begin().await.unwrap();
    sqlx::raw_sql(lock("root", ""))
        .execute(&mut *holder)
        .await
        .unwrap();
    let probe = async {
        until_blocked(&books.owner).await;
        // A return that took the child first would hold it here, and the two could deadlock.
        sqlx::raw_sql(lock("a", "nowait"))
            .execute(&mut *holder)
            .await
            .unwrap();
        holder.commit().await.unwrap();
    };
    let back = ledger::give_back(&scanning, "a", "root", micros(1), "", None);
    let (back, ()) = tokio::join!(back, probe);

    back.unwrap();
}
