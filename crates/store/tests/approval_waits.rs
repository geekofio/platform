//! How long an approval write waits on another writer, and what it is told.

mod common;

use std::time::{Duration, Instant};

use common::approval::*;
use common::{DAY, migrate, run, session};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim};
use sqlx::PgPool;

const APPROVE: &str = "insert into geekofio.approval_decision (request_id, approved, digest)
    select id, true, digest from geekofio.approval_request where id = $1";
const USE: &str = "insert into geekofio.approval_use (request_id) values ($1)";

const LIMIT: Duration = Duration::from_secs(60);

/// The wait is past the 5 seconds other writes get, and it ends.
fn assert_waited(started: Instant) {
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(14), "{waited:?}");
}

async fn lock_timeout(pool: &PgPool) -> String {
    sqlx::query_scalar("select current_setting('lock_timeout')")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn a_claim_does_not_wait_for_ever(pool: PgPool) {
    migrate(&pool).await;
    let (action, gateway) = (publish(), session(&pool, AS_GATEWAY).await);
    let id = file(&pool, &action).await;
    answer(&pool, id, true).await;
    let before = lock_timeout(&gateway).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(USE)
        .bind(id.0)
        .execute(&mut *holder)
        .await
        .unwrap();

    let started = Instant::now();
    let outcome = tokio::time::timeout(LIMIT, claim(&gateway, id, &action))
        .await
        .expect("a claim waited without a limit");

    assert!(
        matches!(outcome, Claim::Unreadable(StoreError::ApprovalBusy)),
        "{outcome:?}"
    );
    assert_waited(started);
    holder.rollback().await.unwrap();
    assert_eq!(uses(&pool).await, 0);
    let outcome = claim(&gateway, id, &action).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    // The limit ends with the claim's own transaction.
    assert_eq!(lock_timeout(&gateway).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_decision_does_not_wait_for_ever(pool: PgPool) {
    migrate(&pool).await;
    let steward = session(&pool, AS_STEWARD).await;
    let id = file(&pool, &publish()).await;
    let digest = digest_of(&pool, id).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(APPROVE)
        .bind(id.0)
        .execute(&mut *holder)
        .await
        .unwrap();

    let started = Instant::now();
    let refused = tokio::time::timeout(LIMIT, approval::decide(&steward, id, true, &digest))
        .await
        .expect("a decision waited without a limit");

    assert!(
        matches!(refused, Err(StoreError::ApprovalBusy)),
        "{refused:?}"
    );
    assert_waited(started);
    holder.rollback().await.unwrap();
    approval::decide(&steward, id, true, &digest).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_request_does_not_wait_for_ever(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.approval_request in exclusive mode")
        .execute(&mut *holder)
        .await
        .unwrap();

    let started = Instant::now();
    let action = publish();
    let proposal = action.proposal();
    let refused = tokio::time::timeout(LIMIT, approval::request(&gateway, &proposal, DAY))
        .await
        .expect("a request waited without a limit");

    assert!(
        matches!(refused, Err(StoreError::ApprovalBusy)),
        "{refused:?}"
    );
    assert_waited(started);
    holder.rollback().await.unwrap();
    assert_happy_path(&pool).await;
}

/// Under a stricter level the second claim would fail to serialize.
#[sqlx::test(migrations = false)]
async fn a_claim_that_loses_to_another_is_told_so_in_a_serializable_session(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();
    let id = file(&pool, &action).await;
    answer(&pool, id, true).await;
    let gateway = session(
        &pool,
        "set role geekofio_gateway; set default_transaction_isolation = serializable",
    )
    .await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query(USE)
        .bind(id.0)
        .execute(&mut *holder)
        .await
        .unwrap();

    let release = async {
        run(&pool, "select pg_sleep(1)").await;
        holder.commit().await.unwrap();
    };
    let (outcome, ()) = tokio::join!(claim(&gateway, id, &action), release);

    assert!(matches!(outcome, Claim::AlreadyUsed), "{outcome:?}");
    assert_eq!(uses(&pool).await, 1);
}
