//! Holding and ending an action inside a transaction, the right to act on a key, and where an
//! approval stands.

#[path = "common/action.rs"]
mod acts;
#[path = "common/ledger.rs"]
mod books;
mod common;

use std::collections::HashSet;

use acts::*;
use books::*;
use common::approval::{answer, claim, expire, file, publish};
use common::audit::append;
use common::{migrate, session};
use geekofio_gateway::cedar_policy::{Context, RestrictedExpression};
use geekofio_store::action::{self, ActionError, Caller, Ending, State};
use geekofio_store::approval::{self, RequestId, Standing};
use geekofio_store::{StoreError, stop, transaction};
use sqlx::PgPool;

const AGENT: Caller<'_> = Caller::Agent("a");

#[sqlx::test(migrations = false)]
async fn a_request_stands_where_its_records_leave_it(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let steward = session(&pool, "set role geekofio_steward").await;
    let standing = async |id| approval::standing(&gateway, id).await.unwrap();

    let waiting = file(&gateway, &publish()).await;
    assert_eq!(standing(waiting).await, Standing::Pending);
    answer(&steward, waiting, true).await;
    assert_eq!(standing(waiting).await, Standing::Approved);
    let _ = claim(&gateway, waiting, &publish()).await;
    assert_eq!(standing(waiting).await, Standing::Used);
    // Its use is what counts, also once its time is over.
    expire(&pool, waiting).await;
    assert_eq!(standing(waiting).await, Standing::Used);

    let refused = file(&gateway, &publish()).await;
    answer(&steward, refused, false).await;
    assert_eq!(standing(refused).await, Standing::Refused);
    expire(&pool, refused).await;
    assert_eq!(standing(refused).await, Standing::Refused);

    let late = file(&gateway, &publish()).await;
    expire(&pool, late).await;
    assert_eq!(standing(late).await, Standing::Expired);

    let ended = file(&gateway, &publish()).await;
    answer(&steward, ended, true).await;
    stop::stop(&steward, None).await.unwrap();
    assert_eq!(standing(ended).await, Standing::Ended);

    let unknown = approval::standing(&gateway, RequestId(99)).await;
    assert!(
        matches!(unknown, Err(StoreError::Database(_))),
        "{unknown:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_held_action_is_ended_only_as_held(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let request = file(&gateway, &publish()).await;
    let sequence = append(&gateway).await.sequence;
    let held = begun(&gateway, AGENT, "held").await;
    let free = begun(&gateway, AGENT, "free").await;
    let mut open = transaction(&gateway).await.unwrap();
    action::held_in(&mut open, held, request).await.unwrap();
    open.commit().await.unwrap();
    assert_eq!(
        action::state(&gateway, held).await.unwrap(),
        State::Held(request)
    );

    for ending in [Ending::Refused, Ending::Done, Ending::Failed] {
        let mut open = transaction(&gateway).await.unwrap();
        let ended = action::end_in(&mut open, held, ending, sequence, None).await;
        assert!(matches!(ended, Err(ActionError::Held)), "{ended:?}");
        let spoiled = open.commit().await;
        assert!(matches!(spoiled, Err(StoreError::Spoiled)), "{spoiled:?}");
    }
    let mut open = transaction(&gateway).await.unwrap();
    let ended = action::end_held_in(&mut open, free, Ending::Refused, sequence, None).await;
    assert!(matches!(ended, Err(ActionError::NotHeld)), "{ended:?}");
    drop(open);
    assert_eq!(action::state(&gateway, free).await.unwrap(), State::Begun);

    let mut open = transaction(&gateway).await.unwrap();
    action::end_held_in(&mut open, held, Ending::Refused, sequence, Some("\"a\""))
        .await
        .unwrap();
    open.commit().await.unwrap();
    let expected = State::Ended {
        ending: Ending::Refused,
        sequence,
        result: Some("\"a\"".to_owned()),
    };
    assert_eq!(action::state(&gateway, held).await.unwrap(), expected);

    let next = append(&gateway).await.sequence;
    let mut open = transaction(&gateway).await.unwrap();
    action::end_in(&mut open, free, Ending::Done, next, None)
        .await
        .unwrap();
    open.commit().await.unwrap();
}

/// The holder sits idle in a transaction for as long as its call runs.
#[sqlx::test(migrations = false)]
async fn a_server_s_own_timeouts_do_not_take_the_key_back(pool: PgPool) {
    migrate(&pool).await;
    let one = session(
        &pool,
        "set idle_in_transaction_session_timeout = '200ms';
         set transaction_timeout = '200ms'",
    )
    .await;
    let two = session(&pool, AS_GATEWAY).await;
    let held = action::enter(&one, AGENT, &key("k")).await.unwrap();
    let mut held = held.unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(600)).await;

    assert!(held.is_live().await);
    let other = action::enter(&two, AGENT, &key("k")).await.unwrap();
    assert!(other.is_none());
    held.release().await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_right_whose_connection_is_gone_says_so(pool: PgPool) {
    migrate(&pool).await;
    let one = session(&pool, AS_GATEWAY).await;
    let held = action::enter(&one, AGENT, &key("k")).await.unwrap();
    let mut held = held.unwrap();
    assert!(held.is_live().await);

    end_holders(&pool).await;

    assert!(!held.is_live().await);
    // Releasing asks the server, so it cannot pass over a connection that is gone.
    let released = held.release().await;
    assert!(
        matches!(released, Err(ActionError::Database(_))),
        "{released:?}"
    );
}

#[test]
fn a_digest_is_of_its_action_resource_and_parameters() {
    let parameters = |micros| {
        let amount = RestrictedExpression::new_long(micros);
        Context::from_pairs([("amountMicros".to_owned(), amount)]).unwrap()
    };
    let digest =
        |name, resource, micros| action::digest(name, resource, &parameters(micros)).unwrap();
    let digests = [
        digest("fundSubordinate", "a", 1),
        digest("retireSubordinate", "a", 1),
        digest("fundSubordinate", "b", 1),
        digest("fundSubordinate", "a", 2),
    ];

    assert_eq!(digest("fundSubordinate", "a", 1), digests[0]);
    let distinct: HashSet<_> = digests.iter().collect();
    assert_eq!(distinct.len(), digests.len());
    for one in digests {
        assert!(one.iter().any(|byte| *byte != one[0]), "{one:?}");
    }
}

/// Ends the sessions that hold an advisory lock, and returns once they are gone.
async fn end_holders(pool: &PgPool) {
    let holders = "from pg_locks where locktype = 'advisory'
                    and database = (select oid from pg_database where datname = current_database())";
    let ended: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(pg_terminate_backend(pid, 5000)) {holders}"
    )))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(ended, 1);
}

#[sqlx::test(migrations = false)]
async fn a_key_is_acted_on_by_one_at_a_time(pool: PgPool) {
    migrate(&pool).await;
    let one = session(&pool, AS_GATEWAY).await;
    let two = session(&pool, AS_GATEWAY).await;
    let enter =
        async |pool, caller, name: &str| action::enter(pool, caller, &key(name)).await.unwrap();

    let entered = enter(&one, AGENT, "k").await.unwrap();
    assert!(enter(&two, AGENT, "k").await.is_none());
    // Another key, and another caller's.
    for (caller, name) in [(AGENT, "l"), (Caller::Agent("b"), "k")] {
        enter(&two, caller, name)
            .await
            .unwrap()
            .release()
            .await
            .unwrap();
    }

    entered.release().await.unwrap();
    assert!(enter(&two, AGENT, "k").await.is_some());
}
