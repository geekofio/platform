//! The open reservations, and the close of a dead one.

mod common;

use std::time::Duration;

use common::store::approval::{AS_GATEWAY, AS_STEWARD};
use common::store::backdate;
use common::*;
use geekofio_steward::{REFUSED, USAGE};
use geekofio_store::ledger::{self, Micros};
use geekofio_store::reservation::{self, MIN_CLOSE_AGE, ReservationError, Token};
use sqlx::PgPool;

const BOSS: &str = r#"Geekofio::Agent::"boss""#;
const HOUR: Duration = Duration::from_secs(60 * 60);
const UNCOUNTED: &str = "A cost is charged later only if a running process reports it, so a call \
                         the provider billed to a process that is gone is never counted.";
const OVER_CAP: &str = "If the call turns out to be alive and the freed room has been spent, the \
                        month can end over the cap.";

async fn migrated_with_boss(pool: &PgPool) {
    migrate(pool).await;
    let root = [
        "agents",
        "create-root",
        "boss",
        "--expires",
        "2099-01-01",
        "--kind=reader",
        "--actions=readTask",
    ];
    done(pool, &[&root[..], &["--yes"]].concat()).await;
    let steward = session(pool, AS_STEWARD).await;
    let budget = Micros::new(100_000_000).unwrap();
    ledger::fund(&steward, BOSS, budget, "", None)
        .await
        .unwrap();
    done(pool, &["cap", "set", "10", "--yes"]).await;
}

async fn reserve(pool: &PgPool, micros: i64) -> Result<i64, ReservationError> {
    static NEXT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);
    let token = Token([NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst); 16]);
    let gateway = session(pool, AS_GATEWAY).await;
    let amount = Micros::new(micros).unwrap();
    let id = reservation::reserve(&gateway, BOSS, token, amount).await?;
    Ok(id.0)
}

/// A reservation of `micros`, seven hours old.
async fn dead(pool: &PgPool, micros: i64) -> i64 {
    let id = reserve(pool, micros).await.unwrap();
    backdate(pool, id, 7 * HOUR).await;
    id
}

async fn closes(pool: &PgPool) -> Vec<(i64, String)> {
    sqlx::query_as("select reservation_id, reason from geekofio.model_close order by 1")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn close(id: &str) -> [&str; 5] {
    ["reservations", "close", id, "--reason", "the gateway died"]
}

#[sqlx::test(migrations = false)]
async fn with_none_open_it_says_so(pool: PgPool) {
    migrated_with_boss(&pool).await;

    assert_eq!(
        done(&pool, &["reservations"]).await,
        "no open reservations\n"
    );
    let status = done(&pool, &["status"]).await;
    assert!(status.contains("open reservations: none\n"), "{status}");
}

#[sqlx::test(migrations = false)]
async fn one_is_listed_with_its_agent_amount_time_and_age(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = dead(&pool, 1_250_000).await;
    let made: String = sqlx::query_scalar(
        "select to_char(reserved_at at time zone 'UTC', 'YYYY-MM-DD HH24:MI:SS') || ' UTC'
           from geekofio.model_reservation",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let out = done(&pool, &["reservations"]).await;

    assert_eq!(
        out,
        format!(
            "reservation {id}: $1.25 (1250000 millionths)\n  \
             agent     | {BOSS}\n  \
             made {made}, 0d 7h 0m ago\n"
        )
    );
    let status = done(&pool, &["status"]).await;
    let line = "open reservations: 1 holding $1.25 (1250000 millionths), the oldest made \
                0d 7h 0m ago\n";
    assert!(status.contains(line), "{status}");
}

#[sqlx::test(migrations = false)]
async fn past_fifty_the_oldest_are_listed_and_the_rest_counted(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let mut ids = Vec::new();
    for _ in 0..50 {
        ids.push(reserve(&pool, 1).await.unwrap());
    }
    let out = done(&pool, &["reservations"]).await;
    assert!(!out.contains(" more"), "{out}");

    for _ in 0..2 {
        ids.push(reserve(&pool, 1).await.unwrap());
    }
    // The newest id is the oldest by time, so the list goes by time.
    backdate(&pool, ids[51], HOUR).await;
    let out = done(&pool, &["reservations"]).await;

    let listed: Vec<i64> = out
        .lines()
        .filter_map(|line| line.strip_prefix("reservation "))
        .map(|line| line.split_once(':').unwrap().0.parse().unwrap())
        .collect();
    assert_eq!(listed, [&ids[51..], &ids[..49]].concat());
    assert!(out.ends_with("and 2 more, all newer\n"), "{out}");
    let status = done(&pool, &["status"]).await;
    let line = "open reservations: 52 holding $0.000052 (52 millionths), the oldest made \
                0d 1h 0m ago\n";
    assert!(status.contains(line), "{status}");
}

#[sqlx::test(migrations = false)]
async fn closing_a_dead_one_frees_the_room_it_held(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = dead(&pool, 10_000_000).await;
    let full = reserve(&pool, 1).await;
    assert!(full.is_err(), "{full:?}");
    let id_text = id.to_string();
    let line = close(&id_text);
    let before = rows(&pool).await;

    let output = refused(&pool, &line, "add --yes").await;

    assert!(
        output.out.contains("close: settle reservation"),
        "{output:?}"
    );
    for warning in [UNCOUNTED, OVER_CAP] {
        assert!(output.out.contains(warning), "{output:?}");
    }
    assert!(!output.out.contains("sending"), "{output:?}");
    assert_eq!(rows(&pool).await, before);

    let out = done(&pool, &[&line[..], &["--yes"]].concat()).await;

    let (_, after) = out.split_once("sending\n").unwrap();
    assert_eq!(after, format!("done. reservation {id} is closed.\n"));
    assert_eq!(closes(&pool).await, [(id, "the gateway died".to_owned())]);
    reserve(&pool, 10_000_000).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_young_one_is_refused_and_nothing_is_written(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = reserve(&pool, 1).await.unwrap();
    backdate(&pool, id, 5 * HOUR).await;
    let id = id.to_string();
    let line = close(&id);
    let before = rows(&pool).await;

    for line in [line.to_vec(), [&line[..], &["--yes"]].concat()] {
        let why = "is 0d 5h 0m old, and one younger than 0d 6h 0m may still be a call in flight";
        let output = refused(&pool, &line, why).await;
        assert!(!output.out.contains("sending"), "{output:?}");
    }
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_closed_one_and_an_unknown_one_are_told_apart(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = dead(&pool, 1).await.to_string();
    done(&pool, &[&close(&id)[..], &["--yes"]].concat()).await;
    let before = rows(&pool).await;

    for (id, why) in [
        (
            id.as_str(),
            format!("nothing was written: reservation {id} is already settled\n"),
        ),
        (
            "999",
            "nothing was written: there is no reservation 999\n".to_owned(),
        ),
    ] {
        let output = tool(&pool, &[&close(id)[..], &["--yes"]].concat()).await;
        assert_eq!((output.code, output.err), (REFUSED, why));
        assert_eq!(output.out, "");
    }
    assert_eq!(rows(&pool).await, before);
}

/// As `cap set` does, and unlike a check-in.
#[sqlx::test(migrations = false)]
async fn a_stop_in_force_refuses_neither_a_cap_nor_a_close(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = dead(&pool, 1).await.to_string();
    done(&pool, &["stop", "--yes"]).await;

    done(&pool, &["cap", "set", "9", "--yes"]).await;
    done(&pool, &[&close(&id)[..], &["--yes"]].concat()).await;

    assert_eq!(closes(&pool).await.len(), 1);
}

#[sqlx::test(migrations = false)]
async fn a_close_takes_a_reason(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = dead(&pool, 1).await.to_string();

    let output = tool(&pool, &["reservations", "close", &id, "--yes"]).await;
    assert_eq!(output.code, USAGE, "{output:?}");
    let blank = ["reservations", "close", &id, "--reason", " ", "--yes"];
    refused(&pool, &blank, "nothing was written: a close needs a reason").await;
    assert_eq!(closes(&pool).await, []);
}

#[sqlx::test(migrations = false)]
async fn a_close_kept_waiting_is_reported_as_not_written(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = dead(&pool, 1).await.to_string();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("select only_row from geekofio.spending_total for update")
        .fetch_all(&mut *holder)
        .await
        .unwrap();

    let output = tool(&pool, &yes_close(&id)).await;

    assert_eq!(output.code, REFUSED, "{output:?}");
    assert_eq!(
        output.err,
        "the database is busy: nothing was written, run it again\n"
    );
    holder.rollback().await.unwrap();
    assert_eq!(closes(&pool).await, []);
}

#[sqlx::test(migrations = false)]
async fn a_commit_that_fails_is_not_claimed_either_way(pool: PgPool) {
    migrated_with_boss(&pool).await;
    let id = dead(&pool, 1).await.to_string();
    run(
        &pool,
        "create function public.late() returns trigger language plpgsql as
           $$ begin raise exception 'planted'; end $$;
         create constraint trigger late after insert on geekofio.model_close
           deferrable initially deferred for each row execute function public.late()",
    )
    .await;

    untrusted(&pool, &yes_close(&id), "may or may not").await;
}

#[sqlx::test(migrations = false)]
async fn the_help_states_the_minimum_age_and_what_a_close_can_lose(pool: PgPool) {
    let out = done(&pool, &["reservations", "close", "--help"]).await;

    let words = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let age = format!(
        "Only one at least {}h old.",
        MIN_CLOSE_AGE.as_secs() / HOUR.as_secs()
    );
    for said in [&age, UNCOUNTED, OVER_CAP] {
        assert!(words.contains(said), "{said:?} not in {out}");
    }
}

#[sqlx::test(migrations = false)]
async fn status_does_not_say_none_of_reservations_it_cannot_read(pool: PgPool) {
    migrated_with_boss(&pool).await;
    run(
        &pool,
        "revoke select on geekofio.model_reservation from geekofio_steward",
    )
    .await;

    let output = untrusted(&pool, &["status"], "permission denied").await;

    let line = "open reservations: CANNOT BE TRUSTED, see the error\n";
    assert!(output.out.contains(line), "{output:?}");
    assert!(
        !output.out.contains("open reservations: none"),
        "{output:?}"
    );
}

fn yes_close(id: &str) -> Vec<&str> {
    [&close(id)[..], &["--yes"]].concat()
}
