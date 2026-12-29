//! The audit log and the one-screen status.

mod common;

use common::store::DAY;
use common::store::approval::{AS_GATEWAY, file, publish};
use common::store::audit::append;
use common::*;
use geekofio_steward::USAGE;
use geekofio_store::audit;
use sqlx::PgPool;

async fn head_line(pool: &PgPool) -> String {
    audit::head(pool).await.unwrap().to_line()
}

/// Removes or changes entries as only the table's owner can.
async fn tamper(pool: &PgPool, sql: &'static str) {
    run(pool, "alter table geekofio.audit_entry disable trigger all").await;
    run(pool, sql).await;
}

#[sqlx::test(migrations = false)]
async fn a_sound_log_gives_its_head_to_keep(pool: PgPool) {
    migrate(&pool).await;
    let out = done(&pool, &["audit", "verify"]).await;
    assert!(out.starts_with("the log verifies: 0 entries\n"), "{out}");

    append(&pool).await;
    append(&pool).await;
    let out = done(&pool, &["audit", "verify"]).await;
    assert!(out.starts_with("the log verifies: 2 entries\n"), "{out}");
    assert!(out.contains("cut off the end"), "{out}");
    let kept = head_line(&pool).await;
    assert!(out.ends_with(&format!("somewhere else:\n{kept}")), "{out}");

    append(&pool).await;
    let line = ["audit", "verify", "--from", kept.trim_end()];
    let out = done(&pool, &line).await;
    assert!(out.starts_with("the log verifies: 3 entries\n"), "{out}");
    assert!(out.contains("still begins with the head given"), "{out}");
    assert!(!out.contains("cut off"), "{out}");
    assert!(out.ends_with(&head_line(&pool).await), "{out}");
}

#[sqlx::test(migrations = false)]
async fn a_log_cut_short_or_changed_is_not_trusted(pool: PgPool) {
    migrate(&pool).await;
    append(&pool).await;
    append(&pool).await;
    let kept = head_line(&pool).await;
    tamper(&pool, "delete from geekofio.audit_entry where sequence = 1").await;
    done(&pool, &["audit", "verify"]).await;
    untrusted(&pool, &["audit", "verify", "--from", &kept], "2").await;

    tamper(&pool, "update geekofio.audit_entry set action = 'other'").await;
    untrusted(&pool, &["audit", "verify"], "0").await;

    let empty = format!("geekofio-audit-head v1 0 {}", "0".repeat(64));
    refused(&pool, &["audit", "verify", "--from", &empty], "no entries").await;
    let output = tool(&pool, &["audit", "verify", "--from", "nonsense"]).await;
    assert_eq!(output.code, USAGE, "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn status_is_one_screen(pool: PgPool) {
    migrate(&pool).await;
    assert_eq!(
        done(&pool, &["status"]).await,
        "lease: lapsed: there has never been a check-in\nrequests waiting: 0\n\
         audit log: 0 entries, verifies\n\
         spending this month: no cap is set, so every cost is refused\n\
         forbidden since check-in: 0 (no check-in yet)\n\
         open reservations: none\nroot agents\n"
    );
    check_in(&pool, DAY).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    file(&gateway, &publish()).await;
    append(&pool).await;
    let out = done(&pool, &["status"]).await;
    assert!(out.starts_with("lease: current, expires 2"), "{out}");
    assert!(out.contains("(in 0d 23h 59m)\n"), "{out}");
    assert!(out.contains("requests waiting: 1\n"), "{out}");
    assert!(out.contains("audit log: 1 entries, verifies\n"), "{out}");

    run(
        &pool,
        "insert into geekofio.approval_request
             (expires_at, chain, action, resource, context, digest)
         values (now() + interval '1 day', '{a}', 'b', 'c', '{}', decode(repeat('00', 32), 'hex'))",
    )
    .await;
    let out = done(&pool, &["status"]).await;
    let damaged = "requests waiting: 2, of which 1 ALTERED or UNREADABLE\n";
    assert!(out.contains(damaged), "{out}");
}

#[sqlx::test(migrations = false)]
async fn status_shows_what_it_can_and_fails_for_the_rest(pool: PgPool) {
    migrate(&pool).await;
    append(&pool).await;
    tamper(&pool, "update geekofio.audit_entry set action = 'other'").await;
    let output = untrusted(&pool, &["status"], "0").await;
    assert!(output.out.contains("requests waiting: 0\n"), "{output:?}");
    assert!(
        output.out.contains("audit log: CANNOT BE TRUSTED"),
        "{output:?}"
    );
    assert!(output.out.contains("root agents\n"), "{output:?}");

    run(
        &pool,
        "revoke select on geekofio.agent from geekofio_steward",
    )
    .await;
    run(
        &pool,
        "revoke select on geekofio.steward_check_in from geekofio_steward",
    )
    .await;
    // The first failure is the one reported.
    let output = untrusted(&pool, &["status"], "the lease cannot be read").await;
    assert!(
        output.out.starts_with("lease: CANNOT BE TRUSTED"),
        "{output:?}"
    );
    assert!(output.out.ends_with("  CANNOT BE READ\n"), "{output:?}");
}
