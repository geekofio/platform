//! Money moved under an action inside a caller's transaction moves once.

#[path = "common/action.rs"]
mod acts;
#[path = "common/ledger.rs"]
mod books;
mod common;

use acts::*;
use books::*;
use geekofio_store::action::{ActionId, Caller};
use geekofio_store::ledger::{self, LedgerError, Written};
use geekofio_store::{StoreError, Transaction, transaction};
use sqlx::PgPool;

const AGENT: Caller<'_> = Caller::Agent("root");

async fn open(pool: &PgPool) -> Transaction {
    transaction(pool).await.unwrap()
}

async fn down(
    open: &mut Transaction,
    amount: i64,
    action: ActionId,
) -> Result<Written, LedgerError> {
    ledger::delegate_in(open, "root", "a", micros(amount), "", Some(action)).await
}

async fn back(open: &mut Transaction, action: ActionId) -> Result<Written, LedgerError> {
    ledger::give_back_in(open, "a", "root", micros(1), "", Some(action)).await
}

async fn pay(open: &mut Transaction, action: ActionId) -> Result<Written, LedgerError> {
    ledger::record_simulated_pay_in(open, "root", micros(1), "", Some(action)).await
}

/// Each movement the gateway makes, under an action of its own, twice.
async fn gateway_movements(open: &mut Transaction, ids: [ActionId; 3], first: Written) {
    let [given, returned, paid] = ids;
    for expected in [first, Written::Before] {
        // All that the account holds, so a second insert could not be paid for.
        assert_eq!(down(open, 100, given).await.unwrap(), expected);
    }
    for expected in [first, Written::Before] {
        assert_eq!(back(open, returned).await.unwrap(), expected);
    }
    for expected in [first, Written::Before] {
        assert_eq!(pay(open, paid).await.unwrap(), expected);
    }
}

#[sqlx::test(migrations = false)]
async fn a_repeat_moves_nothing_in_the_same_transaction_or_a_later_one(pool: PgPool) {
    let books = funded(pool).await;
    let mut ids = Vec::new();
    for name in ["down", "back", "pay"] {
        ids.push(begun(&books.gateway, AGENT, name).await);
    }
    let ids = [ids[0], ids[1], ids[2]];

    let mut first = open(&books.gateway).await;
    gateway_movements(&mut first, ids, Written::Now).await;
    // The transaction is still usable after the repeats.
    let cost = ledger::record_cost_in(&mut first, "a", micros(1), "").await;
    cost.unwrap();
    first.commit().await.unwrap();

    let mut second = open(&books.gateway).await;
    gateway_movements(&mut second, ids, Written::Before).await;
    second.commit().await.unwrap();

    assert_eq!(assert_balanced(&books.owner).await, 5);
    for (name, holds) in [("root", 0), ("a", 98), ("simulated_pay", 1), ("cost", 1)] {
        assert_eq!(held(&books.owner, name).await, holds, "{name}");
    }
}

#[sqlx::test(migrations = false)]
async fn the_stewards_funding_repeats_the_same_way(pool: PgPool) {
    let books = tree(pool).await;
    let action = begun(&books.steward, Caller::Steward, "k").await;
    let mut answers = Vec::new();

    for _ in 0..2 {
        let mut open = open(&books.steward).await;
        for _ in 0..2 {
            let funded = ledger::fund_in(&mut open, "root", micros(10), "", Some(action)).await;
            answers.push(funded.unwrap());
        }
        open.commit().await.unwrap();
    }

    use Written::{Before, Now};
    assert_eq!(answers, [Now, Before, Before, Before]);
    assert_eq!(held(&books.owner, "root").await, 10);
}

#[sqlx::test(migrations = false)]
async fn without_an_action_every_call_moves_the_money(pool: PgPool) {
    let books = funded(pool).await;
    let mut open = open(&books.gateway).await;

    for _ in 0..2 {
        let given = ledger::delegate_in(&mut open, "root", "a", micros(10), "", None).await;
        assert_eq!(given.unwrap(), Written::Now);
    }
    open.commit().await.unwrap();

    assert_eq!(held(&books.owner, "a").await, 20);
}

#[sqlx::test(migrations = false)]
async fn another_movement_under_the_action_spoils_the_transaction(pool: PgPool) {
    let books = funded(pool).await;
    let action = begun(&books.gateway, AGENT, "k").await;
    let mut open = open(&books.gateway).await;
    down(&mut open, 10, action).await.unwrap();

    let other = down(&mut open, 11, action).await;

    assert!(
        matches!(other, Err(LedgerError::ActionMismatch)),
        "{other:?}"
    );
    let commit = open.commit().await;
    assert!(matches!(commit, Err(StoreError::Spoiled)), "{commit:?}");
    assert_eq!(held(&books.owner, "root").await, 100);
}

#[sqlx::test(migrations = false)]
async fn an_action_that_was_never_begun_moves_nothing(pool: PgPool) {
    let books = funded(pool).await;
    let mut open = open(&books.gateway).await;

    let given = down(&mut open, 1, ActionId(99)).await;

    assert!(
        matches!(given, Err(LedgerError::UnknownAction)),
        "{given:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn two_transactions_racing_one_action_leave_one_movement(pool: PgPool) {
    let books = funded(pool).await;
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    ledger::delegate(&books.gateway, "root", "a", micros(10), "", None)
        .await
        .unwrap();

    // The three wait on different things once inserted, so each is raced.
    for kind in ["down", "back", "pay"] {
        let action = begun(&books.gateway, AGENT, kind).await;
        let ask = async |open: &mut Transaction| match kind {
            "down" => down(open, 1, action).await,
            "back" => back(open, action).await,
            _ => pay(open, action).await,
        };
        let mut first = open(&callers).await;
        let mut second = open(&callers).await;
        assert_eq!(ask(&mut first).await.unwrap(), Written::Now);

        let commit = async {
            until_blocked(&books.owner).await;
            first.commit().await.unwrap();
        };
        let (beside, ()) = tokio::join!(ask(&mut second), commit);

        assert_eq!(beside.unwrap(), Written::Before, "{kind}");
        second.commit().await.unwrap();
    }

    // The funding, the delegation above and one row for each race.
    assert_eq!(assert_balanced(&books.owner).await, 5);
}

#[sqlx::test(migrations = false)]
async fn a_second_transaction_moves_the_money_if_the_first_rolls_back(pool: PgPool) {
    let books = funded(pool).await;
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;
    let action = begun(&books.gateway, AGENT, "k").await;
    let mut first = open(&callers).await;
    let mut second = open(&callers).await;
    down(&mut first, 1, action).await.unwrap();

    let rollback = async {
        until_blocked(&books.owner).await;
        first.rollback().await.unwrap();
    };
    let (beside, ()) = tokio::join!(down(&mut second, 1, action), rollback);

    assert_eq!(beside.unwrap(), Written::Now);
    second.commit().await.unwrap();
    assert_eq!(held(&books.owner, "a").await, 1);
}
