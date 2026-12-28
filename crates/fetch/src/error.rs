use std::net::IpAddr;
use std::time::Duration;

use crate::Range;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("allowed host {0:?} is not a plain host name")]
    Host(String),
    #[error("a concurrency cap is zero or too large")]
    Concurrency,
    #[error("no root certificate could be loaded")]
    Roots,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("the URL cannot be parsed")]
    InvalidUrl,
    #[error("the URL is too long")]
    UrlTooLong,
    #[error("scheme {0:?} is not https")]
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
    #[error("{host} resolves to {address}, which is refused as {range:?}")]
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
    #[error("content type {0:?} is not allowed")]
    ContentType(String),
    #[error("content encoding {0:?} is not supported")]
    Encoding(String),
    #[error("the compressed response is corrupt")]
    Compression,
    #[error("{host} asked for no requests for {retry_after:?}")]
    BackingOff { host: String, retry_after: Duration },
    #[error("robots.txt disallows {0}")]
    RobotsDisallowed(String),
    #[error("robots.txt of {host} answered {status}")]
    RobotsUnavailable { host: String, status: u16 },
}
