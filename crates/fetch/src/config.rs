use std::path::PathBuf;
use std::time::Duration;

/// The only thing a server learns about who is asking.
pub const USER_AGENT: &str = concat!("geekofio-fetch/", env!("CARGO_PKG_VERSION"));
pub(crate) const PRODUCT: &str = "geekofio-fetch";
pub(crate) const ACCEPT: &str =
    "text/*, application/xhtml+xml, application/xml, application/json, application/pdf";

pub const MAX_REDIRECTS: usize = 5;
pub const MAX_URL_BYTES: usize = 2048;
pub const MAX_ROBOTS_BYTES: usize = 512 * 1024;
pub const ROBOTS_TTL: Duration = Duration::from_secs(60 * 60);
/// The wait after a 429 or 503 that names none.
pub(crate) const DEFAULT_BACKOFF: Duration = Duration::from_secs(60);
pub const MAX_BACKOFF: Duration = Duration::from_secs(24 * 60 * 60);
pub(crate) const MAX_HEADERS: usize = 100;
pub(crate) const MAX_HEADER_BYTES: usize = 64 * 1024;

pub(crate) const CONTENT_TYPES: [&str; 11] = [
    "text/html",
    "text/plain",
    "text/markdown",
    "text/csv",
    "text/xml",
    "application/xhtml+xml",
    "application/xml",
    "application/json",
    "application/rss+xml",
    "application/atom+xml",
    "application/pdf",
];

#[derive(Clone, Debug)]
pub struct Config {
    /// Exact host names. An empty list refuses every request.
    pub allowed_hosts: Vec<String>,
    /// A PEM bundle of root certificates, typically the gateway host's system bundle. It is the
    /// only source of trust, and it is read once. Every certificate in it is a trust anchor for any
    /// allowlisted host, a non-CA or server certificate included. An expired root stays trusted.
    /// The file holds certificates only, so nothing in it can distrust or revoke one.
    pub root_certificates: PathBuf,
    /// Covers name resolution, the TCP connection and the TLS handshake.
    pub connect_timeout: Duration,
    /// Covers one `get`, with its redirects, robots.txt and waits.
    pub total_timeout: Duration,
    /// Applies to the bytes received and again to the bytes after decompression.
    pub max_body_bytes: usize,
    pub min_host_interval: Duration,
    pub max_concurrent: usize,
    pub max_concurrent_per_host: usize,
    pub cache_ttl: Duration,
    pub cache_max_entries: usize,
    pub cache_max_bytes: usize,
}

impl Config {
    pub fn new(
        allowed_hosts: impl IntoIterator<Item = impl Into<String>>,
        root_certificates: impl Into<PathBuf>,
    ) -> Self {
        Self {
            allowed_hosts: allowed_hosts.into_iter().map(Into::into).collect(),
            root_certificates: root_certificates.into(),
            connect_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(30),
            max_body_bytes: 2 * 1024 * 1024,
            min_host_interval: Duration::from_secs(1),
            max_concurrent: 8,
            max_concurrent_per_host: 2,
            cache_ttl: Duration::from_secs(5 * 60),
            cache_max_entries: 256,
            cache_max_bytes: 32 * 1024 * 1024,
        }
    }
}
