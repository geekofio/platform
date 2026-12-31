//! A settlement or a close of a retired agent's reservation, beside other writes.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/retire.rs"]
mod tree;

use std::time::Duration;

use agent::*;
use books::*;
use common::{backdate, code, session};
use geekofio_store::reservation::MIN_CLOSE_AGE;
use sqlx::PgPool;
use tree::*;

const UNSUPPORTED: &str = "0A000";
const SUBTREE: [&str; 3] = ["lead", "worker", "leaf"];
const SETTLE: &str = "insert into geekofio.model_settlement (reservation_id, amount_micros)
                      select id, 100 from geekofio.model_reservation";
const CLOSE: &str = "insert into geekofio.model_close (reservation_id, reason)
                     select id, 'drill' from geekofio.model_reservation";

/// `deep`, with 300 reserved from `leaf`, old enough to close, and `worker` retired.
async fn held_below_a_retired_agent(pool: PgPool) -> Books {
    let books = deep(pool).await;
    let held = format!(
        "insert into geekofio.model_reservation (account_id, token, amount_micros)
         select id, '\\x00000000000000000000000000000001', 300 from geekofio.ledger_account
          where agent_uid = '{}'",
        text("leaf")
    );
    ok(&books.gateway, held).await;
    let id: i64 = sqlx::query_scalar("select id from geekofio.model_reservation")
        .fetch_one(&books.owner)
        .await
        .unwrap();
    backdate(&books.owner, id, MIN_CLOSE_AGE * 2).await;
    ok(&books.gateway, retirement("worker")).await;
    books
}

/// Returns once `sessions` of this database wait for a lock.
async fn waiting(owner: &PgPool, sessions: i64) {
    let count = "select count(*) from pg_stat_activity
                  where datname = current_database() and wait_event_type = 'Lock'";
    for _ in 0..1000 {
        let now: i64 = sqlx::query_scalar(count).fetch_one(owner).await.unwrap();
        if now == sessions {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{sessions} sessions did not wait for a lock");
}

/// Runs `end`, which settles the reservation of `leaf`, holds it between releasing the money
/// and sending it up the line, and runs `other` meanwhile.
async fn ending_beside(books: &Books, end: (&PgPool, &str), other: String) -> Option<String> {
    ok(
        &books.owner,
        // Fires after the money is released and before it goes up, by its name.
        "create function public.paused() returns trigger language plpgsql as $$
         begin perform pg_catalog.pg_advisory_xact_lock_shared(99); return new; end $$;
         create trigger model_settlement_paused after insert on geekofio.model_settlement
             for each row execute function public.paused()",
    )
    .await;
    let mut pause = books.owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(99)")
        .execute(&mut *pause)
        .await
        .unwrap();
    let beside = session(&books.owner, AS_GATEWAY).await;
    let meanwhile = async {
        waiting(&books.owner, 1).await;
        execute(&beside, other).await
    };
    let release = async {
        waiting(&books.owner, 2).await;
        pause.commit().await.unwrap();
    };

    let (ended, other, ()) = tokio::join!(execute(end.0, end.1), meanwhile, release);

    ended.unwrap();
    other.err().map(|error| {
        let constraint = error.as_database_error().and_then(|e| e.constraint());
        constraint.map_or_else(|| code(&error).unwrap(), str::to_owned)
    })
}

#[sqlx::test(migrations = false)]
async fn a_settlement_and_a_retirement_above_it_do_not_deadlock(pool: PgPool) {
    let books = held_below_a_retired_agent(pool).await;
    let end = (&books.gateway, SETTLE);

    let other = ending_beside(&books, end, retirement("lead")).await;

    assert_eq!(other, None);
    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss"]).await, [8_900]);
}

#[sqlx::test(migrations = false)]
async fn a_close_and_a_retirement_above_it_do_not_deadlock(pool: PgPool) {
    let books = held_below_a_retired_agent(pool).await;
    let end = (&books.steward, CLOSE);

    let other = ending_beside(&books, end, retirement("lead")).await;

    assert_eq!(other, None);
    assert_eq!(free(&books, SUBTREE).await, [0, 0, 0]);
    assert_eq!(free(&books, ["boss"]).await, [9_000]);
}

#[sqlx::test(migrations = false)]
async fn a_settlement_and_a_funding_into_its_retired_line_do_not_deadlock(pool: PgPool) {
    let books = held_below_a_retired_agent(pool).await;
    let funding = insert("delegate", &text("worker"), &text("leaf"), "1");

    let other = ending_beside(&books, (&books.gateway, SETTLE), funding).await;

    assert_eq!(other.as_deref(), Some("ledger_receiver_may_act"));
    assert_eq!(free(&books, ["worker", "leaf"]).await, [0, 0]);
}

/// The registry comes before the month's total, so waiting for it holds up no cost.
async fn waiting_for_the_registry(pool: PgPool, end: &str, by_the_steward: bool) {
    let books = held_below_a_retired_agent(pool).await;
    let mut writing = books.owner.begin().await.unwrap();
    sqlx::raw_sql("select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))")
        .execute(&mut *writing)
        .await
        .unwrap();
    let role = if by_the_steward {
        &books.steward
    } else {
        &books.gateway
    };
    let spender = session(&books.owner, AS_GATEWAY).await;
    let meanwhile = async {
        waiting(&books.owner, 1).await;
        let cost = insert("cost", &text("peer"), "cost", "1");
        let spent = tokio::time::timeout(Duration::from_secs(2), execute(&spender, cost)).await;
        writing.commit().await.unwrap();
        spent
    };

    let (ended, spent) = tokio::join!(execute(role, end), meanwhile);

    spent.expect("the cost waited").unwrap();
    ended.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_settlement_waiting_for_the_registry_holds_up_no_cost(pool: PgPool) {
    waiting_for_the_registry(pool, SETTLE, false).await;
}

#[sqlx::test(migrations = false)]
async fn a_close_waiting_for_the_registry_holds_up_no_cost(pool: PgPool) {
    waiting_for_the_registry(pool, CLOSE, true).await;
}

#[sqlx::test(migrations = false)]
async fn a_reservation_is_charged_or_closed_at_read_committed_only(pool: PgPool) {
    let books = held_below_a_retired_agent(pool).await;
    for level in ["repeatable read", "serializable"] {
        for (role, end) in [("gateway", SETTLE), ("steward", CLOSE)] {
            let sql = format!(
                "begin isolation level {level}; set local role geekofio_{role}; {end}; commit"
            );
            let own = pool_of(&books.owner, "reset role", 1).await;
            refused(&own, sql, UNSUPPORTED, None).await;
        }
    }
    ok(&books.gateway, SETTLE).await;

    let excess = "insert into geekofio.model_excess (reservation_id, billed_micros)
                  select id, 200 from geekofio.model_reservation";
    let sql = format!("begin isolation level repeatable read; {excess}; commit");
    // A session of its own, which the refusal leaves in a failed transaction.
    let own = pool_of(&books.owner, AS_GATEWAY, 1).await;
    refused(&own, sql, UNSUPPORTED, None).await;
    ok(&books.gateway, excess).await;
}
