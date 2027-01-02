//! Each limit, served under it and refused as it says over it.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::tls::Certificate;
use common::*;
use geekofio_server::limits::*;
use geekofio_server::{listen, start};
use geekofio_store::{stop, text};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PUBLISHED: &str = "/v0/published";

#[test]
fn the_limits_are_these() {
    let expected = Limits {
        body_bytes: 65_536,
        header_bytes: 16_384,
        handshake: Duration::from_secs(5),
        header: Duration::from_secs(5),
        body: Duration::from_secs(10),
        stop_note: Duration::from_secs(2),
        stop_attempt: Duration::from_secs(20),
        read_back: Duration::from_secs(5),
        request: Duration::from_secs(30),
        send: Duration::from_secs(5),
        connections: 256,
    };
    assert_eq!(Limits::default(), expected);
}

async fn get(server: &Running, body: &[u8]) -> u16 {
    send(server.address, "GET", PUBLISHED, None, body)
        .await
        .status
}

#[sqlx::test(migrations = false)]
async fn an_operation_that_takes_no_body_refuses_one(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let agents = serve(store.agents().await).await;
    let people_server = serve(store.people_server(None).await).await;
    for server in [&agents, &people_server] {
        assert_eq!(get(server, b"").await, 200);
        for length in [1, 70_000] {
            let body = vec![b'x'; length];
            let over = send(server.address, "GET", PUBLISHED, None, &body).await;
            assert_eq!(over.said(), (400, "malformed_request"), "{length}");
        }
        // With no length said ahead.
        let chunked = ["Transfer-Encoding: chunked"];
        let mut bytes = request("GET", PUBLISHED, None, &chunked, b"");
        bytes.extend_from_slice(b"1\r\nx\r\n0\r\n\r\n");
        let over = exchange(open(server.address, b"").await, &bytes).await;
        assert_eq!(over.unwrap().status, 400);
    }
}

/// A note in a body of `length` bytes.
fn padded(note: &str, length: usize) -> Vec<u8> {
    let mut body = format!(r#"{{"note":"{note}","pad":""#);
    body.push_str(&"x".repeat(length - body.len() - 2));
    body.push_str(r#""}"#);
    body.into_bytes()
}

#[sqlx::test(migrations = false)]
async fn a_stop_keeps_the_note_of_a_body_at_the_size_and_none_over_it(pool: PgPool) {
    let store = Store::new(&pool, true).await;
    let server = serve(store.people_server(Some(people())).await).await;
    for (length, kept) in [(65_536, Some("at")), (65_537, None)] {
        let body = padded("at", length);
        assert_eq!(body.len(), length);
        let token = Some(ROLE_HOLDER);
        let answer = send(server.address, "POST", "/v0/steward/stop", token, &body).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        let latest = stop::latest(&store.steward).await.unwrap().unwrap();
        let note = match latest.note {
            Some(note) => text::read(&store.steward, note.text).await.unwrap(),
            None => None,
        };
        assert_eq!(note.as_deref(), kept);
    }
}

#[sqlx::test(migrations = false)]
async fn headers_over_the_size_are_refused(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let server = serve(store.agents().await).await;
    for (bytes, status) in [(15 * 1024, 200), (17 * 1024, 431)] {
        let header = format!("X-Pad: {}", "x".repeat(bytes));
        let sent = request("GET", PUBLISHED, None, &[&header], b"");
        let answer = exchange(open(server.address, b"").await, &sent).await;
        assert_eq!(answer.unwrap().status, status, "{bytes}");
    }
}

/// How long the server takes to close a connection it is owed something on.
async fn closed_after(mut stream: TcpStream) -> Duration {
    let begun = Instant::now();
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(8), stream.read_to_end(&mut rest));
    let _ = read.await.expect("never closed");
    begun.elapsed()
}

fn about(wait: Duration, expected: u64) {
    let expected = Duration::from_millis(expected);
    assert!(
        wait >= expected - Duration::from_millis(100) && wait < expected + Duration::from_secs(3),
        "{wait:?} for {expected:?}"
    );
}

async fn late(server: &Running, wait: u64) -> Option<u16> {
    let bytes = request("GET", PUBLISHED, None, &[], b"");
    let (first, rest) = bytes.split_at(10);
    let mut stream = open(server.address, first).await;
    tokio::time::sleep(Duration::from_millis(wait)).await;
    let _ = stream.write_all(rest).await;
    answer(stream).await.map(|answer| answer.status)
}

#[sqlx::test(migrations = false)]
async fn headers_must_arrive_in_their_time(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = store.agents().await;
    server.limits.header = Duration::from_secs(1);
    let server = serve(server).await;
    assert_eq!(late(&server, 300).await, Some(200));
    let stream = open(server.address, b"GET /v0/publ").await;
    about(closed_after(stream).await, 1000);
    about(closed_after(open(server.address, b"").await).await, 1000);
}

#[sqlx::test(migrations = false)]
async fn a_handshake_must_be_made_in_its_time(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = start::agents(&store.gateway_login.url, None, None)
        .await
        .unwrap();
    server.limits.handshake = Duration::from_secs(1);
    // So that it is the handshake's time that runs out.
    server.limits.header = Duration::from_secs(20);
    let certificate = Certificate::new("handshake");
    let (cert, key) = certificate.paths();
    let tls = listen::tls(Path::new(&cert), Path::new(&key)).unwrap();
    let listener = listen::bind("127.0.0.1:0".parse().unwrap(), true)
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(listen::serve(Arc::new(server), listener, Some(tls)));

    let silent = TcpStream::connect(address).await.unwrap();
    about(closed_after(silent).await, 1000);

    let tcp = TcpStream::connect(address).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stream = certificate.connect(tcp).await;
    let bytes = request("GET", PUBLISHED, None, &[], b"");
    assert_eq!(exchange(stream, &bytes).await.unwrap().status, 200);
    task.abort();
}

#[test]
fn a_certificate_and_key_that_cannot_be_used_are_refused() {
    let one = Certificate::new("one");
    let two = Certificate::new("two");
    let (cert, key) = one.paths();
    let (_, other_key) = two.paths();
    let tls = |cert: &str, key: &str| {
        listen::tls(Path::new(cert), Path::new(key)).map_err(|error| error.to_string())
    };
    assert!(tls(&cert, &key).is_ok());
    assert!(
        tls(&cert, &other_key)
            .unwrap_err()
            .contains("belong together")
    );
    assert!(
        tls("/nonexistent", &key)
            .unwrap_err()
            .contains("certificate")
    );
    let mode = |mode| {
        let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(&key, mode).unwrap();
    };
    for open in [0o640, 0o604] {
        mode(open);
        let refused = tls(&cert, &key).unwrap_err();
        assert!(
            refused.contains("--tls-key is open to group or others"),
            "{refused}"
        );
    }
    mode(0o600);
    // A certificate is no key. It is made private so that the reading gets that far.
    let private = std::os::unix::fs::PermissionsExt::from_mode(0o600);
    std::fs::set_permissions(&cert, private).unwrap();
    assert!(tls(&cert, &cert).unwrap_err().contains("TLS key"));
}

#[sqlx::test(migrations = false)]
async fn a_body_must_arrive_in_its_time(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = store.agents().await;
    server.limits.body = Duration::from_secs(1);
    let server = serve(server).await;
    let chunked = ["Transfer-Encoding: chunked"];
    let head = request("GET", PUBLISHED, None, &chunked, b"");

    let mut stream = open(server.address, &head).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    stream.write_all(b"0\r\n\r\n").await.unwrap();
    assert_eq!(answer(stream).await.unwrap().status, 200);

    let begun = Instant::now();
    let late = answer(open(server.address, &head).await).await.unwrap();
    about(begun.elapsed(), 1000);
    assert_eq!(late.said(), (400, "malformed_request"));
}

#[sqlx::test(migrations = false)]
async fn one_connection_carries_one_request(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let server = serve(store.agents().await).await;
    let one = request("GET", PUBLISHED, None, &[], b"");
    let two = [one.clone(), one].concat();
    let answers = everything(open(server.address, &two).await).await;
    assert_eq!(answers.matches("HTTP/1.1 200").count(), 1, "{answers}");
    assert!(answers.contains("connection: close"), "{answers}");
}

// A caller that takes nothing leaves the answer unsent, which no request's limit ends.
#[sqlx::test(migrations = false)]
async fn a_connection_whose_answer_is_not_taken_is_ended(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = store.agents().await;
    server.limits.header = Duration::from_millis(500);
    server.limits.request = Duration::from_millis(500);
    server.limits.send = Duration::from_millis(500);
    // In memory, since a socket would take the whole of so short an answer.
    let (mut near, far) = tokio::io::duplex(16);
    let served = tokio::spawn(listen::serve_connection(Arc::new(server), far));
    let begun = Instant::now();
    near.write_all(&request("GET", PUBLISHED, None, &[], b""))
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(8), served).await;
    ended.expect("never ended").unwrap();
    about(begun.elapsed(), 1500);
}

#[sqlx::test(migrations = false)]
async fn a_request_that_is_not_done_in_its_time_is_unavailable(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = store.agents().await;
    server.limits.request = Duration::from_secs(1);
    let server = serve(server).await;
    assert_eq!(get(&server, b"").await, 200);
    let held = store.lock("geekofio.spending_total").await;
    let begun = Instant::now();
    let answer = send(server.address, "GET", PUBLISHED, None, b"").await;
    about(begun.elapsed(), 1000);
    assert_eq!(answer.said(), (503, "unavailable"));
    // Nothing of a stop, which this is not.
    assert_eq!(
        answer.body["detail"],
        "the gateway could not read or record"
    );
    held.rollback().await.unwrap();
    assert_eq!(
        server.logged(),
        ["GET readPublished 503 unavailable: not done in time"]
    );
}

#[sqlx::test(migrations = false)]
async fn a_connection_over_the_number_waits_for_one_to_close(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = store.agents().await;
    server.limits.connections = 3;
    server.limits.header = Duration::from_secs(20);
    let server = serve(server).await;
    let mut idle = vec![
        open(server.address, b"").await,
        open(server.address, b"").await,
    ];
    // Under the number: the third is served.
    assert_eq!(get(&server, b"").await, 200);
    idle.push(open(server.address, b"").await);
    let bytes = request("GET", PUBLISHED, None, &[], b"");
    let mut fourth = open(server.address, &bytes).await;
    let mut first = [0; 1];
    let early = tokio::time::timeout(Duration::from_millis(500), fourth.read(&mut first));
    assert!(early.await.is_err(), "served over the number");
    idle.pop();
    assert_eq!(answer(fourth).await.unwrap().status, 200);
}

// A socket that is connected and not listening, whose every accept fails once the far end has
// closed it.
#[sqlx::test(migrations = false)]
async fn a_connection_that_cannot_be_accepted_is_logged_and_tried_again_at_a_pace(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = store.agents().await;
    let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let logged = Arc::clone(&lines);
    server.log = Arc::new(move |line| {
        let line = (Instant::now(), line.to_owned());
        logged.lock().unwrap().push(line);
    });

    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connected = std::net::TcpStream::connect(other.local_addr().unwrap()).unwrap();
    drop(other.accept().unwrap());
    connected.set_nonblocking(true).unwrap();
    let broken = std::net::TcpListener::from(std::os::fd::OwnedFd::from(connected));
    let broken = tokio::net::TcpListener::from_std(broken).unwrap();

    let task = tokio::spawn(listen::serve(Arc::new(server), broken, None));
    until("tried three times", async || {
        lines.lock().unwrap().len() >= 3
    })
    .await;
    task.abort();

    let lines = lines.lock().unwrap().clone();
    // Two waits of a tenth of a second lie between the first and the third. Only this side is
    // bounded, which a loaded machine cannot break.
    let apart = lines[2].0 - lines[0].0;
    assert!(apart >= Duration::from_millis(190), "{apart:?}");
    for (_, line) in lines {
        assert!(
            line.starts_with("a connection was not accepted: "),
            "{line}"
        );
    }
}
