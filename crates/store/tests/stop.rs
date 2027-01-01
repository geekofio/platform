//! The steward's stop and resume against a real database, as each role.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::audit::{append, assert_sound, sessions, try_append};
use common::{DAY, LAPSED, check_in, code, decide, migrate, near, reading_code, run, session};
use geekofio_audit::{ContextValue, Entry, Outcome};
use geekofio_gateway::Decision;
use geekofio_store::StoreError;
use geekofio_store::audit;
use geekofio_store::lease::{self, LeaseReading, LeaseState};
use geekofio_store::stop::{self, ResumeError, Stop, StopError, StopId, Written};
use geekofio_store::text;
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

const AS_GATEWAY: &str = "set role geekofio_gateway";
const AS_STEWARD: &str = "set role geekofio_steward";
const AS_AUDITOR: &str = "set role geekofio_auditor";
const PERMISSION_DENIED: &str = "42501";

struct Roles {
    owner: PgPool,
    gateway: PgPool,
    steward: PgPool,
}

async fn roles(owner: PgPool) -> Roles {
    migrate(&owner).await;
    let gateway = session(&owner, AS_GATEWAY).await;
    let steward = session(&owner, AS_STEWARD).await;
    Roles {
        owner,
        gateway,
        steward,
    }
}

fn assert_stopped(reading: &LeaseReading) {
    assert!(
        matches!(reading.state(), LeaseState::Stopped),
        "{reading:?}"
    );
    assert_eq!(reading.expires_at, UNIX_EPOCH);
    assert!(near(reading.now, SystemTime::now()), "{reading:?}");
    assert_eq!(decide(reading), LAPSED);
}

async fn latest(pool: &PgPool) -> Stop {
    stop::latest(pool).await.unwrap().expect("a stop")
}

/// Stops without a note.
async fn halt(pool: &PgPool) -> StopId {
    stop::stop(pool, None).await.unwrap().id
}

/// The text that was written, as the steward reads it.
async fn said(steward: &PgPool, written: Written) -> String {
    let text = text::read(steward, written.text).await.unwrap();
    text.expect("a text")
}

async fn note(steward: &PgPool, stop: &Stop) -> String {
    said(steward, stop.note.expect("a note")).await
}

/// A resume of `id` written past the store, with a reason kept for it.
async fn raw_resume(steward: &PgPool, id: i64, reason: &str) -> String {
    let (text, fingerprint) = text::keep(steward, reason).await.unwrap();
    format!(
        "insert into geekofio.steward_resume (stop_id, stops_reviewed, text_id, fingerprint)
         values ({id}, (select pg_catalog.count(*) from geekofio.steward_stop), {}, '\\x{fingerprint}')",
        text.0
    )
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "select count(*) from geekofio.{table}"
    )))
    .fetch_one(pool)
    .await
    .unwrap()
}

fn assert_refused_by<T: std::fmt::Debug>(result: Result<T, sqlx::Error>, constraint: &str) {
    let error = result.unwrap_err();
    let by = error.as_database_error().and_then(|e| e.constraint());
    assert_eq!(by, Some(constraint), "{error}");
}

async fn raw(pool: &PgPool, sql: &str) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .map(drop)
}

#[sqlx::test(migrations = false)]
async fn a_stop_refuses_a_lease_that_is_in_date_and_a_resume_renews_nothing(pool: PgPool) {
    let roles = roles(pool).await;
    assert!(stop::latest(&roles.steward).await.unwrap().is_none());
    check_in(&roles.steward, DAY).await;
    assert!(matches!(
        lease::read(&roles.gateway).await.state(),
        LeaseState::Current
    ));

    let id = stop::stop(&roles.steward, Some("odd spending"))
        .await
        .unwrap()
        .id;

    assert_stopped(&lease::read(&roles.gateway).await);
    let stopped = latest(&roles.gateway).await;
    assert_eq!(stopped.id, id);
    assert_eq!(note(&roles.steward, &stopped).await, "odd spending");
    assert!(near(stopped.stopped_at, SystemTime::now()), "{stopped:?}");
    assert!(stopped.resumed.is_none());

    let refused = lease::check_in(&roles.steward, DAY).await;
    assert!(matches!(refused, Err(StoreError::Stopped)), "{refused:?}");
    assert_eq!(count(&roles.owner, "steward_check_in").await, 1);

    common::resume(&roles.steward, id, "read the log, spending was expected")
        .await
        .unwrap();
    let resumed = latest(&roles.steward).await;
    let resume = resumed.resumed.expect("a resume");
    assert_eq!(
        said(&roles.steward, resume.reason).await,
        "read the log, spending was expected"
    );
    assert!(resume.resumed_at >= resumed.stopped_at);

    // The check-in from before the stop is still in date.
    let reading = lease::read(&roles.gateway).await;
    assert!(matches!(reading.state(), LeaseState::Lapsed), "{reading:?}");
    assert_eq!(decide(&reading), LAPSED);

    check_in(&roles.steward, DAY).await;
    let reading = lease::read(&roles.gateway).await;
    assert!(
        matches!(reading.state(), LeaseState::Current),
        "{reading:?}"
    );
    assert_eq!(decide(&reading), Decision::Allow);
}

#[sqlx::test(migrations = false)]
async fn a_check_in_between_two_stops_is_not_current_after_the_second(pool: PgPool) {
    let roles = roles(pool).await;
    let first = halt(&roles.steward).await;
    common::resume(&roles.steward, first, "x").await.unwrap();
    check_in(&roles.steward, DAY).await;
    assert_eq!(decide(&lease::read(&roles.gateway).await), Decision::Allow);

    let second = halt(&roles.steward).await;
    // A resume of the first stop, reviewed before the second, ends nothing.
    assert!(matches!(
        common::resume(&roles.steward, first, "stale").await,
        Err(ResumeError::Superseded)
    ));
    assert_stopped(&lease::read(&roles.gateway).await);
    common::resume(&roles.steward, second, "x").await.unwrap();

    let reading = lease::read(&roles.gateway).await;
    assert!(matches!(reading.state(), LeaseState::Lapsed), "{reading:?}");
    assert_eq!(decide(&reading), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn each_state_of_the_lease_is_told_apart(pool: PgPool) {
    let roles = roles(pool).await;
    let state = lease::read(&roles.gateway).await;
    assert!(
        matches!(state.state(), LeaseState::NeverCheckedIn),
        "{state:?}"
    );

    let id = halt(&roles.steward).await;
    assert_stopped(&lease::read(&roles.gateway).await);
    common::resume(&roles.steward, id, "a drill").await.unwrap();
    let state = lease::read(&roles.gateway).await;
    assert!(
        matches!(state.state(), LeaseState::NeverCheckedIn),
        "{state:?}"
    );

    run(
        &roles.owner,
        "insert into geekofio.steward_check_in (checked_in_at, expires_at)
         values (now() - interval '2 days', now() - interval '1 day')",
    )
    .await;
    let state = lease::read(&roles.gateway).await;
    assert!(matches!(state.state(), LeaseState::Lapsed), "{state:?}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_that_cannot_be_read_refuses(pool: PgPool) {
    let roles = roles(pool).await;
    check_in(&roles.steward, DAY).await;

    for table in ["steward_stop", "steward_resume"] {
        raw(
            &roles.owner,
            &format!("revoke select on geekofio.{table} from geekofio_gateway"),
        )
        .await
        .unwrap();
        let reading = lease::read(&roles.gateway).await;
        assert!(
            matches!(reading.state(), LeaseState::Unreadable(_)),
            "{table}: {reading:?}"
        );
        assert_eq!(reading_code(&reading).as_deref(), Some(PERMISSION_DENIED));
        assert_eq!(decide(&reading), LAPSED);
        raw(
            &roles.owner,
            &format!("grant select on geekofio.{table} to geekofio_gateway"),
        )
        .await
        .unwrap();
        assert_eq!(decide(&lease::read(&roles.gateway).await), Decision::Allow);
    }

    raw(&roles.owner, "drop table geekofio.steward_resume")
        .await
        .unwrap();
    assert_eq!(decide(&lease::read(&roles.gateway).await), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn only_the_steward_can_stop_and_resume(pool: PgPool) {
    let roles = roles(pool).await;
    let auditor = session(&roles.owner, AS_AUDITOR).await;
    let id = stop::stop(&roles.steward, Some("first")).await.unwrap().id;

    for pool in [&roles.gateway, &auditor] {
        let refused = stop::stop(pool, None).await;
        assert!(
            matches!(&refused, Err(StopError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
            "{refused:?}"
        );
        let refused = common::resume(pool, id, "because").await;
        assert!(
            matches!(&refused, Err(ResumeError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
            "{refused:?}"
        );
        for sql in [
            "insert into geekofio.steward_stop default values",
            "insert into geekofio.steward_resume (stop_id, text_id, fingerprint)
             values (1, 1, ''::bytea)",
            "update geekofio.steward_stop set text_id = 1",
            "update geekofio.steward_resume set text_id = 1",
            "delete from geekofio.steward_stop",
            "delete from geekofio.steward_resume",
            "truncate geekofio.steward_stop cascade",
            "truncate geekofio.steward_resume",
            "begin; lock table geekofio.steward_gate in access share mode",
            "begin; lock table geekofio.steward_stop in exclusive mode",
        ] {
            let error = raw(pool, sql).await.expect_err(sql);
            assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
            raw(pool, "rollback").await.unwrap();
        }
        assert_eq!(note(&roles.steward, &latest(pool).await).await, "first");
    }

    for sql in [
        "insert into geekofio.steward_stop (stopped_at) values (now())",
        "insert into geekofio.steward_stop (id) overriding system value values (9)",
        "insert into geekofio.steward_resume (stop_id, resumed_at) values (1, now())",
        "insert into geekofio.steward_check_in (expires_at, after_stop_id)
         values (now() + interval '1 day', 1)",
        "update geekofio.steward_stop set text_id = 1",
        "update geekofio.steward_resume set text_id = 1",
        "delete from geekofio.steward_stop",
        "delete from geekofio.steward_resume",
        "truncate geekofio.steward_stop cascade",
        "truncate geekofio.steward_resume",
        "select setval('geekofio.steward_stop_id_seq', 1)",
    ] {
        let error = raw(&roles.steward, sql).await.expect_err(sql);
        assert_eq!(code(&error).as_deref(), Some(PERMISSION_DENIED), "{sql}");
    }
    assert_stopped(&lease::read(&roles.gateway).await);
    common::resume(&roles.steward, id, "done").await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn not_even_the_owner_alters_the_record_in_passing(pool: PgPool) {
    let roles = roles(pool).await;
    let id = halt(&roles.steward).await;
    common::resume(&roles.steward, id, "checked").await.unwrap();
    let replica = session(&roles.owner, "set session_replication_role = replica").await;

    for pool in [&roles.owner, &replica] {
        for sql in [
            "update geekofio.steward_stop set text_id = 1",
            "update geekofio.steward_resume set text_id = 1",
            "delete from geekofio.steward_resume",
            "delete from geekofio.steward_stop",
            "truncate geekofio.steward_resume",
            "truncate geekofio.steward_stop cascade",
        ] {
            let error = raw(pool, sql).await.expect_err(sql);
            // restrict_violation
            assert_eq!(code(&error).as_deref(), Some("23001"), "{sql}: {error}");
        }
    }
    // Each holds without the other table's trigger and the key between them.
    run(
        &roles.owner,
        "alter table geekofio.steward_resume disable trigger steward_resume_is_final",
    )
    .await;
    let error = raw(&roles.owner, "truncate geekofio.steward_stop cascade")
        .await
        .unwrap_err();
    assert_eq!(code(&error).as_deref(), Some("23001"), "{error}");
    run(
        &roles.owner,
        "alter table geekofio.steward_resume disable trigger steward_resume_allowed",
    )
    .await;
    let error = raw(&roles.owner, &raw_resume(&roles.steward, 9, "x").await)
        .await
        .unwrap_err();
    // foreign_key_violation
    assert_eq!(code(&error).as_deref(), Some("23503"), "{error}");
    assert_eq!(count(&roles.owner, "steward_stop").await, 1);
    assert_eq!(count(&roles.owner, "steward_resume").await, 1);
}

#[sqlx::test(migrations = false)]
async fn the_rules_hold_with_triggers_skipped_by_replication(pool: PgPool) {
    migrate(&pool).await;
    let replica = session(&pool, "set session_replication_role = replica").await;
    halt(&replica).await;

    assert!(matches!(
        lease::check_in(&replica, DAY).await,
        Err(StoreError::Stopped)
    ));
    let stale = raw_resume(&replica, 9, "x").await;
    assert_refused_by(raw(&replica, &stale).await, "steward_resume_latest_stop");
    let blank = raw_resume(&replica, 1, " ").await;
    assert_refused_by(raw(&replica, &blank).await, "steward_resume_reason_given");
    let (text, fingerprint) = text::keep(&replica, " ").await.unwrap();
    let blank = format!(
        "insert into geekofio.steward_stop (text_id, fingerprint)
         values ({}, '\\x{fingerprint}')",
        text.0
    );
    assert_refused_by(raw(&replica, &blank).await, "steward_stop_note_given");
    for insert in STRICT_INSERTS {
        let sql = format!("begin isolation level serializable; {insert}");
        assert_refused_by(raw(&replica, &sql).await, "steward_write_read_committed");
        raw(&replica, "rollback").await.unwrap();
    }
}

#[sqlx::test(migrations = false)]
async fn the_text_trigger_and_its_function_are_fixed(pool: PgPool) {
    migrate(&pool).await;
    assert_text_trigger_fixed(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn default_privileges_leave_the_text_function_to_its_owner(pool: PgPool) {
    run(
        &pool,
        "alter default privileges grant all on functions to public, pg_monitor",
    )
    .await;
    migrate(&pool).await;
    assert_text_trigger_fixed(&pool).await;
}

async fn assert_text_trigger_fixed(pool: &PgPool) {
    /// Definer, settings, owned by the migrator, grants to anyone else.
    type Function = (bool, Option<Vec<String>>, bool, i64);
    let function: Function = sqlx::query_as(
        "select prosecdef, proconfig, proowner = current_user::regrole,
                (select count(*) from aclexplode(coalesce(proacl, acldefault('f', proowner)))
                  where grantee <> proowner)
           from pg_proc where oid = 'geekofio.steward_text_allowed()'::regprocedure",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let path = vec!["search_path=pg_catalog, pg_temp".to_owned()];
    assert_eq!(function, (false, Some(path), true, 0));

    let triggers: Vec<(String, String)> = sqlx::query_as(
        "select tgrelid::regclass::text, tgenabled::text from pg_trigger
          where tgname = 'steward_text_allowed' order by 1",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let always = |table: &str| (format!("geekofio.{table}"), "A".to_owned());
    assert_eq!(triggers, [always("steward_resume"), always("steward_stop")]);
}

const STRICT_INSERTS: [&str; 3] = [
    "insert into geekofio.steward_check_in (expires_at) values (now() + interval '1 day')",
    "insert into geekofio.steward_stop default values",
    "insert into geekofio.steward_resume (stop_id, text_id, fingerprint)
     values (1, 1, ''::bytea)",
];

#[sqlx::test(migrations = false)]
async fn a_second_stop_is_recorded_and_is_the_one_to_resume(pool: PgPool) {
    let roles = roles(pool).await;
    assert!(matches!(
        common::resume(&roles.steward, StopId(1), "nothing to end").await,
        Err(ResumeError::Superseded)
    ));

    let first = stop::stop(&roles.steward, Some("one")).await.unwrap().id;
    let second = stop::stop(&roles.steward, Some("two")).await.unwrap().id;
    assert!(second.0 > first.0);
    assert_eq!(count(&roles.owner, "steward_stop").await, 2);
    let recorded = latest(&roles.steward).await;
    assert_eq!(recorded.id, second);
    assert_eq!(note(&roles.steward, &recorded).await, "two");

    assert!(matches!(
        common::resume(&roles.steward, first, "old").await,
        Err(ResumeError::Superseded)
    ));
    assert_stopped(&lease::read(&roles.gateway).await);
    common::resume(&roles.steward, second, "once")
        .await
        .unwrap();
    assert!(matches!(
        common::resume(&roles.steward, second, "twice").await,
        Err(ResumeError::NotStopped)
    ));
    let insert = raw_resume(&roles.steward, second.0, "twice").await;
    assert_refused_by(raw(&roles.steward, &insert).await, "steward_resume_pkey");
    assert_eq!(count(&roles.owner, "steward_resume").await, 1);

    // The first stop stays unresumed, and the latest one governs.
    check_in(&roles.steward, DAY).await;
    assert_eq!(decide(&lease::read(&roles.gateway).await), Decision::Allow);
    assert_refused_by(
        raw(
            &roles.steward,
            "insert into geekofio.steward_resume (stop_id, text_id, fingerprint)
             values (null, 1, ''::bytea)",
        )
        .await,
        "steward_resume_latest_stop",
    );
}

#[sqlx::test(migrations = false)]
async fn a_resume_needs_a_reason_that_can_be_read(pool: PgPool) {
    let roles = roles(pool).await;
    let id = halt(&roles.steward).await;

    for blank in ["", " ", "   \u{a0}\u{2003}\u{3000}"] {
        let refused = common::resume(&roles.steward, id, blank).await;
        assert!(
            matches!(refused, Err(ResumeError::ReasonMissing)),
            "{blank:?}: {refused:?}"
        );
    }
    let long = "é".repeat(1001);
    // Past the reason's limit, and then past what a text may hold.
    for long in [long, "x".repeat(4097)] {
        assert!(matches!(
            common::resume(&roles.steward, id, &long).await,
            Err(ResumeError::ReasonTooLong)
        ));
    }
    for hidden in [
        "\t",
        "a\nb",
        "a\rb",
        "a\u{0}b",
        "a\u{1b}[2J",
        "a\u{7f}",
        "a\u{85}",
        "a\u{ad}",
        "a\u{61c}",
        "a\u{200b}",
        "a\u{2028}",
        "a\u{202e}b",
        "a\u{2066}",
        "\u{feff}a",
        "\u{3164}",
        "\u{115f}",
        "\u{1160}",
        "\u{2800}",
        "\u{180e}",
        "\u{34f}",
        "\u{17b4}",
        "\u{17b5}",
        "a\u{fe0f}",
        "\u{ffa0}",
        "\u{1d173}",
        "a\u{e0041}",
        "\u{e007f}",
    ] {
        let refused = common::resume(&roles.steward, id, hidden).await;
        assert!(
            matches!(refused, Err(ResumeError::ReasonUnprintable)),
            "{hidden:?}: {refused:?}"
        );
    }
    let error = raw(
        &roles.steward,
        "insert into geekofio.steward_resume (stop_id, stops_reviewed) values (1, 1)",
    )
    .await
    .unwrap_err();
    // not_null_violation
    assert_eq!(code(&error).as_deref(), Some("23502"), "{error}");
    assert_eq!(count(&roles.owner, "steward_resume").await, 0);
    assert_stopped(&lease::read(&roles.gateway).await);

    // A refused reason is not left behind.
    assert_eq!(count(&roles.owner, "kept_text").await, 0);

    let longest = "é".repeat(1000);
    common::resume(&roles.steward, id, &longest).await.unwrap();
    let reason = latest(&roles.steward).await.resumed.unwrap().reason;
    assert_eq!(said(&roles.steward, reason).await, longest);
}

#[sqlx::test(migrations = false)]
async fn a_note_that_cannot_be_kept_does_not_hold_back_the_stop(pool: PgPool) {
    let roles = roles(pool).await;
    let long = "é".repeat(501);
    let huge = "x".repeat(4097);
    let blank = "a note must not be blank";
    let length = "a note cannot be longer than 500 characters";
    let unprintable = "a note must be one line with no control or invisible characters";
    let cases = [
        ("", blank),
        ("  ", blank),
        (long.as_str(), length),
        (huge.as_str(), length),
        ("a\nb", unprintable),
        ("a\u{0}", unprintable),
    ];
    for (given, why) in cases {
        check_in(&roles.steward, DAY).await;
        let made = stop::stop(&roles.steward, Some(given)).await.unwrap();

        assert_stopped(&lease::read(&roles.gateway).await);
        assert_eq!(made.note_lost.unwrap().to_string(), why, "{given:?}");
        let recorded = latest(&roles.steward).await;
        assert_eq!((recorded.id, recorded.note), (made.id, None), "{given:?}");
        common::resume(&roles.steward, made.id, "drill")
            .await
            .unwrap();
    }
    // One stop each, and no text but the reasons.
    assert_eq!(count(&roles.owner, "steward_stop").await, 6);
    assert_eq!(count(&roles.owner, "kept_text").await, 6);

    let longest = "é".repeat(500);
    let made = stop::stop(&roles.steward, Some(&longest)).await.unwrap();
    assert!(made.note_lost.is_none(), "{:?}", made.note_lost);
    assert_eq!(
        note(&roles.steward, &latest(&roles.steward).await).await,
        longest
    );
}

#[sqlx::test(migrations = false)]
async fn a_write_that_is_not_read_committed_is_refused(pool: PgPool) {
    let roles = roles(pool).await;
    for level in ["repeatable read", "serializable"] {
        for insert in STRICT_INSERTS {
            let sql = format!("begin isolation level {level}; {insert}");
            assert_refused_by(
                raw(&roles.steward, &sql).await,
                "steward_write_read_committed",
            );
            raw(&roles.steward, "rollback").await.unwrap();
        }
    }
    // The store's own writes set the level, whatever the session's is.
    let strict = session(
        &roles.owner,
        "set default_transaction_isolation = serializable",
    )
    .await;
    let id = halt(&strict).await;
    common::resume(&strict, id, "x").await.unwrap();
    check_in(&strict, DAY).await;
}

/// A steward's transaction that has run `sql` and not committed, so it holds the gate.
async fn uncommitted(steward: &PgPool, sql: &str) -> Transaction<'static, Postgres> {
    let mut transaction = steward.begin().await.unwrap();
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction
}

/// Returns once `count` sessions wait for a lock, or poll for a stop in flight.
async fn until_waiting(owner: &PgPool, count: i64) {
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "select count(*) from pg_stat_activity
              where datname = current_database()
                and (wait_event_type = 'Lock' or wait_event = 'PgSleep')",
        )
        .fetch_one(owner)
        .await
        .unwrap();
        if waiting == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{count} sessions did not wait");
}

/// Runs `second` while `first` is uncommitted, and commits `first` once `second` waits for it.
async fn after<T>(
    owner: &PgPool,
    first: Transaction<'static, Postgres>,
    second: impl Future<Output = T>,
) -> T {
    let (outcome, ()) = tokio::join!(second, async {
        until_waiting(owner, 1).await;
        first.commit().await.unwrap();
    });
    outcome
}

const RAW_STOP: &str = "insert into geekofio.steward_stop default values";
const RAW_CHECK_IN: &str =
    "insert into geekofio.steward_check_in (expires_at) values (now() + interval '1 day')";

#[sqlx::test(migrations = false)]
async fn a_check_in_behind_an_uncommitted_stop_is_refused(pool: PgPool) {
    let roles = roles(pool).await;
    let other = session(&roles.owner, AS_STEWARD).await;

    let held = uncommitted(&roles.steward, RAW_STOP).await;
    let checked_in = after(&roles.owner, held, lease::check_in(&other, DAY)).await;

    assert!(
        matches!(checked_in, Err(StoreError::Stopped)),
        "{checked_in:?}"
    );
    assert_eq!(count(&roles.owner, "steward_check_in").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_stop_beside_an_uncommitted_check_in_ends_that_lease(pool: PgPool) {
    let roles = roles(pool).await;
    let other = session(&roles.owner, AS_STEWARD).await;

    let held = uncommitted(&roles.steward, RAW_CHECK_IN).await;
    let id = halt(&other).await;
    held.commit().await.unwrap();

    assert_stopped(&lease::read(&roles.gateway).await);
    common::resume(&other, id, "x").await.unwrap();
    assert_eq!(decide(&lease::read(&roles.gateway).await), LAPSED);
}

#[sqlx::test(migrations = false)]
async fn a_resume_behind_an_uncommitted_stop_ends_nothing(pool: PgPool) {
    let roles = roles(pool).await;
    let other = session(&roles.owner, AS_STEWARD).await;
    let first = halt(&roles.steward).await;

    let held = uncommitted(&roles.steward, RAW_STOP).await;
    let resumed = after(
        &roles.owner,
        held,
        common::resume(&other, first, "reviewed"),
    )
    .await;

    assert!(
        matches!(resumed, Err(ResumeError::Superseded)),
        "{resumed:?}"
    );
    assert_stopped(&lease::read(&roles.gateway).await);
    assert_eq!(count(&roles.owner, "steward_resume").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_stop_beside_an_uncommitted_resume_holds(pool: PgPool) {
    let roles = roles(pool).await;
    let other = session(&roles.owner, AS_STEWARD).await;
    let first = halt(&roles.steward).await;

    let resume = raw_resume(&roles.steward, first.0, "reviewed").await;
    let held = uncommitted(&roles.steward, &resume).await;
    let second = halt(&other).await;
    held.commit().await.unwrap();

    assert_stopped(&lease::read(&roles.gateway).await);
    assert_eq!(latest(&other).await.id, second);
}

#[sqlx::test(migrations = false)]
async fn a_writer_that_sits_idle_is_dropped_and_the_next_gets_through(pool: PgPool) {
    let roles = roles(pool).await;
    let other = session(&roles.owner, AS_STEWARD).await;

    for (insert, table) in [
        (RAW_CHECK_IN, "steward_check_in"),
        (RAW_STOP, "steward_stop"),
    ] {
        let before = count(&roles.owner, table).await;
        let held = uncommitted(&roles.steward, insert).await;
        lease::check_in(&other, DAY).await.unwrap();

        held.commit().await.unwrap_err();
        let made = i64::from(table == "steward_check_in");
        assert_eq!(count(&roles.owner, table).await, before + made);
    }
}

#[sqlx::test(migrations = false)]
async fn a_check_ins_times_are_read_once_it_has_the_gate(pool: PgPool) {
    let roles = roles(pool).await;
    let mut held = uncommitted(&roles.owner, "lock table geekofio.steward_gate").await;

    let (checked_in, released) = tokio::join!(lease::check_in(&roles.steward, DAY), async {
        until_waiting(&roles.owner, 1).await;
        let released: String = sqlx::query_scalar("select clock_timestamp()::text")
            .fetch_one(&mut *held)
            .await
            .unwrap();
        held.commit().await.unwrap();
        released
    });
    checked_in.unwrap();

    let after: (bool, bool) = sqlx::query_as(
        "select checked_in_at > $1::timestamptz,
                expires_at > $1::timestamptz + interval '1 day'
           from geekofio.steward_check_in",
    )
    .bind(released)
    .fetch_one(&roles.owner)
    .await
    .unwrap();
    assert_eq!(after, (true, true));
}

#[sqlx::test(migrations = false)]
async fn of_two_resumes_at_once_one_is_recorded(pool: PgPool) {
    let roles = roles(pool).await;
    let other = session(&roles.owner, AS_STEWARD).await;
    let id = halt(&roles.steward).await;

    let first = raw_resume(&roles.steward, id.0, "first").await;
    let held = uncommitted(&roles.steward, &first).await;
    let second = after(&roles.owner, held, common::resume(&other, id, "second")).await;

    assert!(matches!(second, Err(ResumeError::NotStopped)), "{second:?}");
    let reason = latest(&other).await.resumed.unwrap().reason;
    assert_eq!(said(&other, reason).await, "first");
}

#[sqlx::test(migrations = false)]
async fn a_resume_does_not_end_a_stop_made_while_it_waited(pool: PgPool) {
    let roles = roles(pool).await;
    let other = session(&roles.owner, AS_STEWARD).await;
    let id = halt(&roles.steward).await;

    let first = raw_resume(&roles.steward, id.0, "first").await;
    let again = format!("{first}; {RAW_STOP}");
    let held = uncommitted(&roles.steward, &again).await;
    let late = after(&roles.owner, held, common::resume(&other, id, "stale")).await;

    assert!(matches!(late, Err(ResumeError::Superseded)), "{late:?}");
    assert_stopped(&lease::read(&roles.gateway).await);
    assert_eq!(latest(&other).await.id, StopId(id.0 + 1));
}

#[sqlx::test(migrations = false)]
async fn a_write_gives_up_on_a_lock_held_too_long(pool: PgPool) {
    let roles = roles(pool).await;
    let second = session(&roles.owner, AS_STEWARD).await;
    let third = session(&roles.owner, AS_STEWARD).await;
    let stopper = session(&roles.owner, AS_STEWARD).await;
    let id = halt(&roles.steward).await;
    let locks = "lock table geekofio.steward_gate, geekofio.steward_stopping";
    let held = uncommitted(&roles.owner, locks).await;

    let writes = async {
        tokio::join!(
            stop::stop(&stopper, None),
            lease::check_in(&second, DAY),
            common::resume(&third, id, "x"),
        )
    };
    let (stopped, checked_in, resumed) = tokio::time::timeout(Duration::from_secs(30), writes)
        .await
        .expect("a write waited without end");

    assert!(matches!(stopped, Err(StopError::Busy)), "{stopped:?}");
    assert!(
        matches!(checked_in, Err(StoreError::LeaseBusy)),
        "{checked_in:?}"
    );
    assert!(matches!(resumed, Err(ResumeError::Busy)), "{resumed:?}");
    held.rollback().await.unwrap();
}

fn text_of(entry: &Entry, name: &str) -> Option<String> {
    match entry.context.get(name) {
        Some(ContextValue::String(text)) => Some(text.clone()),
        _ => None,
    }
}

/// What the log says, one line per entry.
async fn log(pool: &PgPool) -> Vec<String> {
    let rows: Vec<(String, String, Vec<String>, String)> = sqlx::query_as(
        "select action, resource, chain, outcome from geekofio.audit_entry order by sequence",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(action, resource, chain, outcome)| {
            let action = action.rsplit('"').nth(1).unwrap().to_owned();
            let resource = resource.rsplit('"').nth(1).unwrap().to_owned();
            format!("{action} {resource} {} {outcome}", chain.len())
        })
        .collect()
}

async fn stopped(roles: &Roles) -> StopId {
    latest(&roles.steward).await.id
}

const DECIDED: &str = "push octo-org/example 1 allow";

#[sqlx::test(migrations = false)]
async fn a_clock_stepped_back_logs_no_resume_ahead_of_its_stop(pool: PgPool) {
    let roles = roles(pool).await;
    stop::stop(&roles.steward, None).await.unwrap();
    let id = stopped(&roles).await;
    common::resume(&roles.steward, id, "reviewed")
        .await
        .unwrap();
    // As a clock set back between the two would have it, which only the owner can write.
    run(
        &roles.owner,
        "alter table geekofio.steward_resume disable trigger steward_resume_is_final;
         update geekofio.steward_resume set resumed_at = resumed_at - interval '1 hour';
         alter table geekofio.steward_resume enable always trigger steward_resume_is_final",
    )
    .await;

    append(&roles.gateway).await;

    let act = |action: &str| format!("{action} {} 0 allow", id.0);
    assert_eq!(
        log(&roles.owner).await,
        [act("stopSystem"), act("resumeSystem"), DECIDED.to_owned()]
    );
}

#[sqlx::test(migrations = false)]
async fn the_next_append_logs_each_stop_and_resume_once_and_in_order(pool: PgPool) {
    let roles = roles(pool).await;
    append(&roles.gateway).await;
    // The gateway writes nothing while these happen.
    stop::stop(&roles.steward, Some("first")).await.unwrap();
    common::resume(
        &roles.steward,
        stopped(&roles).await,
        "why \"one\" \\ ended",
    )
    .await
    .unwrap();
    stop::stop(&roles.steward, None).await.unwrap();
    assert_eq!(log(&roles.owner).await, [DECIDED]);

    let entry = append(&roles.gateway).await;
    assert_eq!(entry.sequence, 4);
    common::resume(&roles.steward, stopped(&roles).await, "second")
        .await
        .unwrap();
    append(&roles.gateway).await;
    append(&roles.gateway).await;

    let ids: Vec<i64> = sqlx::query_scalar("select id from geekofio.steward_stop order by id")
        .fetch_all(&roles.owner)
        .await
        .unwrap();
    let act = |action: &str, id: i64| format!("{action} {id} 0 allow");
    assert_eq!(
        log(&roles.owner).await,
        [
            DECIDED.to_owned(),
            act("stopSystem", ids[0]),
            act("resumeSystem", ids[0]),
            act("stopSystem", ids[1]),
            DECIDED.to_owned(),
            act("resumeSystem", ids[1]),
            DECIDED.to_owned(),
            DECIDED.to_owned(),
        ]
    );
    let head = assert_sound(&roles.gateway).await;
    assert_eq!(head.count, 8);
    let entries = entries(&roles.owner).await;
    let prints: Vec<String> = sqlx::query_scalar(
        "select encode(fingerprint, 'hex') from geekofio.steward_stop where id = $1
          union all
         select encode(fingerprint, 'hex') from geekofio.steward_resume where stop_id = $1",
    )
    .bind(ids[0])
    .fetch_all(&roles.owner)
    .await
    .unwrap();
    assert_eq!(
        text_of(&entries[1], "noteFingerprint"),
        Some(prints[0].clone())
    );
    assert_eq!(
        text_of(&entries[2], "reasonFingerprint"),
        Some(prints[1].clone())
    );
    assert!(!entries[3].context.contains_key("noteFingerprint"));
    assert_eq!(entries[1].outcome, Outcome::Allow);
    let stopped_at: i64 = sqlx::query_scalar(
        "select (extract(epoch from stopped_at) * 1000000)::int8
           from geekofio.steward_stop order by id limit 1",
    )
    .fetch_one(&roles.owner)
    .await
    .unwrap();
    assert_eq!(
        entries[1].context.get("atMicros"),
        Some(&ContextValue::Long(stopped_at))
    );
}

/// The entries as the log gives them back, checked against their own hashes.
async fn entries(pool: &PgPool) -> Vec<Entry> {
    type Columns = (i64, i64, String, String, String, Vec<u8>, Vec<u8>);
    let rows: Vec<Columns> = sqlx::query_as(
        "select sequence, time_micros, action, resource, context::text, previous_hash, hash
           from geekofio.audit_entry order by sequence",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(
            |(sequence, time, action, resource, context, previous, hash)| {
                let nodes: Vec<(Option<String>, String, serde_json::Value)> =
                    serde_json::from_str(&context).unwrap();
                let context = nodes
                    .into_iter()
                    .filter_map(|(name, tag, payload)| {
                        let value = match tag.as_str() {
                            "string" => ContextValue::String(payload.as_str()?.to_owned()),
                            "long" => ContextValue::Long(payload.as_i64()?),
                            _ => return None,
                        };
                        Some((name?, value))
                    })
                    .collect();
                Entry {
                    sequence: sequence.try_into().unwrap(),
                    time_micros: time.try_into().unwrap(),
                    chain: Vec::new(),
                    action,
                    resource,
                    context,
                    outcome: Outcome::Allow,
                    previous_hash: previous.try_into().unwrap(),
                    hash: hash.try_into().unwrap(),
                }
            },
        )
        .collect()
}

#[sqlx::test(migrations = false)]
async fn a_stop_whose_entry_is_rolled_back_is_logged_by_the_next_append(pool: PgPool) {
    let roles = roles(pool).await;
    stop::stop(&roles.steward, None).await.unwrap();
    // The stop's entry goes in, and the one that follows it does not.
    run(
        &roles.owner,
        "create function public.refuse() returns trigger language plpgsql as $$
         begin raise exception 'refused'; end $$;
         create trigger refuse before insert on geekofio.audit_entry
           for each row when (new.sequence > 0) execute function public.refuse()",
    )
    .await;
    try_append(&roles.gateway).await.unwrap_err();
    assert_eq!(count(&roles.owner, "audit_entry").await, 0);

    run(&roles.owner, "drop trigger refuse on geekofio.audit_entry").await;
    append(&roles.gateway).await;
    assert_eq!(count(&roles.owner, "audit_entry").await, 2);
}

#[sqlx::test(migrations = false)]
async fn two_appends_at_once_log_a_stop_once(pool: PgPool) {
    let roles = roles(pool).await;
    let gateways = sessions(&roles.owner, 2, AS_GATEWAY).await;
    stop::stop(&roles.steward, None).await.unwrap();
    let held = uncommitted(
        &roles.owner,
        "select pg_advisory_xact_lock(7450479463790048372)",
    )
    .await;

    let (one, two, ()) = tokio::join!(try_append(&gateways), try_append(&gateways), async {
        until_waiting(&roles.owner, 2).await;
        held.commit().await.unwrap();
    });

    one.unwrap();
    two.unwrap();
    assert_eq!(count(&roles.owner, "audit_entry").await, 3);
    assert_sound(&roles.gateway).await;
}

#[sqlx::test(migrations = false)]
async fn the_database_takes_one_entry_for_a_stop_and_one_for_its_resume(pool: PgPool) {
    let roles = roles(pool).await;
    let id = halt(&roles.steward).await;
    common::resume(&roles.steward, id, "x").await.unwrap();
    append(&roles.gateway).await;
    let head = audit::head(&roles.gateway).await.unwrap();

    for action in ["stopSystem", "resumeSystem"] {
        let forged = format!(
            "insert into geekofio.audit_entry
            (sequence, time_micros, chain, action, resource, context, outcome,
             previous_hash, hash)
         select sequence + 1, time_micros, chain, 'Geekofio::Action::\"{action}\"',
                'Geekofio::Stop::\"{}\"', context, outcome, hash, hash
           from geekofio.audit_entry order by sequence desc limit 1",
            id.0
        );
        assert_refused_by(
            raw(&roles.gateway, &forged).await,
            "audit_entry_one_per_steward_act",
        );
    }
    assert_eq!(audit::head(&roles.gateway).await.unwrap(), head);
}

#[sqlx::test(migrations = false)]
async fn a_stop_record_the_log_cannot_read_stops_the_log(pool: PgPool) {
    let roles = roles(pool).await;
    run(
        &roles.owner,
        "revoke select on geekofio.steward_resume from geekofio_gateway",
    )
    .await;

    let refused = try_append(&roles.gateway).await;

    assert!(
        matches!(&refused, Err(StoreError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{refused:?}"
    );
    assert_eq!(count(&roles.owner, "audit_entry").await, 0);
}
