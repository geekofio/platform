//! Redirects pass every check again.

mod common;

use common::{Reply, Server, client, config, ok, resolving, response};
use geekofio_fetch::{AddressPolicy, FetchError, MAX_REDIRECTS, Range};

fn to(status: u16, location: &str) -> Reply {
    Reply::Bytes(response(
        status,
        &[("location", location), ("content-length", "0")],
        b"",
    ))
}

/// `/to?<url>` redirects to the URL, `/hop/n` redirects n more times.
async fn server() -> Server {
    Server::start(|seen| {
        if let Some(target) = seen.path.strip_prefix("/to?") {
            to(302, target)
        } else if let Some(left) = seen.path.strip_prefix("/hop/") {
            match left.parse::<usize>().unwrap() {
                0 => ok("end"),
                left => to(302, &format!("/hop/{}", left - 1)),
            }
        } else if seen.path == "/loop" {
            to(302, "/loop")
        } else {
            ok("end")
        }
    })
    .await
}

#[tokio::test]
async fn allowed_redirects_are_followed() {
    let server = Server::start(|seen| match seen.path.strip_prefix("/status/") {
        Some(status) => to(status.parse().unwrap(), "https://b.test./end#part"),
        None => ok("end"),
    })
    .await;
    let mut config = config();
    config.cache_ttl = std::time::Duration::ZERO;
    let client = client(&server, config);
    for status in [301, 302, 303, 307, 308] {
        let page = client
            .get(&format!("https://a.test/status/{status}"))
            .await
            .unwrap();
        assert_eq!(
            (page.url.as_str(), page.status),
            ("https://b.test/end", 200)
        );
        assert_eq!(page.body, b"end");
    }
}

#[tokio::test]
async fn every_hop_passes_the_url_checks() {
    let server = server().await;
    let client = client(&server, config());
    for (target, expected) in [
        (
            "https://evil.test/",
            FetchError::HostNotAllowed("evil.test".into()),
        ),
        (
            "//evil.test/",
            FetchError::HostNotAllowed("evil.test".into()),
        ),
        ("http://a.test/", FetchError::Scheme("http".into())),
        ("https://u@b.test/", FetchError::UserInfo),
        ("https://b.test:8443/", FetchError::Port(8443)),
        ("https://127.0.0.1/", FetchError::IpLiteral),
    ] {
        let url = format!("https://a.test/to?{target}");
        assert_eq!(client.get(&url).await, Err(expected), "{target}");
    }
    let lookups = client.network.lookups.lock().unwrap().clone();
    assert!(lookups.iter().all(|name| name == "a.test."), "{lookups:?}");
    assert!(
        client
            .get("https://a.test/to?https://b.test/")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn every_hop_passes_the_address_policy() {
    let server = server().await;
    let client = resolving(&server, config(), AddressPolicy::public(), |name, _| {
        let address = if name == "b.test." {
            "169.254.169.254"
        } else {
            "93.184.215.14"
        };
        vec![address.parse().unwrap()]
    });
    let error = client
        .get("https://a.test/to?https://b.test/")
        .await
        .unwrap_err();
    assert!(
        matches!(&error, FetchError::AddressRefused { host, range: Range::CloudMetadata, .. } if host == "b.test"),
        "{error:?}"
    );
    assert!(
        client
            .get("https://a.test/to?https://c.test/")
            .await
            .is_ok()
    );
    assert!(server.seen().iter().all(|seen| seen.host != "b.test"));
}

#[tokio::test]
async fn redirects_are_counted() {
    let server = server().await;
    let mut config = config();
    config.cache_ttl = std::time::Duration::ZERO;
    let client = client(&server, config);
    let limit = Err(FetchError::TooManyRedirects(MAX_REDIRECTS));
    assert_eq!(MAX_REDIRECTS, 5);
    assert_eq!(
        client.get("https://a.test/hop/5").await.unwrap().body,
        b"end"
    );
    assert_eq!(server.pages().len(), 6);
    assert_eq!(client.get("https://a.test/hop/6").await, limit);
    assert_eq!(server.pages().len(), 12);
    assert_eq!(client.get("https://a.test/loop").await, limit);
    assert_eq!(server.pages().len(), 18);
}

#[tokio::test]
async fn a_redirect_needs_a_location() {
    let server = Server::start(|seen| match seen.path.as_str() {
        "/none" => Reply::Bytes(response(302, &[("content-length", "0")], b"")),
        "/bad" => to(302, "https://["),
        _ => ok("end"),
    })
    .await;
    let client = client(&server, config());
    for path in ["none", "bad"] {
        let url = format!("https://a.test/{path}");
        assert_eq!(
            client.get(&url).await,
            Err(FetchError::BadRedirect),
            "{path}"
        );
    }
    assert!(client.get("https://a.test/").await.is_ok());
}
