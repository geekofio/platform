//! The one HTTP stack, used for both the API and AWS. It trusts the configured roots and no
//! others, and reads no proxy setting.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anthropic::transport::{AttemptOptions, Body, HttpClient, TransportError};
use aws_smithy_runtime_api::client::http as aws;
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::{self, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::ConfigError;
use crate::gate::GATE;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MESSAGES_PATH: &str = "/v1/messages";
const TOKEN_PATH: &str = "/v1/oauth/token";

tokio::task_local! {
    /// Set while a message request may have reached the API and been billed.
    pub(crate) static SENT: Arc<AtomicBool>;
}

fn mark(sent: bool) {
    // Outside an attempt there is nothing to account for.
    let _ = SENT.try_with(|flag| flag.store(sent, Ordering::Relaxed));
}

type Pool<B> = legacy::Client<HttpsConnector<HttpConnector>, B>;

fn pool<B>(roots: RootCertStore, connect_timeout: Duration) -> Result<Pool<B>, ConfigError>
where
    B: http_body::Body + Send + 'static,
    B::Data: Send,
{
    let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| ConfigError::Build)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut tcp = HttpConnector::new();
    tcp.enforce_http(false);
    tcp.set_connect_timeout(Some(connect_timeout));
    // Which of the two each user may send to is checked before anything is sent.
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .wrap_connector(tcp);
    // A reused connection that has gone stale fails in a way that cannot be told from a lost reply.
    Ok(legacy::Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(0)
        .build(connector))
}

/// The wait the last token exchange was told to make, which the SDK's error does not carry.
pub(crate) type ExchangeWait = Arc<Mutex<Option<Duration>>>;

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
    number("retry-after-ms")
        .map(Duration::from_millis)
        .or_else(|| number("retry-after").map(Duration::from_secs))
}

/// The API's transport. It sends to one origin only, and reads no more of a reply than it is told.
pub(crate) struct ApiTransport {
    origin: Uri,
    client: Pool<Body>,
    max_reply_bytes: usize,
    exchange_wait: ExchangeWait,
}

impl ApiTransport {
    pub(crate) fn new(
        origin: Uri,
        roots: RootCertStore,
        max_reply_bytes: usize,
        exchange_wait: ExchangeWait,
    ) -> Result<Self, ConfigError> {
        Ok(Self {
            origin,
            client: pool(roots, CONNECT_TIMEOUT)?,
            max_reply_bytes,
            exchange_wait,
        })
    }
}

impl HttpClient for ApiTransport {
    async fn send(
        &self,
        request: Request<Body>,
        _options: AttemptOptions,
    ) -> Result<Response<Body>, TransportError> {
        let uri = request.uri();
        if uri.scheme() != self.origin.scheme() || uri.authority() != self.origin.authority() {
            return Err(TransportError::connect(
                "the request is not for the API's origin",
            ));
        }
        let billable = uri.path() == MESSAGES_PATH;
        let exchange = uri.path() == TOKEN_PATH;
        if billable {
            // The SDK has set the token. From a yes, only the connection is left to wait for.
            let may = match GATE.try_with(Clone::clone) {
                Ok((gate, by)) => gate.pass(by).await,
                Err(_) => false,
            };
            if !may {
                return Err(TransportError::connect("the request was held back"));
            }
            mark(true);
        }
        let response = match self.client.request(request).await {
            Ok(response) => response,
            Err(error) if error.is_connect() => {
                if billable {
                    mark(false);
                }
                return Err(TransportError::connect(error));
            }
            Err(error) => return Err(TransportError::io(error)),
        };
        // The API does not bill a request it turns down, or one it has no capacity for.
        let status = response.status();
        if billable && (status.is_client_error() || status == overloaded()) {
            mark(false);
        }
        if exchange {
            *self
                .exchange_wait
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = retry_after(response.headers());
        }
        let max = self.max_reply_bytes;
        Ok(response.map(|body| Body::new(Limited::new(body, max).map_err(TransportError::io))))
    }
}

pub(crate) fn overloaded() -> StatusCode {
    StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
}

// The endpoints of `aws-config`'s instance metadata provider, which puts a session token with PUT.
const INSTANCE_METADATA: [&str; 2] = ["169.254.169.254", "[fd00:ec2::254]"];
// The container provider's hosts in `aws-config`, for ECS and for EKS pod identity. It takes
// loopback too, and only ever reads.
const CONTAINER_METADATA: [&str; 3] = ["169.254.170.2", "169.254.170.23", "[fd00:ec2::23]"];

fn loopback(host: &str) -> bool {
    let address = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || address.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Everywhere the AWS SDK may send: the region's STS over https, and the metadata services over
/// http. A credential provider that asks for anything else is refused before anything leaves.
fn permitted(method: &Method, uri: &Uri, sts: &str) -> bool {
    let host = uri.host().unwrap_or_default();
    let port_80 = matches!(uri.port_u16(), None | Some(80));
    let read = method == Method::GET;
    match uri.scheme_str() {
        Some("https") => uri.authority().is_some_and(|a| a.as_str() == sts),
        Some("http") if INSTANCE_METADATA.contains(&host) => {
            port_80 && (read || method == Method::PUT)
        }
        Some("http") if CONTAINER_METADATA.contains(&host) => port_80 && read,
        Some("http") => loopback(host) && read,
        _ => false,
    }
}

/// The same stack for the AWS SDK.
#[derive(Clone, Debug)]
pub(crate) struct AwsTransport {
    client: Pool<SdkBody>,
    read_timeout: Option<Duration>,
    /// The authority of the one https endpoint.
    sts: Arc<str>,
}

impl AwsTransport {
    pub(crate) fn new(roots: RootCertStore, sts: String) -> Result<Self, ConfigError> {
        Ok(Self {
            client: pool(roots, CONNECT_TIMEOUT)?,
            read_timeout: None,
            sts: sts.into(),
        })
    }
}

impl aws::HttpConnector for AwsTransport {
    fn call(&self, request: HttpRequest) -> aws::HttpConnectorFuture {
        let (client, limit, sts) = (self.client.clone(), self.read_timeout, self.sts.clone());
        aws::HttpConnectorFuture::new(async move {
            let request = request
                .try_into_http1x()
                .map_err(|error| ConnectorError::user(error.into()))?;
            if !permitted(request.method(), request.uri(), &sts) {
                let refused = "not an endpoint AWS credentials may be sent to";
                return Err(ConnectorError::user(refused.into()));
            }
            let response = client.request(request);
            let response = match limit {
                Some(limit) => tokio::time::timeout(limit, response)
                    .await
                    .map_err(|error| ConnectorError::timeout(error.into()))?,
                None => response.await,
            };
            let response = response.map_err(|error| ConnectorError::io(error.into()))?;
            HttpResponse::try_from(response.map(SdkBody::from_body_1_x))
                .map_err(|error| ConnectorError::other(error.into(), None))
        })
    }
}

impl aws::HttpClient for AwsTransport {
    fn http_connector(
        &self,
        settings: &aws::HttpConnectorSettings,
        _components: &RuntimeComponents,
    ) -> aws::SharedHttpConnector {
        aws::SharedHttpConnector::new(Self {
            client: self.client.clone(),
            read_timeout: settings.read_timeout(),
            sts: self.sts.clone(),
        })
    }
}

#[cfg(test)]
mod tests;
