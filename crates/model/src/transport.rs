//! The one HTTP stack, used for both the API and AWS. It trusts the configured roots and no
//! others, and reads no proxy setting.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anthropic::transport::{AttemptOptions, Body, HttpClient, TransportError};
use aws_smithy_runtime_api::client::http as aws;
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use http::{Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::{self, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::ConfigError;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MESSAGES_PATH: &str = "/v1/messages";

tokio::task_local! {
    /// Set while a message request may have reached the API and been billed.
    pub(crate) static SENT: Arc<AtomicBool>;
}

fn mark(sent: bool) {
    // Outside an attempt there is nothing to account for.
    let _ = SENT.try_with(|flag| flag.store(sent, Ordering::Relaxed));
}

type Pool<B> = legacy::Client<HttpsConnector<HttpConnector>, B>;

fn pool<B>(roots: RootCertStore) -> Result<Pool<B>, ConfigError>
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
    tcp.set_connect_timeout(Some(CONNECT_TIMEOUT));
    // Plain http is for the instance metadata service and for loopback test servers.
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

/// The API's transport. It sends to one origin only.
pub(crate) struct ApiTransport {
    origin: Uri,
    client: Pool<Body>,
}

impl ApiTransport {
    pub(crate) fn new(origin: Uri, roots: RootCertStore) -> Result<Self, ConfigError> {
        Ok(Self {
            origin,
            client: pool(roots)?,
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
        if billable {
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
        Ok(response.map(|body| Body::new(body.map_err(TransportError::io))))
    }
}

pub(crate) fn overloaded() -> StatusCode {
    StatusCode::from_u16(529).unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// The same stack for the AWS SDK.
#[derive(Clone, Debug)]
pub(crate) struct AwsTransport {
    client: Pool<SdkBody>,
    read_timeout: Option<Duration>,
}

impl AwsTransport {
    pub(crate) fn new(roots: RootCertStore) -> Result<Self, ConfigError> {
        Ok(Self {
            client: pool(roots)?,
            read_timeout: None,
        })
    }
}

impl aws::HttpConnector for AwsTransport {
    fn call(&self, request: HttpRequest) -> aws::HttpConnectorFuture {
        let (client, limit) = (self.client.clone(), self.read_timeout);
        aws::HttpConnectorFuture::new(async move {
            let request = request
                .try_into_http1x()
                .map_err(|error| ConnectorError::user(error.into()))?;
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
        })
    }
}

#[cfg(test)]
mod tests;
