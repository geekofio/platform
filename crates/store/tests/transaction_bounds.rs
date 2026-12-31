//! What a caller's transaction may wait for and hold, and for how long.

#[path = "common/agents.rs"]
mod agent;
#[path = "common/ledger.rs"]
mod books;
mod common;
#[path = "common/transaction.rs"]
mod shared;

use std::time::{Duration, Instant};

use agent::{text, uid};
use books::{AS_GATEWAY, micros};
use common::any::agents;
use common::approval::{answer, file, publish};
use common::audit::{append, count};
use common::{code, session};
use geekofio_store::approval::{self, Claim};
use geekofio_store::ledger;
use geekofio_store::{StoreError, stop};
use shared::{active, begin, done_in, funded, held, propose};
use sqlx::PgPool;

const A_WHILE: Duration = Duration::from_millis(200);
/// Longer than any bounded wait.
const NO_END: Duration = Duration::from_secs(15);

#[sqlx::test(migrations = false)]
async fn a_transaction_has_its_bounds(pool: PgPool) {
    let books = funded(pool).await;
    let mut open = begin(&books.gateway).await;

    let bounds: (String, String, String, String) = sqlx::query_as(
        "select current_setting('lock_timeout'),
                current_setting('idle_in_transaction_session_timeout'),
                current_setting('transaction_timeout'),
                current_setting('transaction_isolation')",
    )
    .fetch_one(&mut *open)
    .await
    .unwrap();

    let wanted = ["5s", "3s", "10s", "read committed"].map(str::to_owned);
    assert_eq!(bounds, wanted.into());
}

#[sqlx::test(migrations = false)]
async fn a_filing_waits_longer_for_a_lock_and_has_no_bound_on_the_whole(pool: PgPool) {
    let books = funded(pool).await;
    let mut open = approval::filing(&books.gateway).await.unwrap();

    let bounds: (String, String, String, String) = sqlx::query_as(
        "select current_setting('lock_timeout'),
                current_setting('idle_in_transaction_session_timeout'),
                current_setting('transaction_timeout'),
                current_setting('transaction_isolation')",
    )
    .fetch_one(&mut *open)
    .await
    .unwrap();

    let wanted = ["15s", "3s", "0", "read committed"].map(str::to_owned);
    assert_eq!(bounds, wanted.into());
}

#[sqlx::test(migrations = false)]
async fn an_append_behind_another_gives_up(pool: PgPool) {
    let books = funded(pool).await;
    let other = session(&books.owner, AS_GATEWAY).await;
    let mut first = begin(&books.gateway).await;
    done_in(&mut first).await.unwrap();
    let mut second = begin(&other).await;

    // The first is kept from idling, so that only the second's patience ends the wait.
    let busy = async {
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            sqlx::query("select 1").execute(&mut *first).await.unwrap();
        }
    };
    let append = tokio::time::timeout(NO_END, done_in(&mut second));
    let (waited, ()) = tokio::join!(append, busy);

    let waited = waited.expect("the wait had no end");
    assert!(matches!(waited, Err(StoreError::Busy)), "{waited:?}");
    first.commit().await.unwrap();
    assert_eq!(count(&books.owner).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_held_approval_queue_is_reported_as_busy(pool: PgPool) {
    let books = funded(pool).await;
    let action = publish();
    let id = file(&books.gateway, &action).await;
    answer(&books.steward, id, true).await;
    let other = session(&books.owner, AS_GATEWAY).await;
    let mut owner = books.owner.begin().await.unwrap();
    sqlx::raw_sql("lock table geekofio.approval_request, geekofio.approval_use in exclusive mode")
        .execute(&mut *owner)
        .await
        .unwrap();
    let mut filing = begin(&books.gateway).await;
    let mut claiming = begin(&other).await;

    let proposal = action.proposal();
    let waits = async {
        tokio::join!(
            approval::request_in(&mut filing, &proposal, common::DAY),
            approval::claim_in(&mut claiming, id, &proposal),
        )
    };
    let waited = tokio::time::timeout(NO_END, waits).await;
    let (filed, claimed) = waited.expect("the wait had no end");

    assert!(matches!(filed, Err(StoreError::ApprovalBusy)), "{filed:?}");
    assert!(
        matches!(claimed, Claim::Unreadable(StoreError::ApprovalBusy)),
        "{claimed:?}"
    );
}

/// Statements a second or two apart, so that neither other bound ends it.
#[sqlx::test(migrations = false)]
async fn a_transaction_held_too_long_is_ended_and_lets_go(pool: PgPool) {
    let books = funded(pool).await;
    let mut open = begin(&books.gateway).await;
    let started = Instant::now();
    done_in(&mut open).await.unwrap();

    let ended = loop {
        let slept = sqlx::query("select pg_sleep(2)").execute(&mut *open).await;
        match slept {
            Ok(_) if started.elapsed() < Duration::from_secs(20) => {}
            other => break other,
        }
    };

    let error = ended.expect_err("the transaction was never ended");
    // transaction_timeout
    assert_eq!(code(&error).as_deref(), Some("25P04"), "{error}");
    let lasted = started.elapsed();
    assert!(lasted >= Duration::from_secs(9), "{lasted:?}");
    let other = session(&books.owner, AS_GATEWAY).await;
    let next = append(&other).await;
    assert_eq!(next.sequence, 0);
    let committed = open.commit().await;
    assert!(committed.is_err(), "{committed:?}");
}

/// A retirement that returns money retires first. Each side is made to wait for the other in
/// turn, and both commit.
#[sqlx::test(migrations = false)]
async fn retiring_and_then_returning_runs_beside_creating(pool: PgPool) {
    let books = funded(pool).await;
    let (boss, peer) = (text("boss"), text("peer"));
    ledger::delegate(&books.gateway, &boss, &peer, micros(10), "", None)
        .await
        .unwrap();
    propose(&books, "a").await;
    propose(&books, "b").await;
    let other = session(&books.owner, AS_GATEWAY).await;

    // The creation holds the registry, and the retirement waits for it.
    let mut creating = begin(&other).await;
    agents::activate_in(&mut creating, &uid("a")).await.unwrap();
    let mut retiring = begin(&books.gateway).await;
    let retire = async {
        agents::retire_in(&mut retiring, &uid("peer"))
            .await
            .unwrap();
        ledger::give_back_in(&mut retiring, &peer, &boss, micros(10), "", None)
            .await
            .unwrap();
        retiring.commit().await.unwrap();
    };
    let create = async {
        tokio::time::sleep(A_WHILE).await;
        ledger::delegate_in(&mut creating, &boss, &text("a"), micros(1), "", None)
            .await
            .unwrap();
        creating.commit().await.unwrap();
    };
    tokio::join!(retire, create);

    // The retirement holds it, and the creation waits.
    let a = text("a");
    let mut retiring = begin(&books.gateway).await;
    agents::retire_in(&mut retiring, &uid("a")).await.unwrap();
    let mut creating = begin(&other).await;
    let retire = async {
        tokio::time::sleep(A_WHILE).await;
        ledger::give_back_in(&mut retiring, &a, &boss, micros(1), "", None)
            .await
            .unwrap();
        retiring.commit().await.unwrap();
    };
    let create = async {
        agents::activate_in(&mut creating, &uid("b")).await.unwrap();
        ledger::delegate_in(&mut creating, &boss, &text("b"), micros(1), "", None)
            .await
            .unwrap();
        creating.commit().await.unwrap();
    };
    tokio::join!(retire, create);

    assert!(active(&books, "b").await);
    assert!(!active(&books, "a").await && !active(&books, "peer").await);
    assert_eq!(
        (held(&books, "boss").await, held(&books, "b").await),
        (99, 1)
    );
}

#[sqlx::test(migrations = false)]
async fn a_rolled_back_append_leaves_the_stop_and_resume_to_the_next(pool: PgPool) {
    let books = funded(pool).await;
    let id = stop::stop(&books.steward, None).await.unwrap().id;
    stop::resume(&books.steward, id, "drill").await.unwrap();

    let mut open = begin(&books.gateway).await;
    done_in(&mut open).await.unwrap();
    open.rollback().await.unwrap();
    assert_eq!(count(&books.owner).await, 0);

    append(&books.gateway).await;
    append(&books.gateway).await;

    let actions: Vec<String> =
        sqlx::query_scalar("select action from geekofio.audit_entry order by sequence")
            .fetch_all(&books.owner)
            .await
            .unwrap();
    assert_eq!(
        actions,
        [
            r#"Geekofio::Action::"stopSystem""#,
            r#"Geekofio::Action::"resumeSystem""#,
            r#"Action::"push""#,
            r#"Action::"push""#,
        ]
    );
}
