//! The configured bundle is the only thing trusted.

mod common;

use std::net::{Ipv4Addr, SocketAddr};
use std::process::Command;

use common::{Bundle, Server, hooked, ok};
use geekofio_fetch::{AddressPolicy, Config, ConfigError, FetchError, Fetcher};

fn authority() -> String {
    let names = vec!["a.test".to_owned()];
    rcgen::generate_simple_self_signed(names)
        .unwrap()
        .cert
        .pem()
}

fn refusal(path: &std::path::Path) -> Option<ConfigError> {
    Fetcher::new(Config::new(["a.test"], path)).err()
}

#[test]
fn a_bundle_without_a_usable_certificate_is_refused() {
    let good = authority();
    let headerless = good.replace("-----END CERTIFICATE-----", "");
    for contents in [
        "",
        "not a bundle",
        "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n",
        "-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n",
        "-----BEGIN PRIVATE KEY-----\naGVsbG8=\n-----END PRIVATE KEY-----\n",
        &headerless,
        &format!("{good}{headerless}"),
    ] {
        let bundle = Bundle::new(contents);
        let expected = ConfigError::Roots(bundle.path().to_owned());
        assert_eq!(refusal(bundle.path()), Some(expected), "{contents:?}");
    }
    // One certificate rustls cannot use does not spoil the rest.
    let junk = "-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n";
    assert_eq!(refusal(Bundle::new(&format!("{junk}{good}")).path()), None);
}

#[test]
fn a_bundle_that_cannot_be_read_is_refused() {
    let directory = std::env::temp_dir();
    let missing = directory.join("geekofio-fetch-no-such-bundle.pem");
    for path in [missing, directory, std::path::PathBuf::new()] {
        let error = refusal(&path);
        assert!(
            matches!(&error, Some(ConfigError::RootsUnreadable(named, _)) if *named == path),
            "{path:?}: {error:?}"
        );
    }
}

const PORT: &str = "GEEKOFIO_TEST_PORT";
const BUNDLE: &str = "GEEKOFIO_TEST_BUNDLE";
const TRUSTED: &str = "GEEKOFIO_TEST_TRUSTED";

/// Runs in a child of this test binary, so that no other test sees the variables set on it.
async fn as_child(port: u16) {
    let bundle = std::fs::read_to_string(std::env::var(BUNDLE).unwrap()).unwrap();
    let client = hooked(
        common::config(),
        AddressPolicy::public(),
        vec![bundle],
        |_, _| vec!["93.184.215.14".parse().unwrap()],
        move |_| SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
    );
    let result = client.get("https://a.test/").await;
    if std::env::var_os(TRUSTED).is_some() {
        assert_eq!(result.unwrap().body, b"page");
    } else {
        assert_eq!(result, Err(FetchError::Tls("a.test".into())));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn certificate_variables_in_the_environment_change_nothing() {
    if let Ok(port) = std::env::var(PORT) {
        return as_child(port.parse().unwrap()).await;
    }
    let server = Server::start(|_| ok("page")).await;
    let serving = Bundle::new(&server.root);
    let other = Bundle::new(&authority());
    // The environment names the server's authority and the config another, then the reverse.
    for (configured, environment, trusted) in [(&other, &serving, false), (&serving, &other, true)]
    {
        let directory = environment.path().parent().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "certificate_variables_in_the_environment_change_nothing",
            ])
            .env("SSL_CERT_FILE", environment.path())
            .env("SSL_CERT_DIR", directory)
            .env(PORT, server.port.to_string())
            .env(BUNDLE, configured.path());
        if trusted {
            child.env(TRUSTED, "1");
        }
        let output = tokio::task::spawn_blocking(move || child.output().unwrap())
            .await
            .unwrap();
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{trusted}: {report}");
        assert!(report.contains("1 passed"), "{trusted}: {report}");
    }
}
