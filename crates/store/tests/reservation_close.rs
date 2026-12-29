//! The steward closes a dead reservation at nothing, on the record, and no later charge is lost.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod held_for;

use std::time::Duration;

use books::*;
use common::{backdate, code, session};
use geekofio_store::reservation::{self, Added, CloseError, MIN_CLOSE_AGE, ReservationId};
use held_for::*;
use sqlx::{AssertSqlSafe, PgPool};

const MINUTE: Duration = Duration::from_secs(60);

/// Every close on record: the reservation, who, and why, with whether it is stamped now.
async fn closes(books: &Books) -> Vec<(i64, String, String, bool)> {
    sqlx::query_as(
        "select reservation_id, closed_by, reason,
                closed_at between now() - interval '1 minute' and now() + interval '1 minute'
           from geekofio.model_close order by reservation_id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

async fn settlements(books: &Books) -> Vec<(i64, i64)> {
    sqlx::query_as(
        "select reservation_id, amount_micros from geekofio.model_settlement
          order by reservation_id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

async fn dead(books: &Books, amount: i64) -> ReservationId {
    let id = reserve(&books.gateway, "root", amount).await.unwrap();
    backdate(&books.owner, id.0, MIN_CLOSE_AGE + MINUTE).await;
    id
}

#[sqlx::test(migrations = false)]
async fn a_close_frees_the_room_and_says_who_and_why(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 100).await;
    let id = dead(&books, 60).await;
    assert_over_cap(reserve(&books.gateway, "other", 41).await);

    // A session of another login than the one that owns the trigger functions.
    let steward = session(&books.owner, "set session authorization geekofio_steward").await;
    reservation::close(&steward, id, "the gateway died")
        .await
        .unwrap();

    reserve(&books.gateway, "other", 100).await.unwrap();
    assert_eq!(held(&books.gateway, "root").await, 1000);
    assert_eq!(settlements(&books).await, [(id.0, 0)]);
    let (who, why) = ("geekofio_steward".to_owned(), "the gateway died".to_owned());
    assert_eq!(closes(&books).await, [(id.0, who, why, true)]);
    let costs: i64 =
        sqlx::query_scalar("select count(*) from geekofio.ledger_transaction where kind = 'cost'")
            .fetch_one(&books.owner)
            .await
            .unwrap();
    assert_eq!(costs, 0);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_charge_that_arrives_after_a_close_is_recorded_as_excess(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 100).await;
    let id = dead(&books, 60).await;
    reservation::close(&books.steward, id, "presumed dead")
        .await
        .unwrap();

    let (_, added) = reservation::record(&books.gateway, id, &charge(45))
        .await
        .unwrap();
    let (_, again) = reservation::record(&books.gateway, id, &charge(45))
        .await
        .unwrap();

    assert_eq!((added, again), (Added::Excess, Added::Nothing));
    assert_eq!(spent(&books).await, 45);
    assert_eq!(held(&books.gateway, "root").await, 955);
    assert_eq!(settlements(&books).await, [(id.0, 0)]);
    let excess: Vec<(i64, i64)> =
        sqlx::query_as("select billed_micros, amount_micros from geekofio.model_excess")
            .fetch_all(&books.owner)
            .await
            .unwrap();
    assert_eq!(excess, [(45, 45)]);
    assert_over_cap(reserve(&books.gateway, "other", 56).await);
    reserve(&books.gateway, "other", 55).await.unwrap();
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_reservation_younger_than_the_minimum_stays_open(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 100).await;
    let id = reserve(&books.gateway, "root", 60).await.unwrap();

    for age in [Duration::ZERO, MIN_CLOSE_AGE - MINUTE] {
        backdate(&books.owner, id.0, age).await;
        let refused = reservation::close(&books.steward, id, "too soon").await;
        assert!(matches!(refused, Err(CloseError::TooYoung)), "{refused:?}");
    }
    assert_eq!(closes(&books).await, []);
    assert_eq!(settlements(&books).await, []);
    assert_over_cap(reserve(&books.gateway, "other", 41).await);

    backdate(&books.owner, id.0, MIN_CLOSE_AGE + MINUTE).await;
    reservation::close(&books.steward, id, "old enough")
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn only_an_open_reservation_is_closed(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 1000).await;
    let closed = dead(&books, 10).await;
    let settled = dead(&books, 10).await;
    settle(&books.gateway, settled, 3).await.unwrap();
    reservation::close(&books.steward, closed, "once")
        .await
        .unwrap();

    for id in [closed, settled] {
        let refused = reservation::close(&books.steward, id, "again").await;
        assert!(
            matches!(refused, Err(CloseError::AlreadySettled)),
            "{refused:?}"
        );
    }
    let unknown = ReservationId(settled.0 + 100);
    let refused = reservation::close(&books.steward, unknown, "nothing there").await;
    assert!(matches!(refused, Err(CloseError::Missing)), "{refused:?}");
    assert_eq!(closes(&books).await.len(), 1);
    assert_eq!(settlements(&books).await, [(closed.0, 0), (settled.0, 3)]);
}

#[sqlx::test(migrations = false)]
async fn a_close_needs_a_reason_of_one_printable_line(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 1000).await;
    let id = dead(&books, 10).await;
    let long = "a".repeat(1001);

    for (reason, expected) in [
        ("  ", "a close needs a reason"),
        (
            long.as_str(),
            "a reason cannot be longer than 1000 characters",
        ),
        (
            "two\nlines",
            "a reason must be one line with no control or invisible characters",
        ),
        (
            "nul\0",
            "a reason must be one line with no control or invisible characters",
        ),
    ] {
        let refused = reservation::close(&books.steward, id, reason).await;
        assert_eq!(refused.unwrap_err().to_string(), expected, "{reason:?}");
    }
    assert_eq!(closes(&books).await, []);
    reservation::close(&books.steward, id, &long[1..])
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_close_kept_waiting_is_not_written(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 1000).await;
    let id = dead(&books, 10).await;
    let mut holder = books.owner.begin().await.unwrap();
    sqlx::query("select only_row from geekofio.spending_total for update")
        .fetch_all(&mut *holder)
        .await
        .unwrap();

    let refused = reservation::close(&books.steward, id, "busy").await;

    assert!(matches!(refused, Err(CloseError::Busy)), "{refused:?}");
    holder.rollback().await.unwrap();
    assert_eq!(closes(&books).await, []);
    reservation::close(&books.steward, id, "free")
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_close_beside_a_settlement_waits_and_is_refused(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 1000).await;
    let id = dead(&books, 10).await;
    let mut settling = books.gateway.begin().await.unwrap();
    sqlx::query(
        "insert into geekofio.model_settlement (reservation_id, amount_micros) values ($1, 3)",
    )
    .bind(id.0)
    .execute(&mut *settling)
    .await
    .unwrap();

    let steward = books.steward.clone();
    let closing = tokio::spawn(async move { reservation::close(&steward, id, "dead").await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!closing.is_finished());
    settling.commit().await.unwrap();

    let refused = closing.await.unwrap();
    assert!(
        matches!(refused, Err(CloseError::AlreadySettled)),
        "{refused:?}"
    );
    assert_eq!(closes(&books).await, []);
}

async fn refusal(pool: &PgPool, sql: String) -> String {
    let error = sqlx::query(AssertSqlSafe(sql.clone()))
        .execute(pool)
        .await
        .expect_err(&sql);
    code(&error).unwrap()
}

#[sqlx::test(migrations = false)]
async fn no_role_writes_a_close_but_the_steward_and_nobody_changes_one(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 1000).await;
    let id = dead(&books, 10).await.0;
    let auditor = session(&books.owner, "set role geekofio_auditor").await;
    let insert =
        format!("insert into geekofio.model_close (reservation_id, reason) values ({id}, 'x')");

    for role in [&books.gateway, &auditor] {
        assert_eq!(refusal(role, insert.clone()).await, PERMISSION_DENIED);
    }
    for sql in [
        format!(
            "insert into geekofio.model_close (reservation_id, reason, closed_by)
             values ({id}, 'x', 'someone else')"
        ),
        format!(
            "insert into geekofio.model_close (reservation_id, reason, closed_at)
             values ({id}, 'x', now())"
        ),
        format!(
            "insert into geekofio.model_settlement (reservation_id, amount_micros)
             values ({id}, 0)"
        ),
    ] {
        assert_eq!(refusal(&books.steward, sql).await, PERMISSION_DENIED);
    }
    sqlx::query(AssertSqlSafe(insert))
        .execute(&books.steward)
        .await
        .unwrap();

    assert_eq!(closes(&books).await.len(), 1);
    let read: (i64, String) =
        sqlx::query_as("select reservation_id, reason from geekofio.model_close")
            .fetch_one(&auditor)
            .await
            .unwrap();
    assert_eq!(read, (id, "x".to_owned()));
    let gateway = refusal(
        &books.gateway,
        "select * from geekofio.model_close".to_owned(),
    )
    .await;
    assert_eq!(gateway, PERMISSION_DENIED);
    // The owner, as a replica too, is held by the trigger and by nothing else.
    let replica = session(&books.owner, "set session_replication_role = replica").await;
    for sql in [
        "update geekofio.model_close set reason = 'y'",
        "delete from geekofio.model_close",
        "truncate geekofio.model_close",
    ] {
        for role in [&books.owner, &replica] {
            let code = refusal(role, sql.to_owned()).await;
            assert_eq!(code, "23001", "{sql}");
        }
    }
    let missing = "insert into geekofio.model_close (reservation_id, reason) values (999, 'x')";
    assert_eq!(
        refusal(&replica, missing.to_owned()).await,
        FOREIGN_KEY_VIOLATION
    );
}

#[sqlx::test(migrations = false)]
async fn what_is_open_is_counted_whole_and_listed_from_the_oldest(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 1000).await;
    let none = reservation::outstanding(&books.steward, 2).await.unwrap();
    assert_eq!((none.count, none.micro_usd, none.oldest), (0, 0, vec![]));

    let mut ids = Vec::new();
    for amount in [1, 2, 4, 8] {
        ids.push(reserve(&books.gateway, "root", amount).await.unwrap());
    }
    settle(&books.gateway, ids[0], 1).await.unwrap();

    let open = reservation::outstanding(&books.steward, 2).await.unwrap();
    let listed: Vec<_> = open.oldest.iter().map(|one| one.id).collect();
    assert_eq!((open.count, open.micro_usd), (3, 14));
    assert_eq!(listed, ids[1..3]);
    assert!(open.as_of >= open.oldest[1].reserved_at);
    assert_eq!(reservation::open(&books.steward, 0).await.unwrap(), []);

    let found = reservation::find(&books.steward, ids[0]).await.unwrap();
    let found = found.unwrap();
    assert!(found.settled);
    assert_eq!(
        (
            found.reservation.micro_usd,
            found.reservation.agent.as_str()
        ),
        (1, "root")
    );
    let found = reservation::find(&books.steward, ids[1]).await.unwrap();
    assert!(!found.unwrap().settled);
    let unknown = ReservationId(ids[3].0 + 1);
    assert_eq!(
        reservation::find(&books.steward, unknown).await.unwrap(),
        None
    );
}
