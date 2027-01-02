//! Where and how to connect, taken from the URL alone.
//!
//! sqlx's own reading of a URL is not used: it fills gaps from libpq's environment variables
//! and `.pgpass`, skips parameters it does not know and leaves TLS unverified.

use std::net::IpAddr;
use std::path::Path;

use percent_encoding::percent_decode_str;
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use url::Url;

use crate::Error;

/// sqlx 0.9.1 reads these into its options and has no way to take them out again.
const UNCLEARABLE: [&str; 4] = ["PGHOSTADDR", "PGOPTIONS", "PGSSLCERT", "PGSSLKEY"];
/// The TLS library reads these for further roots.
const MORE_ROOTS: [&str; 2] = ["SSL_CERT_FILE", "SSL_CERT_DIR"];

fn usage(message: impl Into<String>) -> Error {
    Error::Usage(message.into())
}

// No message here holds the URL, any part of it or an error that might quote it.
fn unreadable<E>(_: E) -> Error {
    usage("the database URL cannot be read")
}

fn decoded(part: &str) -> Result<String, Error> {
    let decoded = percent_decode_str(part).decode_utf8().map_err(unreadable)?;
    Ok(decoded.into_owned())
}

fn this_machine(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    host.starts_with('/')
        || host.eq_ignore_ascii_case("localhost")
        || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The one parameter a URL may have.
fn ssl_mode(url: &Url) -> Result<Option<PgSslMode>, Error> {
    let mut mode = None;
    for (name, value) in url.query_pairs() {
        if name != "sslmode" || mode.is_some() {
            return Err(usage("the database URL takes one parameter, sslmode, once"));
        }
        mode = Some(value.parse().map_err(unreadable)?);
    }
    Ok(mode)
}

/// The certificates in the file at `path`.
fn bundle(path: &Path) -> Result<Vec<u8>, Error> {
    let pem = std::fs::read(path).map_err(|error| {
        usage(format!(
            "cannot read the file given to --root-certificates: {}",
            error.kind()
        ))
    })?;
    let begin = b"-----BEGIN CERTIFICATE-----";
    if pem.windows(begin.len()).any(|window| window == begin) {
        Ok(pem)
    } else {
        Err(usage(
            "the file given to --root-certificates holds no certificate",
        ))
    }
}

/// The options for `url`, with nothing taken from the environment. `is_set` says whether an
/// environment variable is set.
pub(crate) fn options(
    url: &str,
    roots: Option<&Path>,
    application: &str,
    is_set: impl Fn(&str) -> bool,
) -> Result<PgConnectOptions, Error> {
    let refuse_set = |names: &[&str]| match names.iter().find(|name| is_set(name)) {
        Some(name) => Err(usage(format!("unset {name}: the tool does not take it"))),
        None => Ok(()),
    };
    refuse_set(&UNCLEARABLE)?;
    let url = Url::parse(url).map_err(unreadable)?;
    if !matches!(url.scheme(), "postgres" | "postgresql") || url.fragment().is_some() {
        return Err(unreadable(()));
    }
    let host = decoded(url.host_str().unwrap_or_default())?;
    let user = decoded(url.username())?;
    if host.is_empty() || user.is_empty() {
        return Err(usage("the database URL must name the user and the host"));
    }
    let password = decoded(url.password().unwrap_or_default())?;
    let database = decoded(url.path().trim_start_matches('/'))?;
    let database = if database.is_empty() {
        &user
    } else {
        &database
    };
    let asked = ssl_mode(&url)?;
    let mode = if this_machine(&host) {
        asked.unwrap_or(PgSslMode::Prefer)
    } else if matches!(asked, None | Some(PgSslMode::VerifyFull)) {
        PgSslMode::VerifyFull
    } else {
        return Err(usage(
            "a database on another machine is reached only with sslmode=verify-full",
        ));
    };

    if password.is_empty() && !this_machine(&host) {
        return Err(usage(
            "a database on another machine needs its password in the URL: .pgpass and \
             PGPASSWORD are not read",
        ));
    }

    // Each of these replaces what the constructor took from the environment.
    let mut options = PgConnectOptions::new_without_pgpass()
        .port(url.port().unwrap_or(5432))
        .username(&user)
        .password(&password)
        .database(database)
        .ssl_mode(mode)
        .application_name(application);
    options = if host.starts_with('/') {
        options.host("localhost").socket(&host)
    } else {
        options.host(&host)
    };
    if matches!(mode, PgSslMode::VerifyCa | PgSslMode::VerifyFull) {
        refuse_set(&MORE_ROOTS)?;
        let roots = roots.ok_or_else(|| {
            usage("give --root-certificates, the PEM bundle to check the server against")
        })?;
        options = options.ssl_root_cert_from_pem(bundle(roots)?);
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use super::*;

    /// Written once, since tests run side by side.
    fn bundle_file() -> &'static Path {
        static FILE: OnceLock<std::path::PathBuf> = OnceLock::new();
        FILE.get_or_init(|| {
            let path = std::env::temp_dir().join(format!("connect-roots-{}", std::process::id()));
            std::fs::write(&path, "-----BEGIN CERTIFICATE-----\n").unwrap();
            path
        })
    }

    fn read(url: &str) -> Result<PgConnectOptions, String> {
        let roots = bundle_file();
        options(url, Some(roots), "geekofio-test", |_| false)
            .map_err(|failure| failure.message().to_owned())
    }

    fn mode(url: &str) -> String {
        format!("{:?}", read(url).unwrap().get_ssl_mode())
    }

    #[test]
    fn another_machine_is_fully_verified() {
        for url in [
            "postgres://u:p@db.example/d",
            "postgresql://u:p@192.0.2.1:6000/d?sslmode=verify-full",
            "postgres://u:p@[2001:db8::1]/d",
            "postgres://u:p@localhost.example/d",
            "postgres://u:p@127.1/d",
        ] {
            assert_eq!(mode(url), "VerifyFull", "{url}");
        }
        for asked in ["disable", "allow", "prefer", "require", "verify-ca"] {
            let url = format!("postgres://u:p@db.example/d?sslmode={asked}");
            let why = read(&url).unwrap_err();
            assert!(why.contains("only with sslmode=verify-full"), "{why}");
        }
    }

    #[test]
    fn this_machine_takes_what_it_is_asked() {
        for url in [
            "postgres://u@localhost/d",
            "postgres://u@LocalHost/d",
            "postgres://u@127.0.0.1/d",
            "postgres://u@127.9.9.9/d",
            "postgres://u@[::1]/d",
            "postgres://u@%2Fvar%2Frun/d",
        ] {
            assert_eq!(mode(url), "Prefer", "{url}");
        }
        assert_eq!(mode("postgres://u@localhost/d?sslmode=disable"), "Disable");
    }

    #[test]
    fn another_machine_needs_a_password_in_the_url() {
        for url in ["postgres://u@db.example/d", "postgres://u:@db.example/d"] {
            let why = read(url).unwrap_err();
            assert!(why.contains("needs its password in the URL"), "{why}");
        }
        for url in ["postgres://u@localhost/d", "postgres://u@%2Ftmp/d"] {
            assert!(read(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn every_part_comes_from_the_url() {
        let options = read("postgres://a%40b:p@db.example:6000/the%20db").unwrap();
        assert_eq!(options.get_host(), "db.example");
        assert_eq!(options.get_port(), 6000);
        assert_eq!(options.get_username(), "a@b");
        assert_eq!(options.get_database(), Some("the db"));
        assert_eq!(options.get_application_name(), Some("geekofio-test"));
        assert_eq!(options.get_socket(), None);

        let options = read("postgres://alice@%2Ftmp").unwrap();
        assert_eq!(options.get_socket(), Some(&"/tmp".into()));
        assert_eq!(options.get_port(), 5432);
        assert_eq!(options.get_database(), Some("alice"));
    }

    #[test]
    fn what_cannot_be_read_whole_is_refused() {
        for (url, why) in [
            ("postgres://u@h/d?ssl_mode=verify-full", "one parameter"),
            ("postgres://u@h/d?sslmod=disable", "one parameter"),
            ("postgres://u@localhost/d?host=db.example", "one parameter"),
            (
                "postgres://u@localhost/d?hostaddr=192.0.2.1",
                "one parameter",
            ),
            (
                "postgres://u@h/d?sslmode=disable&sslmode=verify-full",
                "one parameter",
            ),
            ("postgres://u@h/d?sslmode=nonsense", "cannot be read"),
            ("mysql://u@h/d", "cannot be read"),
            ("postgres://u@h/d#x", "cannot be read"),
            ("postgres://u@h:port/d", "cannot be read"),
            ("postgres://u@%ff/d", "cannot be read"),
            ("nonsense", "cannot be read"),
            ("postgres://h/d", "must name the user and the host"),
            ("postgres:///d", "must name the user and the host"),
        ] {
            let refused = read(url).unwrap_err();
            assert!(refused.contains(why), "{url}: {refused}");
        }
    }

    #[test]
    fn variables_that_cannot_be_overridden_are_refused() {
        let roots = bundle_file();
        let refused = |url, set: &str| {
            options(url, Some(roots), "geekofio-test", |name| name == set)
                .err()
                .map(|failure| failure.message().to_owned())
        };
        let near = "postgres://u@localhost/d";
        let far = "postgres://u:p@db.example/d";
        for name in ["PGHOSTADDR", "PGOPTIONS", "PGSSLCERT", "PGSSLKEY"] {
            for url in [near, far] {
                let why = refused(url, name).unwrap();
                assert!(why.contains(&format!("unset {name}")), "{why}");
            }
        }
        for name in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
            assert!(refused(far, name).unwrap().contains(name));
            assert_eq!(refused(near, name), None);
        }
        assert_eq!(refused(far, "PGHOST"), None);
    }

    #[test]
    fn verification_needs_a_bundle_with_a_certificate() {
        let why = |url, roots: Option<&Path>| {
            let refused = options(url, roots, "geekofio-test", |_| false).unwrap_err();
            refused.message().to_owned()
        };
        for url in [
            "postgres://u:p@db.example/d",
            "postgres://u@localhost/d?sslmode=verify-ca",
        ] {
            assert!(why(url, None).contains("give --root-certificates"));
        }
        let far = "postgres://u:p@db.example/d";
        let missing = Path::new("/nonexistent/secret-name");
        let unread = why(far, Some(missing));
        assert!(unread.contains("cannot read the file"), "{unread}");
        assert!(!unread.contains("secret-name"), "{unread}");
        let empty = std::env::temp_dir().join(format!("connect-empty-{}", std::process::id()));
        // Longer than the marker looked for.
        std::fs::write(&empty, "no certificate here, only words ".repeat(4)).unwrap();
        assert!(why(far, Some(&empty)).contains("holds no certificate"));
    }
}
