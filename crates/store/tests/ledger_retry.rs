//! Money moved under an action moves once, however often it is asked for.

#[path = "common/action.rs"]
mod acts;
#[path = "common/ledger.rs"]
mod books;
mod common;

use acts::*;
use books::*;
use geekofio_store::action::{ActionId, Caller};
use geekofio_store::ledger::{self, LedgerError, Written};
use sqlx::PgPool;

const AGENT: Caller<'_> = Caller::Agent("root");

fn assert_mismatch(result: Result<Written, LedgerError>) {
    assert!(
        matches!(result, Err(LedgerError::ActionMismatch)),
        "{result:?}"
    );
}

fn under(kind: &str, from: &str, to: &str, action: ActionId) -> String {
    format!(
        "insert into geekofio.ledger_transaction
             (kind, from_account_id, to_account_id, amount_micros, memo, action_id)
         values ('{kind}', {}, {}, 1, '', {})",
        id(from),
        id(to),
        action.0
    )
}

#[sqlx::test(migrations = false)]
async fn a_repeat_under_one_action_moves_the_money_once(pool: PgPool) {
    let books = tree(pool).await;
    let (gateway, steward) = (&books.gateway, &books.steward);
    let funding = Some(begun(steward, Caller::Steward, "fund").await);
    let mut ids = Vec::new();
    for name in ["delegate", "return", "pay"] {
        ids.push(Some(begun(gateway, AGENT, name).await));
    }
    let (down, back, pay) = (ids[0], ids[1], ids[2]);

    for expected in [Written::Now, Written::Before, Written::Before] {
        let owner = &books.owner;
        let funded = ledger::fund(owner, "root", micros(100), "month", funding).await;
        assert_eq!(funded.unwrap(), expected);
        // All that the account holds, so a repeat could not be paid for twice.
        let given = ledger::delegate(gateway, "root", "a", micros(100), "task", down).await;
        assert_eq!(given.unwrap(), expected);
        let returned = ledger::give_back(gateway, "a", "root", micros(30), "unused", back).await;
        assert_eq!(returned.unwrap(), expected);
        let paid = ledger::record_simulated_pay(gateway, "root", micros(30), "pay", pay).await;
        assert_eq!(paid.unwrap(), expected);
        for (name, holds) in [
            ("funding", -100),
            ("root", 0),
            ("a", 70),
            ("simulated_pay", 30),
        ] {
            assert_eq!(held(gateway, name).await, holds, "{name}");
        }
    }
    assert_eq!(assert_balanced(&books.owner).await, 4);
}

#[sqlx::test(migrations = false)]
async fn without_an_action_every_call_moves_the_money(pool: PgPool) {
    let books = funded(pool).await;

    for _ in 0..2 {
        let given = ledger::delegate(&books.gateway, "root", "a", micros(10), "", None).await;
        assert_eq!(given.unwrap(), Written::Now);
    }

    assert_eq!(held(&books.gateway, "a").await, 20);
}

#[sqlx::test(migrations = false)]
async fn a_repeat_answers_the_same_after_the_receiver_may_no_longer_act(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    let down = Some(begun(gateway, AGENT, "down").await);
    ledger::delegate(gateway, "root", "a", micros(10), "", down)
        .await
        .unwrap();
    ok(
        &books.owner,
        "insert into geekofio.agent_retirement (agent_id)
         select id from geekofio.agent where uid = 'a'",
    )
    .await;

    let again = ledger::delegate(gateway, "root", "a", micros(10), "", down).await;
    assert_eq!(again.unwrap(), Written::Before);
    let fresh = ledger::delegate(gateway, "root", "a", micros(10), "", None).await;
    assert!(matches!(fresh, Err(LedgerError::Inactive)), "{fresh:?}");
}

#[sqlx::test(migrations = false)]
async fn another_movement_out_of_the_same_account_is_refused(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    let action = Some(begun(gateway, AGENT, "k").await);
    ledger::delegate(gateway, "root", "a", micros(10), "task", action)
        .await
        .unwrap();

    assert_mismatch(ledger::delegate(gateway, "root", "a", micros(11), "task", action).await);
    assert_mismatch(ledger::delegate(gateway, "root", "c", micros(10), "task", action).await);
    assert_mismatch(ledger::delegate(gateway, "root", "a", micros(10), "other", action).await);
    assert_mismatch(
        ledger::record_simulated_pay(gateway, "root", micros(10), "task", action).await,
    );

    assert_eq!(held(gateway, "root").await, 90);
    assert_eq!(assert_balanced(&books.owner).await, 2);
}

/// The same accounts, amount and memo ask for a `delegate` one way and a `return` the other.
#[sqlx::test(migrations = false)]
async fn the_other_kind_between_the_same_accounts_is_refused(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    let given = Some(begun(gateway, AGENT, "given").await);
    let taken = Some(begun(gateway, AGENT, "taken").await);

    ledger::delegate(gateway, "root", "a", micros(10), "", given)
        .await
        .unwrap();
    assert_mismatch(ledger::give_back(gateway, "root", "a", micros(10), "", given).await);
    ledger::give_back(gateway, "a", "root", micros(10), "", taken)
        .await
        .unwrap();
    assert_mismatch(ledger::delegate(gateway, "a", "root", micros(10), "", taken).await);

    assert_eq!(assert_balanced(&books.owner).await, 3);
}

#[sqlx::test(migrations = false)]
async fn one_action_moves_money_out_of_each_account_once(pool: PgPool) {
    let books = funded(pool).await;
    let gateway = &books.gateway;
    let action = Some(begun(gateway, AGENT, "k").await);

    // Three accounts, one of them a system account, each with the same amount and memo.
    for expected in [Written::Now, Written::Before] {
        let down = ledger::delegate(gateway, "root", "a", micros(10), "", action).await;
        assert_eq!(down.unwrap(), expected);
        let lower = ledger::delegate(gateway, "a", "b", micros(10), "", action).await;
        assert_eq!(lower.unwrap(), expected);
        let funded = ledger::fund(&books.owner, "other", micros(10), "", action).await;
        assert_eq!(funded.unwrap(), expected);
    }

    assert_eq!(assert_balanced(&books.owner).await, 4);
}

#[sqlx::test(migrations = false)]
async fn an_action_that_was_never_begun_moves_nothing(pool: PgPool) {
    let books = funded(pool).await;

    let never = Some(ActionId(99));
    let given = ledger::delegate(&books.gateway, "root", "a", micros(1), "", never).await;

    assert!(
        matches!(given, Err(LedgerError::UnknownAction)),
        "{given:?}"
    );
    assert_eq!(assert_balanced(&books.owner).await, 1);
}

/// What a `delegate` answers while another session writes `first` under the same action in a
/// transaction that then ends.
async fn behind(books: &Books, first: String, action: ActionId) -> Result<Written, LedgerError> {
    let mut holder = books.gateway.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(first))
        .execute(&mut *holder)
        .await
        .unwrap();
    let second = pool_of(&books.owner, AS_GATEWAY, 1).await;
    let end = async {
        until_blocked(&books.owner).await;
        holder.commit().await.unwrap();
    };
    let ask = ledger::delegate(&second, "root", "a", micros(1), "", Some(action));
    tokio::join!(ask, end).0
}

#[sqlx::test(migrations = false)]
async fn a_call_beside_the_one_that_writes_answers_before(pool: PgPool) {
    let books = funded(pool).await;
    let action = begun(&books.gateway, AGENT, "k").await;
    let first = under("delegate", "root", "a", action);

    let second = behind(&books, first, action).await;

    assert_eq!(second.unwrap(), Written::Before);
    assert_eq!(held(&books.gateway, "a").await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_call_beside_one_that_writes_something_else_is_refused(pool: PgPool) {
    let books = funded(pool).await;
    let action = begun(&books.gateway, AGENT, "k").await;
    let first = under("delegate", "root", "c", action);

    let second = behind(&books, first, action).await;

    assert_mismatch(second);
    assert_eq!(held(&books.gateway, "a").await, 0);
}

#[sqlx::test(migrations = false)]
async fn two_calls_racing_under_one_action_move_the_money_once(pool: PgPool) {
    let books = tree(pool).await;
    ledger::fund(&books.owner, "root", micros(100), "", None)
        .await
        .unwrap();
    let callers = pool_of(&books.owner, AS_GATEWAY, 2).await;

    for round in 0..50 {
        let action = Some(begun(&books.gateway, AGENT, &format!("k{round}")).await);
        let ask = || ledger::delegate(&callers, "root", "a", micros(1), "", action);
        let (first, second) = tokio::join!(ask(), ask());

        let mut answers = [first.unwrap(), second.unwrap()];
        answers.sort_by_key(|written| *written == Written::Before);
        assert_eq!(answers, [Written::Now, Written::Before], "round {round}");
        assert_eq!(held(&books.gateway, "a").await, round + 1);
    }
}
