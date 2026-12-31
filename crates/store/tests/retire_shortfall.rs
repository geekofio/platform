//! What a retired agent spends after its money has gone back is charged to the nearest agent
//! above that is not retired, and every movement a retirement makes names it.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod money;
#[path = "common/retire.rs"]
mod tree;

use agent::*;
use books::*;
use common::any::agents;
use common::backdate;
use geekofio_store::ledger::{self, LedgerError};
use geekofio_store::reservation::{self, MIN_CLOSE_AGE, ReservationId};
use money::{reserve, settle};
use sqlx::PgPool;
use tree::*;

const LINE: [&str; 4] = ["boss", "lead", "worker", "leaf"];
const BY_A_RETIREMENT: &str = "ledger_transaction_by_a_retirement";

/// What each account of the line holds in all, the reserved included, and the funding source.
async fn balances(books: &Books) -> ([i64; 4], i64) {
    let mut all = [0; 4];
    for (place, name) in all.iter_mut().zip(LINE) {
        *place = sqlx::query_scalar(
            "select balance_micros from geekofio.ledger_account where agent_uid = $1",
        )
        .bind(text(name))
        .fetch_one(&books.owner)
        .await
        .unwrap();
    }
    assert_balanced(&books.owner).await;
    (all, held(&books.gateway, "funding").await)
}

type Movement = (String, String, String, i64, Option<String>);

/// Every movement a retirement made: its kind, ends, amount and the agent it names.
async fn movements(books: &Books) -> Vec<Movement> {
    sqlx::query_as(
        r#"select m.kind,
                  coalesce(pg_catalog.split_part(f.agent_uid, '"', 2), f.kind),
                  coalesce(pg_catalog.split_part(t.agent_uid, '"', 2), t.kind),
                  m.amount_micros, pg_catalog.split_part(c.uid, '"', 2)
             from geekofio.ledger_transaction m
             join geekofio.ledger_account f on f.id = m.from_account_id
             join geekofio.ledger_account t on t.id = m.to_account_id
             left join geekofio.agent c on c.id = m.retirement_of
            where m.kind in ('return', 'cover')
            order by m.id"#,
    )
    .fetch_all(&books.owner)
    .await
    .unwrap()
}

fn made(kind: &str, from: &str, to: &str, amount: i64, cause: &str) -> Movement {
    let [kind, from, to, cause] = [kind, from, to, cause].map(str::to_owned);
    (kind, from, to, amount, Some(cause))
}

/// `deep`, with 100 reserved from `leaf` and then `lead` retired over it.
async fn retired_over_a_reservation(pool: PgPool) -> (Books, ReservationId) {
    let books = deep(pool).await;
    let id = reserve(&books.gateway, &text("leaf"), 100).await.unwrap();
    agents::retire(&books.gateway, &uid("lead")).await.unwrap();
    assert_eq!(balances(&books).await.0, [8_900, 0, 0, 100]);
    (books, id)
}

#[sqlx::test(migrations = false)]
async fn a_charge_above_its_reservation_is_taken_from_the_survivor(pool: PgPool) {
    let (books, id) = retired_over_a_reservation(pool).await;
    let before = movements(&books).await.len();

    settle(&books.gateway, id, 150).await.unwrap();

    assert_eq!(balances(&books).await, ([8_850, 0, 0, 0], -10_500));
    assert_eq!(spent(&books).await, 150);
    assert_eq!(
        movements(&books).await.split_off(before),
        [
            made("cover", "worker", "leaf", 50, "lead"),
            made("cover", "lead", "worker", 50, "lead"),
            made("cover", "boss", "lead", 50, "lead"),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn a_late_charge_on_a_closed_reservation_is_taken_from_the_survivor(pool: PgPool) {
    let (books, id) = retired_over_a_reservation(pool).await;
    backdate(&books.owner, id.0, MIN_CLOSE_AGE * 2).await;
    reservation::close(&books.steward, id, "the process died")
        .await
        .unwrap();
    assert_eq!(balances(&books).await, ([9_000, 0, 0, 0], -10_500));

    reservation::record(&books.gateway, id, &money::charge(70))
        .await
        .unwrap();

    assert_eq!(balances(&books).await, ([8_930, 0, 0, 0], -10_500));
    assert_eq!(spent(&books).await, 70);
}

#[sqlx::test(migrations = false)]
async fn a_retired_top_level_agents_charge_is_taken_from_the_funding_source(pool: PgPool) {
    let books = deep(pool).await;
    let id = reserve(&books.gateway, &text("worker"), 100).await.unwrap();
    agents::retire(&books.steward, &uid("boss")).await.unwrap();
    assert_eq!(balances(&books).await, ([0, 0, 100, 0], -600));

    settle(&books.gateway, id, 150).await.unwrap();

    assert_eq!(balances(&books).await, ([0, 0, 0, 0], -650));
    assert_eq!(spent(&books).await, 150);
}

#[sqlx::test(migrations = false)]
async fn a_survivor_that_cannot_cover_is_left_short_as_any_overrun_is(pool: PgPool) {
    let (books, id) = retired_over_a_reservation(pool).await;

    settle(&books.gateway, id, 9_500).await.unwrap();

    assert_eq!(balances(&books).await, ([-500, 0, 0, 0], -10_500));
    assert_eq!(spent(&books).await, 9_500);
    let boss = text("boss");
    let refused = ledger::record_cost(&books.gateway, &boss, micros(1), "").await;
    assert!(
        matches!(refused, Err(LedgerError::WouldOverdraw)),
        "{refused:?}"
    );
    // Money that arrives pays the shortfall first.
    ledger::fund(&books.steward, &boss, micros(600), "", None)
        .await
        .unwrap();
    assert_eq!(free(&books, ["boss"]).await, [100]);
}

#[sqlx::test(migrations = false)]
async fn an_account_that_overran_before_its_retirement_is_covered_by_it(pool: PgPool) {
    let books = deep(pool).await;
    let id = reserve(&books.gateway, &text("leaf"), 100).await.unwrap();
    settle(&books.gateway, id, 1_200).await.unwrap();

    agents::retire(&books.gateway, &uid("lead")).await.unwrap();

    assert_eq!(balances(&books).await, ([7_800, 0, 0, 0], -10_500));
}

#[sqlx::test(migrations = false)]
async fn every_movement_of_a_cascade_and_of_the_sweep_names_its_retirement(pool: PgPool) {
    let books = deep(pool).await;
    agents::retire(&books.gateway, &uid("worker"))
        .await
        .unwrap();
    expire(&books.owner, "other").await;
    expire(&books.owner, "stranger").await;
    agents::retire_expired(&books.gateway).await.unwrap();

    assert_eq!(
        movements(&books).await,
        [
            made("return", "leaf", "worker", 1_000, "worker"),
            made("return", "worker", "lead", 3_000, "worker"),
            made("return", "stranger", "other", 200, "other"),
            made("return", "other", "funding", 500, "other"),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn no_role_writes_a_cover_or_names_a_retirement(pool: PgPool) {
    let books = deep(pool).await;
    ok(&books.gateway, retirement("peer")).await;
    let cover = insert("cover", &text("boss"), &text("peer"), "1");
    let named = format!(
        "insert into geekofio.ledger_transaction
             (kind, from_account_id, to_account_id, amount_micros, memo, retirement_of)
         values ('return', {}, {}, 1, 'raw', {})",
        id(&text("lead")),
        id(&text("boss")),
        agent_id("peer")
    );
    for role in [&books.gateway, &books.steward] {
        denied(role, cover.clone()).await;
        denied(role, named.clone()).await;
    }
    // With the column granted by mistake, the trigger still refuses it.
    ok(
        &books.owner,
        "grant insert (retirement_of) on geekofio.ledger_transaction to geekofio_gateway",
    )
    .await;
    let by = Some(BY_A_RETIREMENT);
    refused(&books.gateway, named, PERMISSION_DENIED, by).await;
    refused(&books.gateway, cover.clone(), PERMISSION_DENIED, by).await;

    // Even the owner covers only a retired account, and only from the one above it.
    for (from, to) in [("boss", "lead"), ("other", "peer"), ("lead", "boss")] {
        let wrong = insert("cover", &text(from), &text(to), "1");
        refused(&books.owner, wrong, CHECK_VIOLATION, Some(ROUTE)).await;
    }
    ok(&books.owner, cover).await;
}
