//! A server that stops answering leaves neither a silent screen nor a wrong report.

mod common;

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use common::store::approval::{AS_GATEWAY, file, publish};
use common::*;
use geekofio_steward::{DONE, Setup, UNCONFIRMED, UNTRUSTED, run_into};
use geekofio_store::ledger;
use sqlx::{AssertSqlSafe, PgPool};

// Past the time a debug build takes to sign in.
const SOON: Duration = Duration::from_secs(3);
const NEVER: Duration = Duration::from_secs(120);

fn bounded(statement: Duration, command: Duration) -> Setup {
    Setup {
        statement_timeout: statement,
        command_timeout: command,
        ..Setup::default()
    }
}

async fn execute(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = false)]
async fn the_server_gives_up_on_a_statement(pool: PgPool) {
    migrate(&pool).await;
    plant(
        &pool,
        "steward_check_in",
        "perform pg_sleep(20); return new;",
    )
    .await;
    let began = Instant::now();
    let output = tool_setup(bounded(SOON, NEVER), &pool, &["stop", "--yes"]).await;
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.err.contains("statement timeout"), "{output:?}");
    assert!(output.err.contains("run `stop` again"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_write_that_never_answers_is_reported_as_unsure(pool: PgPool) {
    migrate(&pool).await;
    plant(
        &pool,
        "steward_check_in",
        "perform pg_sleep(8); return new;",
    )
    .await;
    let began = Instant::now();
    let output = tool_setup(bounded(NEVER, SOON), &pool, &["stop", "--yes"]).await;
    assert!(began.elapsed() < Duration::from_secs(7));
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.out.ends_with("sending\n"), "{output:?}");
    assert!(output.err.contains("run `stop` again"), "{output:?}");
}

/// Reading the lease takes forever once it holds more than `rows` check-ins.
async fn stall_reads_past(pool: &PgPool, rows: u32) {
    let sql = format!(
        "alter table geekofio.steward_check_in rename to real_check_in;
         create view geekofio.steward_check_in as
             select * from geekofio.real_check_in
              where case when (select count(*) from geekofio.real_check_in) > {rows}
                         then pg_sleep(8) is null else true end;
         grant select, insert (expires_at) on geekofio.steward_check_in to geekofio_steward"
    );
    execute(pool, &sql).await;
}

#[sqlx::test(migrations = false)]
async fn a_read_that_never_answers_wrote_nothing(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, common::store::DAY).await;
    stall_reads_past(&pool, 0).await;
    let output = tool_setup(bounded(NEVER, SOON), &pool, &["status"]).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("nothing was written"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn a_stop_that_is_never_confirmed_is_not_taken_for_done(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, common::store::DAY).await;
    stall_reads_past(&pool, 1).await;
    let setup = bounded(NEVER, SOON);
    let output = tool_setup(setup, &pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.err.contains("run `stop` again"), "{output:?}");
    assert!(output.err.contains("did not answer"), "{output:?}");
}

/// What has been flushed to the screen, apart from what only sits in a buffer.
#[derive(Clone, Default)]
struct Screen {
    buffered: Rc<RefCell<Vec<u8>>>,
    shown: Rc<RefCell<Vec<u8>>>,
}

impl Write for Screen {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffered.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut buffered = self.buffered.borrow_mut();
        self.shown.borrow_mut().append(&mut buffered);
        Ok(())
    }
}

async fn until_a_write_waits(pool: &PgPool) {
    for _ in 0..500 {
        let waiting: bool = sqlx::query_scalar(
            "select exists (select from pg_locks l join pg_database d on d.oid = l.database
              where d.datname = current_database() and l.locktype = 'advisory' and not l.granted)",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no write waited");
}

#[sqlx::test(migrations = false)]
async fn every_write_is_announced_before_it_is_sent(pool: PgPool) {
    migrate(&pool).await;
    let root = ["agents", "create-root", "boss", "--expires", "2099-01-01"];
    done(&pool, &[&root[..], &["--yes"]].concat()).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    ledger::open_account(&gateway, r#"Geekofio::Agent::"boss""#)
        .await
        .unwrap();
    let id = file(&gateway, &publish()).await.0.to_string();
    let shown = done(&pool, &["show", &id]).await;
    let digest = value(&shown, "  digest    ").to_owned();
    for table in [
        "steward_check_in",
        "agent",
        "ledger_transaction",
        "approval_decision",
    ] {
        plant(
            &pool,
            table,
            "perform pg_advisory_xact_lock(77); return new;",
        )
        .await;
    }
    let mut holder = pool.acquire().await.unwrap();

    let other = ["agents", "create-root", "two", "--expires", "2099-01-01"];
    for line in [
        &["check-in", "--for", "1d", "--resume"][..],
        &["stop"],
        &other,
        &["fund", "boss", "1"],
        &["approve", &id, "--digest", &digest],
    ] {
        sqlx::query("select pg_advisory_lock(77)")
            .execute(&mut *holder)
            .await
            .unwrap();
        let screen = Screen::default();
        let mut sink = screen.clone();
        let line = [line, &["--yes"]].concat();
        let url = url(&pool).into();
        let command = run_into(Setup::default(), args(&line), Some(url), &mut sink);
        let watch = async {
            until_a_write_waits(&pool).await;
            let shown = String::from_utf8(screen.shown.borrow().clone()).unwrap();
            assert!(shown.ends_with("sending\n"), "{line:?}: {shown:?}");
            sqlx::query("select pg_advisory_unlock(77)")
                .execute(&mut *holder)
                .await
                .unwrap();
        };
        let (output, ()) = tokio::join!(command, watch);
        assert_eq!(output.code, DONE, "{output:?}");
    }
}

#[sqlx::test(migrations = false)]
async fn a_transfer_that_is_never_confirmed_is_still_made(pool: PgPool) {
    migrate(&pool).await;
    let root = ["agents", "create-root", "boss", "--expires", "2099-01-01"];
    done(&pool, &[&root[..], &["--yes"]].concat()).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    ledger::open_account(&gateway, r#"Geekofio::Agent::"boss""#)
        .await
        .unwrap();
    // The balance is read at once before the transfer, and slowly after it.
    execute(
        &pool,
        "alter table geekofio.ledger_account enable row level security;
         create policy stall on geekofio.ledger_account to geekofio_steward using (
             case when exists (select from geekofio.ledger_transaction)
                  then pg_sleep(8) is null else true end);
         create policy open on geekofio.ledger_account as permissive for all
             to geekofio_gateway, current_user using (true)",
    )
    .await;
    let line = ["fund", "boss", "1", "--yes"];
    let output = tool_setup(bounded(NEVER, SOON), &pool, &line).await;
    assert_eq!(output.code, DONE, "{output:?}");
    assert!(output.err.starts_with("THE WRITE WAS MADE."), "{output:?}");
}
