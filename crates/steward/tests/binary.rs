//! The compiled program: its arguments, its environment and its exit codes.

mod common;

use std::io::Read;
use std::process::{Command, Output};

use common::store::approval::{AS_GATEWAY, context, file, publish};
use common::*;
use geekofio_steward::URL_VARIABLE;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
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

/// Runs the program with a terminal this wide as its output, and returns what it showed.
fn on_a_terminal(url: &str, columns: u16, line: &[&str]) -> (i32, String) {
    let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&controller).unwrap();
    unlockpt(&controller).unwrap();
    let name = ptsname(&controller, Vec::new()).unwrap();
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(name.to_str().unwrap())
        .unwrap();
    let size = Winsize {
        ws_row: 50,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&terminal, size).unwrap();
    let mut controller = std::fs::File::from(controller);
    let mut child = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"))
        .args(line)
        .env(URL_VARIABLE, url)
        .stdout(terminal)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let reader = std::thread::spawn(move || {
        let mut shown = Vec::new();
        // Reading fails once the program has gone, which ends what there is to read.
        let _ = controller.read_to_end(&mut shown);
        String::from_utf8(shown).unwrap().replace('\r', "")
    });
    let code = child.wait().unwrap().code().unwrap();
    (code, reader.join().unwrap())
}

#[sqlx::test(migrations = false)]
async fn it_wraps_to_the_terminal_it_is_on(pool: PgPool) {
    migrate(&pool).await;
    let gateway = session(&pool, AS_GATEWAY).await;
    let mut action = publish();
    action.context = context(serde_json::json!({ "note": "word ".repeat(60) }));
    let id = file(&gateway, &action).await.0.to_string();
    let url = url(&pool);
    let line = ["show", &id, "--full"];
    let longest = |shown: &str| {
        shown
            .lines()
            .filter(|line| line.contains("| "))
            .map(str::len)
            .max()
            .unwrap()
    };

    for (columns, expected) in [(50, 50), (120, 78), (0, 78)] {
        let (code, shown) = on_a_terminal(&url, columns, &line);
        assert_eq!((code, longest(&shown)), (0, expected), "{shown}");
    }
    let (code, shown) = on_a_terminal(&url, 39, &line);
    assert_eq!((code, shown.as_str()), (1, ""));
    for line in [&["pending"][..], &["approve", &id, "--digest", "0"]] {
        assert_eq!(on_a_terminal(&url, 39, line), (1, String::new()));
    }
    // A pipe has no width.
    let (_, out, _) = binary(Some(&url), &line);
    assert_eq!(longest(&out), 78, "{out}");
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
