//! Temporary tables and functions under the ledger's names change nothing.

#[path = "common/ledger.rs"]
mod books;
mod common;

use books::*;
use common::session;
use geekofio_store::ledger::{self, Account};
use sqlx::PgPool;

/// Temporary tables and functions under the ledger's names.
const SHADOW: &str = "
    create temp table ledger_account (
        id bigint, kind text, agent_uid text, parent_id bigint, balance_micros bigint, simulated boolean);
    insert into pg_temp.ledger_account values
        (1, 'funding', null, null, 0, true),
        (4, 'agent', 'root', null, 1000000, true),
        (5, 'agent', 'a', 4, 1000000, true);
    create temp table ledger_transaction (
        kind text, from_account_id bigint, to_account_id bigint, amount_micros bigint,
        memo text, recorded_at timestamptz default now());
    insert into pg_temp.ledger_transaction values ('cost', 4, 2, 1000000, '');
    create function pg_temp.ledger_apply() returns trigger language plpgsql as
      $$ begin return null; end $$;
    create function pg_temp.ledger_authorise() returns trigger language plpgsql as
      $$ begin return new; end $$;
    create temp table spending_cap (micros bigint);
    insert into pg_temp.spending_cap values (0);
    create temp table spending_total (
        only_row boolean, cap_micros bigint, month timestamptz, total_micros bigint);
    insert into pg_temp.spending_total values (true, 0, now(), 0);
    create function pg_temp.spending_enforce() returns trigger language plpgsql as
      $$ begin return new; end $$
";

/// Spends through the Rust API and reads it back, with every refusal still in place.
async fn assert_ledger_works(books: &Books, gateway: &PgPool, steward: &PgPool) {
    ledger::fund(steward, "root", micros(100), "", None)
        .await
        .unwrap();
    ledger::delegate(gateway, "root", "a", micros(40), "", None)
        .await
        .unwrap();
    ledger::give_back(gateway, "a", "root", micros(10), "", None)
        .await
        .unwrap();
    assert_overdraws(ledger::record_cost(gateway, "a", micros(31), "").await);
    ledger::record_cost(gateway, "a", micros(30), "")
        .await
        .unwrap();
    ledger::record_simulated_pay(gateway, "root", micros(5), "", None)
        .await
        .unwrap();
    assert!(
        ledger::fund(gateway, "root", micros(1), "", None)
            .await
            .is_err()
    );
    assert!(
        ledger::delegate(gateway, "a", "c", micros(1), "", None)
            .await
            .is_err()
    );

    assert_eq!(
        ledger::balance(gateway, Account::Agent("root"))
            .await
            .unwrap(),
        65
    );
    assert_eq!(
        ledger::balance(gateway, Account::Agent("a")).await.unwrap(),
        0
    );
    assert_eq!(
        ledger::balance(gateway, Account::Funding).await.unwrap(),
        -100
    );
    assert_eq!(ledger::spending(gateway).await.unwrap().spent_micros, 30);
    assert_eq!(assert_balanced(&books.owner).await, 5);
}

#[sqlx::test(migrations = false)]
async fn names_planted_in_a_session_change_nothing(pool: PgPool) {
    let books = tree(pool).await;
    let gateway = session(&books.owner, AS_GATEWAY).await;
    let steward = session(&books.owner, AS_STEWARD).await;
    ok(&gateway, SHADOW).await;
    ok(&steward, SHADOW).await;

    assert_ledger_works(&books, &gateway, &steward).await;

    let untouched: (i64, i64) = sqlx::query_as(
        "select sum(balance_micros)::int8, (select count(*) from pg_temp.ledger_transaction)
           from pg_temp.ledger_account",
    )
    .fetch_one(&gateway)
    .await
    .unwrap();
    assert_eq!(untouched, (2_000_000, 1));
}
