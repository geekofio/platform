//! What the steward sees of a note or a reason, kept or gone.

mod common;

use common::*;
use geekofio_steward::UNTRUSTED;
use sqlx::PgPool;

const GONE_NOTE: &str = "  note      [the text has been deleted]\n";
const GONE_REASON: &str = "  reason    [the text has been deleted]\n";

#[sqlx::test(migrations = false)]
async fn a_deleted_note_and_reason_are_said_to_be_gone(pool: PgPool) {
    migrate(&pool).await;
    done(&pool, &["stop", "--note", "odd spending", "--yes"]).await;
    done(&pool, &["resume", "1", "--reason", "read the log", "--yes"]).await;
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
        let out = done(&pool, &["stop", "--note", note, "--yes"]).await;
        let said = format!("THE NOTE WAS NOT KEPT: {why}");
        assert!(out.contains(&said), "{out}");
        assert!(out.contains("stopped.\n"), "{out}");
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
    let resume = ["resume", "1", "--reason", "x", "--yes"];
    let output = tool(&pool, &resume).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    run(
        &pool,
        "grant select on geekofio.kept_text to geekofio_steward",
    )
    .await;
    done(&pool, &resume).await;
}
