//! A session that sits on a stop's lock is named to the steward, and holds up no stop.

mod common;

use common::*;
use geekofio_steward::{DONE, REFUSED};
use sqlx::{PgPool, Postgres, Transaction};

async fn hold(pool: &PgPool) -> Transaction<'static, Postgres> {
    let mut open = pool.begin().await.unwrap();
    sqlx::raw_sql(
        "set local role geekofio_role_holder;
         insert into geekofio.steward_stop (text_id) select 1 where false;
         set local idle_in_transaction_session_timeout = 0;
         set local transaction_timeout = 0",
    )
    .execute(&mut *open)
    .await
    .unwrap();
    open
}

#[sqlx::test(migrations = false)]
async fn status_names_who_holds_and_who_waits(pool: PgPool) {
    migrate(&pool).await;
    let quiet = done(&pool, &["status"]).await;
    assert!(!quiet.contains("lock"), "{quiet}");

    let open = hold(&pool).await;
    let (login, process): (String, i32) =
        sqlx::query_as("select session_user::text, pg_backend_pid()")
            .fetch_one(&pool)
            .await
            .unwrap();
    let held = done(&pool, &["status"]).await;
    assert!(held.contains("stopped: a stop is not committed"), "{held}");
    let holds = format!("HOLDS the stop lock: login {login}, process ");
    assert!(held.contains(&holds), "{held}");
    assert!(held.contains("select pg_terminate_backend("), "{held}");
    assert!(!held.contains(&format!("process {process}.")), "{held}");
    assert!(!held.contains("waiting on"), "{held}");

    let refused = tool(&pool, &["check-in", "--for", "1d", "--resume", "--yes"]).await;
    assert_eq!(refused.code, REFUSED, "{refused:?}");
    assert!(refused.err.contains("the database is busy"), "{refused:?}");
    // Refused before a plan is drawn from a reading that says nothing.
    assert!(!refused.out.contains("check in for"), "{refused:?}");

    // A check-in past the tool waits out the stop, and holds the gate while it does.
    let patient = session(&pool, "set role geekofio_steward").await;
    let second = session(&pool, "set role geekofio_steward").await;
    let check = "insert into geekofio.steward_check_in (expires_at)
        values (now() + interval '1 day')";
    let seen = async {
        for _ in 0..500 {
            let out = done(&pool, &["status"]).await;
            if out.contains("waiting on the lock of check-ins and resumes: login ") {
                assert!(
                    out.contains("HOLDS the lock of check-ins and resumes: login "),
                    "{out}"
                );
                open.rollback().await.unwrap();
                return;
            }
        }
        panic!("no session was seen to wait");
    };
    let (first, next, ()) = tokio::join!(
        sqlx::query(check).execute(&patient),
        sqlx::query(check).execute(&second),
        seen
    );
    first.unwrap();
    next.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_stop_goes_through_a_held_lock_and_says_so(pool: PgPool) {
    migrate(&pool).await;
    let open = hold(&pool).await;

    let output = tool(&pool, &["stop", "--yes"]).await;

    assert_eq!((output.code, output.err.as_str()), (DONE, ""), "{output:?}");
    assert!(output.out.contains("HOLDS the stop lock"), "{output:?}");
    assert!(output.out.contains("stopped.\n"), "{output:?}");
    open.rollback().await.unwrap();
}
