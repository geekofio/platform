use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use http_body_util::Empty;
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, ACCEPT_ENCODING, CONNECTION, HOST, HeaderMap, USER_AGENT};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use url::Url;

use crate::config::{self, MAX_HEADER_BYTES, MAX_HEADERS};
use crate::{AddressPolicy, Config, ConfigError, FetchError};

const HTTPS_PORT: u16 = 443;

pub(crate) struct Transport {
    pub(crate) policy: AddressPolicy,
    tls: TlsConnector,
    #[cfg(feature = "insecure-test-hooks")]
    pub(crate) hooks: Option<crate::TestHooks>,
}

/// A response whose body has not been read. Dropping it closes the connection.
pub(crate) struct Exchange {
    pub(crate) response: Response<Incoming>,
    pub(crate) _connection: JoinSet<()>,
}

/// The roots in the bundle at `path` and no others.
pub(crate) fn roots(path: &Path) -> Result<RootCertStore, ConfigError> {
    let pem = std::fs::read(path)
        .map_err(|error| ConfigError::RootsUnreadable(path.to_owned(), error.kind()))?;
    let refused = || ConfigError::Roots(path.to_owned());
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| refused())?;
    let mut roots = RootCertStore::empty();
    // A system bundle may hold a few certificates that rustls cannot use.
    roots.add_parsable_certificates(certificates);
    if roots.is_empty() {
        return Err(refused());
    }
    Ok(roots)
}

impl Transport {
    pub(crate) fn new(policy: AddressPolicy, roots: RootCertStore) -> Result<Self, ConfigError> {
        let mut tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| ConfigError::Tls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            policy,
            tls: TlsConnector::from(Arc::new(tls)),
            #[cfg(feature = "insecure-test-hooks")]
            hooks: None,
        })
    }

    async fn resolve(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        #[cfg(feature = "insecure-test-hooks")]
        if let Some(hooks) = &self.hooks {
            return (hooks.resolve)(host.to_owned()).await;
        }
        let found = tokio::net::lookup_host((host, HTTPS_PORT)).await?;
        Ok(found.map(|address| address.ip()).collect())
    }

    fn port(&self) -> u16 {
        #[cfg(feature = "insecure-test-hooks")]
        if let Some(hooks) = &self.hooks {
            return hooks.port;
        }
        HTTPS_PORT
    }

    async fn dial(&self, checked: SocketAddr) -> std::io::Result<TcpStream> {
        let target = checked;
        #[cfg(feature = "insecure-test-hooks")]
        let target = match self.hooks.as_ref().and_then(|hooks| hooks.reroute.as_ref()) {
            Some(reroute) => reroute(checked),
            None => target,
        };
        TcpStream::connect(target).await
    }

    /// Resolves once, checks every answer, and dials only the addresses that were checked.
    async fn connect(&self, host: &str) -> Result<TlsStream<TcpStream>, FetchError> {
        // Rooted, so that no search domain is tried.
        let addresses = self
            .resolve(&format!("{host}."))
            .await
            .map_err(|_| FetchError::Resolve(host.to_owned()))?;
        for &address in &addresses {
            self.policy
                .check(address)
                .map_err(|range| FetchError::AddressRefused {
                    host: host.to_owned(),
                    address,
                    range,
                })?;
        }
        if addresses.is_empty() {
            return Err(FetchError::Resolve(host.to_owned()));
        }
        let mut stream = None;
        for &address in &addresses {
            if let Ok(connected) = self.dial(SocketAddr::new(address, self.port())).await {
                stream = Some(connected);
                break;
            }
        }
        let stream = stream.ok_or_else(|| FetchError::Connect(host.to_owned()))?;
        let name =
            ServerName::try_from(host.to_owned()).map_err(|_| FetchError::Tls(host.to_owned()))?;
        self.tls
            .connect(name, stream)
            .await
            .map_err(|_| FetchError::Tls(host.to_owned()))
    }

    pub(crate) async fn get(
        &self,
        url: &Url,
        host: &str,
        validators: HeaderMap,
        config: &Config,
    ) -> Result<Exchange, FetchError> {
        let stream = timeout(config.connect_timeout, self.connect(host))
            .await
            .map_err(|_| FetchError::Timeout)??;
        let broken = |_| FetchError::Protocol(host.to_owned());
        let (mut sender, connection) = http1::Builder::new()
            .max_headers(MAX_HEADERS)
            .max_buf_size(MAX_HEADER_BYTES)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(broken)?;
        let mut driver = JoinSet::new();
        driver.spawn(async move {
            // A failure here also fails the request or the body, which report it.
            let _ = connection.await;
        });

        let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
        let mut request = Request::get(path)
            .header(HOST, host)
            .header(USER_AGENT, config::USER_AGENT)
            .header(ACCEPT, config::ACCEPT)
            .header(ACCEPT_ENCODING, "gzip")
            .header(CONNECTION, "close")
            .body(Empty::<Bytes>::new())
            .map_err(|_| FetchError::InvalidUrl)?;
        request.headers_mut().extend(validators);
        let response = sender.send_request(request).await.map_err(broken)?;
        Ok(Exchange {
            response,
            _connection: driver,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{RootCertStore, Transport};
    use crate::AddressPolicy;

    #[test]
    fn the_shipped_transport_dials_the_https_port() {
        let transport = Transport::new(AddressPolicy::public(), RootCertStore::empty()).unwrap();
        assert_eq!(transport.port(), 443);
    }
}
