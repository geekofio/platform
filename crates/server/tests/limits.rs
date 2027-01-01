//! Each limit, served under it and refused as it says over it.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::tls::Certificate;
use common::*;
use geekofio_server::limits::*;
use geekofio_server::route::Base;
use geekofio_server::{listen, start};
use geekofio_store::{stop, text};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PUBLISHED: &str = "/v0/published";

#[test]
fn the_limits_are_these() {
    let people = Limits::of(Base::People);
    let expected = Limits {
        body_bytes: 65_536,
        header_bytes: 16_384,
        handshake: Duration::from_secs(5),
        header: Duration::from_secs(5),
        body: Duration::from_secs(10),
        stop_note: Duration::from_secs(2),
        request: Duration::from_secs(30),
        connections: 256,
    };
    assert_eq!(people, expected);
    let agents = Limits {
        body_bytes: 2_097_152,
        ..expected
    };
    assert_eq!(Limits::of(Base::Agents), agents);
}

async fn get(server: &Running, body: &[u8]) -> u16 {
    send(server.address, "GET", PUBLISHED, None, body)
        .await
        .status
}

#[sqlx::test(migrations = false)]
async fn a_body_over_its_base_urls_size_is_malformed(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let agents = serve(store.agents().await).await;
    let people_server = serve(store.people_server(None).await).await;
    for (server, limit) in [(&agents, 2_097_152), (&people_server, 65_536)] {
        assert_eq!(get(server, &vec![b'x'; limit]).await, 200, "{limit}");
        let over = send(
            server.address,
            "GET",
            PUBLISHED,
            None,
            &vec![b'x'; limit + 1],
        )
        .await;
        assert_eq!(over.said(), (400, "malformed_request"), "{limit}");

        // With no length said ahead.
        let chunked = ["Transfer-Encoding: chunked"];
        let mut bytes = request("GET", PUBLISHED, None, &chunked, b"");
        bytes.extend_from_slice(format!("{:x}\r\n", limit + 1).as_bytes());
        bytes.extend_from_slice(&vec![b'x'; limit + 1]);
        bytes.extend_from_slice(b"\r\n0\r\n\r\n");
        let over = exchange(open(server.address, b"").await, &bytes).await;
        assert_eq!(over.unwrap().status, 400, "{limit}");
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
    let mut server = start::agents(&store.gateway_login.url, None).await.unwrap();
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
    assert!(tls(&cert, &cert).unwrap_err().contains("TLS key"));
}

#[sqlx::test(migrations = false)]
async fn a_body_must_arrive_in_its_time(pool: PgPool) {
    let store = Store::new(&pool, false).await;
    let mut server = store.agents().await;
    server.limits.body = Duration::from_secs(1);
    let server = serve(server).await;
    let length = ["Content-Length: 2"];
    let head = request("GET", PUBLISHED, None, &length, b"");

    let mut stream = open(server.address, &head).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    stream.write_all(b"ok").await.unwrap();
    assert_eq!(answer(stream).await.unwrap().status, 200);

    let begun = Instant::now();
    let late = answer(open(server.address, &head).await).await.unwrap();
    about(begun.elapsed(), 1000);
    assert_eq!(late.said(), (400, "malformed_request"));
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
