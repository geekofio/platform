//! robots.txt is fetched through the same checks and obeyed.

mod common;

use std::time::Duration;

use common::{Reply, Server, client, config, ok, resolving, response, text};
use geekofio_fetch::{AddressPolicy, FetchError, MAX_ROBOTS_BYTES, ROBOTS_TTL};

async fn with_robots(robots: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Server {
    Server::raw(move |seen| match seen.path.as_str() {
        "/robots.txt" => robots(&seen.host),
        _ => ok("page"),
    })
    .await
}

#[tokio::test]
async fn disallowed_pages_are_not_requested() {
    let server = with_robots(|_| ok("User-agent: *\nDisallow: /private\n")).await;
    let client = client(&server, config());
    for path in ["private", "private/x?q=1", "%70rivate", "x/../private"] {
        let result = client.get(&format!("https://a.test/{path}")).await;
        assert!(
            matches!(result, Err(FetchError::RobotsDisallowed(_))),
            "{path}: {result:?}"
        );
    }
    assert!(server.pages().is_empty());
    assert!(client.get("https://a.test/public").await.is_ok());
    // Once for all of the above.
    assert_eq!(server.seen().len(), 2);
}

#[tokio::test]
async fn the_group_for_this_fetcher_replaces_the_general_one() {
    let server = with_robots(|_| {
        ok("User-agent: *\nDisallow: /\n\nUser-agent: Geekofio-Fetch\nDisallow: /mine\n")
    })
    .await;
    let client = client(&server, config());
    assert!(client.get("https://a.test/other").await.is_ok());
    assert!(client.get("https://a.test/mine").await.is_err());
}

#[tokio::test]
async fn a_redirect_is_checked_against_the_next_hosts_rules() {
    let server = Server::raw(|seen| match (seen.host.as_str(), seen.path.as_str()) {
        ("b.test", "/robots.txt") => ok("User-agent: *\nDisallow: /no\n"),
        (_, "/robots.txt") => ok(""),
        ("a.test", path) => {
            let location = format!("https://b.test{path}");
            Reply::Bytes(response(
                302,
                &[("location", &location), ("content-length", "0")],
                b"",
            ))
        }
        _ => ok("page"),
    })
    .await;
    let client = client(&server, config());
    assert_eq!(
        client.get("https://a.test/no").await,
        Err(FetchError::RobotsDisallowed("https://b.test/no".into()))
    );
    assert!(client.get("https://a.test/yes").await.is_ok());
    assert!(!server.pages().contains(&"b.test/no".to_owned()));
}

#[tokio::test]
async fn a_missing_file_allows_and_an_unreadable_one_refuses() {
    for (status, allowed) in [
        (404, true),
        (410, true),
        (204, false),
        (400, false),
        (401, false),
        (403, false),
        (500, false),
        (502, false),
    ] {
        let server = with_robots(move |_| text(status, &[], b"")).await;
        let client = client(&server, config());
        let result = client.get("https://a.test/x").await;
        if allowed {
            assert!(result.is_ok(), "{status}");
        } else {
            let host = "a.test".to_owned();
            assert_eq!(result, Err(FetchError::RobotsUnavailable { host, status }));
            assert!(server.pages().is_empty(), "{status}");
        }
    }
}

#[tokio::test]
async fn robots_failures_refuse_the_page() {
    let big = |_: &str| ok(&"#".repeat(MAX_ROBOTS_BYTES + 1));
    let waiting = |_: &str| text(429, &[], b"");
    let corrupt = |_: &str| text(200, &[("content-encoding", "br")], b"");
    for (server, check) in [
        (with_robots(big).await, "larger"),
        (with_robots(waiting).await, "no requests"),
        (with_robots(corrupt).await, "encoding"),
    ] {
        let client = client(&server, config());
        let error = client.get("https://a.test/x").await.unwrap_err();
        assert!(error.to_string().contains(check), "{error}");
        assert!(server.pages().is_empty());
    }
    let server = with_robots(|_| ok(&"#".repeat(MAX_ROBOTS_BYTES))).await;
    assert!(
        client(&server, config())
            .get("https://a.test/x")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn robots_redirects_pass_the_same_checks() {
    let to = |location: &'static str| {
        Reply::Bytes(response(
            301,
            &[("location", location), ("content-length", "0")],
            b"",
        ))
    };
    let server = with_robots(move |host| match host {
        "a.test" => to("https://evil.test/robots.txt"),
        "b.test" => to("https://c.test/robots.txt"),
        "c.test" => ok("User-agent: *\nDisallow: /no\n"),
        _ => to("/robots.txt"),
    })
    .await;
    let client = client(&server, config());
    assert_eq!(
        client.get("https://a.test/x").await,
        Err(FetchError::HostNotAllowed("evil.test".into()))
    );
    assert!(client.get("https://b.test/no").await.is_err());
    assert!(client.get("https://b.test/yes").await.is_ok());
    assert_eq!(
        client.get("https://d.test/x").await,
        Err(FetchError::TooManyRedirects(5))
    );
    assert_eq!(server.pages(), ["b.test/yes"]);
}

#[tokio::test]
async fn robots_is_fetched_from_checked_addresses_only() {
    let server = with_robots(|_| ok("")).await;
    let client = resolving(&server, config(), AddressPolicy::public(), |_, _| {
        vec!["10.0.0.1".parse().unwrap()]
    });
    let result = client.get("https://a.test/x").await;
    assert!(
        matches!(result, Err(FetchError::AddressRefused { .. })),
        "{result:?}"
    );
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn the_rules_are_read_again_after_their_time_to_live() {
    let server = with_robots(|_| ok("")).await;
    let client = client(&server, config());
    let asked = || {
        server
            .seen()
            .iter()
            .filter(|s| s.path == "/robots.txt")
            .count()
    };
    client.get("https://a.test/1").await.unwrap();
    for (wait, expected) in [
        (ROBOTS_TTL - Duration::from_secs(60), 1),
        (Duration::from_secs(61), 2),
    ] {
        tokio::time::pause();
        tokio::time::advance(wait).await;
        tokio::time::resume();
        client
            .get(&format!("https://a.test/after-{expected}"))
            .await
            .unwrap();
        assert_eq!(asked(), expected);
    }
}
