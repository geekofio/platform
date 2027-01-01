//! When the latest check-in was, which a stop or a resume does not move.

mod common;

use std::time::{Duration, SystemTime};

use common::{DAY, check_in, migrate, near, run, session};
use geekofio_store::lease::last_check_in;
use geekofio_store::{StoreError, stop};
use sqlx::PgPool;

async fn last(pool: &PgPool) -> Option<SystemTime> {
    last_check_in(pool).await.unwrap()
}

async fn stored(pool: &PgPool) -> Vec<SystemTime> {
    let micros: Vec<i64> = sqlx::query_scalar(
        "select (extract(epoch from checked_in_at) * 1000000::numeric)::int8
           from geekofio.steward_check_in order by id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    micros
        .into_iter()
        .map(|micros| SystemTime::UNIX_EPOCH + Duration::from_micros(micros as u64))
        .collect()
}

#[sqlx::test(migrations = false)]
async fn it_is_when_the_latest_check_in_was_made(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(last(&pool).await, None);

    check_in(&pool, DAY).await;
    let first = last(&pool).await.unwrap();
    assert!(near(first, SystemTime::now()), "{first:?}");
    // The shortest a steward can type.
    check_in(&pool, Duration::from_secs(60)).await;

    let times = stored(&pool).await;
    assert_eq!(times[0], first);
    assert_eq!(last(&pool).await, Some(times[1]));
    assert!(times[1] > times[0]);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_that_has_lapsed_is_still_the_latest(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    // Only the owner may say when a check-in was made.
    run(
        &pool,
        "insert into geekofio.steward_check_in (checked_in_at, expires_at)
         values (now() - interval '2 days', now() - interval '1 day')",
    )
    .await;

    let times = stored(&pool).await;
    assert_eq!(last(&pool).await, Some(times[1]));
    assert!(times[1] < times[0]);
}

#[sqlx::test(migrations = false)]
async fn a_stop_and_a_resume_do_not_move_it(pool: PgPool) {
    migrate(&pool).await;
    stop::stop(&pool, None).await.unwrap();
    assert_eq!(last(&pool).await, None);
    let first = stop::latest(&pool).await.unwrap().unwrap().id;
    common::resume(&pool, first, "reviewed").await.unwrap();
    check_in(&pool, DAY).await;
    let held = last(&pool).await;

    let second = stop::stop(&pool, None).await.unwrap().id;
    assert_eq!(last(&pool).await, held);
    common::resume(&pool, second, "reviewed").await.unwrap();

    assert_eq!(last(&pool).await, held);
    assert!(held.is_some());
}

#[sqlx::test(migrations = false)]
async fn a_role_that_cannot_read_it_gets_an_error_and_not_none(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, DAY).await;
    let steward = session(&pool, "set role geekofio_steward").await;
    assert!(last(&steward).await.is_some());
    run(
        &pool,
        "revoke select on geekofio.steward_check_in from geekofio_steward",
    )
    .await;

    let refused = last_check_in(&steward).await;

    assert!(
        matches!(refused, Err(StoreError::Database(_))),
        "{refused:?}"
    );
}
