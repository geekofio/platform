//! Two costs that each fit under the cap cannot both land.
//!
//! The costs come from different root agents, so no account lock orders them.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use books::*;
use common::code;
use geekofio_store::ledger::{self, LedgerError};
use sqlx::{AssertSqlSafe, PgPool};

const SERIALIZATION_FAILURE: &str = "40001";

/// `root` and `other` hold a million micros each.
async fn two_spenders(pool: PgPool) -> Books {
    let books = tree(pool).await;
    for agent in ["root", "other"] {
        ledger::fund(&books.steward, agent, micros(1_000_000), "", None)
            .await
            .unwrap();
    }
    books
}

#[sqlx::test(migrations = false)]
async fn a_second_cost_waits_for_the_first_and_is_judged_after_it(pool: PgPool) {
    let books = two_spenders(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;

    for (commits, total) in [(true, 60), (false, 120)] {
        cap(&books, spent(&books).await + 100).await;
        let mut first = spenders.begin().await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(insert("cost", "root", "cost", "60")))
            .execute(&mut *first)
            .await
            .unwrap();
        let second = ledger::record_cost(&spenders, "other", micros(60), "");
        let end = async {
            until_blocked(&books.owner).await;
            if commits {
                first.commit().await.unwrap();
            } else {
                first.rollback().await.unwrap();
            }
        };
        let (second, ()) = tokio::join!(second, end);

        if commits {
            assert!(
                matches!(second, Err(LedgerError::CapExceeded)),
                "{second:?}"
            );
        } else {
            second.unwrap();
        }
        assert_eq!(spent(&books).await, total);
    }
    assert_eq!(assert_balanced(&books.owner).await, 4);
}

#[sqlx::test(migrations = false)]
async fn exactly_one_of_two_racing_costs_commits(pool: PgPool) {
    let books = two_spenders(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        | 1;
    let mut state = seed;
    // Xorshift, from 1 to `most`.
    let mut upto = move |most: i64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % most as u64) as i64 + 1
    };

    let mut expected = 0;
    for round in 0..100 {
        let (mine, theirs) = (upto(100), upto(100));
        // Room for the larger alone, and never for both.
        let room = mine.max(theirs) + upto(mine.min(theirs)) - 1;
        cap(&books, expected + room).await;

        let first = ledger::record_cost(&spenders, "root", micros(mine), "");
        let second = ledger::record_cost(&spenders, "other", micros(theirs), "");
        let (first, second) = if upto(2) == 1 {
            tokio::join!(first, second)
        } else {
            let (second, first) = tokio::join!(second, first);
            (first, second)
        };

        let context = format!("seed {seed} round {round}: {first:?} {second:?}");
        match (&first, &second) {
            (Ok(()), Err(LedgerError::CapExceeded)) => expected += mine,
            (Err(LedgerError::CapExceeded), Ok(())) => expected += theirs,
            _ => panic!("{context}"),
        }
        assert_eq!(spent(&books).await, expected, "{context}");
    }
    assert_eq!(held(&books.owner, "cost").await, expected);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_crowd_takes_only_what_the_cap_leaves(pool: PgPool) {
    let books = two_spenders(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 4).await;
    cap(&books, 100).await;
    let spend = |agent| ledger::record_cost(&spenders, agent, micros(30), "");

    let results = tokio::join!(
        spend("root"),
        spend("other"),
        spend("root"),
        spend("other"),
        spend("root"),
        spend("other")
    );
    let results = [
        results.0, results.1, results.2, results.3, results.4, results.5,
    ];

    let won = results.iter().filter(|r| r.is_ok()).count();
    let capped = results
        .iter()
        .filter(|r| matches!(r, Err(LedgerError::CapExceeded)))
        .count();
    assert_eq!((won, capped), (3, 3), "{results:?}");
    assert_eq!(spent(&books).await, 90);
}

/// A transaction holding an older snapshot cannot use the cap or the total it saw there.
#[sqlx::test(migrations = false)]
async fn an_old_snapshot_fails_to_serialize(pool: PgPool) {
    let books = two_spenders(pool).await;
    let spenders = pool_of(&books.owner, AS_GATEWAY, 2).await;

    for level in ["repeatable read", "serializable"] {
        for lowered in [true, false] {
            cap(&books, spent(&books).await + 100).await;
            let mut stale = spenders
                .begin_with(AssertSqlSafe(format!("begin isolation level {level}")))
                .await
                .unwrap();
            sqlx::raw_sql("select * from geekofio.spending_total")
                .execute(&mut *stale)
                .await
                .unwrap();
            if lowered {
                cap(&books, 0).await;
            } else {
                ledger::record_cost(&spenders, "other", micros(60), "")
                    .await
                    .unwrap();
            }
            let before = spent(&books).await;

            let error = sqlx::raw_sql(AssertSqlSafe(insert("cost", "root", "cost", "60")))
                .execute(&mut *stale)
                .await
                .unwrap_err();

            let context = format!("{level}, lowered {lowered}: {error}");
            assert_eq!(
                code(&error).as_deref(),
                Some(SERIALIZATION_FAILURE),
                "{context}"
            );
            stale.rollback().await.unwrap();
            assert_eq!(spent(&books).await, before, "{context}");
        }
    }
}

/// The highest id is the last cap to commit, so the history's latest row is the cap in force.
#[sqlx::test(migrations = false)]
async fn a_second_cap_waits_for_the_first_before_it_takes_an_id(pool: PgPool) {
    let books = two_spenders(pool).await;
    let stewards = pool_of(&books.owner, AS_STEWARD, 2).await;

    let mut first = stewards.begin().await.unwrap();
    sqlx::raw_sql("insert into geekofio.spending_cap (micros) values (10)")
        .execute(&mut *first)
        .await
        .unwrap();
    let second = ledger::set_cap(&stewards, micros(20));
    let end = async {
        until_blocked(&books.owner).await;
        // A second that had drawn an id would have moved the sequence past the first's.
        let drawn: i64 = sqlx::query_scalar("select last_value from geekofio.spending_cap_id_seq")
            .fetch_one(&books.owner)
            .await
            .unwrap();
        // The cap `tree` set and the first's, and none for the second.
        assert_eq!(drawn, 2);
        first.commit().await.unwrap();
    };
    let (second, ()) = tokio::join!(second, end);
    second.unwrap();

    let latest: i64 =
        sqlx::query_scalar("select micros from geekofio.spending_cap order by id desc limit 1")
            .fetch_one(&books.gateway)
            .await
            .unwrap();
    let in_force = ledger::spending(&books.gateway).await.unwrap().cap_micros;
    assert_eq!((latest, in_force), (20, 20));
}

#[sqlx::test(migrations = false)]
async fn a_cost_and_a_cap_give_up_on_a_lock_that_is_held(pool: PgPool) {
    let books = two_spenders(pool).await;
    cap(&books, 100).await;
    // One connection each, so a setting that outlived its transaction would show.
    let spender = pool_of(&books.owner, AS_GATEWAY, 1).await;
    let steward = pool_of(&books.owner, AS_STEWARD, 1).await;

    let mut holder = books.gateway.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(insert("cost", "root", "cost", "1")))
        .execute(&mut *holder)
        .await
        .unwrap();
    let waits = async {
        tokio::join!(
            ledger::record_cost(&spender, "other", micros(1), ""),
            ledger::set_cap(&steward, micros(1)),
        )
    };
    let (cost, lowered) = tokio::time::timeout(Duration::from_secs(20), waits)
        .await
        .expect("both waits end");
    assert!(matches!(cost, Err(LedgerError::Busy)), "{cost:?}");
    assert!(matches!(lowered, Err(LedgerError::Busy)), "{lowered:?}");
    holder.commit().await.unwrap();

    let spending = ledger::spending(&books.gateway).await.unwrap();
    assert_eq!((spending.cap_micros, spending.spent_micros), (100, 1));
    ledger::record_cost(&spender, "other", micros(1), "")
        .await
        .unwrap();
    ledger::set_cap(&steward, micros(1)).await.unwrap();
    // A rollback undoes a plain `set` too, so only a commit shows whether the setting stayed.
    for pool in [&spender, &steward] {
        let left: String = sqlx::query_scalar("show lock_timeout")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(left, "0");
    }
}
