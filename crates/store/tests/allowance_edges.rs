//! Allowances against a clock that steps back, other writers, and agents that may not be
//! given anything.

#[path = "common/allowance.rs"]
mod allowances;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/reservation.rs"]
mod holds;

use std::future::Future;

use allowances::*;
use books::*;
use common::audit::{append, try_append};
use geekofio_store::StoreError;
use geekofio_store::agents;
use geekofio_store::ledger::{self, LedgerError};
use geekofio_store::reservation::{self, ReservationError};
use holds::{reserve, settle};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

const JANUARY: &str = "2100-01-15 00:00:00+00";

const BOSS: &str = r#"Geekofio::Agent::"boss""#;
const LEAD: &str = r#"Geekofio::Agent::"lead""#;

fn uid(text: &str) -> geekofio_gateway::cedar_policy::EntityUid {
    text.parse().unwrap()
}

/// `boss` alone with 100 a month, under a cap of 1000, in January.
async fn alone(pool: PgPool) -> Books {
    let books = company(pool, 1000, &[("boss", None)]).await;
    top(&books, "boss", 100).await;
    books
}

async fn pay(books: &Books, agent: &str, amount: i64) -> Result<(), LedgerError> {
    ledger::record_simulated_pay(&books.gateway, agent, micros(amount), "", None)
        .await
        .map(drop)
}

async fn hold(books: &Books, sql: String) -> Transaction<'static, Postgres> {
    let mut held = books.owner.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut *held)
        .await
        .unwrap();
    held
}

const REGISTRY: &str = "select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))";

/// Runs `work` while `held` is open, and commits it once a session waits for a lock.
async fn released<T>(
    books: &Books,
    held: Transaction<'static, Postgres>,
    work: impl Future<Output = T>,
) -> T {
    let release = async {
        until_blocked(&books.owner).await;
        held.commit().await.unwrap();
    };
    tokio::join!(work, release).0
}

#[sqlx::test(migrations = false)]
async fn a_charge_settled_behind_the_month_made_is_not_given_again(pool: PgPool) {
    let books = alone(pool).await;
    at(&books, FEBRUARY).await;
    let call = reserve(&books.gateway, "boss", 30).await.unwrap();
    at(&books, JANUARY).await;
    settle(&books.gateway, call, 30).await.unwrap();
    at(&books, FEBRUARY).await;

    top(&books, "boss", 100).await;

    assert_eq!(free(&books, ["boss"]).await, [70]);
}

#[sqlx::test(migrations = false)]
async fn an_old_hold_settled_behind_the_month_made_does_not_carry_over(pool: PgPool) {
    let books = alone(pool).await;
    let cheap = reserve(&books.gateway, "boss", 30).await.unwrap();
    let dear = reserve(&books.gateway, "boss", 30).await.unwrap();
    at(&books, FEBRUARY).await;
    roll(&books).await;
    at(&books, JANUARY).await;

    settle(&books.gateway, cheap, 10).await.unwrap();
    // The other's hold is still open.
    assert_eq!(free(&books, ["boss"]).await, [100]);
    // What is billed above a hold comes out of February, behind the clock or not.
    settle(&books.gateway, dear, 40).await.unwrap();
    assert_eq!(free(&books, ["boss"]).await, [90]);

    at(&books, FEBRUARY).await;
    top(&books, "boss", 100).await;
    assert_eq!(free(&books, ["boss"]).await, [90]);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn simulated_pay_is_made_out_of_the_month_it_is_in(pool: PgPool) {
    let books = alone(pool).await;
    spend(&books, "boss", 90).await.unwrap();
    at(&books, FEBRUARY).await;

    pay(&books, "boss", 50).await.unwrap();

    top(&books, "boss", 100).await;
    assert_eq!(free(&books, ["boss"]).await, [50]);
    at(&books, JANUARY).await;
    let behind = pay(&books, "boss", 1).await;
    assert!(matches!(behind, Err(LedgerError::Time)), "{behind:?}");
}

#[sqlx::test(migrations = false)]
async fn with_the_month_made_an_unreadable_table_still_refuses(pool: PgPool) {
    let books = alone(pool).await;
    let call = reserve(&books.gateway, "boss", 10).await.unwrap();
    ok(
        &books.owner,
        "alter table geekofio.agent_allowance rename to agent_allowance_gone",
    )
    .await;
    let before = rows(&books).await;

    spend(&books, "boss", 1).await.unwrap_err();
    pay(&books, "boss", 1).await.unwrap_err();
    reserve(&books.gateway, "boss", 1).await.unwrap_err();
    assert_eq!(rows(&books).await, before);

    // What is already spent is still recorded.
    settle(&books.gateway, call, 4).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn an_allowance_whose_agent_cannot_be_read_stops_the_log(pool: PgPool) {
    let books = alone(pool).await;
    ok(
        &books.owner,
        "alter table geekofio.agent enable row level security;
         create policy hidden on geekofio.agent to geekofio_gateway using (false)",
    )
    .await;

    let appended = try_append(&books.gateway).await;

    assert!(
        matches!(
            appended,
            Err(StoreError::Row {
                column: "context",
                ..
            })
        ),
        "{appended:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn the_log_is_written_while_the_table_of_allowances_cannot_be_read(pool: PgPool) {
    let books = alone(pool).await;
    ok(
        &books.owner,
        "revoke select on geekofio.agent_allowance from geekofio_gateway",
    )
    .await;

    append(&books.gateway).await;
}

#[sqlx::test(migrations = false)]
async fn a_roll_waits_for_a_movement_in_flight(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None), ("zed", Some("boss"))]).await;
    top(&books, "boss", 100).await;
    at(&books, FEBRUARY).await;
    roll(&books).await;
    ok(
        &books.owner,
        "update geekofio.spending_total set rolled = '-infinity'",
    )
    .await;
    // All that boss holds moves down, and is not committed yet.
    let delegation = hold(&books, insert("delegate", "boss", "zed", "100")).await;

    released(&books, delegation, roll(&books)).await;

    assert_eq!(free(&books, ["boss", "zed"]).await, [100, 0]);
}

/// Holds the funding source, the first account in id order, and says whether `boss` can still
/// be locked once `work` waits.
async fn takes_accounts_in_order<T>(books: &Books, work: impl Future<Output = T>) -> T {
    let mut first = hold(
        books,
        format!(
            "select from geekofio.ledger_account where id = {} for update",
            id("funding")
        ),
    )
    .await;
    let look = async {
        until_blocked(&books.owner).await;
        let sql = format!(
            "select from geekofio.ledger_account where id = {} for update nowait",
            id("boss")
        );
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut *first)
            .await
            .expect("a later account is held while an earlier one is waited for");
        first.commit().await.unwrap();
    };
    tokio::join!(work, look).0
}

#[sqlx::test(migrations = false)]
async fn a_roll_locks_the_accounts_in_id_order(pool: PgPool) {
    let books = alone(pool).await;
    // Withdrawing writes the funding source's row last, so a scan comes to it last.
    top(&books, "boss", 0).await;
    at(&books, FEBRUARY).await;

    takes_accounts_in_order(&books, roll(&books)).await;
}

#[sqlx::test(migrations = false)]
async fn an_old_reservation_takes_every_account_before_any(pool: PgPool) {
    let books = alone(pool).await;
    let call = reserve(&books.gateway, "boss", 30).await.unwrap();
    at(&books, FEBRUARY).await;
    roll(&books).await;

    let settled = takes_accounts_in_order(&books, settle(&books.gateway, call, 10)).await;

    settled.unwrap();
    assert_eq!(free(&books, ["boss"]).await, [100]);
}

#[sqlx::test(migrations = false)]
async fn a_month_that_is_due_waits_for_the_registry(pool: PgPool) {
    let books = alone(pool).await;
    at(&books, FEBRUARY).await;
    let registry = hold(&books, REGISTRY.to_owned()).await;

    let written = released(&books, registry, spend(&books, "boss", 1)).await;

    written.unwrap();
    assert_eq!(free(&books, ["boss"]).await, [99]);
}

#[sqlx::test(migrations = false)]
async fn the_stewards_allowance_waits_for_the_registry_and_makes_the_month(pool: PgPool) {
    let books = alone(pool).await;
    at(&books, FEBRUARY).await;
    let registry = hold(&books, REGISTRY.to_owned()).await;

    released(&books, registry, top(&books, "boss", 80)).await;

    assert_eq!(free(&books, ["boss"]).await, [80]);
    let before = rows(&books).await;
    roll(&books).await;
    assert_eq!(rows(&books).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_new_cap_in_a_new_month_makes_it_once(pool: PgPool) {
    let books = alone(pool).await;
    at(&books, FEBRUARY).await;

    cap(&books, 500).await;

    let before = rows(&books).await;
    roll(&books).await;
    assert_eq!(rows(&books).await, before);
    assert_eq!(free(&books, ["boss"]).await, [100]);
}

/// With nothing to grant, no other check stands between the roll and a registry being written.
#[sqlx::test(migrations = false)]
async fn a_month_with_nothing_to_grant_is_not_made_past_the_registry(pool: PgPool) {
    let books = alone(pool).await;
    top(&books, "boss", 0).await;
    let registry = hold(&books, REGISTRY.to_owned()).await;
    let total = hold(
        &books,
        "select from geekofio.spending_total for update".to_owned(),
    )
    .await;

    let turn = async {
        until_blocked(&books.owner).await;
        at(&books, FEBRUARY).await;
        total.commit().await.unwrap();
    };
    let (written, ()) = tokio::join!(spend(&books, "boss", 1), turn);

    assert!(matches!(written, Err(LedgerError::Busy)), "{written:?}");
    registry.commit().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn an_allowance_is_set_at_read_committed_only(pool: PgPool) {
    let books = company(pool, 1000, &[("boss", None), ("zed", Some("boss"))]).await;
    // A subordinate's allowance moves no money, so nothing else asks for the level.
    let sql = format!(
        "begin isolation level repeatable read; {}; commit",
        allowance_of("zed", 1)
    );

    refused(&books.gateway, sql, "0A000", None).await;
}

#[sqlx::test(migrations = false)]
async fn a_raise_after_a_lowering_is_judged_from_the_latest(pool: PgPool) {
    let books = company(pool, 100, &[("boss", None), ("other", None)]).await;
    top(&books, "boss", 60).await;
    top(&books, "boss", 10).await;
    top(&books, "other", 90).await;

    let raised = ledger::set_allowance(&books.steward, "boss", 20).await;

    assert!(
        matches!(raised, Err(LedgerError::AllowanceOverCap)),
        "{raised:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn an_expired_top_level_allowance_takes_no_room_under_the_cap(pool: PgPool) {
    let books = company(pool, 100, &[("boss", None)]).await;
    hire(&books.owner, "brief", None, "2100-01-20 00:00:00+00").await;
    top(&books, "brief", 60).await;
    at(&books, FEBRUARY).await;

    top(&books, "boss", 100).await;

    assert_eq!(free(&books, ["boss", "brief"]).await, [100, 0]);
}

#[sqlx::test(migrations = false)]
async fn a_subordinate_that_never_started_is_given_nothing(pool: PgPool) {
    let books = alone(pool).await;
    ok(
        &books.owner,
        "insert into geekofio.agent (uid, parent_id, expires_at, kind_id)
         select 'idle', id, expires_at, kind_id from geekofio.agent where uid = 'boss'",
    )
    .await;
    under(&books, "idle", 40).await;
    at(&books, FEBRUARY).await;

    roll(&books).await;

    assert_eq!(free(&books, ["boss", "idle"]).await, [100, 0]);
}

const LINE: [(&str, Option<&str>); 4] = [
    ("boss", None),
    ("zed", Some("boss")),
    ("tot", Some("zed")),
    ("other", None),
];

/// `boss` has 100 a month, `zed` under it 60 and `tot` under that 25, and it is February.
async fn three_deep(pool: PgPool, limit: i64) -> Books {
    let books = company(pool, limit, &LINE).await;
    top(&books, "boss", 100).await;
    under(&books, "zed", 60).await;
    under(&books, "tot", 25).await;
    at(&books, FEBRUARY).await;
    roll(&books).await;
    books
}

#[sqlx::test(migrations = false)]
async fn money_goes_up_from_the_deepest_and_down_from_the_top(pool: PgPool) {
    // A cap with room to spare, so that it hides nothing a grant leaves out.
    let books = three_deep(pool, 1000).await;
    let line = ["boss", "zed", "tot", "funding"];
    assert_eq!(free(&books, line).await, [40, 35, 25, -100]);

    // Made again, nothing is left behind on the way up.
    top(&books, "boss", 100).await;
    assert_eq!(free(&books, line).await, [40, 35, 25, -100]);

    spend(&books, "tot", 20).await.unwrap();
    top(&books, "boss", 100).await;
    assert_eq!(free(&books, line).await, [40, 35, 5, -100]);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn what_a_grandchild_spent_stays_off_the_cap(pool: PgPool) {
    let books = three_deep(pool, 100).await;
    spend(&books, "tot", 20).await.unwrap();
    top(&books, "boss", 0).await;

    let over = ledger::set_allowance(&books.steward, "other", 81).await;

    assert!(
        matches!(over, Err(LedgerError::AllowanceOverCap)),
        "{over:?}"
    );
    top(&books, "other", 80).await;
}

/// `boss` and under it `lead`, who holds a reservation of 10 made in January, and it is
/// February.
async fn held_over(pool: PgPool) -> (Books, reservation::ReservationId) {
    let books = company(pool, 1000, &[(BOSS, None), (LEAD, Some(BOSS))]).await;
    top(&books, BOSS, 100).await;
    under(&books, LEAD, 40).await;
    top(&books, BOSS, 100).await;
    let call = reserve(&books.gateway, LEAD, 10).await.unwrap();
    at(&books, FEBRUARY).await;
    (books, call)
}

#[sqlx::test(migrations = false)]
async fn a_retired_agents_old_hold_billed_above_it_comes_out_of_this_month(pool: PgPool) {
    let (books, call) = held_over(pool).await;
    agents::retire(&books.gateway, &uid(LEAD)).await.unwrap();
    roll(&books).await;

    settle(&books.gateway, call, 25).await.unwrap();

    assert_eq!(free(&books, [BOSS, LEAD]).await, [85, 0]);
    assert_balanced(&books.owner).await;
}

#[sqlx::test(migrations = false)]
async fn a_closed_old_hold_goes_back_to_the_cap(pool: PgPool) {
    let (books, call) = held_over(pool).await;
    roll(&books).await;
    assert_eq!(free(&books, [BOSS, LEAD]).await, [60, 40]);

    reservation::close(&books.steward, call, "the gateway died")
        .await
        .unwrap();

    assert_eq!(free(&books, [BOSS, LEAD, "funding"]).await, [60, 40, -100]);
    let settled = settle(&books.gateway, call, 1).await;
    assert!(
        matches!(settled, Err(ReservationError::AlreadySettled)),
        "{settled:?}"
    );
}
