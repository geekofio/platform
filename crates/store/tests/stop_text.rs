//! Stop notes and resume reasons are kept where they can be deleted, the log holds only their
//! fingerprints, and no note holds back a stop.

mod common;

use std::fs;
use std::time::{Duration, Instant};

use common::audit::{append, assert_sound, try_append};
use common::{DAY, check_in, code, migrate, run, session};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::stop::{self, NoteError, ResumeError, StopError, Written};
use geekofio_store::text;
use sqlx::{AssertSqlSafe, PgPool};

const AS_GATEWAY: &str = "set role geekofio_gateway";
const AS_STEWARD: &str = "set role geekofio_steward";
const PERMISSION_DENIED: &str = "42501";
const NOTE: &str = "zyzzyva jukebox vexed";

async fn roles(pool: &PgPool) -> (PgPool, PgPool) {
    migrate(pool).await;
    (
        session(pool, AS_GATEWAY).await,
        session(pool, AS_STEWARD).await,
    )
}

async fn assert_stopped(pool: &PgPool) {
    let reading = lease::read(pool).await;
    assert!(
        matches!(reading.state(), LeaseState::Stopped),
        "{reading:?}"
    );
}

async fn note_of(steward: &PgPool) -> Option<Written> {
    stop::latest(steward).await.unwrap().expect("a stop").note
}

/// The logged contexts of the stops and resumes, oldest first.
async fn contexts(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "select context::text from geekofio.audit_entry
          where resource like 'Geekofio::Stop::%' order by sequence",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The context's one string, checked to sit under `name` beside the time and nothing else.
fn fingerprint_in(context: &str, name: &str) -> String {
    let nodes: Vec<(Option<String>, String, serde_json::Value)> =
        serde_json::from_str(context).unwrap();
    let shape: Vec<(Option<&str>, &str)> = nodes
        .iter()
        .map(|(name, tag, _)| (name.as_deref(), tag.as_str()))
        .collect();
    // A stop also says which role made it, and a resume how many stops it counted.
    let stop = name == "noteFingerprint";
    let also = if stop {
        (Some("byRole"), "string")
    } else {
        (Some("stopsReviewed"), "long")
    };
    assert_eq!(shape.len(), 4, "{context}");
    assert!(shape.contains(&also), "{context}");
    assert!(shape.contains(&(None, "record")), "{context}");
    assert!(shape.contains(&(Some("atMicros"), "long")), "{context}");
    assert!(shape.contains(&(Some(name), "string")), "{context}");
    let value = nodes
        .iter()
        .find(|node| node.0.as_deref() == Some(name))
        .and_then(|node| node.2.as_str())
        .unwrap();
    assert_eq!(value.len(), 64, "{context}");
    assert!(value.bytes().all(|byte| byte.is_ascii_hexdigit()));
    value.to_owned()
}

/// No four characters of `written` in a row appear in the context.
fn assert_holds_none_of(context: &str, written: &str) {
    let characters: Vec<char> = written.chars().collect();
    for window in characters.windows(4) {
        let part: String = window.iter().collect();
        assert!(!context.contains(&part), "{part:?} in {context}");
    }
}

#[sqlx::test(migrations = false)]
async fn the_log_holds_a_fingerprint_and_no_part_of_the_text(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let reason = "quixotic wombats returned";
    let id = stop::stop(&steward, Some(NOTE)).await.unwrap().id;
    common::resume(&steward, id, reason).await.unwrap();
    append(&gateway).await;

    let logged = contexts(&pool).await;
    assert_eq!(logged.len(), 2);
    let note = fingerprint_in(&logged[0], "noteFingerprint");
    let why = fingerprint_in(&logged[1], "reasonFingerprint");
    assert_holds_none_of(&logged[0], NOTE);
    assert_holds_none_of(&logged[1], reason);

    let latest = stop::latest(&steward).await.unwrap().unwrap();
    assert_eq!(latest.note.unwrap().fingerprint.to_string(), note);
    assert_eq!(latest.resumed.unwrap().reason.fingerprint.to_string(), why);
    assert_sound(&gateway).await;
}

#[sqlx::test(migrations = false)]
async fn the_same_note_twice_has_two_fingerprints(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    stop::stop(&steward, Some(NOTE)).await.unwrap();
    stop::stop(&steward, Some(NOTE)).await.unwrap();
    append(&gateway).await;

    let logged = contexts(&pool).await;
    let first = fingerprint_in(&logged[0], "noteFingerprint");
    let second = fingerprint_in(&logged[1], "noteFingerprint");
    assert_ne!(first, second);
}

#[sqlx::test(migrations = false)]
async fn a_stop_with_no_note_or_an_empty_one_stops_and_is_logged(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    for note in [None, Some("")] {
        let made = stop::stop(&steward, note).await.unwrap();
        assert_stopped(&gateway).await;
        assert_eq!(note_of(&steward).await, None);
        assert_eq!(made.note_lost.is_some(), note.is_some(), "{note:?}");
    }
    append(&gateway).await;

    let logged = contexts(&pool).await;
    assert_eq!(logged.len(), 2);
    for context in logged {
        assert!(!context.contains("Fingerprint"), "{context}");
    }
}

#[sqlx::test(migrations = false)]
async fn the_gateway_reads_neither_note_nor_reason(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let id = stop::stop(&steward, Some(NOTE)).await.unwrap().id;
    common::resume(&steward, id, "reviewed").await.unwrap();

    let latest = stop::latest(&gateway).await.unwrap().unwrap();
    let written = [latest.note.unwrap(), latest.resumed.unwrap().reason];
    for (written, body) in written.into_iter().zip([NOTE, "reviewed"]) {
        assert_eq!(text::read(&gateway, written.text).await.unwrap(), None);
        let kept = text::read(&steward, written.text).await.unwrap();
        assert_eq!(kept.as_deref(), Some(body));
    }
    let seen: i64 = sqlx::query_scalar("select count(*) from geekofio.kept_text")
        .fetch_one(&gateway)
        .await
        .unwrap();
    assert_eq!(seen, 0);
}

#[sqlx::test(migrations = false)]
async fn a_deleted_note_leaves_the_log_sound_and_the_stop_in_force(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    stop::stop(&steward, Some(NOTE)).await.unwrap();
    append(&gateway).await;
    let logged = contexts(&pool).await;
    let head = assert_sound(&gateway).await;
    let written = note_of(&steward).await.unwrap();

    assert!(text::delete(&steward, written.text).await.unwrap());

    assert_eq!(assert_sound(&gateway).await, head);
    assert_eq!(contexts(&pool).await, logged);
    assert_eq!(note_of(&steward).await, Some(written));
    assert_eq!(text::read(&steward, written.text).await.unwrap(), None);
    assert_stopped(&gateway).await;
    append(&gateway).await;
    assert_sound(&gateway).await;
}

/// An entry written after the text is gone is the one that would have been written before.
#[sqlx::test(migrations = false)]
async fn a_note_deleted_before_the_entry_is_still_logged(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    stop::stop(&steward, Some(NOTE)).await.unwrap();
    let written = note_of(&steward).await.unwrap();
    assert!(text::delete(&steward, written.text).await.unwrap());

    append(&gateway).await;

    let logged = contexts(&pool).await;
    assert_eq!(
        fingerprint_in(&logged[0], "noteFingerprint"),
        written.fingerprint.to_string()
    );
}

/// Ways for keeping a text to fail, each with what undoes it.
const BROKEN: [(&str, &str); 3] = [
    (
        "revoke insert (body) on geekofio.kept_text from geekofio_steward",
        "grant insert (body) on geekofio.kept_text to geekofio_steward",
    ),
    (
        "create function public.broken() returns trigger language plpgsql as
           $$ begin raise exception 'broken'; end $$;
         create trigger broken before insert on geekofio.kept_text
           for each row execute function public.broken()",
        "drop function public.broken() cascade",
    ),
    // Held past the whole transaction's bound, which ends the session.
    (
        "create function public.broken() returns trigger language plpgsql as
           $$ begin perform pg_sleep(60); return new; end $$;
         create trigger broken before insert on geekofio.kept_text
           for each row execute function public.broken()",
        "drop function public.broken() cascade",
    ),
];

#[sqlx::test(migrations = false)]
async fn a_text_that_cannot_be_kept_does_not_hold_back_a_stop(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    for (broken, mended) in BROKEN {
        check_in(&steward, DAY).await;
        run(&pool, broken).await;
        let began = Instant::now();

        let made = stop::stop(&steward, Some(NOTE)).await.unwrap();

        assert!(began.elapsed() < Duration::from_secs(30), "{broken}");
        assert!(
            matches!(made.note_lost, Some(NoteError::Database(_))),
            "{broken}: {:?}",
            made.note_lost
        );
        assert_stopped(&gateway).await;
        assert_eq!(note_of(&steward).await, None);
        run(&pool, mended).await;
        common::resume(&steward, made.id, "drill").await.unwrap();
    }
}

#[sqlx::test(migrations = false)]
async fn a_reason_that_cannot_be_kept_resumes_nothing(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let id = stop::stop(&steward, None).await.unwrap().id;
    let (broken, mended) = BROKEN[0];
    run(&pool, broken).await;

    let refused = common::resume(&steward, id, "reviewed").await;

    assert!(
        matches!(&refused, Err(ResumeError::Database(e)) if code(e).as_deref() == Some(PERMISSION_DENIED)),
        "{refused:?}"
    );
    assert_stopped(&gateway).await;
    run(&pool, mended).await;
    common::resume(&steward, id, "reviewed").await.unwrap();
}

/// A commit that fails leaves it open whether the note went in, so the stop is made again.
#[sqlx::test(migrations = false)]
async fn a_commit_that_fails_with_the_note_is_followed_by_a_stop_without_it(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    run(
        &pool,
        "create function public.refuse() returns trigger language plpgsql as
           $$ begin raise exception 'refused'; end $$;
         create constraint trigger refuse after insert on geekofio.kept_text
           deferrable initially deferred
           for each row execute function public.refuse()",
    )
    .await;

    let made = stop::stop(&steward, Some(NOTE)).await.unwrap();

    assert!(
        matches!(made.note_lost, Some(NoteError::Unknown(_))),
        "{:?}",
        made.note_lost
    );
    assert_stopped(&gateway).await;

    // With the stop alone refused too, the first try may still be in the record.
    run(
        &pool,
        "create trigger refuse_bare before insert on geekofio.steward_stop
           for each row when (new.text_id is null) execute function public.refuse()",
    )
    .await;
    let failed = stop::stop(&steward, Some(NOTE)).await;
    assert!(matches!(failed, Err(StopError::Unknown(_))), "{failed:?}");
    let failed = stop::stop(&steward, None).await;
    assert!(matches!(failed, Err(StopError::Database(_))), "{failed:?}");
}

#[sqlx::test(migrations = false)]
async fn a_row_written_past_the_store_names_a_sound_text(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let insert = |text: i64, bytes: usize| {
        format!(
            "insert into geekofio.steward_stop (text_id, fingerprint)
             values ({text}, decode(repeat('00', {bytes}), 'hex'))"
        )
    };
    let keep = async |pool: &PgPool, body: &str| text::keep(pool, body).await.unwrap().0.0;
    let sound = keep(&steward, "sound").await;
    let refusals = [
        (insert(sound + 100, 32), "steward_stop_note_kept"),
        // The gateway could read this one.
        (
            insert(keep(&gateway, "seen").await, 32),
            "steward_stop_note_kept",
        ),
        (
            insert(keep(&steward, " ").await, 32),
            "steward_stop_note_given",
        ),
        (
            insert(keep(&steward, &"x".repeat(501)).await, 32),
            "steward_stop_note_length",
        ),
        (
            insert(keep(&steward, "a\nb").await, 32),
            "steward_stop_note_printable",
        ),
        (insert(sound, 31), "steward_stop_fingerprint_length"),
        (insert(sound, 33), "steward_stop_fingerprint_length"),
        (
            format!("insert into geekofio.steward_stop (text_id) values ({sound})"),
            "steward_stop_note_whole",
        ),
        (
            "insert into geekofio.steward_stop (fingerprint)
             values (decode(repeat('00', 32), 'hex'))"
                .to_owned(),
            "steward_stop_note_whole",
        ),
    ];
    for (sql, constraint) in refusals {
        let error = sqlx::query(AssertSqlSafe(sql.clone()))
            .execute(&steward)
            .await
            .expect_err(&sql);
        let by = error.as_database_error().and_then(|e| e.constraint());
        assert_eq!(by, Some(constraint), "{sql}: {error}");
    }
    sqlx::query(AssertSqlSafe(insert(sound, 32)))
        .execute(&steward)
        .await
        .unwrap();
    append(&gateway).await;
}

#[sqlx::test(migrations = false)]
async fn a_text_belongs_to_one_act(pool: PgPool) {
    let (_, steward) = roles(&pool).await;
    let keep = async || text::keep(&steward, "words").await.unwrap().0.0;
    let print = "decode(repeat('00', 32), 'hex')";
    let stop_with = |text: i64| {
        format!("insert into geekofio.steward_stop (text_id, fingerprint) values ({text}, {print})")
    };
    let resume_with = |text: i64| {
        format!(
            "insert into geekofio.steward_resume (stop_id, stops_reviewed, text_id, fingerprint)
             select pg_catalog.max(id), pg_catalog.count(*), {text}, {print}
               from geekofio.steward_stop"
        )
    };
    let run_as_steward = async |sql: String| {
        let done = sqlx::raw_sql(AssertSqlSafe(sql)).execute(&steward).await;
        done.map(drop).map_err(|error| {
            let by = error.as_database_error().and_then(|e| e.constraint());
            by.map(str::to_owned).expect("a constraint")
        })
    };
    let refused = |constraint: &str| Err(constraint.to_owned());
    let (noted, reason) = (keep().await, keep().await);
    run_as_steward(stop_with(noted)).await.unwrap();

    // Two stops.
    let again = run_as_steward(stop_with(noted)).await;
    assert_eq!(again, refused("steward_stop_note_once"));
    run_as_steward(stop_with(keep().await)).await.unwrap();
    // A resume with a stop's note.
    let taken = run_as_steward(resume_with(noted)).await;
    assert_eq!(taken, refused("steward_resume_reason_once"));
    run_as_steward(resume_with(reason)).await.unwrap();
    // A stop with a resume's reason.
    let taken = run_as_steward(stop_with(reason)).await;
    assert_eq!(taken, refused("steward_stop_note_once"));
    run_as_steward(stop_with(keep().await)).await.unwrap();
    // Two resumes.
    let again = run_as_steward(resume_with(reason)).await;
    assert_eq!(again, refused("steward_resume_reason_once"));
    run_as_steward(resume_with(keep().await)).await.unwrap();
    // Both acts in one statement.
    let both = |note: i64, why: i64| {
        format!(
            "with made as (
                 insert into geekofio.steward_stop (text_id, fingerprint)
                 values ({note}, {print}) returning id)
             insert into geekofio.steward_resume (stop_id, stops_reviewed, text_id, fingerprint)
             select id,
                    (select pg_catalog.count(*) operator(pg_catalog.+) 1
                       from geekofio.steward_stop),
                    {why}, {print} from made"
        )
    };
    let shared = keep().await;
    let taken = run_as_steward(both(shared, shared)).await;
    assert_eq!(taken, refused("steward_resume_reason_once"));
    run_as_steward(both(shared, keep().await)).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn every_stop_in_force_is_listed_oldest_first_with_its_note(pool: PgPool) {
    let (_, steward) = roles(&pool).await;
    let listed = async || {
        let standing = stop::in_force(&steward).await.unwrap();
        let stops: Vec<_> = standing
            .stops
            .into_iter()
            .map(|stop| (stop.id, stop.by_role, stop.body))
            .collect();
        (standing.recorded, stops)
    };
    assert_eq!(listed().await, (0, Vec::new()));
    // A stop that is rolled back takes a number, so the count is not the latest stop's.
    let mut undone = steward.begin().await.unwrap();
    sqlx::query("insert into geekofio.steward_stop default values")
        .execute(&mut *undone)
        .await
        .unwrap();
    undone.rollback().await.unwrap();
    let noted = stop::stop(&steward, Some(NOTE)).await.unwrap().id;
    let written = note_of(&steward).await.unwrap();
    let bare = stop::stop(&steward, None).await.unwrap().id;
    let by = || Some("geekofio_steward".to_owned());
    let note = Some(NOTE.to_owned());
    assert_eq!(
        listed().await,
        (2, vec![(noted, by(), note), (bare, by(), None)])
    );

    assert!(text::delete(&steward, written.text).await.unwrap());
    let first = stop::in_force(&steward).await.unwrap().stops.remove(0);
    assert_eq!((first.note, first.body), (Some(written), None));

    // A resume covers every stop up to the one it names.
    common::resume(&steward, bare, "reviewed").await.unwrap();
    assert_eq!(listed().await, (0, Vec::new()));
    let last = stop::stop(&steward, None).await.unwrap().id;
    assert_eq!(listed().await, (3, vec![(last, by(), None)]));
}

#[sqlx::test(migrations = false)]
async fn the_resumes_entry_carries_the_count_of_stops_reviewed(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    // A stop that is rolled back takes a number, so no stop's number is the count.
    let mut undone = steward.begin().await.unwrap();
    sqlx::query("insert into geekofio.steward_stop default values")
        .execute(&mut *undone)
        .await
        .unwrap();
    undone.rollback().await.unwrap();
    stop::stop(&steward, None).await.unwrap();
    let latest = stop::stop(&steward, None).await.unwrap().id;
    common::resume(&steward, latest, "reviewed").await.unwrap();
    append(&gateway).await;

    let logged = contexts(&pool).await;
    let nodes: Vec<(Option<String>, String, serde_json::Value)> =
        serde_json::from_str(logged.last().unwrap()).unwrap();
    let reviewed = nodes
        .iter()
        .find(|node| node.0.as_deref() == Some("stopsReviewed"))
        .and_then(|node| node.2.as_i64());
    assert_eq!(reviewed, Some(2), "{logged:?}");
    assert_eq!(latest.0, 3);
}

#[sqlx::test(migrations = false)]
async fn a_record_that_holds_rows_is_not_migrated(pool: PgPool) {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
    let mut files: Vec<(i64, std::path::PathBuf)> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            (name.split('_').next().unwrap().parse().unwrap(), path)
        })
        .collect();
    files.sort();
    let apply = async |pool: &PgPool, path: &std::path::Path| {
        let sql = fs::read_to_string(path).unwrap();
        sqlx::raw_sql(AssertSqlSafe(sql)).execute(pool).await
    };
    for (_, path) in files.iter().filter(|file| file.0 < 24) {
        apply(&pool, path).await.unwrap();
    }
    run(
        &pool,
        "insert into geekofio.steward_stop (note) values ('kept')",
    )
    .await;
    let (_, stop_text) = files.iter().find(|file| file.0 == 24).unwrap();

    let error = apply(&pool, stop_text).await.unwrap_err();

    let message = error.to_string();
    assert!(message.contains("recreate the database"), "{message}");
    let note: String = sqlx::query_scalar("select note from geekofio.steward_stop")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(note, "kept");
}

/// A try that is rolled back uses up an id, so only the order of ids counts.
#[sqlx::test(migrations = false)]
async fn stops_stay_in_order_around_one_that_loses_its_note(pool: PgPool) {
    let (gateway, steward) = roles(&pool).await;
    let first = stop::stop(&steward, Some(NOTE)).await.unwrap().id;
    let second = stop::stop(&steward, Some(" ")).await.unwrap().id;

    assert!(second.0 > first.0, "{first:?} {second:?}");
    assert!(matches!(
        common::resume(&steward, first, "stale").await,
        Err(ResumeError::Superseded)
    ));
    common::resume(&steward, second, "reviewed").await.unwrap();
    try_append(&gateway).await.unwrap();
    assert_eq!(contexts(&pool).await.len(), 3);
}
