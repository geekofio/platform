//! A call settled by someone else still ends up in the ledger at what it was billed.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod held_for;

use books::*;
use common::session;
use geekofio_store::reservation::{self, Added, ReservationError, ReservationId, Settled};
use held_for::*;
use sqlx::{AssertSqlSafe, PgPool};

async fn record(pool: &PgPool, id: ReservationId, amount: i64) -> Added {
    let (_, added) = reservation::record(pool, id, &charge(amount))
        .await
        .unwrap();
    added
}

/// What each cost in the ledger is, and the bill it is the excess of.
async fn costs(books: &Books) -> Vec<(i64, String, Option<i64>)> {
    sqlx::query_as(
        "select amount_micros, memo, excess_billed_micros from geekofio.ledger_transaction
          where kind = 'cost' order by id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

fn settlement(id: ReservationId, amount: i64) -> String {
    format!(
        "insert into geekofio.model_settlement (reservation_id, amount_micros)
         values ({}, {amount})",
        id.0
    )
}

fn excess(id: i64, billed: &str) -> String {
    format!(
        "insert into geekofio.model_excess (reservation_id, billed_micros)
         values ({id}, {billed})"
    )
}

/// `root` holds 100 under a cap of 100, and has 60 reserved.
async fn reserved(pool: PgPool) -> (Books, ReservationId) {
    let books = two(tree(pool).await, 100, 100).await;
    let id = reserve(&books.gateway, "root", 60).await.unwrap();
    (books, id)
}

#[sqlx::test(migrations = false)]
async fn a_record_of_an_open_reservation_settles_it(pool: PgPool) {
    let (books, id) = reserved(pool).await;

    assert_eq!(record(&books.gateway, id, 25).await, Added::Settlement);
    assert_eq!(record(&books.gateway, id, 25).await, Added::Nothing);

    assert_eq!(costs(&books).await, [(25, "model call".to_owned(), None)]);
    assert_eq!(spent(&books).await, 25);
    let unused = reserve(&books.gateway, "root", 5).await.unwrap();
    assert_eq!(record(&books.gateway, unused, 0).await, Added::Nothing);
}

/// The stored month is moved on only by a write that adds cost.
#[sqlx::test(migrations = false)]
async fn last_months_total_is_not_found_over_the_cap(pool: PgPool) {
    let (books, id) = reserved(pool).await;
    settle(&books.gateway, id, 90).await.unwrap();
    ok(
        &books.owner,
        "update geekofio.spending_total set month = month - interval '1 month'",
    )
    .await;
    let first = reserve(&books.gateway, "other", 20).await.unwrap();
    reserve(&books.gateway, "other", 20).await.unwrap();

    let (settled, added) = reservation::record(&books.gateway, first, &charge(0))
        .await
        .unwrap();

    assert_eq!((settled, added), (Settled::default(), Added::Nothing));
}

#[sqlx::test(migrations = false)]
async fn what_an_earlier_settlement_left_out_is_recorded_once(pool: PgPool) {
    for by_hand in [0, 10] {
        let (books, id) = reserved(pool.clone()).await;
        settle(&books.gateway, id, by_hand).await.unwrap();

        assert_eq!(record(&books.gateway, id, 40).await, Added::Excess);
        assert_eq!(record(&books.gateway, id, 40).await, Added::Nothing);
        // Nor does a smaller bill take anything back.
        record(&books.gateway, id, 30).await;

        assert_eq!(spent(&books).await, 40);
        assert_eq!(held(&books.gateway, "root").await, 60);
        let owed = (40 - by_hand, "model call excess".to_owned(), Some(40));
        assert_eq!(costs(&books).await.last(), Some(&owed));
        // The excess counts against the cap like any other cost.
        assert_over_cap(reserve(&books.gateway, "other", 61).await);
        reserve(&books.gateway, "other", 60).await.unwrap();
        // A larger bill is owed the difference only.
        record(&books.gateway, id, 45).await;
        assert_eq!(spent(&books).await, 105);
        assert_balanced(&books.owner).await;
        ok(
            &books.owner,
            "drop schema geekofio, geekofio_migrations cascade",
        )
        .await;
    }
}

#[sqlx::test(migrations = false)]
async fn a_larger_settlement_leaves_nothing_owed(pool: PgPool) {
    let (books, id) = reserved(pool).await;
    settle(&books.gateway, id, 60).await.unwrap();

    assert_eq!(record(&books.gateway, id, 40).await, Added::Nothing);
    assert_eq!(record(&books.gateway, id, 60).await, Added::Nothing);

    assert_eq!(costs(&books).await, [(60, "model call".to_owned(), None)]);
}

/// An excess is money spent: neither the cap nor the balance refuses it.
#[sqlx::test(migrations = false)]
async fn an_excess_above_everything_is_recorded_in_full(pool: PgPool) {
    let (books, id) = reserved(pool).await;
    settle(&books.gateway, id, 0).await.unwrap();

    let (settled, added) = reservation::record(&books.gateway, id, &charge(150))
        .await
        .unwrap();

    assert_eq!(added, Added::Excess);
    assert!(settled.over_reservation && settled.over_cap && settled.over_balance);
    assert_eq!(spent(&books).await, 150);
    assert_eq!(held(&books.gateway, "root").await, -50);
    let kept: (i64, i64, Option<String>, i64) = sqlx::query_as(
        "select billed_micros, amount_micros, model, output_tokens from geekofio.model_excess",
    )
    .fetch_one(&books.steward)
    .await
    .unwrap();
    assert_eq!(kept, (150, 150, Some("claude-haiku-5-5".to_owned()), 2));
}

#[sqlx::test(migrations = false)]
async fn a_record_of_nothing_that_was_reserved_is_refused(pool: PgPool) {
    let (books, _) = reserved(pool).await;

    let unknown = reservation::record(&books.gateway, ReservationId(999), &charge(1)).await;

    assert!(
        matches!(unknown, Err(ReservationError::Unknown)),
        "{unknown:?}"
    );
}

/// Two writers that know different things about one call, at once.
#[sqlx::test(migrations = false)]
async fn two_settlers_of_one_reservation_charge_the_larger_once(pool: PgPool) {
    for (first, second) in [(0, 40), (40, 40), (40, 10)] {
        let (books, id) = reserved(pool.clone()).await;
        let writers = pool_of(&books.owner, AS_GATEWAY, 2).await;
        let mut held_open = writers.begin().await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(settlement(id, first)))
            .execute(&mut *held_open)
            .await
            .unwrap();
        let waiting = record(&writers, id, second);
        let end = async {
            until_blocked(&books.owner).await;
            held_open.commit().await.unwrap();
        };
        tokio::join!(waiting, end);

        assert_eq!(spent(&books).await, first.max(second));
        ok(
            &books.owner,
            "drop schema geekofio, geekofio_migrations cascade",
        )
        .await;
    }
}

/// An excess that waits for another is worked out after it.
#[sqlx::test(migrations = false)]
async fn two_excesses_of_one_reservation_do_not_add_up(pool: PgPool) {
    let (books, id) = reserved(pool).await;
    settle(&books.gateway, id, 0).await.unwrap();
    let writers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let mut first = writers.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(excess(id.0, "40")))
        .execute(&mut *first)
        .await
        .unwrap();
    // A bare excess takes the lock itself, where a record has it from its settlement.
    let second = execute(&writers, excess(id.0, "45"));
    let end = async {
        until_blocked(&books.owner).await;
        first.commit().await.unwrap();
    };
    let (second, ()) = tokio::join!(second, end);
    second.unwrap();

    assert_eq!(spent(&books).await, 45);
}

#[sqlx::test(migrations = false)]
async fn only_what_is_owed_can_be_charged_as_excess(pool: PgPool) {
    let (books, id) = reserved(pool).await;
    let gateway = &books.gateway;
    let open = reserve(gateway, "root", 10).await.unwrap();
    settle(gateway, id, 10).await.unwrap();
    let replica = session(&books.owner, "set session_replication_role = replica").await;

    for role in [gateway, &replica] {
        let early = excess(open.0, "5");
        let constraint = Some("model_excess_of_a_settlement");
        refused(role, early, FOREIGN_KEY_VIOLATION, constraint).await;
    }
    refused(gateway, excess(id.0, "null"), NOT_NULL_VIOLATION, None).await;
    ok(gateway, excess(id.0, "10")).await;
    ok(gateway, excess(id.0, "-1")).await;
    let named = "insert into geekofio.model_excess (reservation_id, billed_micros, model)
                 values (1, 11, repeat('m', 101))";
    refused(
        gateway,
        named,
        CHECK_VIOLATION,
        Some("model_excess_model_short"),
    )
    .await;
    assert_eq!(spent(&books).await, 20);
    ok(&replica, excess(id.0, "15")).await;
    assert_eq!(spent(&books).await, 25);

    for sql in [
        "insert into geekofio.model_excess (reservation_id, billed_micros, amount_micros)
         values (1, 99, 1)",
        "update geekofio.model_excess set amount_micros = 1",
        "delete from geekofio.model_excess",
        "truncate geekofio.model_excess",
    ] {
        denied(gateway, sql).await;
    }
    for sql in [
        "update geekofio.model_excess set amount_micros = 1",
        "delete from geekofio.model_excess",
        "truncate geekofio.model_excess",
    ] {
        refused(&replica, sql, "23001", None).await;
    }
    denied(&books.steward, excess(id.0, "99")).await;
    ok(&books.steward, "select * from geekofio.model_excess").await;
}

/// The ledger takes an excess only as the excess row asks for it.
#[sqlx::test(migrations = false)]
async fn a_cost_is_an_excess_only_for_the_row_that_asks_for_it(pool: PgPool) {
    let (books, id) = reserved(pool).await;
    let gateway = &books.gateway;
    settle(gateway, id, 10).await.unwrap();
    record(gateway, id, 30).await;
    let cost = |from: &str, amount: &str, billed: &str| {
        insert("cost", from, "cost", amount)
            .replace("memo)", "memo, reservation_id, excess_billed_micros)")
            .replace("'raw')", &format!("'raw', {}, {billed})", id.0))
    };
    let asks = Some("ledger_transaction_settles");

    for forged in [
        cost("root", "20", "31"),
        cost("root", "21", "30"),
        cost("other", "20", "30"),
        cost("root", "20", "null"),
        cost("root", "10", "30"),
    ] {
        refused(gateway, forged, CHECK_VIOLATION, asks).await;
    }
    for (again, once) in [
        (cost("root", "20", "30"), "ledger_transaction_excess_once"),
        (
            cost("root", "10", "null"),
            "ledger_transaction_settles_once",
        ),
    ] {
        refused(gateway, again, UNIQUE_VIOLATION, Some(once)).await;
    }
    let unnamed = insert("cost", "root", "cost", "1")
        .replace("memo)", "memo, excess_billed_micros)")
        .replace("'raw')", "'raw', 30)");
    refused(
        gateway,
        unnamed,
        CHECK_VIOLATION,
        Some("ledger_transaction_excess_of_a_reservation"),
    )
    .await;
}

#[sqlx::test(migrations = false)]
async fn an_excess_that_cannot_be_charged_is_not_kept(pool: PgPool) {
    let (books, id) = reserved(pool).await;
    settle(&books.gateway, id, 0).await.unwrap();
    ok(
        &books.owner,
        "alter table geekofio.ledger_account disable trigger agent_ledger_account_is_final;
         alter table geekofio.ledger_account drop constraint ledger_account_kind;
         update geekofio.ledger_account set kind = 'gone' where kind = 'cost'",
    )
    .await;

    refused(
        &books.gateway,
        excess(id.0, "5"),
        CHECK_VIOLATION,
        Some("model_excess_charged"),
    )
    .await;
}
