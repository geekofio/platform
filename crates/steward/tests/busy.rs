//! A write that gives up waiting for a lock is known not to have happened, and says so.

mod common;

use common::store::approval::{AS_GATEWAY, file, publish};
use common::*;
use geekofio_steward::REFUSED;
use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn a_write_kept_waiting_is_reported_as_not_written(pool: PgPool) {
    migrate(&pool).await;
    let root = [
        "agents",
        "create-root",
        "boss",
        "--expires",
        "2099-01-01",
        "--kind=reader",
        "--actions=readTask",
    ];
    done(&pool, &[&root[..], &["--yes"]].concat()).await;
    done(&pool, &["cap", "set", "300", "--yes"]).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let first = file(&gateway, &publish()).await.0.to_string();
    let second = file(&gateway, &publish()).await.0.to_string();
    let shown = done(&pool, &["show", &first]).await;
    let digest = value(&shown, "  digest    ");
    let approve = ["approve", &first, "--digest", digest, "--yes"];
    let refuse = ["refuse", &second, "--digest", digest, "--yes"];
    let fund = ["allowance", "set", "boss", "1", "--yes"];
    let other = [
        "agents",
        "create-root",
        "two",
        "--expires",
        "2099-01-01",
        "--kind=reader",
        "--actions=readTask",
        "--yes",
    ];
    let before = rows(&pool).await;

    let mut holder = pool.begin().await.unwrap();
    for sql in [
        "select id from geekofio.approval_request for update",
        "select id from geekofio.ledger_account for update",
        "select pg_advisory_xact_lock(hashtextextended('geekofio.agent', 0))",
    ] {
        sqlx::query(sql).fetch_all(&mut *holder).await.unwrap();
    }
    let outputs = tokio::join!(
        tool(&pool, &approve),
        tool(&pool, &refuse),
        tool(&pool, &fund),
        tool(&pool, &other),
    );
    for output in [outputs.0, outputs.1, outputs.2, outputs.3] {
        assert_eq!(output.code, REFUSED, "{output:?}");
        assert_eq!(
            output.err, "the database is busy: nothing was written, run it again\n",
            "{output:?}"
        );
    }
    holder.rollback().await.unwrap();
    assert_eq!(rows(&pool).await, before);
    for line in [&approve[..], &refuse, &fund, &other] {
        done(&pool, line).await;
    }
}
