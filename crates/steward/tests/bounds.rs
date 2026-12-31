//! A server that stops answering leaves neither a silent screen nor a wrong report.

mod common;

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::store::approval::{AS_GATEWAY, file, publish};
use common::*;
use geekofio_steward::{DONE, REFUSED, Setup, UNCONFIRMED, UNTRUSTED, run, run_into, run_with};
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
    plant(&pool, "steward_stop", "perform pg_sleep(20); return new;").await;
    let began = Instant::now();
    let output = tool_setup(bounded(SOON, NEVER), &pool, &["stop", "--yes"]).await;
    assert!(began.elapsed() < Duration::from_secs(10));
    // The server says it gave the statement up, so nothing was written.
    assert_eq!(output.code, REFUSED, "{output:?}");
    assert!(output.err.contains("statement timeout"), "{output:?}");
    assert!(
        output.err.contains("nothing was written: run `stop` again"),
        "{output:?}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_write_that_never_answers_is_reported_as_unsure(pool: PgPool) {
    migrate(&pool).await;
    plant(&pool, "steward_stop", "perform pg_sleep(8); return new;").await;
    let began = Instant::now();
    let output = tool_setup(bounded(NEVER, SOON), &pool, &["stop", "--yes"]).await;
    assert!(began.elapsed() < Duration::from_secs(7));
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.out.ends_with("sending\n"), "{output:?}");
    assert!(output.err.contains("run `stop` again"), "{output:?}");
}

#[sqlx::test(migrations = false)]
async fn only_a_stop_that_never_answers_is_told_to_run_again(pool: PgPool) {
    migrate(&pool).await;
    plant(
        &pool,
        "steward_check_in",
        "perform pg_sleep(8); return new;",
    )
    .await;
    let line = ["check-in", "--for", "1d", "--resume", "--yes"];
    let output = tool_setup(bounded(NEVER, SOON), &pool, &line).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("may or may not"), "{output:?}");
    assert!(!output.err.contains("`stop`"), "{output:?}");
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
    stall_reads_past(&pool, 0).await;
    let setup = bounded(NEVER, SOON);
    let output = tool_setup(setup, &pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, UNCONFIRMED, "{output:?}");
    assert!(output.err.contains("not confirmed stopped"), "{output:?}");
    assert!(output.err.contains("did not answer"), "{output:?}");
    assert!(!output.err.contains("may or may not"), "{output:?}");
    assert!(output.out.contains("the stop was written."), "{output:?}");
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
    let id = file(&gateway, &publish()).await.0.to_string();
    let shown = done(&pool, &["show", &id]).await;
    let digest = value(&shown, "  digest    ").to_owned();
    for table in [
        "steward_check_in",
        "steward_stop",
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

    let other = [
        "agents",
        "create-root",
        "two",
        "--expires",
        "2099-01-01",
        "--kind=reader",
        "--actions=readTask",
    ];
    for line in [
        &["check-in", "--for", "1d", "--resume"][..],
        &["approve", &id, "--digest", &digest],
        &["stop"],
        &other,
        &["allowance", "set", "boss", "1"],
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
    let line = ["allowance", "set", "boss", "1", "--yes"];
    let output = tool_setup(bounded(NEVER, SOON), &pool, &line).await;
    assert_eq!(output.code, DONE, "{output:?}");
    assert!(output.err.starts_with("THE WRITE WAS MADE."), "{output:?}");
}

/// Signs in whoever connects and then says nothing more.
fn goes_silent(listener: TcpListener) -> TcpListener {
    let (mut socket, _) = listener.accept().unwrap();
    let mut length = [0; 4];
    socket.read_exact(&mut length).unwrap();
    let mut startup = vec![0; u32::from_be_bytes(length) as usize - 4];
    socket.read_exact(&mut startup).unwrap();
    // Signed in, and ready for a query.
    socket
        .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I'])
        .unwrap();
    // Holds the connection until the program lets it go.
    let _ = socket.read_to_end(&mut Vec::new());
    // Still listening, and as silent, for whoever tries again.
    listener
}

#[tokio::test]
async fn a_server_that_goes_silent_after_signing_in_hangs_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || goes_silent(listener));
    let url = format!("postgres://u@127.0.0.1:{port}/d?sslmode=disable");
    let setup = Setup {
        connect_timeout: SOON,
        ..Setup::default()
    };
    let run = run_with(setup, args(&["stop", "--yes"]), Some(url.into()));
    let output = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the program hung");
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    assert!(output.err.contains("no answer in time"), "{output:?}");
    drop(server.join().unwrap());
}

#[sqlx::test(migrations = false)]
async fn a_stop_reads_nothing_before_it_writes(pool: PgPool) {
    migrate(&pool).await;
    check_in(&pool, common::store::DAY).await;
    // Slow while no stop is recorded, which is until the stop has been written.
    execute(
        &pool,
        "alter table geekofio.steward_check_in rename to real_check_in;
         create view geekofio.steward_check_in as
             select * from geekofio.real_check_in
              where case when (select count(*) from geekofio.steward_stop) = 0
                         then pg_sleep(8) is null else true end;
         grant select, insert (expires_at) on geekofio.steward_check_in to geekofio_steward",
    )
    .await;
    let began = Instant::now();
    let output = tool(&pool, &["stop", "--yes"]).await;
    assert_eq!(output.code, DONE, "{output:?}");
    assert!(began.elapsed() < Duration::from_secs(7), "{output:?}");
}

/// Forwards to the database, and keeps what the program said each time it took a turn.
fn relays(
    listener: TcpListener,
    server: String,
    turns: Arc<Mutex<Vec<String>>>,
    taken: Arc<AtomicUsize>,
) {
    for client in listener.incoming() {
        let client = client.unwrap();
        taken.fetch_add(1, Ordering::SeqCst);
        let upstream = TcpStream::connect(&server).unwrap();
        let answered = Arc::new(AtomicBool::new(true));
        let (mut from, mut to) = (upstream.try_clone().unwrap(), client.try_clone().unwrap());
        let spoke = Arc::clone(&answered);
        std::thread::spawn(move || {
            let mut bytes = [0; 65_536];
            while let Ok(read @ 1..) = from.read(&mut bytes) {
                spoke.store(true, Ordering::SeqCst);
                if to.write_all(&bytes[..read]).is_err() {
                    break;
                }
            }
        });
        let (mut from, mut to, turns) = (client, upstream, Arc::clone(&turns));
        std::thread::spawn(move || {
            let mut bytes = [0; 65_536];
            while let Ok(read @ 1..) = from.read(&mut bytes) {
                let said = String::from_utf8_lossy(&bytes[..read]).into_owned();
                let mut turns = turns.lock().unwrap();
                if answered.swap(false, Ordering::SeqCst) {
                    turns.push(said);
                } else if let Some(turn) = turns.last_mut() {
                    turn.push_str(&said);
                }
                if to.write_all(&bytes[..read]).is_err() {
                    break;
                }
            }
        });
    }
}

#[sqlx::test(migrations = false)]
async fn a_stop_takes_one_connection_and_ten_turns_once_signed_in(pool: PgPool) {
    migrate(&pool).await;
    let url = url(&pool);
    let (before, after) = url.rsplit_once('@').unwrap();
    let (server, database) = after.split_once('/').unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap();
    let turns = Arc::new(Mutex::new(Vec::new()));
    let taken = Arc::new(AtomicUsize::new(0));
    let (server, kept, count) = (server.to_owned(), Arc::clone(&turns), Arc::clone(&taken));
    std::thread::spawn(move || relays(listener, server, kept, count));

    let url = format!("{before}@{relay}/{database}?sslmode=disable");
    let output = run(args(&["stop", "--yes"]), Some(url.into())).await;
    assert_eq!(output.code, DONE, "{output:?}");
    assert_eq!(taken.load(Ordering::SeqCst), 1);
    let turns = turns.lock().unwrap();
    let from = turns
        .iter()
        .position(|turn| turn.contains("set role"))
        .unwrap();
    let to = turns
        .iter()
        .position(|turn| turn.contains("COMMIT"))
        .unwrap();
    assert!(turns[from].contains("current_user"), "{turns:#?}");
    assert_eq!(to - from + 1, 10, "{:#?}", &turns[from..=to]);
}

/// Refuses everyone who connects as a server that is still starting does.
fn still_starting(listener: TcpListener) {
    for socket in listener.incoming() {
        let mut socket = socket.unwrap();
        let mut length = [0; 4];
        socket.read_exact(&mut length).unwrap();
        let mut startup = vec![0; u32::from_be_bytes(length) as usize - 4];
        socket.read_exact(&mut startup).unwrap();
        let fields = b"SFATAL\0VFATAL\0C57P03\0Mstarting\0\0";
        let length = u32::try_from(fields.len() + 4).unwrap().to_be_bytes();
        let refusal = [&b"E"[..], &length, fields].concat();
        socket.write_all(&refusal).unwrap();
    }
}

/// What `status` says of a server it cannot sign in to.
async fn refusal(port: u16) -> String {
    let url = format!("postgres://u@127.0.0.1:{port}/d?sslmode=disable");
    let setup = Setup {
        connect_timeout: Duration::from_secs(1),
        ..Setup::default()
    };
    let output = run_with(setup, args(&["status"]), Some(url.into())).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
    output.err
}

#[tokio::test]
async fn why_a_server_was_not_reached_is_told_apart() {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let why = refusal(port).await;
    assert!(why.contains("connection refused"), "{why}");

    // Accepts, by way of the backlog, and never says a word.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let why = refusal(silent.local_addr().unwrap().port()).await;
    assert!(why.contains("no answer in time"), "{why}");

    let starting = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = starting.local_addr().unwrap().port();
    std::thread::spawn(move || still_starting(starting));
    let why = refusal(port).await;
    assert!(why.contains("SQLSTATE 57P03"), "{why}");
}
