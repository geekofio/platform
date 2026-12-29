//! An open reservation counts as spent everywhere, and a settlement records the whole charge
//! once.

#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod held_for;

use std::time::Duration;

use books::*;
use common::session;
use geekofio_store::ledger::{self, Account, LedgerError};
use geekofio_store::reservation::{self, Charge, ReservationError, ReservationId, Settled, Token};
use held_for::*;
use sqlx::PgPool;

async fn spent_now(books: &Books) -> i64 {
    spent(books).await
}

/// Every cost in the ledger, with the reservation it settles.
async fn costs(books: &Books) -> Vec<(i64, String, Option<i64>)> {
    sqlx::query_as(
        "select amount_micros, memo, reservation_id from geekofio.ledger_transaction
          where kind = 'cost' order by id",
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_settlement_replaces_the_reservation_with_the_cost(pool: PgPool) {
    let books = two(tree(pool).await, 100, 1000).await;

    let id = reserve(&books.gateway, "root", 60).await.unwrap();
    assert_eq!(spent_now(&books).await, 60);
    assert_eq!(held(&books.gateway, "root").await, 40);
    assert_eq!(costs(&books).await, []);

    let settled = settle(&books.gateway, id, 25).await.unwrap();

    assert_eq!(settled, Settled::default());
    assert_eq!(spent_now(&books).await, 25);
    assert_eq!(held(&books.steward, "root").await, 75);
    assert_eq!(
        costs(&books).await,
        [(25, "model call".to_owned(), Some(id.0))]
    );
    let kept: (i64, Option<String>, i64, i64, i64, i64, i64) = sqlx::query_as(
        "select amount_micros, model, input_tokens, output_tokens, cache_read_tokens,
                cache_write_5m_tokens, cache_write_1h_tokens
           from geekofio.model_settlement where reservation_id = $1",
    )
    .bind(id.0)
    .fetch_one(&books.steward)
    .await
    .unwrap();
    assert_eq!(
        kept,
        (25, Some("claude-haiku-5-5".to_owned()), 1, 2, 3, 4, 5)
    );
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn open_reservations_count_against_the_cap(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 100).await;
    ledger::record_cost(&books.gateway, "root", micros(10), "")
        .await
        .unwrap();

    reserve(&books.gateway, "root", 60).await.unwrap();

    assert_over_cap(reserve(&books.gateway, "other", 31).await);
    let cost = ledger::record_cost(&books.gateway, "other", micros(31), "").await;
    assert!(matches!(cost, Err(LedgerError::CapExceeded)), "{cost:?}");
    reserve(&books.gateway, "other", 29).await.unwrap();
    ledger::record_cost(&books.gateway, "other", micros(1), "")
        .await
        .unwrap();
    assert_eq!(spent_now(&books).await, 100);
    assert_over_cap(reserve(&books.gateway, "other", 1).await);
}

#[sqlx::test(migrations = false)]
async fn open_reservations_count_against_the_balance_on_every_way_out(pool: PgPool) {
    let books = two(tree(pool).await, 100, 1000).await;
    ledger::delegate(&books.gateway, "root", "a", micros(20), "", None)
        .await
        .unwrap();
    reserve(&books.gateway, "root", 50).await.unwrap();
    reserve(&books.gateway, "a", 15).await.unwrap();

    assert_over_balance(reserve(&books.gateway, "root", 31).await);
    let gateway = &books.gateway;
    assert_overdraws(ledger::record_cost(gateway, "root", micros(31), "").await);
    assert_overdraws(ledger::delegate(gateway, "root", "a", micros(31), "", None).await);
    assert_overdraws(ledger::record_simulated_pay(gateway, "root", micros(31), "", None).await);
    assert_overdraws(ledger::give_back(gateway, "a", "root", micros(6), "", None).await);

    ledger::give_back(gateway, "a", "root", micros(5), "", None)
        .await
        .unwrap();
    ledger::delegate(gateway, "root", "a", micros(1), "", None)
        .await
        .unwrap();
    ledger::record_simulated_pay(gateway, "root", micros(1), "", None)
        .await
        .unwrap();
    ledger::record_cost(gateway, "root", micros(3), "")
        .await
        .unwrap();
    reserve(gateway, "root", 30).await.unwrap();
    assert_eq!(held(gateway, "root").await, 0);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_call_that_was_not_billed_is_released_with_no_cost(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let id = reserve(&books.gateway, "root", 100).await.unwrap();

    settle(&books.gateway, id, 0).await.unwrap();

    assert_eq!(spent_now(&books).await, 0);
    assert_eq!(held(&books.gateway, "root").await, 100);
    assert_eq!(costs(&books).await, []);
    assert_eq!(reservation::open(&books.steward, 10).await.unwrap(), []);
    reserve(&books.gateway, "root", 100).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_reservation_is_settled_once(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    for first in [0, 10] {
        let id = reserve(&books.gateway, "root", 20).await.unwrap();
        settle(&books.gateway, id, first).await.unwrap();
        for again in [0, first, 20] {
            let second = settle(&books.gateway, id, again).await;
            assert!(
                matches!(second, Err(ReservationError::AlreadySettled)),
                "{second:?}"
            );
        }
    }
    assert_eq!(spent_now(&books).await, 10);
    assert_eq!(held(&books.gateway, "root").await, 90);
    let unknown = settle(&books.gateway, ReservationId(999), 1).await;
    assert!(
        matches!(unknown, Err(ReservationError::Unknown)),
        "{unknown:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_token_makes_one_reservation_and_an_agent_needs_an_account(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let once = Token([0xab; 16]);
    reservation::reserve(&books.gateway, "root", once, micros(10))
        .await
        .unwrap();

    let again = reservation::reserve(&books.gateway, "root", once, micros(10)).await;
    assert!(
        matches!(again, Err(ReservationError::Duplicate)),
        "{again:?}"
    );
    let nobody = reserve(&books.gateway, "nobody", 1).await;
    assert!(
        matches!(
            nobody,
            Err(ReservationError::Ledger(LedgerError::UnknownAccount))
        ),
        "{nobody:?}"
    );
    assert_eq!(spent_now(&books).await, 10);
}

#[sqlx::test(migrations = false)]
async fn nothing_is_reserved_without_a_cap(pool: PgPool) {
    let books = uncapped(pool).await;
    ledger::fund(&books.steward, "root", micros(100), "", None)
        .await
        .unwrap();

    let refused = reserve(&books.gateway, "root", 1).await;

    assert!(
        matches!(refused, Err(ReservationError::Ledger(LedgerError::NoCap))),
        "{refused:?}"
    );
}

/// Each of the three things a settlement can find, on its own.
#[sqlx::test(migrations = false)]
async fn a_settlement_says_what_the_charge_passed(pool: PgPool) {
    let books = two(tree(pool).await, 100, 150).await;
    let found = |over_reservation, over_cap, over_balance| Settled {
        over_reservation,
        over_cap,
        over_balance,
    };

    let id = reserve(&books.gateway, "root", 10).await.unwrap();
    let exact = settle(&books.gateway, id, 10).await.unwrap();
    assert_eq!(exact, found(false, false, false));
    let id = reserve(&books.gateway, "root", 10).await.unwrap();
    let above = settle(&books.gateway, id, 11).await.unwrap();
    assert_eq!(above, found(true, false, false));
    // 21 spent, 100 held for `other`, and the cap of 150 is passed by `root` alone.
    let other = reserve(&books.gateway, "other", 100).await.unwrap();
    let id = reserve(&books.gateway, "root", 29).await.unwrap();
    let past_cap = settle(&books.gateway, id, 30).await.unwrap();
    assert_eq!(past_cap, found(true, true, false));
    settle(&books.gateway, other, 0).await.unwrap();
    // 51 spent, so 99 are left under the cap and `root` has 49.
    let id = reserve(&books.gateway, "root", 49).await.unwrap();
    let past_balance = settle(&books.gateway, id, 50).await.unwrap();
    assert_eq!(past_balance, found(true, false, true));
    // A charge that fills the cap and the balance to the last millionth passes neither.
    cap(&books, 201).await;
    let id = reserve(&books.gateway, "other", 100).await.unwrap();
    let full = settle(&books.gateway, id, 100).await.unwrap();
    assert_eq!(full, found(false, false, false));
}

#[sqlx::test(migrations = false)]
async fn a_charge_above_everything_is_recorded_in_full(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let id = reserve(&books.gateway, "root", 10).await.unwrap();

    settle(&books.gateway, id, 150).await.unwrap();

    assert_eq!(spent_now(&books).await, 150);
    assert_eq!(held(&books.gateway, "root").await, -50);
    assert_eq!(
        costs(&books).await,
        [(150, "model call".to_owned(), Some(id.0))]
    );
    assert_balanced(&books.owner).await;
    assert_over_cap(reserve(&books.gateway, "other", 1).await);
    cap(&books, 10_000).await;
    let gateway = &books.gateway;
    assert_over_balance(reserve(gateway, "root", 1).await);
    assert_overdraws(ledger::record_cost(gateway, "root", micros(1), "").await);
    assert_overdraws(ledger::delegate(gateway, "root", "a", micros(1), "", None).await);

    // Money given to a short account pays off what is short and no more.
    ledger::fund(&books.steward, "root", micros(30), "", None)
        .await
        .unwrap();
    assert_eq!(held(gateway, "root").await, -20);
    assert_overdraws(ledger::record_cost(gateway, "root", micros(1), "").await);
    ledger::fund(&books.steward, "root", micros(30), "", None)
        .await
        .unwrap();
    assert_over_balance(reserve(gateway, "root", 11).await);
    ledger::record_cost(gateway, "root", micros(10), "")
        .await
        .unwrap();
    assert_over_balance(reserve(gateway, "root", 1).await);
    assert_overdraws(ledger::record_cost(gateway, "root", micros(1), "").await);
    assert_balanced(&books.owner).await;
}

/// A charge above its reservation can take what another call holds.
#[sqlx::test(migrations = false)]
async fn the_other_calls_of_a_short_agent_are_still_settled(pool: PgPool) {
    for (second, left) in [(40, -10), (0, 30), (15, 15)] {
        let books = two(tree(pool.clone()).await, 100, 1000).await;
        let first = reserve(&books.gateway, "root", 40).await.unwrap();
        let other = reserve(&books.gateway, "root", 40).await.unwrap();

        let settled = settle(&books.gateway, first, 70).await.unwrap();
        assert!(settled.over_balance);
        assert_eq!(held(&books.gateway, "root").await, -10);
        settle(&books.gateway, other, second).await.unwrap();

        assert_eq!(held(&books.gateway, "root").await, left);
        // What a release made up can no longer be overdrawn.
        assert_over_balance(reserve(&books.gateway, "root", left.max(0) + 1).await);
        ok(
            &books.owner,
            "drop schema geekofio, geekofio_migrations cascade",
        )
        .await;
    }
}

#[sqlx::test(migrations = false)]
async fn what_is_open_is_listed_oldest_first(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let first = reserve(&books.gateway, "root", 1).await.unwrap();
    let done = reserve(&books.gateway, "root", 2).await.unwrap();
    let last = reserve(&books.gateway, "other", 3).await.unwrap();
    settle(&books.gateway, done, 2).await.unwrap();
    // The newest by its id is the oldest by the clock.
    ok(
        &books.owner,
        format!(
            "alter table geekofio.model_reservation disable trigger model_reservation_is_final;
             update geekofio.model_reservation set reserved_at = '2000-01-01Z' where id = {};
             alter table geekofio.model_reservation enable always trigger model_reservation_is_final",
            last.0
        ),
    )
    .await;

    let open = reservation::open(&books.steward, 10).await.unwrap();

    let listed: Vec<_> = open
        .iter()
        .map(|one| (one.id, one.agent.as_str(), one.micro_usd))
        .collect();
    assert_eq!(listed, [(last, "other", 3), (first, "root", 1)]);
    let start = std::time::UNIX_EPOCH + Duration::from_secs(946_684_800);
    assert_eq!(open[0].reserved_at, start);
    assert!(common::near(
        open[1].reserved_at,
        std::time::SystemTime::now()
    ));
    let one = reservation::open(&books.steward, 1).await.unwrap();
    assert_eq!(one, open[..1]);
}

#[sqlx::test(migrations = false)]
async fn a_listing_is_bounded(pool: PgPool) {
    let books = two(tree(pool).await, 1000, 1000).await;
    ok(
        &books.gateway,
        "do $$ begin for n in 1..501 loop
             insert into geekofio.model_reservation (account_id, token, amount_micros)
             select id, pg_catalog.decode(pg_catalog.md5(n::text), 'hex'), 1
               from geekofio.ledger_account where agent_uid = 'root';
         end loop; end $$",
    )
    .await;

    let open = reservation::open(&books.steward, u16::MAX).await.unwrap();

    assert_eq!(open.len(), usize::from(reservation::MAX_LISTED));
}

#[sqlx::test(migrations = false)]
async fn the_spending_read_stops_at_the_largest_number(pool: PgPool) {
    let books = two(tree(pool).await, 100, i64::MAX).await;
    let first = reserve(&books.gateway, "root", 1).await.unwrap();
    reserve(&books.gateway, "other", 10).await.unwrap();

    settle(&books.gateway, first, i64::MAX - 5).await.unwrap();

    assert_eq!(spent_now(&books).await, i64::MAX);
    // A cap under what is spent and held leaves less than the smallest number.
    cap(&books, 0).await;
    assert_over_cap(reserve(&books.gateway, "other", 1).await);
    let cost = ledger::record_cost(&books.gateway, "other", micros(1), "").await;
    assert!(matches!(cost, Err(LedgerError::CapExceeded)), "{cost:?}");
    assert_eq!(
        ledger::balance(&books.gateway, Account::Agent("root"))
            .await
            .unwrap(),
        105 - i64::MAX
    );
}

#[sqlx::test(migrations = false)]
async fn a_held_lock_ends_the_wait_as_busy(pool: PgPool) {
    let books = two(tree(pool).await, 100, 100).await;
    let id = reserve(&books.gateway, "root", 10).await.unwrap();
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let owner = session(&books.owner, "select 1").await;
    let mut holder = owner.begin().await.unwrap();
    sqlx::query("select from geekofio.spending_total for update")
        .execute(&mut *holder)
        .await
        .unwrap();

    let nothing = Charge {
        micro_usd: 0,
        model: None,
        tokens: None,
    };
    let both = async {
        tokio::join!(
            reserve(&callers, "root", 1),
            reservation::settle(&callers, id, &nothing)
        )
    };
    let (held, settled) = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .expect("the wait did not end");

    for error in [held.map(drop), settled.map(drop)] {
        assert!(
            matches!(error, Err(ReservationError::Ledger(LedgerError::Busy))),
            "{error:?}"
        );
    }
    holder.rollback().await.unwrap();
    reservation::settle(&callers, id, &nothing).await.unwrap();
}
