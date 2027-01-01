//! Until when the latest check-in held the lease, which a stop does not hide.

mod common;

use std::time::{Duration, SystemTime};

use common::{DAY, check_in, code, migrate, near, run, session};
use geekofio_store::{StoreError, lease, stop};
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn a_stop_and_a_resume_leave_the_latest_expiry_to_be_read(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, "set role geekofio_gateway").await;
    assert_eq!(lease::expiry(&gateway).await.unwrap(), None);

    check_in(&pool, DAY).await;
    let first = lease::expiry(&gateway).await.unwrap().unwrap();
    assert!(near(first, SystemTime::now() + DAY), "{first:?}");
    check_in(&pool, Duration::from_secs(60)).await;
    let latest = lease::expiry(&gateway).await.unwrap().unwrap();
    assert!(
        near(latest, SystemTime::now() + Duration::from_secs(60)),
        "{latest:?}"
    );

    let id = stop::stop(&pool, None).await.unwrap().id;
    assert_eq!(
        lease::read(&gateway).await.expires_at,
        SystemTime::UNIX_EPOCH
    );
    assert_eq!(lease::expiry(&gateway).await.unwrap(), Some(latest));

    common::resume(&pool, id, "reviewed").await.unwrap();
    assert_eq!(lease::expiry(&gateway).await.unwrap(), Some(latest));
}

#[sqlx::test(migrations = false)]
async fn a_check_in_that_has_lapsed_still_gives_its_past_expiry(pool: PgPool) {
    migrate(&pool).await;
    // Only the owner may say when a check-in was made.
    run(
        &pool,
        "insert into geekofio.steward_check_in (checked_in_at, expires_at)
         values (now() - interval '2 days', now() - interval '1 day')",
    )
    .await;
    let gateway = session(&pool, "set role geekofio_gateway").await;
    let expired = lease::expiry(&gateway).await.unwrap().unwrap();
    assert!(near(expired, SystemTime::now() - DAY), "{expired:?}");
}

#[sqlx::test(migrations = false)]
async fn a_check_in_record_that_cannot_be_read_is_an_error_and_not_none(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    run(
        &pool,
        "revoke select on geekofio.steward_check_in from geekofio_gateway",
    )
    .await;
    let gateway = session(&pool, "set role geekofio_gateway").await;
    let read = lease::expiry(&gateway).await;
    assert!(
        matches!(&read, Err(StoreError::Database(e)) if code(e).as_deref() == Some("42501")),
        "{read:?}"
    );
}
