//! A session is the role asked for, or there is no pool.

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use geekofio_connect::{Error, Role, Settings, open, options, private, url};
use sqlx::PgPool;

const SETTINGS: Settings = Settings {
    application: "geekofio-test",
    connect_timeout: Duration::from_secs(10),
    lock_timeout: Duration::from_millis(1100),
    statement_timeout: Duration::from_millis(2200),
    idle_timeout: Duration::from_millis(3300),
    release_wait: None,
};
// Built-in roles, so that no test needs the store's schema.
const MONITOR: Role = Role {
    name: "pg_monitor",
    assume: "set role pg_monitor",
};
const SIGNAL: Role = Role {
    name: "pg_signal_backend",
    assume: "set role pg_signal_backend",
};
const ABSENT: Role = Role {
    name: "geekofio_absent",
    assume: "set role geekofio_absent",
};
const UNTAKEN: Role = Role {
    name: "pg_monitor",
    assume: "select 1",
};

/// The test database's own URL.
fn own_url(pool: &PgPool) -> String {
    let server = std::env::var("DATABASE_URL").unwrap();
    let (base, _) = server.rsplit_once('/').unwrap();
    let database = pool.connect_options().get_database().unwrap().to_owned();
    format!("{base}/{database}")
}

async fn refused(url: &str, settings: Settings, role: Role, fallback: Option<Role>) -> String {
    match open(url, None, settings, 1, role, fallback).await {
        Err(Error::Database(message)) => message,
        other => panic!("{other:?}"),
    }
}

#[sqlx::test(migrations = false)]
async fn every_connection_is_the_role_with_the_settings(pool: PgPool) {
    let (held, fell_back) = open(&own_url(&pool), None, SETTINGS, 2, MONITOR, None)
        .await
        .unwrap();
    assert!(!fell_back);
    let mut first = held.acquire().await.unwrap();
    let mut second = held.acquire().await.unwrap();
    for connection in [&mut *first, &mut *second] {
        let session: (String, String, String, String, String) = sqlx::query_as(
            "select current_user::text, current_setting('application_name'),
                    current_setting('lock_timeout'), current_setting('statement_timeout'),
                    current_setting('idle_in_transaction_session_timeout')",
        )
        .fetch_one(connection)
        .await
        .unwrap();
        let expected = ["pg_monitor", "geekofio-test", "1100ms", "2200ms", "3300ms"];
        let [user, application, lock, statement, idle] = expected.map(str::to_owned);
        assert_eq!(session, (user, application, lock, statement, idle));
    }
}

#[sqlx::test(migrations = false)]
async fn the_fallback_is_taken_only_where_the_role_is_refused(pool: PgPool) {
    let url = own_url(&pool);
    let (held, fell_back) = open(&url, None, SETTINGS, 1, ABSENT, Some(SIGNAL))
        .await
        .unwrap();
    assert!(fell_back);
    let user: String = sqlx::query_scalar("select current_user::text")
        .fetch_one(&held)
        .await
        .unwrap();
    assert_eq!(user, "pg_signal_backend");

    let (_, fell_back) = open(&url, None, SETTINGS, 1, MONITOR, Some(SIGNAL))
        .await
        .unwrap();
    assert!(!fell_back);
}

#[sqlx::test(migrations = false)]
async fn a_session_that_is_not_the_role_gives_no_pool(pool: PgPool) {
    let url = own_url(&pool);
    let neither = refused(&url, SETTINGS, ABSENT, Some(ABSENT)).await;
    assert!(
        neither.contains("cannot become geekofio_absent or geekofio_absent"),
        "{neither}"
    );
    let one = refused(&url, SETTINGS, ABSENT, None).await;
    assert!(one.contains("cannot become geekofio_absent:"), "{one}");
    let untaken = refused(&url, SETTINGS, UNTAKEN, None).await;
    assert!(
        untaken.contains("the session is not pg_monitor"),
        "{untaken}"
    );
}

#[sqlx::test(migrations = false)]
async fn a_server_that_cannot_be_used_is_described(pool: PgPool) {
    // Not a suffix on the test database's name, which the server would cut at 63 bytes.
    let own = own_url(&pool);
    let (base, _) = own.rsplit_once('/').unwrap();
    let missing = format!("{base}/geekofio_absent");
    let settings = Settings {
        connect_timeout: Duration::from_secs(2),
        ..SETTINGS
    };
    let why = refused(&missing, settings, MONITOR, None).await;
    assert!(
        why.ends_with("the server refused with SQLSTATE 3D000"),
        "{why}"
    );

    // Accepted by the kernel and never answered.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap();
    let url = format!("postgres://u@{address}/d?sslmode=disable");
    let why = refused(&url, settings, MONITOR, None).await;
    assert!(why.ends_with("no answer in time"), "{why}");
}

fn file(name: &str, text: &str, mode: u32) -> PathBuf {
    let path = std::env::temp_dir().join(format!("connect-{name}-{}", std::process::id()));
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[test]
fn a_file_that_others_can_read_is_refused_by_its_flag() {
    let mine = file("private", "secret\n", 0o600);
    assert_eq!(private("--flag", &mine).unwrap(), "secret\n");
    for mode in [0o640, 0o604] {
        let open = file("open", "secret", mode);
        let refused = private("--flag", &open).unwrap_err();
        assert_eq!(
            refused.message(),
            "the file given to --flag is open to group or others: chmod 600 it"
        );
    }
    let missing = private("--flag", "/nonexistent/x".as_ref()).unwrap_err();
    assert!(
        missing
            .message()
            .starts_with("cannot read the file given to --flag"),
        "{missing:?}"
    );
}

#[test]
fn the_url_comes_from_the_file_ahead_of_the_variable() {
    let from = file("url", " postgres://file\n", 0o600);
    let read = url("--flag", Some(&from), "NAME", Some("postgres://set".into()));
    assert_eq!(read.unwrap(), "postgres://file");
    let unset = url("--flag", None, "NAME", None).unwrap_err();
    assert_eq!(unset, Error::Usage("set NAME or use --flag".to_owned()));
    let blank = url("--flag", None, "NAME", Some("  ".into())).unwrap_err();
    assert_eq!(blank.message(), "the database URL is empty");
}

#[test]
fn options_name_the_application() {
    let options = options("postgres://u@localhost/d", None, "geekofio-test").unwrap();
    assert_eq!(options.get_application_name(), Some("geekofio-test"));
}

#[test]
fn what_the_database_says_reaches_a_terminal_as_printable_ascii() {
    use geekofio_connect::{escape, printable};
    assert_eq!(printable("a b\\~\n\u{e9}"), r"a b\~\u{a}\u{e9}");
    assert_eq!(escape("  a\\b "), r"\u{20}\u{20}a\\b\u{20}");
    assert_eq!(escape("2J\u{1b}"), r"2J\u{1b}");
}

/// Whether the pool's one place comes free within two seconds of a query being abandoned.
async fn freed(url: &str, release_wait: Option<Duration>) -> bool {
    let settings = Settings {
        statement_timeout: Duration::from_secs(30),
        release_wait,
        ..SETTINGS
    };
    let (held, _) = open(url, None, settings, 1, MONITOR, None).await.unwrap();
    let query = sqlx::query("select pg_sleep(6)").execute(&held);
    let abandoned = tokio::time::timeout(Duration::from_millis(200), query).await;
    assert!(abandoned.is_err());
    let next = sqlx::query("select 1").execute(&held);
    let next = tokio::time::timeout(Duration::from_secs(2), next).await;
    next.is_ok_and(|done| done.is_ok())
}

#[sqlx::test(migrations = false)]
async fn a_connection_that_does_not_answer_gives_up_its_place(pool: PgPool) {
    let url = own_url(&pool);
    assert!(!freed(&url, None).await);
    assert!(freed(&url, Some(Duration::from_millis(300))).await);
}
