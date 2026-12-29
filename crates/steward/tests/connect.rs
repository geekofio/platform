//! Only the steward's role gets to do anything, and the database URL is never repeated.

mod common;

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use common::store::approval::{file, publish, roles};
use common::*;
use geekofio_steward::{DONE, Output, Setup, UNTRUSTED, USAGE, run, run_with};
use geekofio_store::{agents, ledger};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};

/// A login role for this test, a member of `member_of`. Roles outlive the test's database,
/// so this drops its role however the test ends.
struct Login {
    name: String,
    password: String,
    url: String,
}

impl Login {
    async fn new(owner: &PgPool, member_of: Option<&str>) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "steward_test_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let password: String = sqlx::query_scalar("select gen_random_uuid()::text")
            .fetch_one(owner)
            .await
            .unwrap();
        let membership = member_of.map_or_else(String::new, |role| format!("in role {role}"));
        let sql = format!(
            "drop role if exists {name};
             create role {name} login password '{password}' {membership}"
        );
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(owner)
            .await
            .unwrap();
        let url = url_as(owner, &name, &password);
        Self {
            name,
            password,
            url,
        }
    }
}

impl Drop for Login {
    // A thread of its own, because the test's runtime is busy running this.
    fn drop(&mut self) {
        let sql = format!("drop role {}", self.name);
        let dropped = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let url = std::env::var("DATABASE_URL")?;
                let mut server = PgConnection::connect(&url).await?;
                sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(&mut server)
                    .await?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            })?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .join();
        if !matches!(dropped, Ok(Ok(()))) {
            eprintln!("the login role {} was not dropped", self.name);
        }
    }
}

#[sqlx::test(migrations = false)]
async fn a_login_is_dropped_when_its_test_fails(pool: PgPool) {
    migrate(&pool).await;
    let login = Login::new(&pool, None).await;
    let name = login.name.clone();
    let exists = async || -> bool {
        sqlx::query_scalar("select exists (select from pg_roles where rolname = $1)")
            .bind(&name)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert!(exists().await);
    let failing = std::panic::AssertUnwindSafe(move || {
        let _held = login;
        panic!("a failing test");
    });
    assert!(std::panic::catch_unwind(failing).is_err());
    assert!(!exists().await);
}

/// A database in which every command has something to do, and each command's arguments.
async fn busy(pool: &PgPool) -> Vec<Vec<String>> {
    migrate(pool).await;
    let (gateway, steward) = roles(pool).await;
    let root = r#"Geekofio::Agent::"boss""#.parse().unwrap();
    let tomorrow = std::time::SystemTime::now() + common::store::DAY;
    agents::create_root(&steward, &root, false, tomorrow)
        .await
        .unwrap();
    ledger::open_account(&gateway, &root.to_string())
        .await
        .unwrap();
    let first = file(&gateway, &publish()).await.0.to_string();
    let second = file(&gateway, &publish()).await.0.to_string();
    let shown = done(pool, &["show", &first]).await;
    let digest = value(&shown, "  digest    ");
    let lines: [&[&str]; 11] = [
        &["status"],
        &["pending"],
        &["show", &first],
        &["agents"],
        &["audit", "verify"],
        &["check-in", "--for", "1d", "--resume", "--yes"],
        &["stop", "--yes"],
        &["approve", &first, "--digest", digest, "--yes"],
        &["refuse", &second, "--digest", digest, "--yes"],
        &[
            "agents",
            "create-root",
            "new",
            "--expires",
            "2099-01-01",
            "--yes",
        ],
        &["fund", "boss", "1", "--yes"],
    ];
    lines
        .iter()
        .map(|line| line.iter().map(|&word| word.to_owned()).collect())
        .collect()
}

async fn each(assume: &'static str, url: &str, lines: &[Vec<String>]) -> Vec<Output> {
    let mut outputs = Vec::new();
    for line in lines {
        let line: Vec<&str> = line.iter().map(String::as_str).collect();
        outputs.push(tool_with(assume, url, &line).await);
    }
    outputs
}

#[sqlx::test(migrations = false)]
async fn every_command_refuses_any_other_role_before_writing(pool: PgPool) {
    let lines = busy(&pool).await;
    let stranger = Login::new(&pool, None).await;
    let gateway = Login::new(&pool, Some("geekofio_gateway")).await;
    let before = rows(&pool).await;

    let superuser = url(&pool);
    for (assume, url, why) in [
        (
            "set role geekofio_gateway",
            &superuser,
            "the session is not",
        ),
        // A superuser whose `set role` did not take effect.
        ("select 1", &superuser, "the session is not"),
        (
            "set role geekofio_auditor",
            &superuser,
            "the session is not",
        ),
        (ASSUME, &stranger.url, "cannot become geekofio_steward"),
        (ASSUME, &gateway.url, "cannot become geekofio_steward"),
    ] {
        for output in each(assume, url, &lines).await {
            assert_eq!(output.code, UNTRUSTED, "{assume}: {output:?}");
            assert!(output.err.contains(why), "{assume}: {output:?}");
            assert_eq!(output.out, "", "{assume}");
        }
        assert_eq!(rows(&pool).await, before, "{assume}");
    }

    for output in each(ASSUME, &superuser, &lines).await {
        assert_eq!(output.code, DONE, "{output:?}");
    }
    assert_ne!(rows(&pool).await, before);
}

#[sqlx::test(migrations = false)]
async fn a_member_of_the_stewards_role_can_do_everything(pool: PgPool) {
    let lines = busy(&pool).await;
    let member = Login::new(&pool, Some("geekofio_steward")).await;
    for output in each(ASSUME, &member.url, &lines).await {
        assert_eq!(output.code, DONE, "{output:?}");
        assert!(
            !format!("{output:?}").contains(&member.password),
            "{output:?}"
        );
    }
}

#[sqlx::test(migrations = false)]
async fn a_database_never_migrated_is_not_trusted(pool: PgPool) {
    let output = tool(&pool, &["status"]).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
}

fn says_nothing_secret(output: &Output, secret: &str, code: u8) {
    assert_eq!(output.code, code, "{output:?}");
    let printed = format!("{}{}", output.out, output.err);
    assert!(!printed.contains(secret), "{printed}");
    assert!(!printed.contains("127.0.0.1"), "{printed}");
}

#[sqlx::test(migrations = false)]
async fn the_url_is_never_printed(pool: PgPool) {
    migrate(&pool).await;
    let login = Login::new(&pool, Some("geekofio_steward")).await;
    let secret = login.password.as_str();
    let right = login.url.clone();
    // A server that trusts the connection ignores a wrong password, not an unknown login.
    let no_login = url_as(&pool, &format!("{}_x", login.name), secret);
    // PostgreSQL cuts a long name short, so a suffix could name the same database.
    let server = &right[..right.rfind('/').unwrap()];
    let no_database = format!("{server}/{secret}");
    let refusing = format!("postgres://u:{secret}@127.0.0.1:1/db");
    let unreadable = format!("postgres://u:{secret}@127.0.0.1:port/db");
    let odd_option = format!("{right}?sslmode={secret}");
    for (url, code) in [
        (&right, DONE),
        (&no_login, UNTRUSTED),
        (&no_database, UNTRUSTED),
        (&refusing, UNTRUSTED),
        (&unreadable, USAGE),
        (&odd_option, USAGE),
    ] {
        let output = run(args(&["status"]), Some(url.into())).await;
        says_nothing_secret(&output, secret, code);
    }
    let output = run(args(&["status"]), Some(no_database.into())).await;
    assert!(output.err.contains("SQLSTATE 3D000"), "{output:?}");
    // Each is refused before anything is sent.
    let far = format!("postgres://u:{secret}@db.invalid/d?sslmode=disable");
    let unbundled = format!("postgres://u:{secret}@db.invalid/d");
    for url in [far, unbundled] {
        let output = run(args(&["status"]), Some(url.into())).await;
        says_nothing_secret(&output, secret, USAGE);
    }
    // An unencoded slash moves the password into another part of the URL.
    let mangled = format!("postgres://u:1/{secret}@127.0.0.1:1/db");
    let output = run(args(&["status"]), Some(mangled.into())).await;
    assert_ne!(output.code, DONE);
    assert!(!format!("{output:?}").contains(secret), "{output:?}");

    // Given as an argument, in each place one could land.
    let conninfo = format!("host=db password={secret}");
    for line in [
        vec![right.as_str()],
        vec!["status", right.as_str()],
        vec!["show", right.as_str()],
        vec!["--url", right.as_str(), "status"],
        vec!["status", &conninfo],
    ] {
        says_nothing_secret(&run(args(&line), None).await, secret, USAGE);
    }
    let output = run(args(&["--url-file", &right, "status"]), None).await;
    says_nothing_secret(&output, secret, USAGE);
}

#[sqlx::test(migrations = false)]
async fn the_url_comes_from_the_file_or_the_variable(pool: PgPool) {
    migrate(&pool).await;
    let file = std::env::temp_dir().join(format!("steward-url-{}", std::process::id()));
    let path = file.to_str().unwrap();
    std::fs::write(&file, format!("{}\n", url(&pool))).unwrap();
    let mode = |mode| std::fs::set_permissions(&file, Permissions::from_mode(mode)).unwrap();
    for open in [0o640, 0o604, 0o620, 0o602, 0o610, 0o644] {
        mode(open);
        let output = run(args(&["--url-file", path, "status"]), None).await;
        assert_eq!(output.code, USAGE, "{open:o}: {output:?}");
        assert!(output.err.contains("open to group or others"), "{output:?}");
    }
    mode(0o400);
    let output = run(args(&["--url-file", path, "status"]), None).await;
    assert_eq!(output.code, DONE, "{output:?}");
    mode(0o600);
    let named = ["--url-file", path, "status"];
    assert_eq!(run(args(&named), None).await.code, DONE);
    // The file outranks the variable.
    let output = run(args(&named), Some("postgres://u@127.0.0.1:1/db".into())).await;
    assert_eq!(output.code, DONE, "{output:?}");

    std::fs::write(&file, " \n").unwrap();
    let output = run(args(&named), Some(url(&pool).into())).await;
    assert_eq!(output.code, USAGE, "{output:?}");
    assert!(output.err.contains("empty"), "{output:?}");
    std::fs::remove_file(&file).unwrap();

    let output = run(args(&named), Some(url(&pool).into())).await;
    assert_eq!(output.code, USAGE, "{output:?}");
    assert!(output.err.contains("--url-file"), "{output:?}");

    let output = run(args(&["status"]), None).await;
    assert_eq!(output.code, USAGE);
    assert!(output.err.contains("GEEKOFIO_STEWARD_DATABASE_URL"));
}

#[sqlx::test(migrations = false)]
async fn only_a_refused_role_is_blamed_on_the_login(pool: PgPool) {
    migrate(&pool).await;
    let superuser = url(&pool);
    let setup = |assume| Setup {
        assume,
        statement_timeout: Duration::from_millis(500),
        ..Setup::default()
    };
    for (assume, why) in [
        ("set role no_such_role", "cannot become geekofio_steward"),
        ("select pg_sleep(5)", "SQLSTATE 57014"),
        (
            "select pg_terminate_backend(pg_backend_pid())",
            "SQLSTATE 57P01",
        ),
    ] {
        let output = run_with(setup(assume), args(&["status"]), Some((&superuser).into())).await;
        assert_eq!(output.code, UNTRUSTED, "{assume}: {output:?}");
        assert!(output.err.contains(why), "{assume}: {output:?}");
        assert_eq!(output.out, "", "{assume}");
        let blamed = output.err.contains("grant it that role");
        assert_eq!(blamed, why.starts_with("cannot"), "{assume}: {output:?}");
    }
}
