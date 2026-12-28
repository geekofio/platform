//! What is refused before any network activity, and what is sent when nothing is.

mod common;

use std::process::Command;

use common::{Server, client, config, ok};
use geekofio_fetch::{Config, ConfigError, FetchError, Fetcher, MAX_URL_BYTES, USER_AGENT};

#[tokio::test]
async fn refused_urls_never_reach_the_network() {
    let server = Server::start(|_| ok("page")).await;
    let client = client(&server, config());
    let refused = |name: &str| FetchError::HostNotAllowed(name.to_owned());
    let cases = [
        ("https://evil.test/", refused("evil.test")),
        ("https://sub.a.test/", refused("sub.a.test")),
        ("https://a.test.evil.test/", refused("a.test.evil.test")),
        ("https://nota.test/", refused("nota.test")),
        ("https://a.test../", refused("a.test.")),
        ("https://a.test%2f@evil.test/", FetchError::UserInfo),
        ("https://evil.test\\@a.test/", refused("evil.test")),
        ("http://a.test/", FetchError::Scheme("http".into())),
        ("ftp://a.test/", FetchError::Scheme("ftp".into())),
        ("file:///etc/passwd", FetchError::Scheme("file".into())),
        ("https://user@a.test/", FetchError::UserInfo),
        ("https://:secret@a.test/", FetchError::UserInfo),
        ("https://user:secret@a.test/", FetchError::UserInfo),
        ("https://a.test:80/", FetchError::Port(80)),
        ("https://a.test:8443/", FetchError::Port(8443)),
        ("https://127.0.0.1/", FetchError::IpLiteral),
        ("https://2130706433/", FetchError::IpLiteral),
        ("https://0x7f.1/", FetchError::IpLiteral),
        ("https://169.254.169.254/latest/", FetchError::IpLiteral),
        ("https://[::1]/", FetchError::IpLiteral),
        ("https://[::ffff:127.0.0.1]/", FetchError::IpLiteral),
        ("a.test/", FetchError::InvalidUrl),
    ];
    for (url, expected) in cases {
        let error = client.get(url).await.unwrap_err();
        assert_eq!(error, expected, "{url}");
    }
    assert!(client.network.lookups.lock().unwrap().is_empty());
    assert!(server.seen().is_empty());

    assert_eq!(client.get("https://a.test/").await.unwrap().body, b"page");
}

#[tokio::test]
async fn host_forms_are_one_name() {
    let server = Server::start(|_| ok("page")).await;
    let mut config = config();
    config.allowed_hosts = vec!["A.TEST.".into(), "bücher.test".into()];
    config.cache_ttl = std::time::Duration::ZERO;
    let client = client(&server, config);
    for (url, final_url) in [
        ("https://A.Test/x", "https://a.test/x"),
        ("https://a.test./x", "https://a.test/x"),
        ("https://a.test:443/x", "https://a.test/x"),
        ("HTTPS://a.test/x#part", "https://a.test/x"),
        ("https://@a.test/x", "https://a.test/x"),
        ("https://BÜCHER.test/x", "https://xn--bcher-kva.test/x"),
        (
            "https://xn--bcher-kva.test/x",
            "https://xn--bcher-kva.test/x",
        ),
    ] {
        assert_eq!(client.get(url).await.unwrap().url, final_url, "{url}");
    }
    for seen in server.seen() {
        assert!(["a.test", "xn--bcher-kva.test"].contains(&seen.host.as_str()));
    }
}

#[tokio::test]
async fn an_empty_allowlist_refuses_everything() {
    let server = Server::start(|_| ok("page")).await;
    let mut empty = config();
    empty.allowed_hosts.clear();
    assert_eq!(
        client(&server, empty).get("https://a.test/").await,
        Err(FetchError::HostNotAllowed("a.test".into()))
    );
    assert!(
        client(&server, config())
            .get("https://a.test/")
            .await
            .is_ok()
    );
}

#[test]
fn entries_that_are_not_host_names_are_refused() {
    for entry in [
        "",
        ".",
        "a.test..",
        "*",
        "*.a.test",
        "1.2.3.4",
        "2130706433",
        "[::1]",
        "::1",
        "a.test:443",
        "user@a.test",
        "https://a.test",
        "a.test/path",
        "a b.test",
    ] {
        let error = Fetcher::new(Config::new(["a.test", entry])).err();
        assert_eq!(
            error,
            Some(ConfigError::Host(entry.to_owned())),
            "{entry:?}"
        );
    }
    assert!(Fetcher::new(Config::new(["a.test"])).is_ok());
    for set in [
        |c: &mut Config| c.max_concurrent = 0,
        |c: &mut Config| c.max_concurrent_per_host = 0,
        |c: &mut Config| c.max_concurrent = usize::MAX,
    ] {
        let mut config = Config::new(["a.test"]);
        set(&mut config);
        assert_eq!(Fetcher::new(config).err(), Some(ConfigError::Concurrency));
    }
}

// Each case runs in a child of this test binary, so no other test sees the variable.
#[test]
fn certificate_variables_in_the_environment_are_refused() {
    const CASE: &str = "GEEKOFIO_TEST_CASE";
    if let Ok(case) = std::env::var(CASE) {
        let expected = ["SSL_CERT_FILE", "SSL_CERT_DIR"]
            .into_iter()
            .find(|name| *name == case)
            .map(ConfigError::RootsOverridden);
        assert_eq!(Fetcher::new(Config::new(["a.test"])).err(), expected);
        return;
    }
    for case in ["SSL_CERT_FILE", "SSL_CERT_DIR", "neither"] {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "certificate_variables_in_the_environment_are_refused",
            ])
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .env(CASE, case);
        if case != "neither" {
            child.env(case, "");
        }
        let output = child.output().unwrap();
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{case}: {report}");
        assert!(report.contains("1 passed"), "{case}: {report}");
    }
}

#[tokio::test]
async fn long_urls_are_refused() {
    let server = Server::start(|_| ok("page")).await;
    let client = client(&server, config());
    let url = |length: usize| {
        let base = "https://a.test/";
        format!("{base}{}", "x".repeat(length - base.len()))
    };
    assert!(client.get(&url(MAX_URL_BYTES)).await.is_ok());
    assert_eq!(
        client.get(&url(MAX_URL_BYTES + 1)).await,
        Err(FetchError::UrlTooLong)
    );
    // Short as given, long once percent-encoded.
    let encoded = format!("https://a.test/{}", "é".repeat(500));
    assert!(encoded.len() < MAX_URL_BYTES);
    assert_eq!(client.get(&encoded).await, Err(FetchError::UrlTooLong));
    // Long as given, short once the parser has dropped the line breaks.
    let padded = format!("https://a.test/{}", "\n".repeat(MAX_URL_BYTES));
    assert_eq!(client.get(&padded).await, Err(FetchError::UrlTooLong));
    assert_eq!(server.pages().len(), 1);
}

#[tokio::test]
async fn a_server_learns_only_the_software_name() {
    let server = Server::raw(|seen| match seen.path.as_str() {
        "/robots.txt" => ok(""),
        _ => common::text(200, &[("set-cookie", "id=1; Path=/")], b"page"),
    })
    .await;
    let client = client(&server, config());
    client.get("https://a.test/one?q=1").await.unwrap();
    client.get("https://a.test/two").await.unwrap();

    assert_eq!(
        USER_AGENT,
        format!("geekofio-fetch/{}", env!("CARGO_PKG_VERSION"))
    );
    let seen = server.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[1].path, "/one?q=1");
    for seen in seen {
        let names: Vec<_> = seen.headers.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "host",
                "user-agent",
                "accept",
                "accept-encoding",
                "connection"
            ]
        );
        assert_eq!(seen.header("user-agent"), Some(USER_AGENT));
        assert_eq!(seen.header("accept-encoding"), Some("gzip"));
    }
}
