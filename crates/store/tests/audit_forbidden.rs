//! The steward's list of forbidden attempts.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::audit::{AS_GATEWAY, AS_STEWARD, append, case::Case, database_code, request};
use common::{migrate, session};
use geekofio_audit::{Entry, ReasonCode};
use geekofio_gateway::{Decision, DenyReason};
use geekofio_store::StoreError;
use geekofio_store::audit::{self, Attempt, MAX_FORBIDDEN, forbidden_since};
use sqlx::PgPool;

const MICRO: Duration = Duration::from_micros(1);

async fn attempt(pool: &PgPool, chain: &[&str], reason: DenyReason) -> Entry {
    let case = Case::new(chain);
    audit::append(pool, &request(&case), &Decision::Deny(reason))
        .await
        .unwrap()
}

fn action_refused() -> DenyReason {
    DenyReason::ForbiddenAction {
        agent: None,
        refusal: Box::new(DenyReason::EmptyChain),
    }
}

async fn forbidden(pool: &PgPool) -> Entry {
    attempt(pool, &["a", "b"], action_refused()).await
}

fn time(entry: &Entry) -> SystemTime {
    UNIX_EPOCH + Duration::from_micros(entry.time_micros)
}

async fn sequences(pool: &PgPool, since: SystemTime) -> Vec<u64> {
    let found = forbidden_since(pool, since).await.unwrap();
    found.attempts.iter().map(|one| one.sequence).collect()
}

#[sqlx::test(migrations = false)]
async fn it_lists_the_two_forbidden_codes_newest_first(pool: PgPool) {
    migrate(&pool).await;
    let first = forbidden(&pool).await;
    append(&pool).await;
    attempt(&pool, &["a"], DenyReason::LeaseLapsed).await;
    let permitted = DenyReason::ForbiddenPermitted {
        agent: None,
        needs_approval: false,
    };
    let last = attempt(&pool, &["a"], permitted).await;

    let found = forbidden_since(&pool, UNIX_EPOCH).await.unwrap();

    let listed = |entry: &Entry, reason| Attempt {
        sequence: entry.sequence,
        time: time(entry),
        agent: entry.chain.last().cloned(),
        action: entry.action.clone(),
        resource: entry.resource.clone(),
        reason,
    };
    assert_eq!(
        found.attempts,
        [
            listed(&last, ReasonCode::ForbiddenPermitted),
            listed(&first, ReasonCode::ForbiddenAction),
        ]
    );
    assert_eq!(found.more, 0);
    assert!(
        found.attempts[1]
            .agent
            .as_deref()
            .unwrap()
            .contains("\"b\"")
    );
}

#[sqlx::test(migrations = false)]
async fn since_takes_the_boundary_and_no_earlier(pool: PgPool) {
    migrate(&pool).await;
    let older = forbidden(&pool).await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    let newer = forbidden(&pool).await;
    let both = [newer.sequence, older.sequence];

    assert_eq!(sequences(&pool, time(&older) - MICRO).await, both);
    assert_eq!(sequences(&pool, time(&older)).await, both);
    assert_eq!(sequences(&pool, time(&older) + MICRO).await, both[..1]);
    assert_eq!(sequences(&pool, time(&newer)).await, both[..1]);
    assert_eq!(sequences(&pool, time(&newer) + MICRO).await, [0; 0]);
    assert_eq!(sequences(&pool, UNIX_EPOCH - MICRO).await, both);
    let far = UNIX_EPOCH + Duration::from_secs(1 << 60);
    let refused = forbidden_since(&pool, far).await;
    assert!(matches!(refused, Err(StoreError::Time)), "{refused:?}");
}

#[sqlx::test(migrations = false)]
async fn the_list_is_bounded_and_says_how_many_it_leaves_out(pool: PgPool) {
    migrate(&pool).await;
    for _ in 0..MAX_FORBIDDEN {
        forbidden(&pool).await;
    }
    let full = forbidden_since(&pool, UNIX_EPOCH).await.unwrap();
    assert_eq!((full.attempts.len(), full.more), (MAX_FORBIDDEN, 0));
    assert_eq!(MAX_FORBIDDEN, 50);

    for _ in 0..3 {
        forbidden(&pool).await;
    }
    let over = forbidden_since(&pool, UNIX_EPOCH).await.unwrap();
    assert_eq!((over.attempts.len(), over.more), (MAX_FORBIDDEN, 3));
    let newest: Vec<u64> = (3..53).rev().collect();
    assert_eq!(sequences(&pool, UNIX_EPOCH).await, newest);
}

#[sqlx::test(migrations = false)]
async fn only_a_role_that_reads_the_log_gets_the_list(pool: PgPool) {
    migrate(&pool).await;
    forbidden(&pool).await;
    for role in [AS_STEWARD, AS_GATEWAY, "set role geekofio_auditor"] {
        let reader = session(&pool, role).await;
        assert_eq!(sequences(&reader, UNIX_EPOCH).await, [0], "{role}");
    }
    let stranger = session(&pool, "set role pg_monitor").await;
    let refused = forbidden_since(&stranger, UNIX_EPOCH).await;
    assert_eq!(database_code(&refused), "42501");
}
