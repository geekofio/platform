//! Intervals, caps and back-off, measured where the server sees them.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use common::{Client, Reply, Server, client, config, ok, text};
use geekofio_fetch::{FetchError, MAX_BACKOFF};

async fn all(client: &Arc<Client>, urls: Vec<String>) {
    let tasks: Vec<_> = urls
        .into_iter()
        .map(|url| {
            let client = client.clone();
            tokio::spawn(async move { client.get(&url).await.unwrap() })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_to_one_host_are_spaced() {
    let server = Server::start(|_| ok("page")).await;
    let interval = Duration::from_millis(400);
    let mut config = config();
    config.min_host_interval = interval;
    let client = Arc::new(client(&server, config));
    let started = Instant::now();
    all(
        &client,
        (0..3).map(|n| format!("https://a.test/{n}")).collect(),
    )
    .await;
    // robots.txt and three pages.
    assert!(started.elapsed() >= interval * 3);
    let seen = server.seen();
    assert_eq!(seen.len(), 4);
    for pair in seen.windows(2) {
        assert!(
            pair[1].at - pair[0].at >= interval / 2,
            "{:?}",
            pair[1].at - pair[0].at
        );
    }

    // Another host does not wait for the first.
    let started = Instant::now();
    client.get("https://b.test/robots.txt").await.unwrap();
    assert!(started.elapsed() < interval);
}

fn slow() -> impl Fn(&common::Seen) -> Reply + Send + Sync {
    |_| {
        Reply::After(
            Duration::from_millis(200),
            common::response(200, &[("content-type", "text/plain")], b"x"),
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_to_one_host_are_capped() {
    for cap in [1, 2] {
        let server = Server::start(slow()).await;
        let mut config = config();
        config.max_concurrent_per_host = cap;
        let client = Arc::new(client(&server, config));
        all(
            &client,
            (0..6).map(|n| format!("https://a.test/{n}")).collect(),
        )
        .await;
        assert_eq!(server.peak("a.test"), cap);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_overall_are_capped() {
    let server = Server::start(slow()).await;
    let mut config = config();
    config.max_concurrent = 3;
    let client = Arc::new(client(&server, config));
    let urls = ["a", "b", "c", "d"]
        .iter()
        .flat_map(|host| (0..3).map(move |n| format!("https://{host}.test/{n}")))
        .collect();
    all(&client, urls).await;
    assert_eq!(server.total_peak(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_for_one_host_holds_no_shared_slot() {
    let server = Server::start(|seen| {
        let delay = if seen.host == "a.test" { 1500 } else { 0 };
        Reply::After(
            Duration::from_millis(delay),
            common::response(200, &[("content-type", "text/plain")], b"x"),
        )
    })
    .await;
    let mut config = config();
    config.max_concurrent = 2;
    config.max_concurrent_per_host = 1;
    let client = Arc::new(client(&server, config));
    let queued = client.clone();
    let slow = tokio::spawn(async move {
        all(
            &queued,
            (0..3).map(|n| format!("https://a.test/{n}")).collect(),
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    client.get("https://b.test/").await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(1000));
    slow.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_out_an_interval_holds_no_shared_slot() {
    let server = Server::start(|_| ok("page")).await;
    let interval = Duration::from_secs(3);
    let mut config = config();
    config.min_host_interval = interval;
    config.max_concurrent = 2;
    let client = Arc::new(client(&server, config));
    let urls = || ["a", "b"].map(|host| format!("https://{host}.test/robots.txt"));
    all(&client, urls().to_vec()).await;

    let queued = client.clone();
    let waiting = tokio::spawn(async move { all(&queued, urls().to_vec()).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    client.get("https://c.test/robots.txt").await.unwrap();
    assert!(started.elapsed() < interval / 2);
    waiting.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_interval_counts_from_when_the_shared_slot_is_held() {
    // `raw`, because the slow answer is to a robots.txt.
    let server = Server::raw(|seen| {
        let delay = if seen.host == "b.test" { 1500 } else { 0 };
        let headers = [("content-type", "text/plain")];
        Reply::After(
            Duration::from_millis(delay),
            common::response(200, &headers, b"x"),
        )
    })
    .await;
    let interval = Duration::from_millis(500);
    let mut config = config();
    config.min_host_interval = interval;
    config.max_concurrent = 1;
    let client = Arc::new(client(&server, config));
    let holder = client.clone();
    let slow = tokio::spawn(async move {
        all(&holder, vec!["https://b.test/robots.txt".into()]).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let queued = (0..2).map(|_| "https://a.test/robots.txt".into());
    let started = Instant::now();
    all(&client, queued.collect()).await;
    assert!(started.elapsed() >= interval * 2);
    slow.await.unwrap();
    // The slot was taken for the whole of the other host's answer.
    assert!(server.seen().len() == 3 && server.total_peak() == 1);

    let seen = server.seen();
    let a: Vec<_> = seen.iter().filter(|seen| seen.host == "a.test").collect();
    assert_eq!(a.len(), 2);
    let gap = a[1].at - a[0].at;
    assert!(gap >= interval / 2, "{gap:?}");
}

/// The first page request gets `status` with `retry_after`, later ones succeed.
async fn refusing_once(status: u16, retry_after: Option<String>) -> (Server, Client) {
    let count = AtomicUsize::new(0);
    let server = Server::start(move |_| {
        if count.fetch_add(1, Ordering::SeqCst) > 0 {
            return ok("page");
        }
        match &retry_after {
            Some(value) => text(status, &[("retry-after", value)], b"wait"),
            None => text(status, &[], b"wait"),
        }
    })
    .await;
    let client = client(&server, config());
    (server, client)
}

async fn asked_wait(client: &Client) -> Duration {
    match client.get("https://a.test/").await {
        Err(FetchError::BackingOff { host, retry_after }) => {
            assert_eq!(host, "a.test");
            retry_after
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn retry_after_stops_requests_to_that_host() {
    for status in [429, 503] {
        let (server, client) = refusing_once(status, Some("2".into())).await;
        assert_eq!(
            asked_wait(&client).await,
            Duration::from_secs(2),
            "{status}"
        );
        let left = asked_wait(&client).await;
        assert!(left > Duration::ZERO && left <= Duration::from_secs(2));
        assert_eq!(server.pages().len(), 1);
        assert!(client.get("https://b.test/").await.is_ok());
        tokio::time::sleep(left + Duration::from_millis(50)).await;
        assert!(client.get("https://a.test/").await.is_ok());
    }
}

#[tokio::test]
async fn retry_after_may_be_a_date_absent_or_absurd() {
    let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(600));
    for (value, low, high) in [
        (Some(date), 590, 600),
        (None, 60, 60),
        (Some("soon".into()), 60, 60),
        (Some("-1".into()), 60, 60),
        (Some("99999999999999999999999".into()), 86400, 86400),
        (Some("864000".into()), 86400, 86400),
    ] {
        let (_server, client) = refusing_once(429, value.clone()).await;
        let wait = asked_wait(&client).await.as_secs();
        assert!((low..=high).contains(&wait), "{value:?}: {wait}");
    }
    assert_eq!(MAX_BACKOFF, Duration::from_secs(86400));
}

#[tokio::test]
async fn a_shorter_wait_does_not_replace_a_longer_one() {
    let server = Server::start(|seen| {
        let (delay, wait) = if seen.path == "/long" {
            (100, "600")
        } else {
            (400, "1")
        };
        let headers = [("retry-after", wait), ("content-length", "0")];
        Reply::After(
            Duration::from_millis(delay),
            common::response(429, &headers, b""),
        )
    })
    .await;
    let client = client(&server, config());
    let (long, short) = tokio::join!(
        client.get("https://a.test/long"),
        client.get("https://a.test/short")
    );
    assert!(long.is_err() && short.is_err());
    assert!(asked_wait(&client).await > Duration::from_secs(500));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_request_sees_the_back_off() {
    let server = Server::start(|_| {
        let headers = [("retry-after", "600"), ("content-length", "0")];
        Reply::After(
            Duration::from_millis(500),
            common::response(429, &headers, b""),
        )
    })
    .await;
    let mut config = config();
    config.max_concurrent_per_host = 1;
    let client = client(&server, config);
    let (first, second) = tokio::join!(
        client.get("https://a.test/1"),
        client.get("https://a.test/2")
    );
    for result in [first, second] {
        assert!(
            matches!(result, Err(FetchError::BackingOff { .. })),
            "{result:?}"
        );
    }
    assert_eq!(server.pages().len(), 1);
}
