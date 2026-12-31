//! The compiled program: its arguments, its environment and its exit codes.

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::store::approval::{AS_GATEWAY, context, file, publish};
use common::store::backdate;
use common::*;
use geekofio_steward::URL_VARIABLE;
use rcgen::{CertifiedKey, KeyPair, generate_simple_self_signed};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{ServerConfig, ServerConnection};
use sqlx::PgPool;

/// Puts the program in a session of its own, so that it finds no terminal but those handed to
/// it. With `controlling`, its standard input becomes the controlling one.
fn alone(command: &mut Command, controlling: bool) {
    let own_session = move || {
        rustix::process::setsid()?;
        if controlling {
            rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
        }
        Ok(())
    };
    // SAFETY: between fork and exec this makes two system calls and allocates nothing.
    unsafe { command.pre_exec(own_session) };
}

fn binary(url: Option<&str>, line: &[&str]) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"));
    command.args(line).env_remove(URL_VARIABLE);
    // A CI runner can set these, and the program refuses to verify a server while it does.
    command
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR");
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
        &["allowance", "set", "boss", "1.005"],
        &["approve", "1"],
        &["status", "--yes"],
        &["status"],
    ] {
        let (code, out, err) = binary(None, line);
        assert_eq!((code, out.as_str()), (2, ""), "{line:?}: {err}");
        assert!(!err.is_empty(), "{line:?}");
    }
    let (_, _, err) = binary(None, &["allowance", "set", "boss", "-1"]);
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
        "`cap set` that committed",
        "spending against the cap",
    ] {
        assert!(out.contains(expected), "{expected} not in {out}");
    }
    assert!(!out.contains('\u{1b}'), "{out:?}");
    assert!(out.contains("  5  a fault in the tool itself"), "{out}");
    let (_, out, _) = binary(None, &["check-in", "--help"]);
    let judged = "--resume and --shorten are judged on the lease as read just before the write";
    assert!(out.contains(judged), "{out}");
}

#[test]
fn a_database_out_of_reach_exits_3() {
    let (code, _, err) = binary(Some("postgres://u:pw@127.0.0.1:1/db"), &["status"]);
    assert_eq!(code, 3, "{err}");
    assert!(err.contains("could not connect"), "{err}");
}

/// Which of the program's streams is the terminal. The other is a pipe or nothing.
#[derive(Clone, Copy)]
enum Stream {
    Output,
    Errors,
}

/// A new terminal this wide: the side that reads it, and the side a program is given.
fn terminal(columns: u16) -> (OwnedFd, std::fs::File) {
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
    (controller, terminal)
}

/// Runs the program with a terminal this wide as one of its streams, and returns what it
/// printed to standard output.
fn on_a_terminal(url: &str, columns: u16, stream: Stream, line: &[&str]) -> (i32, String) {
    let (controller, terminal) = terminal(columns);
    let mut command = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"));
    command.args(line).env(URL_VARIABLE, url);
    match stream {
        Stream::Output => command.stdout(terminal).stderr(Stdio::null()),
        Stream::Errors => command.stdout(Stdio::piped()).stderr(terminal),
    };
    alone(&mut command, false);
    let mut child = command.spawn().unwrap();
    // It holds the terminal open.
    drop(command);
    let mut source: Box<dyn Read + Send> = match child.stdout.take() {
        Some(pipe) => Box::new(pipe),
        None => Box::new(std::fs::File::from(controller)),
    };
    let reader = std::thread::spawn(move || {
        let mut shown = Vec::new();
        // Reading a terminal fails once the program has gone, which ends what there is.
        let _ = source.read_to_end(&mut shown);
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
        for stream in [Stream::Output, Stream::Errors] {
            let (code, shown) = on_a_terminal(&url, columns, stream, &line);
            assert_eq!((code, longest(&shown)), (0, expected), "{shown}");
        }
    }
    for stream in [Stream::Output, Stream::Errors] {
        let (code, shown) = on_a_terminal(&url, 39, stream, &line);
        assert_eq!((code, shown.as_str()), (1, ""));
    }
    // With the request's own digest, so that the width is all that stands in the way.
    let (_, shown, _) = binary(Some(&url), &line);
    let digest = value(&shown, "  digest    ");
    for line in [
        &["pending"][..],
        &["flagged"],
        &["approve", &id, "--digest", digest],
        &["refuse", &id, "--digest", digest],
    ] {
        assert_eq!(
            on_a_terminal(&url, 39, Stream::Output, line),
            (1, String::new()),
            "{line:?}"
        );
    }
    // With no terminal at all the width is fixed.
    let (_, out, _) = binary(Some(&url), &line);
    assert_eq!(longest(&out), 78, "{out}");

    // Every stream a pipe or the input, so only the controlling terminal can say.
    let piped = |columns| {
        let (_controller, terminal) = terminal(columns);
        let mut command = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"));
        command.args(line).env(URL_VARIABLE, &url).stdin(terminal);
        alone(&mut command, true);
        let output = command.output().unwrap();
        let shown = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), shown)
    };
    let (code, shown) = piped(50);
    assert_eq!((code, longest(&shown)), (Some(0), 50), "{shown}");
    assert_eq!(piped(39), (Some(1), String::new()));
}

#[sqlx::test(migrations = false)]
async fn it_lists_and_closes_a_dead_reservation(pool: PgPool) {
    migrate(&pool).await;
    common::store::any::seed(&pool).await;
    run(
        &pool,
        r#"insert into geekofio.agent (uid, expires_at, kind_id)
           select 'Geekofio::Agent::"boss"', now() + interval '1 day', k.id
             from geekofio.agent_kind k;
           insert into geekofio.spending_cap (micros) values (10);
           insert into geekofio.ledger_transaction
               (kind, from_account_id, to_account_id, amount_micros, memo)
           select 'fund', f.id, a.id, 10, '' from geekofio.ledger_account f,
                  geekofio.ledger_account a where f.kind = 'funding' and a.kind = 'agent';
           insert into geekofio.model_reservation (account_id, token, amount_micros)
           select id, decode(repeat('01', 16), 'hex'), 10 from geekofio.ledger_account
            where kind = 'agent'"#,
    )
    .await;
    let id: i64 = sqlx::query_scalar("select id from geekofio.model_reservation")
        .fetch_one(&pool)
        .await
        .unwrap();
    backdate(&pool, id, Duration::from_secs(7 * 60 * 60)).await;
    let url = url(&pool);
    let url = Some(url.as_str());
    let id = id.to_string();

    let (code, out, err) = binary(url, &["reservations"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.starts_with(&format!("reservation {id}: ")), "{out}");

    let line = ["reservations", "close", &id, "--reason", "it died"];
    let (code, _, err) = binary(url, &line);
    assert_eq!(code, 1, "{err}");
    let (code, out, err) = binary(url, &[&line[..], &["--yes"]].concat());
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let (_, out, _) = binary(url, &["reservations"]);
    assert_eq!(out, "no open reservations\n");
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
    assert!(out.contains("stop: stop the system now"), "{out}");
    assert!(err.contains("add --yes"), "{err}");
    let (code, out, _) = binary(url, &["stop", "--yes"]);
    assert_eq!(code, 0, "{out}");
    let (code, out, err) = binary(url, &["cap", "set", "-1", "--yes"]);
    assert_eq!(code, 2, "{out}{err}");
    let (code, out, err) = binary(url, &["cap", "set", "12.5", "--yes"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    let (_, out, _) = binary(url, &["cap", "show"]);
    assert!(out.contains("spending cap: $12.50"), "{out}");
    let (code, out, err) = binary(url, &["flagged"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.contains("no attempts to list"), "{out}");
}

/// Stands in for a server that asks for the password in clear, and returns what it was told.
fn told(listener: TcpListener) -> (Vec<String>, String) {
    let (mut socket, _) = listener.accept().unwrap();
    let mut message = |skip: usize| {
        let mut head = [0; 4];
        socket.read_exact(&mut head[skip..]).unwrap();
        let mut body = vec![0; u32::from_be_bytes(head) as usize - 4];
        socket.read_exact(&mut body).unwrap();
        body
    };
    // The startup message: a version, then names and values, each ended by a zero.
    let startup = message(0);
    let words = startup[4..]
        .split(|&byte| byte == 0)
        .filter(|word| !word.is_empty())
        .map(|word| String::from_utf8(word.to_vec()).unwrap())
        .collect();
    socket.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).unwrap();
    let mut kind = [0];
    socket.read_exact(&mut kind).unwrap();
    assert_eq!(&kind, b"p");
    let mut head = [0; 4];
    socket.read_exact(&mut head).unwrap();
    let mut password = vec![0; u32::from_be_bytes(head) as usize - 4];
    socket.read_exact(&mut password).unwrap();
    password.pop();
    (words, String::from_utf8(password).unwrap())
}

#[test]
fn nothing_comes_from_libpqs_variables_or_its_password_file() {
    let home = std::env::temp_dir().join(format!("steward-home-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let passwords = home.join(".pgpass");
    std::fs::write(&passwords, "*:*:*:*:from-the-password-file\n").unwrap();
    std::fs::set_permissions(&passwords, PermissionsExt::from_mode(0o600)).unwrap();

    for (rest, expected_password) in [("", ""), (":given", "given")] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("postgres://alice{rest}@127.0.0.1:{port}/?sslmode=disable");
        let server = std::thread::spawn(move || told(listener));
        let status = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"))
            .arg("status")
            .env(URL_VARIABLE, url)
            .env("HOME", &home)
            .env("PGPASSFILE", &passwords)
            .env("PGHOST", "nowhere.invalid")
            .env("PGPORT", "1")
            .env("PGUSER", "mallory")
            .env("PGPASSWORD", "from-the-environment")
            .env("PGDATABASE", "elsewhere")
            .env("PGSSLMODE", "verify-full")
            .env("PGSSLROOTCERT", "/nonexistent")
            .env("PGAPPNAME", "planted")
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(3));
        let (words, password) = server.join().unwrap();
        assert_eq!(password, expected_password);
        let value = |name| {
            let at = words.iter().position(|word| word == name)?;
            words.get(at + 1).map(String::as_str)
        };
        assert_eq!(value("user"), Some("alice"), "{words:?}");
        assert_eq!(value("database"), Some("alice"), "{words:?}");
        assert_eq!(value("application_name"), Some("geekofio-steward"));
        // The tool's own, and nothing from `PGOPTIONS`, which stops a run.
        let options = value("options");
        let own = "-c lock_timeout=10000 -c statement_timeout=20000 \
                   -c idle_in_transaction_session_timeout=3000";
        assert_eq!(options, Some(own), "{words:?}");
    }
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_variable_that_cannot_be_overridden_stops_the_run() {
    let output = Command::new(env!("CARGO_BIN_EXE_geekofio-steward"))
        .arg("status")
        .env(URL_VARIABLE, "postgres://u@127.0.0.1:1/d")
        .env("PGOPTIONS", "-c search_path=elsewhere")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains("unset PGOPTIONS"), "{err}");
}

/// Answers one TLS connection as `localhost`, and says whether the program went through with it.
fn serves(listener: TcpListener, certified: CertifiedKey<KeyPair>) -> bool {
    let (mut socket, _) = listener.accept().unwrap();
    let mut request = [0; 8];
    socket.read_exact(&mut request).unwrap();
    socket.write_all(b"S").unwrap();
    // The provider sqlx uses. Its deprecation is for the lack of post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let key = PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key.into())
        .unwrap();
    let mut session = ServerConnection::new(Arc::new(config)).unwrap();
    let mut stream = rustls::Stream::new(&mut session, &mut socket);
    stream.read_exact(&mut [0; 4]).is_ok()
}

#[test]
fn verify_full_checks_the_certificate_and_the_name() {
    let certified = |name: &str| generate_simple_self_signed(vec![name.to_owned()]).unwrap();
    let bundle = std::env::temp_dir().join(format!("steward-tls-{}", std::process::id()));
    for (served, trusted, goes_on) in [
        ("localhost", true, true),
        ("localhost", false, false),
        ("elsewhere.invalid", true, false),
    ] {
        let server = certified(served);
        let root = if trusted {
            server.cert.pem()
        } else {
            certified(served).cert.pem()
        };
        std::fs::write(&bundle, root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("postgres://u@localhost:{port}/d?sslmode=verify-full");
        let server = std::thread::spawn(move || serves(listener, server));
        let path = bundle.to_str().unwrap();
        let line = ["--root-certificates", path, "status"];
        let (code, _, err) = binary(Some(&url), &line);
        assert_eq!(code, 3, "{err}");
        assert_eq!(server.join().unwrap(), goes_on, "{served} {trusted}: {err}");
    }
    std::fs::remove_file(&bundle).unwrap();
}
