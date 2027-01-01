//! Until when the latest check-in held the lease, which a stop does not hide.

mod common;

use std::time::{Duration, SystemTime};

use common::{DAY, check_in, migrate, near, session};
use geekofio_store::{lease, stop};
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
