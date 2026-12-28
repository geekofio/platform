//! The configured bundle is the only thing trusted.

mod common;

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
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

fn refusal(path: &Path) -> Option<ConfigError> {
    Fetcher::new(Config::new(["a.test"], path)).err()
}

/// A certificate whose base64 has no padding, so that another block can run on from it.
fn unpadded_authority() -> String {
    std::iter::repeat_with(authority)
        .take(1000)
        .find(|pem| !pem.contains('='))
        .unwrap()
}

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";

#[test]
fn a_bundle_is_loaded_whole_or_not_at_all() {
    let good = authority();
    let endless = good.replace(END, "");
    let unfinished = unpadded_authority().replace(&format!("{END}\n"), "");
    let junk = format!("{BEGIN}\naGVsbG8=\n{END}\n");
    let garbled = format!("{BEGIN}\n!!!!\n{END}\n");
    let key = "-----BEGIN PRIVATE KEY-----\naGVsbG8=\n-----END PRIVATE KEY-----\n";
    let trusted = good.replace("CERTIFICATE", "TRUSTED CERTIFICATE");
    type Expected = fn(PathBuf) -> ConfigError;
    let none: Expected = ConfigError::Roots;
    let cases: [(String, Expected); 14] = [
        (String::new(), none),
        ("not a bundle".into(), none),
        (garbled, none),
        (endless.clone(), none),
        (format!("{good}{endless}"), none),
        (junk.clone(), |path| ConfigError::RootsUnusable {
            path,
            count: 1,
        }),
        (format!("{good}{junk}"), |path| ConfigError::RootsUnusable {
            path,
            count: 1,
        }),
        // The unfinished block swallows the one after it.
        (format!("{unfinished}{good}{good}"), |path| {
            ConfigError::RootsIncomplete {
                path,
                begun: 3,
                parsed: 2,
            }
        }),
        (format!("\u{feff}{good}"), ConfigError::RootsByteOrderMark),
        (format!("# mine\n  {good}"), |path| {
            ConfigError::RootsIndented { path, line: 2 }
        }),
        (trusted, |path| ConfigError::RootsBeginLine {
            path,
            line: 1,
        }),
        (key.into(), |path| ConfigError::RootsBeginLine {
            path,
            line: 1,
        }),
        // Two files joined without a newline between them.
        (format!("{}{good}", good.trim_end()), |path| {
            let line = authority().lines().count();
            ConfigError::RootsBeginLine { path, line }
        }),
        (format!("see {BEGIN}\n{good}"), |path| {
            ConfigError::RootsBeginLine { path, line: 1 }
        }),
    ];
    for (contents, expected) in cases {
        let bundle = Bundle::new(&contents);
        let expected = expected(bundle.path().to_owned());
        assert_eq!(refusal(bundle.path()), Some(expected), "{contents:?}");
    }
}

#[test]
fn comments_and_carriage_returns_are_read() {
    let good = authority();
    for contents in [
        format!("# A root\nSubject: a.test\n{good}"),
        good.replace('\n', "\r\n"),
        good.replace(BEGIN, &format!("{BEGIN}  ")),
    ] {
        let bundle = Bundle::new(&contents);
        assert_eq!(refusal(bundle.path()), None, "{contents:?}");
    }
}

#[test]
fn the_number_of_trusted_roots_is_reported() {
    for count in [1, 3] {
        let bundle = Bundle::new(&(0..count).map(|_| authority()).collect::<String>());
        let fetcher = Fetcher::new(Config::new(["a.test"], bundle.path())).unwrap();
        assert_eq!(fetcher.trust_anchors(), count);
    }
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

// The gateway is configured with its host's bundle, so a stock one has to load whole.
#[test]
fn the_host_system_bundle_loads() {
    let found = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
    ]
    .into_iter()
    .find(|path| Path::new(path).exists());
    let Some(path) = found else {
        assert_ne!(std::env::consts::OS, "linux", "no system bundle found");
        return;
    };
    let fetcher = Fetcher::new(Config::new(["a.test"], path)).unwrap();
    let count = fetcher.trust_anchors();
    // Written past the harness's capture, so that a passing run shows it.
    writeln!(std::io::stdout(), "{path}: {count} trust anchors").unwrap();
    assert!(count > 50, "{path}: {count}");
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
