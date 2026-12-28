//! What is served again without asking, and what is asked again.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{Client, Server, client, config, ok, text};
use geekofio_fetch::{Config, FetchError};

/// Answers with `headers` and a body that numbers the request.
async fn numbered(headers: &'static [(&str, &str)], config: Config) -> (Server, Client) {
    let count = Arc::new(AtomicUsize::new(0));
    let server = Server::start(move |_| {
        let n = count.fetch_add(1, Ordering::SeqCst);
        text(200, headers, n.to_string().as_bytes())
    })
    .await;
    let client = client(&server, config);
    (server, client)
}

async fn body(client: &Client, path: &str) -> (String, bool) {
    let page = client.get(&format!("https://a.test/{path}")).await.unwrap();
    (String::from_utf8(page.body).unwrap(), page.from_cache)
}

fn fresh(n: &str) -> (String, bool) {
    (n.into(), false)
}

fn cached(n: &str) -> (String, bool) {
    (n.into(), true)
}

#[tokio::test]
async fn a_repeat_is_served_from_the_cache() {
    let (server, client) = numbered(&[], config()).await;
    assert_eq!(body(&client, "x").await, fresh("0"));
    assert_eq!(body(&client, "x#part").await, cached("0"));
    assert_eq!(body(&client, "x?q=1").await, fresh("1"));
    assert_eq!(server.pages().len(), 2);
}

#[tokio::test]
async fn responses_that_forbid_keeping_are_asked_again() {
    for headers in [
        &[("cache-control", "no-store"), ("etag", "\"1\"")],
        &[("cache-control", "public, No-Store"), ("etag", "\"1\"")],
        &[("cache-control", "private"), ("etag", "\"1\"")],
        &[("vary", "*"), ("etag", "\"1\"")],
        &[("cache-control", "max-age=0"), ("x", "")],
        &[("cache-control", "no-cache"), ("x", "")],
        &[("cache-control", "max-age=soon"), ("x", "")],
    ] {
        let (server, client) = numbered(headers, config()).await;
        assert_eq!(body(&client, "x").await, fresh("0"), "{headers:?}");
        assert_eq!(body(&client, "x").await, fresh("1"), "{headers:?}");
        for seen in server.seen() {
            assert_eq!(seen.header("if-none-match"), None, "{headers:?}");
        }
    }
}

#[tokio::test]
async fn entries_expire() {
    let mut short = config();
    short.cache_ttl = Duration::from_secs(1);
    for (headers, config) in [
        (&[("cache-control", "max-age=1")][..], config()),
        (&[][..], short.clone()),
        // The time to live is also the ceiling on what a server asks for.
        (&[("cache-control", "max-age=600")][..], short),
    ] {
        let (_server, client) = numbered(headers, config).await;
        assert_eq!(body(&client, "x").await, fresh("0"));
        assert_eq!(body(&client, "x").await, cached("0"));
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(body(&client, "x").await, fresh("1"), "{headers:?}");
    }
}

#[tokio::test]
async fn stale_entries_are_revalidated() {
    const MODIFIED: &str = "Mon, 05 Jan 2026 10:00:00 GMT";
    for (given, sent, value) in [
        ("etag", "if-none-match", "\"v1\""),
        ("last-modified", "if-modified-since", MODIFIED),
    ] {
        let server = Server::start(move |seen| {
            if seen.header(sent) == Some(value) {
                text(304, &[], b"")
            } else {
                text(
                    200,
                    &[(given, value), ("cache-control", "no-cache")],
                    b"page",
                )
            }
        })
        .await;
        let client = client(&server, config());
        assert_eq!(body(&client, "x").await, fresh("page"));
        // The 304 has no Cache-Control, so the stored one still holds.
        assert_eq!(body(&client, "x").await, cached("page"));
        assert_eq!(body(&client, "x").await, cached("page"));
        let asked: Vec<_> = server.seen().into_iter().skip(1).collect();
        assert_eq!(asked.len(), 3, "{given}");
        assert_eq!(asked[0].header(sent), None);
        assert_eq!(asked[2].header(sent), Some(value));
    }
}

#[tokio::test]
async fn a_304_updates_the_stored_headers() {
    let server = Server::start(|seen| match seen.header("if-none-match") {
        Some("\"1\"") => text(
            304,
            &[("cache-control", "max-age=60"), ("etag", "\"2\"")],
            b"",
        ),
        _ => text(
            200,
            &[("etag", "\"1\""), ("cache-control", "no-cache")],
            b"page",
        ),
    })
    .await;
    let client = client(&server, config());
    assert_eq!(body(&client, "x").await, fresh("page"));
    assert_eq!(body(&client, "x").await, cached("page"));
    assert_eq!(body(&client, "x").await, cached("page"));
    assert_eq!(server.pages().len(), 2);
}

#[tokio::test]
async fn a_changed_page_replaces_the_entry() {
    let count = AtomicUsize::new(0);
    let server = Server::start(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => text(
            200,
            &[("etag", "\"1\""), ("cache-control", "no-cache")],
            b"old",
        ),
        1 => ok("new"),
        _ => ok("newer"),
    })
    .await;
    let client = client(&server, config());
    assert_eq!(body(&client, "x").await, fresh("old"));
    assert_eq!(body(&client, "x").await, fresh("new"));
    assert_eq!(body(&client, "x").await, cached("new"));
}

#[tokio::test]
async fn a_304_to_a_plain_request_is_an_error() {
    let server = Server::start(|_| text(304, &[], b"")).await;
    let client = client(&server, config());
    assert_eq!(
        client.get("https://a.test/x").await,
        Err(FetchError::Protocol("a.test".into()))
    );
}

#[tokio::test]
async fn only_success_is_kept() {
    let count = AtomicUsize::new(0);
    let server = Server::start(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => text(404, &[], b"missing"),
        _ => ok("found"),
    })
    .await;
    let client = client(&server, config());
    let missing = client.get("https://a.test/x").await.unwrap();
    assert_eq!(
        (missing.status, missing.body.as_slice()),
        (404, &b"missing"[..])
    );
    assert_eq!(body(&client, "x").await, fresh("found"));
}

#[tokio::test]
async fn the_cache_is_bounded() {
    let mut two_entries = config();
    two_entries.cache_max_entries = 2;
    let mut two_bytes = config();
    two_bytes.cache_max_bytes = 2;
    for config in [two_entries, two_bytes] {
        let (_server, client) = numbered(&[], config).await;
        assert_eq!(body(&client, "a").await, fresh("0"));
        assert_eq!(body(&client, "b").await, fresh("1"));
        assert_eq!(body(&client, "c").await, fresh("2"));
        assert_eq!(body(&client, "b").await, cached("1"));
        assert_eq!(body(&client, "c").await, cached("2"));
        assert_eq!(body(&client, "a").await, fresh("3"));
    }
    let mut none = config();
    none.cache_max_entries = 0;
    let mut tiny = config();
    tiny.cache_max_bytes = 0;
    for config in [none, tiny] {
        let (_server, client) = numbered(&[], config).await;
        assert_eq!(body(&client, "a").await, fresh("0"));
        assert_eq!(body(&client, "a").await, fresh("1"));
    }
}

#[tokio::test]
async fn replaced_entries_free_their_bytes() {
    let mut config = config();
    config.cache_max_bytes = 2;
    let server = Server::start(|seen| match seen.path.as_str() {
        "/stale" => text(
            200,
            &[("cache-control", "no-cache"), ("etag", "\"1\"")],
            b"s",
        ),
        _ => ok("k"),
    })
    .await;
    let client = client(&server, config);
    assert_eq!(body(&client, "kept").await, fresh("k"));
    for _ in 0..3 {
        assert_eq!(body(&client, "stale").await, fresh("s"));
    }
    assert_eq!(body(&client, "kept").await, cached("k"));
}

#[tokio::test]
async fn an_entry_is_dropped_when_the_page_stops_being_readable() {
    let gone = text(404, &[], b"gone");
    let moved = text(302, &[("location", "/elsewhere")], b"");
    let refused = common::Reply::Bytes(common::response(
        200,
        &[("content-type", "image/png"), ("content-length", "0")],
        b"",
    ));
    for reply in [gone, moved, refused] {
        let count = AtomicUsize::new(0);
        let reply = std::sync::Mutex::new(Some(reply));
        let server = Server::start(move |seen| {
            if seen.path == "/x" && count.fetch_add(1, Ordering::SeqCst) == 1 {
                return reply.lock().unwrap().take().unwrap();
            }
            text(
                200,
                &[("etag", "\"1\""), ("cache-control", "no-cache")],
                b"page",
            )
        })
        .await;
        let client = client(&server, config());
        for _ in 0..3 {
            let _ = client.get("https://a.test/x").await;
        }
        let asked: Vec<_> = server
            .seen()
            .into_iter()
            .filter(|s| s.path == "/x")
            .collect();
        assert!(asked[1].header("if-none-match").is_some());
        assert_eq!(asked[2].header("if-none-match"), None);
    }
}

#[tokio::test]
async fn a_304_for_an_expired_entry_without_validators_is_an_error() {
    let count = AtomicUsize::new(0);
    let server = Server::start(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => text(200, &[("cache-control", "max-age=1")], b"page"),
        _ => text(304, &[], b""),
    })
    .await;
    let client = client(&server, config());
    assert_eq!(body(&client, "x").await, fresh("page"));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(
        client.get("https://a.test/x").await,
        Err(FetchError::Protocol("a.test".into()))
    );
}

#[tokio::test]
async fn revalidation_and_uncacheable_pages_take_no_extra_room() {
    let mut config = config();
    config.cache_max_bytes = 2;
    config.cache_max_entries = 2;
    let server = Server::start(|seen| match seen.path.as_str() {
        "/unkept" => text(200, &[("cache-control", "max-age=0")], b"u"),
        "/stale" if seen.header("if-none-match").is_some() => text(304, &[], b""),
        "/stale" => text(
            200,
            &[("cache-control", "no-cache"), ("etag", "\"1\"")],
            b"s",
        ),
        _ => ok("k"),
    })
    .await;
    let client = client(&server, config);
    assert_eq!(body(&client, "kept").await, fresh("k"));
    assert_eq!(body(&client, "stale").await, fresh("s"));
    for _ in 0..3 {
        assert_eq!(body(&client, "stale").await, cached("s"));
    }
    assert_eq!(body(&client, "kept").await, cached("k"));

    assert_eq!(body(&client, "unkept").await, fresh("u"));
    assert_eq!(body(&client, "kept").await, cached("k"));
    assert_eq!(body(&client, "stale").await, cached("s"));
}
