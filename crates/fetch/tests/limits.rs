//! Size, time, type and encoding limits.

mod common;

use std::io::Write;
use std::time::{Duration, Instant};

use common::{Client, Reply, Server, client, config, ok, response, text};
use flate2::Compression;
use flate2::write::GzEncoder;
use geekofio_fetch::{Config, FetchError, MAX_ROBOTS_BYTES, ROBOTS_TTL};

const LIMIT: usize = 1000;
/// Far past the limit once decompressed, and under it on the wire.
const BOMB: usize = 1 << 19;

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn gzipped(body: &[u8]) -> Reply {
    text(200, &[("content-encoding", "gzip")], body)
}

/// Two chunks, each under the limit used here.
fn chunked(body: &[u8]) -> Reply {
    let mut framed = Vec::new();
    for chunk in body.chunks(body.len().div_ceil(2)) {
        framed.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        framed.extend_from_slice(chunk);
        framed.extend_from_slice(b"\r\n");
    }
    framed.extend_from_slice(b"0\r\n\r\n");
    let headers = [
        ("content-type", "text/plain"),
        ("transfer-encoding", "chunked"),
    ];
    Reply::Bytes(response(200, &headers, &framed))
}

fn small() -> Config {
    let mut config = config();
    config.max_body_bytes = LIMIT;
    config
}

async fn serve(reply: impl Fn(&str) -> Reply + Send + Sync + 'static) -> (Server, Client) {
    let server = Server::start(move |seen| reply(&seen.path)).await;
    let client = client(&server, small());
    (server, client)
}

#[tokio::test]
async fn one_byte_past_the_size_limit_is_refused() {
    let (_server, client) = serve(|path| {
        let size = if path.ends_with("over") {
            LIMIT + 1
        } else {
            LIMIT
        };
        let body = vec![b'x'; size];
        match path.split('/').nth(1).unwrap() {
            "length" => text(200, &[], &body),
            "chunked" => chunked(&body),
            _ => Reply::Bytes(response(200, &[("content-type", "text/plain")], &body)),
        }
    })
    .await;
    for framing in ["length", "chunked", "close"] {
        let page = client
            .get(&format!("https://a.test/{framing}/at"))
            .await
            .unwrap();
        assert_eq!(page.body.len(), LIMIT, "{framing}");
        let over = client.get(&format!("https://a.test/{framing}/over")).await;
        assert_eq!(over, Err(FetchError::TooLarge(LIMIT)), "{framing}");
    }
}

#[tokio::test]
async fn bodies_that_lie_or_never_end_are_cut_off() {
    let head = |extra: &[(&str, &str)]| {
        let mut headers = vec![("content-type", "text/plain")];
        headers.extend_from_slice(extra);
        response(200, &headers, b"")
    };
    let (_server, client) = serve(move |path| match path {
        "/endless" => Reply::Endless(head(&[("transfer-encoding", "chunked")])),
        // Refused on the declared length, without waiting for the body.
        "/huge" => Reply::Stall(head(&[("content-length", "10000000")])),
        "/short" => Reply::Bytes(head(&[("content-length", "100")])),
        "/cut" => Reply::Bytes(
            [
                head(&[("transfer-encoding", "chunked")]),
                b"5\r\nab".to_vec(),
            ]
            .concat(),
        ),
        _ => ok("page"),
    })
    .await;
    for path in ["endless", "huge"] {
        let result = client.get(&format!("https://a.test/{path}")).await;
        assert_eq!(result, Err(FetchError::TooLarge(LIMIT)), "{path}");
    }
    for path in ["short", "cut"] {
        let result = client.get(&format!("https://a.test/{path}")).await;
        assert_eq!(result, Err(FetchError::Protocol("a.test".into())), "{path}");
    }
    assert!(client.get("https://a.test/").await.is_ok());
}

#[tokio::test]
async fn compressed_bodies_stay_within_the_limit() {
    assert!(gzip(&vec![0; BOMB]).len() < LIMIT);
    let (_server, client) = serve(|path| match path {
        "/at" => gzipped(&gzip(&[b'x'; LIMIT])),
        "/over" => gzipped(&gzip(&[b'x'; LIMIT + 1])),
        "/bomb" => gzipped(&gzip(&vec![0; BOMB])),
        // Decompression stops at the limit, so the wrong checksum at the end is never reached.
        "/unread" => {
            let mut bomb = gzip(&vec![0; BOMB]);
            let checksum = bomb.len() - 8;
            bomb[checksum] ^= 1;
            gzipped(&bomb)
        }
        // Small once decompressed, too large on the wire.
        "/padded" => gzipped(&gzip(b"").repeat(100)),
        "/members" => gzipped(&[gzip(b"one "), gzip(b"two")].concat()),
        "/x-gzip" => text(200, &[("content-encoding", "X-GZIP")], &gzip(b"page")),
        "/identity" => text(200, &[("content-encoding", "identity")], b"page"),
        "/corrupt" => gzipped(b"not gzip"),
        "/truncated" => gzipped(&gzip(b"page")[..10]),
        "/br" => text(200, &[("content-encoding", "br")], b"page"),
        _ => text(
            200,
            &[("content-encoding", "gzip"), ("content-encoding", "gzip")],
            &gzip(&gzip(b"page")),
        ),
    })
    .await;
    let get = |path: &str| {
        let url = format!("https://a.test/{path}");
        let fetcher = &client.fetcher;
        async move { fetcher.get(&url).await }
    };
    assert_eq!(get("at").await.unwrap().body, [b'x'; LIMIT]);
    assert_eq!(get("members").await.unwrap().body, b"one two");
    assert_eq!(get("x-gzip").await.unwrap().body, b"page");
    assert_eq!(get("identity").await.unwrap().body, b"page");
    for path in ["over", "bomb", "unread", "padded"] {
        assert_eq!(get(path).await, Err(FetchError::TooLarge(LIMIT)), "{path}");
    }
    for path in ["corrupt", "truncated"] {
        assert_eq!(get(path).await, Err(FetchError::Compression), "{path}");
    }
    for (path, encoding) in [("br", "br"), ("twice", "gzip, gzip")] {
        assert_eq!(
            get(path).await,
            Err(FetchError::Encoding(encoding.into())),
            "{path}"
        );
    }
}

#[tokio::test]
async fn only_text_and_documents_are_read() {
    let (_server, client) = serve(|path| {
        let declared = path.trim_start_matches('/').replace('~', " ");
        let mut headers = vec![("content-length", "1")];
        for value in declared.split('|').filter(|v| !v.is_empty()) {
            headers.push(("content-type", value));
        }
        Reply::Bytes(response(200, &headers, b"x"))
    })
    .await;
    for allowed in [
        "text/html",
        "text/plain",
        "text/markdown",
        "text/csv",
        "text/xml",
        "application/xhtml+xml",
        "application/xml",
        "application/json",
        "application/rss+xml",
        "application/atom+xml",
        "application/pdf",
        "Text/HTML;~charset=utf-8",
    ] {
        let page = client
            .get(&format!("https://a.test/{allowed}"))
            .await
            .unwrap();
        assert_eq!(page.content_type, allowed.replace('~', " "));
    }
    for refused in [
        "image/png",
        "application/octet-stream",
        "application/javascript",
        "application/zip",
        "text/html-template",
        "text/css",
        "multipart/mixed",
        "",
        "text/plain|image/png",
        "text/plain;a=b|image/png",
    ] {
        let result = client.get(&format!("https://a.test/{refused}")).await;
        let declared = refused.replace('|', ", ");
        assert_eq!(result, Err(FetchError::ContentType(declared)), "{refused}");
    }
}

#[tokio::test]
async fn slow_servers_meet_the_total_timeout() {
    let server = Server::start(|seen| match seen.path.as_str() {
        "/head" => Reply::Stall(Vec::new()),
        "/body" => Reply::Stall(response(
            200,
            &[("content-type", "text/plain"), ("content-length", "9")],
            b"part",
        )),
        _ => ok("page"),
    })
    .await;
    let mut config = config();
    config.total_timeout = Duration::from_secs(1);
    let client = client(&server, config);
    for path in ["head", "body"] {
        let started = Instant::now();
        let result = client.get(&format!("https://a.test/{path}")).await;
        assert_eq!(result, Err(FetchError::Timeout), "{path}");
        assert!(started.elapsed() < Duration::from_secs(15), "{path}");
    }
    assert!(client.get("https://a.test/").await.is_ok());
}

#[tokio::test]
async fn oversized_response_headers_are_refused() {
    let (_server, client) = serve(|path| match path {
        "/long" => text(200, &[("x-pad", &"x".repeat(200_000))], b"page"),
        "/many" => text(200, &[("x-a", "1"); 101], b"page"),
        _ => text(200, &[("x-pad", &"x".repeat(30_000))], b"page"),
    })
    .await;
    for path in ["long", "many"] {
        let result = client.get(&format!("https://a.test/{path}")).await;
        assert_eq!(result, Err(FetchError::Protocol("a.test".into())), "{path}");
    }
    assert!(client.get("https://a.test/").await.is_ok());
}

#[test]
fn defaults() {
    assert_eq!(MAX_ROBOTS_BYTES, 524_288);
    assert_eq!(ROBOTS_TTL, Duration::from_secs(3600));
    let config = Config::new(["a.test"], "bundle.pem");
    assert_eq!(config.connect_timeout, Duration::from_secs(10));
    assert_eq!(config.total_timeout, Duration::from_secs(30));
    assert_eq!(config.max_body_bytes, 2 * 1024 * 1024);
    assert_eq!(config.min_host_interval, Duration::from_secs(1));
    assert_eq!(
        (config.max_concurrent, config.max_concurrent_per_host),
        (8, 2)
    );
    assert_eq!(config.cache_ttl, Duration::from_secs(300));
    assert_eq!(
        (config.cache_max_entries, config.cache_max_bytes),
        (256, 32 * 1024 * 1024)
    );
}
