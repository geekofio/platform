//! A stop ends every approval not yet used and every request not yet decided. The current
//! charter says so in 3.3, and the pinned one predates the rule.

#[path = "common/ledger.rs"]
mod books;
mod common;

use std::time::Duration;

use books::{CHECK_VIOLATION, execute, refused, until_blocked};
use common::approval::*;
use common::{DAY, check_in, code, migrate, run, session};
use geekofio_store::approval::{self, Claim, RequestId};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::{StoreError, stop, transaction};
use sqlx::{AssertSqlSafe, PgPool};

const PERMISSION_DENIED: &str = "42501";
const STOP: &str = "insert into geekofio.steward_stop (note) values (null)";

async fn halt(pool: &PgPool) -> stop::StopId {
    stop::stop(pool, None).await.unwrap()
}

/// Ends the latest stop and renews the lease, as the steward does after a review.
async fn restart(pool: &PgPool) {
    let stopped = stop::latest(pool).await.unwrap().unwrap();
    stop::resume(pool, stopped.id, "reviewed").await.unwrap();
    check_in(pool, DAY).await;
}

async fn stop_and_restart(pool: &PgPool) {
    halt(pool).await;
    restart(pool).await;
}

fn use_of(id: RequestId) -> String {
    format!(
        "insert into geekofio.approval_use (request_id) values ({})",
        id.0
    )
}

fn decision_of(id: RequestId) -> String {
    format!(
        "insert into geekofio.approval_decision (request_id, approved, digest)
         select id, true, digest from geekofio.approval_request where id = {}",
        id.0
    )
}

async fn decisions(pool: &PgPool) -> i64 {
    sqlx::query_scalar("select count(*) from geekofio.approval_decision")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn assert_claim_ended(pool: &PgPool, id: RequestId) {
    let outcome = claim(pool, id, &publish()).await;
    assert!(matches!(outcome, Claim::Ended), "{outcome:?}");
}

async fn assert_cannot_decide(pool: &PgPool, id: RequestId, digest: &[u8; 32]) {
    for approved in [true, false] {
        let ended = approval::decide(pool, id, approved, digest).await;
        assert!(matches!(ended, Err(StoreError::ApprovalEnded)), "{ended:?}");
    }
}

fn assert_refused_by(error: &sqlx::Error, constraint: &str) {
    let by = error.as_database_error().and_then(|e| e.constraint());
    assert_eq!(by, Some(constraint), "{error}");
}

#[sqlx::test(migrations = false)]
async fn an_approval_from_before_a_stop_is_void_after_the_resume(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    check_in(&steward, DAY).await;
    let id = file(&gateway, &publish()).await;
    answer(&steward, id, true).await;

    stop_and_restart(&steward).await;

    assert!(matches!(
        lease::read(&gateway).await.state(),
        LeaseState::Current
    ));
    assert_claim_ended(&gateway, id).await;
    assert_eq!(uses(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_request_from_before_a_stop_can_never_be_decided(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, id).await;

    halt(&steward).await;
    assert!(intact(&steward).await.is_empty());
    assert_cannot_decide(&steward, id, &digest).await;

    restart(&steward).await;
    assert!(intact(&steward).await.is_empty());
    assert_cannot_decide(&steward, id, &digest).await;
    assert_claim_ended(&gateway, id).await;
    assert_eq!(decisions(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_request_filed_after_the_resume_is_approved_and_used(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let old = file(&gateway, &publish()).await;
    stop_and_restart(&steward).await;
    let new = file(&gateway, &publish()).await;

    let waiting: Vec<_> = intact(&steward).await.iter().map(|one| one.id).collect();
    assert_eq!(waiting, [new]);
    answer(&steward, new, true).await;
    let outcome = claim(&gateway, new, &publish()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    assert_claim_ended(&gateway, old).await;
    assert_eq!(uses(&pool).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_request_filed_between_two_stops_is_ended_by_the_second(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    stop_and_restart(&steward).await;
    let id = file(&gateway, &publish()).await;
    answer(&steward, id, true).await;

    halt(&steward).await;
    stop_and_restart(&steward).await;

    assert_claim_ended(&gateway, id).await;
    assert_happy_path(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_stop_leaves_what_was_already_final(pool: PgPool) {
    migrate(&pool).await;
    let used = file(&pool, &publish()).await;
    answer(&pool, used, true).await;
    let outcome = claim(&pool, used, &publish()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    let denied = file(&pool, &publish()).await;
    answer(&pool, denied, false).await;
    let stale = file(&pool, &publish()).await;
    expire(&pool, stale).await;

    stop_and_restart(&pool).await;

    let outcome = claim(&pool, used, &publish()).await;
    assert!(matches!(outcome, Claim::AlreadyUsed), "{outcome:?}");
    let outcome = claim(&pool, denied, &publish()).await;
    assert!(matches!(outcome, Claim::Refused), "{outcome:?}");
    let outcome = claim(&pool, stale, &publish()).await;
    assert!(matches!(outcome, Claim::Expired), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn a_lapse_without_a_stop_ends_nothing(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    check_in(&steward, DAY).await;
    let before = file(&gateway, &publish()).await;
    answer(&steward, before, true).await;
    let during = file(&gateway, &publish()).await;

    check_in(&steward, Duration::from_micros(1)).await;
    assert!(matches!(
        lease::read(&gateway).await.state(),
        LeaseState::Lapsed
    ));
    answer(&steward, during, true).await;
    check_in(&steward, DAY).await;

    for id in [before, during] {
        let outcome = claim(&gateway, id, &publish()).await;
        assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    }
}

#[sqlx::test(migrations = false)]
async fn nothing_is_filed_while_the_system_is_stopped(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    halt(&steward).await;

    let action = publish();
    let filed = approval::request(&gateway, &action.proposal(), DAY).await;
    assert!(matches!(filed, Err(StoreError::Stopped)), "{filed:?}");
    let mut open = transaction(&gateway).await.unwrap();
    let filed = approval::request_in(&mut open, &action.proposal(), DAY).await;
    assert!(matches!(filed, Err(StoreError::Stopped)), "{filed:?}");
    open.rollback().await.unwrap();
    let count: i64 = sqlx::query_scalar("select count(*) from geekofio.approval_request")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    restart(&steward).await;
    file(&gateway, &action).await;
}

#[sqlx::test(migrations = false)]
async fn the_database_refuses_a_role_that_writes_past_the_store(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let approved = file(&gateway, &publish()).await;
    answer(&steward, approved, true).await;
    let waiting = file(&gateway, &publish()).await;
    stop_and_restart(&steward).await;
    let replica = session(&pool, "set session_replication_role = replica").await;

    for pool in [&gateway, &replica] {
        let sql = use_of(approved);
        refused(pool, sql, CHECK_VIOLATION, Some("approval_use_before_stop")).await;
    }
    for pool in [&steward, &replica] {
        let by = Some("approval_decision_before_stop");
        refused(pool, decision_of(waiting), CHECK_VIOLATION, by).await;
    }
    assert_eq!(uses(&pool).await, 0);
    assert_eq!(decisions(&pool).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_snapshot_from_before_a_stop_decides_and_uses_nothing(pool: PgPool) {
    migrate(&pool).await;
    let approved = file(&pool, &publish()).await;
    answer(&pool, approved, true).await;
    let waiting = file(&pool, &publish()).await;

    for level in ["repeatable read", "serializable"] {
        for write in [use_of(approved), decision_of(waiting)] {
            let sql = format!("begin isolation level {level}; {write}");
            let fresh = session(&pool, "set statement_timeout = '60s'").await;
            refused(
                &fresh,
                sql,
                CHECK_VIOLATION,
                Some("approval_read_committed"),
            )
            .await;
        }
    }
    assert_eq!(uses(&pool).await, 0);
}

#[sqlx::test(migrations = false)]
async fn an_unreadable_stop_record_refuses_a_filing_a_decision_and_a_use(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let approved = file(&gateway, &publish()).await;
    answer(&steward, approved, true).await;
    let waiting = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, waiting).await;
    run(
        &pool,
        "revoke select on geekofio.steward_stop from geekofio_gateway, geekofio_steward",
    )
    .await;

    refused(&gateway, use_of(approved), PERMISSION_DENIED, None).await;
    refused(&steward, decision_of(waiting), PERMISSION_DENIED, None).await;
    let decided = approval::decide(&steward, waiting, true, &digest).await;
    assert_eq!(
        common::audit::database_code(&decided),
        PERMISSION_DENIED,
        "{decided:?}"
    );
    let outcome = claim(&gateway, approved, &publish()).await;
    assert_eq!(
        claim_code(&outcome).as_deref(),
        Some(PERMISSION_DENIED),
        "{outcome:?}"
    );
    let filed = approval::request(&gateway, &publish().proposal(), DAY).await;
    assert_eq!(common::audit::database_code(&filed), PERMISSION_DENIED);
    assert_eq!(uses(&pool).await, 0);
    assert_eq!(decisions(&pool).await, 1);
}

#[sqlx::test(migrations = false)]
async fn the_stop_a_request_was_filed_after_is_the_databases_to_say(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    stop_and_restart(&steward).await;
    let latest = halt(&steward).await;
    restart(&steward).await;
    let supplied = "insert into geekofio.approval_request
             (after_stop_id, expires_at, chain, action, resource, context, digest)
         values (99, now() + interval '1 day', '{a}', 'a', 'a', '{}',
                 decode(repeat('00', 32), 'hex'))";

    refused(&gateway, supplied, PERMISSION_DENIED, None).await;
    execute(&pool, supplied).await.unwrap();
    let after: i64 = sqlx::query_scalar("select after_stop_id from geekofio.approval_request")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, latest.0);

    let change = "update geekofio.approval_request set after_stop_id = null";
    for role in [&gateway, &steward] {
        refused(role, change, PERMISSION_DENIED, None).await;
    }
    let replica = session(&pool, "set session_replication_role = replica").await;
    for owner in [&pool, &replica] {
        let by = Some("approval_request_after_stop_is_final");
        // restrict_violation
        refused(owner, change, "23001", by).await;
    }
}

/// An uncommitted stop holds `steward_gate`, and a write of an approval waits for it there.
#[sqlx::test(migrations = false)]
async fn a_claim_and_a_decision_wait_for_a_stop_in_flight(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let approved = file(&gateway, &publish()).await;
    answer(&steward, approved, true).await;
    let waiting = file(&gateway, &publish()).await;
    let digest = digest_of(&steward, waiting).await;

    let mut stopping = pool.begin().await.unwrap();
    sqlx::query(STOP).execute(&mut *stopping).await.unwrap();
    let action = publish();
    let (outcome, ()) = tokio::join!(claim(&gateway, approved, &action), async {
        until_blocked(&pool).await;
        stopping.commit().await.unwrap();
    });
    assert!(matches!(outcome, Claim::Ended), "{outcome:?}");

    restart(&steward).await;
    let waiting_again = file(&gateway, &publish()).await;
    let digest_again = digest_of(&steward, waiting_again).await;
    let mut stopping = pool.begin().await.unwrap();
    sqlx::query(STOP).execute(&mut *stopping).await.unwrap();
    let (decided, ()) = tokio::join!(
        approval::decide(&steward, waiting_again, true, &digest_again),
        async {
            until_blocked(&pool).await;
            stopping.commit().await.unwrap();
        }
    );
    assert!(
        matches!(decided, Err(StoreError::ApprovalEnded)),
        "{decided:?}"
    );
    assert_cannot_decide(&steward, waiting, &digest).await;
    assert_eq!(uses(&pool).await, 0);
    assert_eq!(decisions(&pool).await, 1);
}

#[sqlx::test(migrations = false)]
async fn a_half_finished_claim_holds_up_no_stop_and_uses_nothing_after_one(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;
    answer(&steward, id, true).await;
    let action = publish();

    let mut open = transaction(&gateway).await.unwrap();
    let outcome = approval::claim_in(&mut open, id, &action.proposal()).await;
    assert!(matches!(outcome, Claim::Approved), "{outcome:?}");
    halt(&steward).await;

    let ended = open.commit().await;
    let Err(StoreError::Database(error)) = &ended else {
        panic!("{ended:?}");
    };
    assert_refused_by(error, "approval_use_before_stop");
    assert_eq!(uses(&pool).await, 0);
}

/// The call is told, ahead of any commit.
#[sqlx::test(migrations = false)]
async fn a_claim_in_a_transaction_is_told_of_a_stop_in_flight(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;
    answer(&steward, id, true).await;
    let action = publish();

    let mut open = transaction(&gateway).await.unwrap();
    let mut stopping = pool.begin().await.unwrap();
    sqlx::query(STOP).execute(&mut *stopping).await.unwrap();
    let proposal = action.proposal();
    let (outcome, ()) = tokio::join!(approval::claim_in(&mut open, id, &proposal), async {
        until_blocked(&pool).await;
        stopping.commit().await.unwrap();
    });

    assert!(matches!(outcome, Claim::Ended), "{outcome:?}");
}

#[sqlx::test(migrations = false)]
async fn a_decision_is_refused_by_its_own_statement_for_a_stop_in_flight(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    let id = file(&gateway, &publish()).await;

    let mut open = steward.begin().await.unwrap();
    let mut stopping = pool.begin().await.unwrap();
    sqlx::query(STOP).execute(&mut *stopping).await.unwrap();
    let insert = sqlx::raw_sql(AssertSqlSafe(decision_of(id))).execute(&mut *open);
    let (inserted, ()) = tokio::join!(insert, async {
        until_blocked(&pool).await;
        stopping.commit().await.unwrap();
    });

    assert_refused_by(&inserted.unwrap_err(), "approval_decision_before_stop");
}

#[sqlx::test(migrations = false)]
async fn a_request_filed_beside_a_stop_in_flight_is_filed_already_ended(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;

    let mut stopping = pool.begin().await.unwrap();
    sqlx::query(STOP).execute(&mut *stopping).await.unwrap();
    let id = file(&gateway, &publish()).await;
    stopping.commit().await.unwrap();
    restart(&steward).await;

    assert!(intact(&steward).await.is_empty());
    assert_claim_ended(&gateway, id).await;
    let by = Some("approval_decision_before_stop");
    refused(&steward, decision_of(id), CHECK_VIOLATION, by).await;
}

#[sqlx::test(migrations = false)]
async fn a_commit_waits_for_a_stop_in_flight(pool: PgPool) {
    migrate(&pool).await;
    let (gateway, steward) = roles(&pool).await;
    for use_it in [true, false] {
        let id = file(&gateway, &publish()).await;
        let (role, write, by) = if use_it {
            answer(&steward, id, true).await;
            (&gateway, use_of(id), "approval_use_before_stop")
        } else {
            (&steward, decision_of(id), "approval_decision_before_stop")
        };
        let mut open = role.begin().await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(write))
            .execute(&mut *open)
            .await
            .unwrap();
        let mut stopping = pool.begin().await.unwrap();
        sqlx::query(STOP).execute(&mut *stopping).await.unwrap();

        let (committed, ()) = tokio::join!(open.commit(), async {
            until_blocked(&pool).await;
            stopping.commit().await.unwrap();
        });

        let error = committed.unwrap_err();
        assert_eq!(code(&error).as_deref(), Some(CHECK_VIOLATION));
        assert_refused_by(&error, by);
        restart(&steward).await;
    }
    assert_eq!(uses(&pool).await, 0);
    assert_eq!(decisions(&pool).await, 1);
}
