//! The compiled program: its arguments, its environment and its exit codes.

mod common;

use std::process::{Command, Output};

use common::*;
use geekofio_steward::URL_VARIABLE;
use sqlx::PgPool;

fn binary(url: Option<&str>, line: &[&str]) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"));
    command.args(line).env_remove(URL_VARIABLE);
    if let Some(url) = url {
        command.env(URL_VARIABLE, url);
    }
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().unwrap();
    (
        status.code().unwrap(),
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

#[test]
fn arguments_it_cannot_take_exit_2() {
    for line in [
        &[][..],
        &["nonsense"],
        &["check-in"],
        &["check-in", "--for", "8d"],
        &["fund", "boss", "1.005"],
        &["approve", "1"],
        &["status", "--yes"],
        &["status"],
    ] {
        let (code, out, err) = binary(None, line);
        assert_eq!((code, out.as_str()), (2, ""), "{line:?}: {err}");
        assert!(!err.is_empty(), "{line:?}");
    }
    let (_, _, err) = binary(None, &["fund", "boss", "-1"]);
    assert!(err.contains("two decimal places"), "{err}");
}

#[test]
fn help_exits_0_and_says_where_the_url_comes_from() {
    let (code, out, err) = binary(None, &["--help"]);
    assert_eq!((code, err.as_str()), (0, ""));
    for expected in [
        URL_VARIABLE,
        "--url-file",
        "--yes",
        "Exit codes",
        "check-in",
    ] {
        assert!(out.contains(expected), "{expected} not in {out}");
    }
    assert!(!out.contains('\u{1b}'), "{out:?}");
}

#[test]
fn a_database_out_of_reach_exits_3() {
    let (code, _, err) = binary(Some("postgres://u:pw@127.0.0.1:1/db"), &["status"]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("could not connect"), "{err}");
}

#[sqlx::test(migrations = false)]
async fn it_reads_and_writes_the_database_in_its_environment(pool: PgPool) {
    migrate(&pool).await;
    let url = url(&pool);
    let url = Some(url.as_str());
    let (code, out, err) = binary(url, &["status"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.contains("audit log: 0 entries"), "{out}");
    let (code, out, err) = binary(url, &["stop"]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(out.contains("stop: lapse the lease now"), "{out}");
    assert!(err.contains("add --yes"), "{err}");
    let (code, out, _) = binary(url, &["stop", "--yes"]);
    assert_eq!(code, 0, "{out}");
}
