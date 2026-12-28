use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::Range;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("allowed host {0:?} is not a plain host name")]
    Host(String),
    #[error("a concurrency cap is zero or too large")]
    Concurrency,
    #[error("cannot read the root certificates at {0:?}: {1}")]
    RootsUnreadable(PathBuf, std::io::ErrorKind),
    #[error("{0:?} is not a PEM bundle with a certificate")]
    Roots(PathBuf),
    #[error("{0:?} starts with a byte order mark")]
    RootsByteOrderMark(PathBuf),
    #[error("{path:?} line {line}: the BEGIN line is indented")]
    RootsIndented { path: PathBuf, line: usize },
    #[error("{path:?} line {line}: not a plain BEGIN CERTIFICATE line")]
    RootsBeginLine { path: PathBuf, line: usize },
    #[error("{path:?} begins {begun} certificates and {parsed} can be read")]
    RootsIncomplete {
        path: PathBuf,
        begun: usize,
        parsed: usize,
    },
    #[error("{path:?} holds {count} certificates that cannot be trust anchors")]
    RootsUnusable { path: PathBuf, count: usize },
    #[error("TLS cannot be set up")]
    Tls,
}

/// The messages carry nothing from the resolver and no text a server chose, except the name of a
/// host that is not allowed. The fields and `Debug` do, so they are for the operator's log and must
/// not be returned to an agent.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("the URL cannot be parsed")]
    InvalidUrl,
    #[error("the URL is too long")]
    UrlTooLong,
    #[error("the scheme is not https")]
    Scheme(String),
    #[error("the URL carries a user name or password")]
    UserInfo,
    #[error("port {0} is not the default port")]
    Port(u16),
    #[error("the host is an IP address")]
    IpLiteral,
    #[error("host {0:?} is not on the allowlist")]
    HostNotAllowed(String),
    #[error("{0} did not resolve")]
    Resolve(String),
    #[error("{host} resolves to a refused address")]
    AddressRefused {
        host: String,
        address: IpAddr,
        range: Range,
    },
    #[error("cannot connect to {0}")]
    Connect(String),
    #[error("TLS with {0} failed")]
    Tls(String),
    #[error("{0} did not answer with a complete HTTP response")]
    Protocol(String),
    #[error("timed out")]
    Timeout,
    #[error("more than {0} redirects")]
    TooManyRedirects(usize),
    #[error("the redirect has no usable Location")]
    BadRedirect,
    #[error("the response is larger than {0} bytes")]
    TooLarge(usize),
    #[error("the content type is not allowed")]
    ContentType(String),
    #[error("the content encoding is not supported")]
    Encoding(String),
    #[error("the compressed response is corrupt")]
    Compression,
    #[error("{host} asked for no requests for {retry_after:?}")]
    BackingOff { host: String, retry_after: Duration },
    #[error("robots.txt disallows the page")]
    RobotsDisallowed(String),
    #[error("robots.txt of {host} answered {status}")]
    RobotsUnavailable { host: String, status: u16 },
}

#[cfg(test)]
mod tests {
    use super::FetchError;
    use crate::Range;

    #[test]
    fn messages_leave_out_what_the_resolver_or_a_server_said() {
        let secret = || "10.1.2.3".to_owned();
        for error in [
            FetchError::AddressRefused {
                host: "a.test".into(),
                address: [10, 1, 2, 3].into(),
                range: Range::Private,
            },
            FetchError::Scheme(secret()),
            FetchError::ContentType(secret()),
            FetchError::Encoding(secret()),
            FetchError::RobotsDisallowed(secret()),
        ] {
            let message = error.to_string();
            assert!(!message.contains("10.1.2.3"), "{message}");
            assert!(!message.contains("Private"), "{message}");
        }
    }
}
