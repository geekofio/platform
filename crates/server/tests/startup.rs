//! What keeps a process from starting.

mod common;

use std::process::{Command, Output};

use common::*;
use geekofio_server::auth::{Digest, People};
use geekofio_server::{StartError, listen, start};
use geekofio_store::instance;
use sqlx::PgPool;

fn why<T>(started: Result<T, StartError>) -> String {
    match started {
        Err(error) => error.to_string(),
        Ok(_) => panic!("it started"),
    }
}

#[sqlx::test(migrations = false)]
async fn a_test_instances_people_are_refused_on_a_store_without_the_mark(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let (holder, gateway) = (&store.holder_login.url, &store.gateway_login.url);
    let refused = why(start::people(holder, gateway, None, Some(people())).await);
    assert!(refused.contains("not a test store"), "{refused}");
    let refused = why(start::agents(gateway, None, Some(people())).await);
    assert!(refused.contains("not a test store"), "{refused}");
}

#[sqlx::test(migrations = false)]
async fn a_database_that_is_not_migrated_serves_nothing(pool: PgPool) {
    let login = Login::new(&pool, &[]).await;
    assert!(start::agents(&login.url, None, None).await.is_err());
    geekofio_store::migrate(&pool).await.unwrap();
    let login = Login::new(&pool, &["geekofio_gateway"]).await;
    pool_run(&pool, "drop table geekofio.test_instance").await;
    let refused = why(start::agents(&login.url, None, None).await);
    assert!(refused.contains("is the database migrated?"), "{refused}");
}

async fn pool_run(pool: &PgPool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn a_login_that_can_become_a_second_role_is_refused(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let (holder, gateway) = (&store.holder_login.url, &store.gateway_login.url);
    let roles = [
        "geekofio_gateway",
        "geekofio_role_holder",
        "geekofio_steward",
    ];
    for other in ["geekofio_role_holder", "geekofio_steward"] {
        let login = Login::new(&pool, &["geekofio_gateway", other]).await;
        let expected = format!("the login for geekofio_gateway can also become {other}");
        let refused = why(start::agents(&login.url, None, None).await);
        assert!(refused.contains(&expected), "{refused}");
        let refused = why(start::people(holder, &login.url, None, None).await);
        assert!(refused.contains(&expected), "{refused}");
    }
    for other in ["geekofio_gateway", "geekofio_steward"] {
        let login = Login::new(&pool, &["geekofio_role_holder", other]).await;
        let expected = format!("the login for geekofio_role_holder can also become {other}");
        let refused = why(start::people(&login.url, gateway, None, None).await);
        assert!(refused.contains(&expected), "{refused}");
    }
    // A membership that cannot be `set role`d into still counts.
    let login = Login::new(&pool, &["geekofio_gateway"]).await;
    let grant = format!(
        "grant geekofio_steward to {} with set false, inherit true",
        login.name
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(grant))
        .execute(&pool)
        .await
        .unwrap();
    let refused = why(start::agents(&login.url, None, None).await);
    assert!(
        refused.contains("can also become geekofio_steward"),
        "{refused}"
    );
    // The database's owner, who is a superuser here, is every role.
    let owner = std::env::var("DATABASE_URL").unwrap();
    let (server, _) = owner.rsplit_once('/').unwrap();
    let database = pool.connect_options().get_database().unwrap().to_owned();
    let refused = why(start::agents(&format!("{server}/{database}"), None, None).await);
    assert!(refused.contains("can also become"), "{refused}");
    // A login with no role at all.
    let login = Login::new(&pool, &[]).await;
    let refused = why(start::agents(&login.url, None, None).await);
    assert!(refused.contains("cannot become"), "{refused}");
    assert_eq!(roles.len(), 3);
}

#[sqlx::test(migrations = false)]
async fn plain_http_is_served_on_loopback_only(_pool: PgPool) {
    for address in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0"] {
        let refused = why(listen::bind(address.parse().unwrap(), false).await);
        assert!(refused.contains("only on a loopback address"), "{refused}");
    }
    for address in ["127.0.0.1:0", "[::1]:0"] {
        assert!(listen::bind(address.parse().unwrap(), false).await.is_ok());
    }
    // With TLS any address may be asked for.
    assert!(
        listen::bind("0.0.0.0:0".parse().unwrap(), true)
            .await
            .is_ok()
    );
}

#[test]
fn two_equal_digests_are_refused_and_only_hex_is_read() {
    let digest = Digest::parse(&hex("one")).unwrap();
    assert!(People::new(digest, digest).is_none());
    let upper = Digest::parse(&hex("one").to_uppercase()).unwrap();
    assert!(People::new(digest, upper).is_none());
    assert!(People::new(digest, Digest::parse(&hex("two")).unwrap()).is_some());
    for unreadable in [
        "",
        "ab",
        &"g".repeat(64),
        &"a".repeat(63),
        &"a".repeat(65),
        &format!("+{}", "a".repeat(63)),
        &"\u{e9}".repeat(32),
    ] {
        assert!(Digest::parse(unreadable).is_none(), "{unreadable}");
    }
    assert_eq!(format!("{digest:?}"), "Digest");
}

#[sqlx::test(migrations = false)]
async fn a_test_instance_is_made_only_of_a_store_that_is_not_there_yet(pool: PgPool) {
    let owner = owner_url(&pool);
    start::migrate_test_instance(&owner, None).await.unwrap();
    let steward = session(&pool, "set role geekofio_steward").await;
    assert!(instance::is_test(&steward).await.unwrap());
    let refused = why(start::migrate_test_instance(&owner, None).await);
    assert!(refused.contains("already has a store"), "{refused}");
}

#[sqlx::test(migrations = false)]
async fn a_used_store_is_not_marked(pool: PgPool) {
    geekofio_store::migrate(&pool).await.unwrap();
    let refused = why(start::migrate_test_instance(&owner_url(&pool), None).await);
    assert!(refused.contains("already has a store"), "{refused}");
    let gateway = session(&pool, "set role geekofio_gateway").await;
    assert!(!instance::is_test(&gateway).await.unwrap());
}

fn owner_url(pool: &PgPool) -> String {
    let owner = std::env::var("DATABASE_URL").unwrap();
    let (server, _) = owner.rsplit_once('/').unwrap();
    let database = pool.connect_options().get_database().unwrap().to_owned();
    format!("{server}/{database}")
}

/// The binary with nothing in its environment but `variables`.
fn binary(arguments: &[&str], variables: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_geekofiod"))
        .args(arguments)
        .env_clear()
        .envs(variables.iter().copied())
        .output()
        .unwrap()
}

fn said(output: &Output) -> String {
    assert!(!output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_binary_repeats_no_argument_and_no_setting() {
    let secret = "postgres://u:hunter2@db.example/d";
    let told = said(&binary(&["people", "--listen", "127.0.0.1:0", secret], &[]));
    assert!(!told.contains("hunter2"), "{told}");
    assert!(told.contains("see --help"), "{told}");

    let lease = "GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256";
    let role = "GEEKOFIO_ROLE_HOLDER_TOKEN_SHA256";
    let one = hex("one");
    let two = hex("two");
    let people = ["people", "--listen", "127.0.0.1:0"];
    let agents = ["agents", "--listen", "127.0.0.1:0"];
    for (variables, expected, needs) in [
        (vec![(lease, one.as_str()), (role, &one)], "are equal", None),
        (
            vec![(lease, one.as_str())],
            "both token digests or neither",
            None,
        ),
        (
            vec![(lease, "hunter2"), (role, &two)],
            "64 hex digits",
            None,
        ),
        (vec![], "set ", Some(())),
    ] {
        for (arguments, missing) in [
            (&people, "GEEKOFIO_ROLE_HOLDER_DATABASE_URL"),
            (&agents, "GEEKOFIO_GATEWAY_DATABASE_URL"),
        ] {
            let told = said(&binary(arguments, &variables));
            assert!(told.contains(expected), "{told}");
            assert!(needs.is_none() || told.contains(missing), "{told}");
            assert!(!told.contains("hunter2") && !told.contains(&one), "{told}");
        }
    }
    let told = said(&binary(&["migrate"], &[]));
    assert!(told.contains("see --help"), "{told}");
    assert!(binary(&["--help"], &[]).status.success());
}

#[test]
fn the_digest_file_is_private_and_read_by_name() {
    use std::os::unix::fs::PermissionsExt;

    let lease = format!("GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256={}", hex("one"));
    let role = format!("GEEKOFIO_ROLE_HOLDER_TOKEN_SHA256={}", hex("two"));
    let path = std::env::temp_dir().join(format!("server-digests-{}", std::process::id()));
    let told = |text: &str, mode: u32, variables: &[(&str, &str)]| {
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let file = path.to_str().unwrap();
        let arguments = [
            "people",
            "--listen",
            "127.0.0.1:0",
            "--token-digest-file",
            file,
        ];
        said(&binary(&arguments, variables))
    };
    let both = format!("{lease}\n\n{role}\n");
    // Read whole, it gets as far as the database.
    let read = told(&both, 0o600, &[]);
    assert!(
        read.contains("set GEEKOFIO_ROLE_HOLDER_DATABASE_URL"),
        "{read}"
    );
    assert!(told(&both, 0o640, &[]).contains("chmod 600"));
    let set = [("GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256", "x")];
    assert!(told(&both, 0o600, &set).contains("not both"));
    for unreadable in [
        format!("{lease}\n{lease}\n{role}"),
        format!("{lease}\nOTHER=x"),
        "nonsense".to_owned(),
    ] {
        assert!(told(&unreadable, 0o600, &[]).contains("cannot be read"));
    }
    std::fs::remove_file(&path).unwrap();
}

#[sqlx::test(migrations = false)]
async fn two_logins_that_reach_two_databases_are_refused(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let other = format!("server_other_{}", std::process::id());
    let create = format!("create database {other}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(create))
        .execute(&pool)
        .await
        .unwrap();
    let options = (*pool.connect_options()).clone().database(&other);
    let second = PgPool::connect_with(options).await.unwrap();
    geekofio_store::migrate(&second).await.unwrap();
    second.close().await;
    let (server, _) = store.holder_login.url.rsplit_once('/').unwrap();
    let elsewhere = format!("{server}/{other}");
    let gateway = &store.gateway_login.url;

    let started = start::people(&elsewhere, gateway, None, Some(people())).await;
    let refused = started.map(drop).map_err(|error| error.to_string());

    // Dropped before the assertion, so that a failure leaves no database behind.
    let drop_it = format!("drop database {other} with (force)");
    sqlx::raw_sql(sqlx::AssertSqlSafe(drop_it))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        refused,
        Err("the two logins do not reach the same database".to_owned())
    );
}
