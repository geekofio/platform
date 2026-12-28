//! Expiry is judged by the clock at the moment a row is written and committed, however long
//! the statement or its transaction has waited.

mod common;

use common::approval::*;
use common::{DAY, code, migrate, run, session};
use geekofio_store::StoreError;
use geekofio_store::approval::{self, Claim, RequestId};
use sqlx::PgPool;

const APPROVE: &str = "insert into geekofio.approval_decision (request_id, approved, digest)
    select id, true, digest from geekofio.approval_request where id = $1";
const DECISION_LATE: &str = "approval_decision_before_expiry";
const USE_LATE: &str = "approval_use_approved";

const USE: &str = "insert into geekofio.approval_use (request_id) values ($1)";

/// Leaves a request a few seconds, counted from here.
async fn expire_soon(pool: &PgPool) {
    run(
        pool,
        "update geekofio.approval_request set expires_at = now() + interval '5 seconds'",
    )
    .await;
}

fn constraint(error: &sqlx::Error) -> Option<&str> {
    error.as_database_error()?.constraint()
}

async fn pid(session: &PgPool) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(session)
        .await
        .unwrap()
}

/// Returns once the session `waiter` waits on another's transaction, then lets the request
/// expire.
async fn expire_while_blocked(pool: &PgPool, waiter: i32) {
    let mut blocked = false;
    for _ in 0..80 {
        blocked = sqlx::query_scalar(
            "select exists (select from pg_locks l join pg_stat_activity a on a.pid = l.pid
                             where not l.granted and l.locktype = 'transactionid'
                               and a.datname = current_database() and a.pid = $1)
                and (select bool_and(expires_at > clock_timestamp())
                       from geekofio.approval_request)",
        )
        .bind(waiter)
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(blocked, "nothing waited before the request expired");
    run(pool, "select pg_sleep(6)").await;
}

#[sqlx::test(migrations = false)]
async fn a_claim_that_waits_past_expiry_on_another_use_is_not_approved(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();
    let id = file(&pool, &action).await;
    answer(&pool, id, true).await;
    let holder = session(&pool, AS_GATEWAY).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let waiter = pid(&gateway).await;
    expire_soon(&pool).await;

    let mut held = holder.begin().await.unwrap();
    sqlx::query(USE)
        .bind(id.0)
        .execute(&mut *held)
        .await
        .unwrap();
    let release = async {
        expire_while_blocked(&pool, waiter).await;
        held.rollback().await.unwrap();
    };
    let (outcome, ()) = tokio::join!(claim(&gateway, id, &action), release);

    assert!(matches!(outcome, Claim::Expired), "{outcome:?}");
    assert_eq!(uses(&pool).await, 0);
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_decision_that_waits_past_expiry_on_another_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let id = file(&pool, &publish()).await;
    let digest = digest_of(&pool, id).await;
    let holder = session(&pool, AS_STEWARD).await;
    let steward = session(&pool, AS_STEWARD).await;
    let waiter = pid(&steward).await;
    expire_soon(&pool).await;

    let mut held = holder.begin().await.unwrap();
    sqlx::query(APPROVE)
        .bind(id.0)
        .execute(&mut *held)
        .await
        .unwrap();
    let release = async {
        expire_while_blocked(&pool, waiter).await;
        held.rollback().await.unwrap();
    };
    let (outcome, ()) = tokio::join!(approval::decide(&steward, id, true, &digest), release);

    assert!(
        matches!(&outcome, Err(StoreError::Database(e)) if constraint(e) == Some(DECISION_LATE)),
        "{outcome:?}"
    );
    let decisions: i64 = sqlx::query_scalar("select count(*) from geekofio.approval_decision")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(decisions, 0);
    assert_happy_path(&pool).await;
}

/// Each row goes in while the request is current and is committed after it has expired.
#[sqlx::test(migrations = false)]
async fn a_row_committed_after_expiry_is_refused(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let undecided = file(&gateway, &publish()).await;
    let approved = file(&gateway, &publish()).await;
    answer(&steward, approved, true).await;

    for (session, sql, id, late) in [
        (&steward, APPROVE, undecided, DECISION_LATE),
        (&gateway, USE, approved, USE_LATE),
    ] {
        expire_soon(&pool).await;
        let mut transaction = session.begin().await.unwrap();
        sqlx::query(sql)
            .bind(id.0)
            .execute(&mut *transaction)
            .await
            .expect(sql);
        sqlx::query("select pg_sleep(6)")
            .execute(&mut *transaction)
            .await
            .unwrap();
        let error = transaction.commit().await.expect_err(sql);
        assert_eq!(code(&error).as_deref(), Some("23514"), "{error}");
        assert_eq!(constraint(&error), Some(late), "{error}");
    }
    assert_eq!(uses(&pool).await, 0);
}

/// `now()` stands at the start of the transaction, before the request expires.
#[sqlx::test(migrations = false)]
async fn a_transaction_left_open_past_expiry_can_neither_decide_nor_use(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let undecided = file(&gateway, &publish()).await;
    let approved = file(&gateway, &publish()).await;
    answer(&steward, approved, true).await;

    for (session, sql, id, late) in [
        (&steward, APPROVE, undecided, DECISION_LATE),
        (&gateway, USE, approved, USE_LATE),
    ] {
        expire_soon(&pool).await;
        let mut transaction = session.begin().await.unwrap();
        sqlx::query("select pg_sleep(6)")
            .execute(&mut *transaction)
            .await
            .unwrap();
        let error = sqlx::query(sql)
            .bind(id.0)
            .execute(&mut *transaction)
            .await
            .expect_err(sql);
        assert_eq!(constraint(&error), Some(late), "{error}");
    }
}

/// Holds the request table until the request has expired.
#[sqlx::test(migrations = false)]
async fn expiry_is_judged_after_waiting_for_a_lock(pool: PgPool) {
    migrate(&pool).await;
    let action = publish();
    let gateway = session(&pool, AS_GATEWAY).await;
    // Prepares the claim's statement, which would otherwise wait for the lock too.
    let warm = claim(&gateway, RequestId(0), &action).await;
    assert!(matches!(warm, Claim::Unknown), "{warm:?}");

    let id = approval::request(&pool, &action.proposal(), DAY)
        .await
        .unwrap();
    answer(&pool, id, true).await;
    expire_soon(&pool).await;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.approval_request in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let release = async {
        sqlx::query("select pg_sleep(6)")
            .execute(&mut *lock)
            .await
            .unwrap();
        lock.commit().await.unwrap();
    };
    let (outcome, ()) = tokio::join!(claim(&gateway, id, &action), release);

    assert!(matches!(outcome, Claim::Expired), "{outcome:?}");
    assert_happy_path(&pool).await;
}

/// Replica mode skips ordinary triggers. The owner can set it, and neither role can.
#[sqlx::test(migrations = false)]
async fn the_triggers_fire_for_a_replica_session(pool: PgPool) {
    migrate(&pool).await;
    let replica = session(&pool, "set session_replication_role = replica").await;
    let undecided = file(&pool, &publish()).await;
    let unapproved = file(&pool, &publish()).await;
    let approved = file(&pool, &publish()).await;
    answer(&pool, approved, true).await;

    // The same two statements go in while the request is current and approved.
    for (sql, id) in [(APPROVE, unapproved), (USE, approved)] {
        let mut transaction = replica.begin().await.unwrap();
        sqlx::query(sql)
            .bind(id.0)
            .execute(&mut *transaction)
            .await
            .expect(sql);
        transaction.rollback().await.unwrap();
    }

    let error = sqlx::query(USE)
        .bind(unapproved.0)
        .execute(&replica)
        .await
        .expect_err(USE);
    assert_eq!(constraint(&error), Some(USE_LATE), "{error}");

    // Committed late, which only the deferred triggers see.
    for (sql, id, late) in [
        (APPROVE, undecided, DECISION_LATE),
        (USE, approved, USE_LATE),
    ] {
        expire_soon(&pool).await;
        let mut transaction = replica.begin().await.unwrap();
        sqlx::query(sql)
            .bind(id.0)
            .execute(&mut *transaction)
            .await
            .expect(sql);
        sqlx::query("select pg_sleep(6)")
            .execute(&mut *transaction)
            .await
            .unwrap();
        let error = transaction.commit().await.expect_err(sql);
        assert_eq!(constraint(&error), Some(late), "{error}");
    }

    // Inserted late, so the statement itself is refused.
    for (sql, id, late) in [
        (APPROVE, undecided, DECISION_LATE),
        (USE, approved, USE_LATE),
    ] {
        let mut transaction = replica.begin().await.unwrap();
        let error = sqlx::query(sql)
            .bind(id.0)
            .execute(&mut *transaction)
            .await
            .expect_err(sql);
        assert_eq!(constraint(&error), Some(late), "{error}");
    }
    assert_eq!(uses(&pool).await, 0);
}
