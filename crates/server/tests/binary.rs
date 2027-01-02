//! The built program, from an empty database to a stop over TLS.

mod common;

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::tls::Certificate;
use common::*;
use sqlx::PgPool;
use tokio::net::TcpStream;

const PROGRAM: &str = env!("CARGO_BIN_EXE_geekofiod");

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A running `geekofiod`, ended when it is dropped.
struct Daemon {
    child: Child,
    address: SocketAddr,
    lines: mpsc::Receiver<String>,
}

impl Daemon {
    fn start(arguments: &[&str], variables: &[(&str, &str)]) -> Self {
        let mut child = Command::new(PROGRAM)
            .args(arguments)
            .env_clear()
            .envs(variables.iter().copied())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = BufReader::new(child.stderr.take().unwrap());
        let (said, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                let _ = said.send(line);
            }
        });
        let first = lines.recv_timeout(Duration::from_secs(30)).unwrap();
        let address = first.strip_prefix("geekofiod: listening on ");
        let address = address
            .unwrap_or_else(|| panic!("{first}"))
            .parse()
            .unwrap();
        Self {
            child,
            address,
            lines,
        }
    }

    /// Every line up to one that holds `last`, and any after it, and the program ended.
    fn end_after(mut self, last: &str) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        while !lines.iter().any(|line| line.contains(last)) {
            let line = self.lines.recv_timeout(Duration::from_secs(10));
            lines.push(line.unwrap_or_else(|_| panic!("no {last:?} in {lines:?}")));
        }
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        lines.extend(std::iter::from_fn(|| {
            self.lines.recv_timeout(Duration::from_secs(5)).ok()
        }));
        lines
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[sqlx::test(migrations = false)]
async fn a_test_instance_is_made_served_and_stopped(pool: PgPool) {
    let server = std::env::var("DATABASE_URL").unwrap();
    let (base, _) = server.rsplit_once('/').unwrap();
    let database = pool.connect_options().get_database().unwrap().to_owned();
    let owner = format!("{base}/{database}");
    let migrated = Command::new(PROGRAM)
        .args(["migrate", "--test-instance"])
        .env_clear()
        .env("GEEKOFIO_OWNER_DATABASE_URL", &owner)
        .status()
        .unwrap();
    assert!(migrated.success());

    let gateway = Login::new(&pool, &["geekofio_gateway"]).await;
    let holder = Login::new(&pool, &["geekofio_role_holder"]).await;
    let certificate = Certificate::new("binary");
    let (cert, key) = certificate.paths();
    let (lease_holder, role_holder) = (hex(LEASE_HOLDER), hex(ROLE_HOLDER));

    let agents = Daemon::start(
        &["agents", "--listen", "127.0.0.1:0"],
        &[
            ("GEEKOFIO_GATEWAY_DATABASE_URL", &gateway.url),
            ("GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256", &lease_holder),
            ("GEEKOFIO_ROLE_HOLDER_TOKEN_SHA256", &role_holder),
        ],
    );
    let people = Daemon::start(
        &[
            "people",
            "--listen",
            "127.0.0.1:0",
            "--tls-cert",
            &cert,
            "--tls-key",
            &key,
        ],
        &[
            ("GEEKOFIO_GATEWAY_DATABASE_URL", &gateway.url),
            ("GEEKOFIO_ROLE_HOLDER_DATABASE_URL", &holder.url),
            ("GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256", &lease_holder),
            ("GEEKOFIO_ROLE_HOLDER_TOKEN_SHA256", &role_holder),
        ],
    );

    let published = send(agents.address, "GET", "/v0/published", None, b"").await;
    assert_eq!(published.body["testInstance"], true, "{published:?}");
    for (token, expected) in [(ROLE_HOLDER, 403), ("wrong-token", 401)] {
        let call = send(agents.address, "POST", "/v0/calls", Some(token), b"").await;
        assert_eq!(call.status, expected, "{call:?}");
    }

    let tcp = TcpStream::connect(people.address).await.unwrap();
    let stream = certificate.connect(tcp).await;
    let bytes = request(
        "POST",
        "/v0/steward/stop",
        Some(ROLE_HOLDER),
        &[],
        br#"{"note":"drill words"}"#,
    );
    let stopped = exchange(stream, &bytes).await.unwrap();
    assert_eq!(stopped.status, 200, "{stopped:?}");
    assert_eq!(stopped.body["state"], "stopped");

    // Plain HTTP to the TLS listener gets no answer.
    let plain = TcpStream::connect(people.address).await.unwrap();
    let bytes = request("GET", "/v0/published", None, &[], b"");
    assert!(exchange(plain, &bytes).await.is_none());

    let tcp = TcpStream::connect(people.address).await.unwrap();
    let stream = certificate.connect(tcp).await;
    let bytes = request("GET", "/v0/steward/lease", Some("wrong-token"), &[], b"");
    assert_eq!(exchange(stream, &bytes).await.unwrap().status, 401);

    // Lines are written from a thread of their own, so the last is waited for.
    let lines = people
        .end_after("GET readLease 401 unauthenticated")
        .join("\n");
    assert!(
        lines.contains("GET readLease 401 unauthenticated"),
        "{lines}"
    );
    for secret in [
        ROLE_HOLDER,
        LEASE_HOLDER,
        "wrong-token",
        "drill words",
        &role_holder,
        &lease_holder,
    ] {
        assert!(!lines.contains(secret), "{lines}");
    }
    let lines = agents.end_after("POST call 401 unauthenticated").join("\n");
    for secret in [ROLE_HOLDER, "wrong-token", &role_holder, &lease_holder] {
        assert!(!lines.contains(secret), "{lines}");
    }
}

// Lines that are written on the way to an answer would block every worker once the pipe is
// full, and no stop would be answered.
#[sqlx::test(migrations = false)]
async fn a_stop_is_answered_while_nobody_takes_the_log(pool: PgPool) {
    geekofio_store::migrate(&pool).await.unwrap();
    geekofio_store::instance::mark(&pool).await.unwrap();
    let gateway = Login::new(&pool, &["geekofio_gateway"]).await;
    let holder = Login::new(&pool, &["geekofio_role_holder"]).await;
    let mut child = Command::new(PROGRAM)
        .args(["people", "--listen", "127.0.0.1:0"])
        .env_clear()
        .env("GEEKOFIO_GATEWAY_DATABASE_URL", &gateway.url)
        .env("GEEKOFIO_ROLE_HOLDER_DATABASE_URL", &holder.url)
        .env("GEEKOFIO_LEASE_HOLDER_TOKEN_SHA256", hex(LEASE_HOLDER))
        .env("GEEKOFIO_ROLE_HOLDER_TOKEN_SHA256", hex(ROLE_HOLDER))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    // Killed however the test ends.
    let _child = Killed(child);
    let mut stderr = BufReader::new(stderr);
    let mut first = String::new();
    stderr.read_line(&mut first).unwrap();
    let address = first.trim().strip_prefix("geekofiod: listening on ");
    let address: SocketAddr = address.unwrap().parse().unwrap();

    // A pipe holds at most 64 KiB, so these lines are more than it and the queue hold.
    for _ in 0..4000 {
        let answer = send(address, "GET", "/nothing", None, b"").await;
        assert_eq!(answer.status, 404);
    }
    let answer = send(address, "POST", "/v0/steward/stop", Some(ROLE_HOLDER), b"").await;
    assert_eq!(answer.status, 200, "{answer:?}");

    // Taken at last, the log says that lines were lost.
    let (said, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            let _ = said.send(line);
        }
    });
    let lost = std::iter::from_fn(|| lines.recv_timeout(Duration::from_secs(5)).ok())
        .find(|line| line.ends_with("lines were dropped for want of room"));
    assert!(lost.is_some());
}
