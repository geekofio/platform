//! Only the steward's role gets to do anything, and the database URL is never repeated.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};

use common::store::approval::{file, publish, roles};
use common::*;
use geekofio_steward::{DONE, Output, UNTRUSTED, USAGE, run};
use geekofio_store::{agents, ledger};
use sqlx::{AssertSqlSafe, PgPool};

const SECRET: &str = "hunter2-Sekr1t";

/// A login role for this test, a member of `member_of`. Roles outlive the test's database.
struct Login {
    name: String,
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
        let membership = member_of.map_or_else(String::new, |role| format!("in role {role}"));
        let sql = format!(
            "drop role if exists {name};
             create role {name} login password '{SECRET}' {membership}"
        );
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(owner)
            .await
            .unwrap();
        let url = url_as(owner, &name, SECRET);
        Self { name, url }
    }

    async fn drop(self, owner: &PgPool) {
        let sql = format!("drop role {}", self.name);
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(owner)
            .await
            .unwrap();
    }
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
        &["check-in", "--for", "1d", "--yes"],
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
    stranger.drop(&pool).await;
    gateway.drop(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_member_of_the_stewards_role_can_do_everything(pool: PgPool) {
    let lines = busy(&pool).await;
    let member = Login::new(&pool, Some("geekofio_steward")).await;
    for output in each(ASSUME, &member.url, &lines).await {
        assert_eq!(output.code, DONE, "{output:?}");
        assert!(!format!("{output:?}").contains(SECRET), "{output:?}");
    }
    member.drop(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_database_never_migrated_is_not_trusted(pool: PgPool) {
    let output = tool(&pool, &["status"]).await;
    assert_eq!(output.code, UNTRUSTED, "{output:?}");
}

fn says_nothing_secret(output: &Output, code: u8) {
    assert_eq!(output.code, code, "{output:?}");
    let printed = format!("{}{}", output.out, output.err);
    assert!(!printed.contains(SECRET), "{printed}");
    assert!(!printed.contains("127.0.0.1"), "{printed}");
}

#[sqlx::test(migrations = false)]
async fn the_url_is_never_printed(pool: PgPool) {
    migrate(&pool).await;
    let login = Login::new(&pool, Some("geekofio_steward")).await;
    let right = login.url.clone();
    // A server that trusts the connection ignores a wrong password, not an unknown login.
    let no_login = url_as(&pool, &format!("{}_x", login.name), SECRET);
    // PostgreSQL cuts a long name short, so a suffix could name the same database.
    let server = &right[..right.rfind('/').unwrap()];
    let no_database = format!("{server}/{SECRET}");
    let refusing = format!("postgres://u:{SECRET}@127.0.0.1:1/db");
    let unreadable = format!("postgres://u:{SECRET}@127.0.0.1:port/db");
    let odd_option = format!("{right}?sslmode={SECRET}");
    for (url, code) in [
        (&right, DONE),
        (&no_login, UNTRUSTED),
        (&no_database, UNTRUSTED),
        (&refusing, UNTRUSTED),
        (&unreadable, USAGE),
        (&odd_option, USAGE),
    ] {
        let output = run(args(&["status"]), Some(url.into())).await;
        says_nothing_secret(&output, code);
    }
    let output = run(args(&["status"]), Some(no_database.into())).await;
    assert!(output.err.contains("SQLSTATE 3D000"), "{output:?}");
    // An unencoded slash moves the password into another part of the URL.
    let mangled = format!("postgres://u:1/{SECRET}@127.0.0.1:1/db");
    let output = run(args(&["status"]), Some(mangled.into())).await;
    assert_ne!(output.code, DONE);
    assert!(!format!("{output:?}").contains(SECRET), "{output:?}");

    // Given as an argument, in each place one could land.
    for line in [
        vec![right.as_str()],
        vec!["status", right.as_str()],
        vec!["show", right.as_str()],
        vec!["--url", right.as_str(), "status"],
        vec!["status", "host=db password=hunter2-Sekr1t"],
    ] {
        says_nothing_secret(&run(args(&line), None).await, USAGE);
    }
    let output = run(args(&["--url-file", &right, "status"]), None).await;
    says_nothing_secret(&output, USAGE);
    login.drop(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn the_url_comes_from_the_file_or_the_variable(pool: PgPool) {
    migrate(&pool).await;
    let file = std::env::temp_dir().join(format!("steward-url-{}", std::process::id()));
    let path = file.to_str().unwrap();
    std::fs::write(&file, format!("{}\n", url(&pool))).unwrap();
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
