//! A session that sits on a stop's lock is named to the steward, and holds up no stop.

mod common;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use geekofio_steward::{DONE, REFUSED, Setup, run_into};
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
    let holds = "HOLDS the stop lock: process ";
    assert!(held.contains(holds), "{held}");
    let named = format!("\n  login     | {login}\n");
    assert!(held.contains(&named), "{held}");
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
            if out.contains("waiting on the lock of check-ins and resumes: process ") {
                assert!(
                    out.contains("HOLDS the lock of check-ins and resumes: process "),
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

/// What has reached the screen, to read while the command is still running.
struct Screen(Arc<Mutex<Vec<u8>>>);

impl io::Write for Screen {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The listing is held back past the limit on the tool's other statements.
#[sqlx::test(migrations = false)]
async fn a_stop_is_on_screen_before_a_listing_that_outlasts_a_statement(pool: PgPool) {
    migrate(&pool).await;
    let mut held = pool.begin().await.unwrap();
    sqlx::query("lock table geekofio.kept_text in access exclusive mode")
        .execute(&mut *held)
        .await
        .unwrap();
    let setup = Setup {
        lock_timeout: Duration::from_secs(30),
        statement_timeout: Duration::from_secs(5),
        ..Setup::default()
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut screen = Screen(Arc::clone(&seen));
    let line = args(&["stop", "--yes"]);
    let run = run_into(setup, line, Some(url(&pool).into()), &mut screen);

    let (output, ()) = tokio::join!(run, async {
        let waiting = "select count(*) from pg_stat_activity
            where datname = current_database() and wait_event_type = 'Lock'";
        for _ in 0..1000 {
            let count: i64 = sqlx::query_scalar(waiting).fetch_one(&pool).await.unwrap();
            if count > 0 {
                let shown = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
                assert!(shown.contains("stopped.\n"), "{shown}");
                assert!(!shown.contains("in force since"), "{shown}");
                tokio::time::sleep(Duration::from_secs(7)).await;
                held.rollback().await.unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the listing did not wait");
    });

    assert_eq!((output.code, output.err.as_str()), (DONE, ""), "{output:?}");
    let shown = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
    assert!(shown.contains("stop 1: in force since "), "{shown}");
    assert!(shown.contains("resume 1 --seen 1\n"), "{shown}");
}
