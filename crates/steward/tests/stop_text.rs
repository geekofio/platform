//! What the steward sees of a note or a reason, kept or gone.

mod common;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::*;
use geekofio_steward::{DONE, UNTRUSTED};
use sqlx::PgPool;

const GONE_NOTE: &str = "  note      [the text has been deleted]\n";
const GONE_REASON: &str = "  reason    [the text has been deleted]\n";

#[sqlx::test(migrations = false)]
async fn a_deleted_note_and_reason_are_said_to_be_gone(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &["stop", "--note", "odd spending", "--yes"]).await;
    done(
        &pool,
        &[
            "resume",
            "1",
            "--seen",
            "1",
            "--reason",
            "read the log",
            "--yes",
        ],
    )
    .await;
    let out = done(&pool, &["status"]).await;
    assert!(out.contains("  note      | odd spending\n"), "{out}");
    assert!(out.contains("  reason    | read the log\n"), "{out}");

    run(&pool, "delete from geekofio.kept_text").await;

    let out = done(&pool, &["status"]).await;
    assert!(out.contains(GONE_NOTE), "{out}");
    assert!(out.contains(GONE_REASON), "{out}");
    assert!(!out.contains("odd spending"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_whose_note_is_refused_stops_and_says_so(pool: PgPool) {
    migrate(&pool).await;
    for (note, why) in [
        ("", "a note must not be blank"),
        ("a\nb", "a note must be one line"),
    ] {
        let output = tool(&pool, &["stop", "--note", note, "--yes"]).await;
        assert_eq!(output.code, DONE, "{output:?}");
        let said = format!("THE NOTE WAS NOT KEPT: {why}");
        assert!(output.out.contains(&said), "{output:?}");
        assert!(output.err.contains(&said), "{output:?}");
        assert!(output.out.contains("stopped.\n"), "{output:?}");
    }
    let out = done(&pool, &["stop", "--note", "kept", "--yes"]).await;
    assert!(!out.contains("NOT KEPT"), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_note_that_cannot_be_read_is_not_taken_for_deleted(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &["stop", "--note", "odd spending", "--yes"]).await;
    run(
        &pool,
        "revoke select on geekofio.kept_text from geekofio_steward",
    )
    .await;

    let output = tool(&pool, &["status"]).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.out.contains("[CANNOT BE READ]"), "{output:?}");
    assert!(!output.out.contains("deleted"), "{output:?}");

    // A review that cannot see the note ends nothing.
    let resume = ["resume", "1", "--seen", "1", "--reason", "x", "--yes"];
    let output = tool(&pool, &resume).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(!output.out.contains("resume: end stop"), "{output:?}");
    assert!(!output.out.contains("sending"), "{output:?}");
    run(
        &pool,
        "grant select on geekofio.kept_text to geekofio_steward",
    )
    .await;
    done(&pool, &resume).await;
}

#[sqlx::test(migrations = false)]
async fn the_earlier_note_is_shown_only_while_the_system_is_stopped(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &["stop", "--note", "odd spending", "--yes"]).await;
    done(&pool, &["stop", "--yes"]).await;
    let earlier = "UTC, by the steward\n  note      | odd spending\nstop 2: in force";
    let out = done(&pool, &["status"]).await;
    assert!(out.contains(earlier), "{out}");

    done(
        &pool,
        &[
            "resume",
            "2",
            "--seen",
            "2",
            "--reason",
            "read the log",
            "--yes",
        ],
    )
    .await;

    let out = done(&pool, &["status"]).await;
    assert!(out.contains("stop 2: made"), "{out}");
    assert!(!out.contains("in force since"), "{out}");
    assert!(!out.contains("odd spending"), "{out}");
}

/// Forwards to the database. The first `COMMIT` reaches it, and its reply does not come back.
fn loses_one_commit_reply(listener: TcpListener, server: String) {
    let lost = Arc::new(AtomicBool::new(false));
    for client in listener.incoming() {
        let mut client = client.unwrap();
        let mut upstream = TcpStream::connect(&server).unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let (mut from, mut to) = (upstream.try_clone().unwrap(), client.try_clone().unwrap());
        let drop_next = Arc::clone(&cut);
        std::thread::spawn(move || {
            let mut bytes = [0; 65_536];
            while let Ok(read @ 1..) = from.read(&mut bytes) {
                if drop_next.load(Ordering::SeqCst) || to.write_all(&bytes[..read]).is_err() {
                    break;
                }
            }
            let _ = to.shutdown(Shutdown::Both);
        });
        let lost = Arc::clone(&lost);
        std::thread::spawn(move || {
            let mut bytes = [0; 65_536];
            while let Ok(read @ 1..) = client.read(&mut bytes) {
                let commit = bytes[..read].windows(6).any(|part| part == b"COMMIT");
                if commit && !lost.swap(true, Ordering::SeqCst) {
                    cut.store(true, Ordering::SeqCst);
                }
                if upstream.write_all(&bytes[..read]).is_err() {
                    break;
                }
            }
        });
    }
}

#[sqlx::test(migrations = false)]
async fn a_lost_commit_reply_leaves_the_note_on_the_earlier_stop(pool: PgPool) {
    migrate(&pool).await;
    let direct = url(&pool);
    let (before, after) = direct.rsplit_once('@').unwrap();
    let (server, database) = after.split_once('/').unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap();
    let server = server.to_owned();
    std::thread::spawn(move || loses_one_commit_reply(listener, server));
    let through = format!("{before}@{relay}/{database}?sslmode=disable");

    let line = ["stop", "--note", "odd spending", "--yes"];
    let output = geekofio_steward::run(args(&line), Some(through.into())).await;

    assert_eq!(output.code, DONE, "{output:?}");
    for said in [
        "THE NOTE MAY NOT HAVE BEEN KEPT: the commit failed",
        "A second stop was written without the note. An earlier stop may hold it.",
    ] {
        assert!(output.out.contains(said), "{output:?}");
        assert!(output.err.contains(said), "{output:?}");
    }
    assert!(!output.out.contains("WAS NOT KEPT"), "{output:?}");
    let earlier = "UTC, by the steward\n  note      | odd spending\nstop 2: in force";
    let out = done(&pool, &["status"]).await;
    assert!(out.contains("stop 2: in force"), "{out}");
    assert!(out.contains(earlier), "{out}");
}
