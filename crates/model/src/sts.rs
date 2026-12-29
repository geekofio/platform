//! Identity tokens from AWS STS.

use std::time::Duration;

use aws_config::default_provider::credentials::DefaultCredentialsChain;
use aws_config::provider_config::ProviderConfig;
use aws_sdk_sts::config::{BehaviorVersion, Region, SharedCredentialsProvider};
use aws_sdk_sts::error::ProvideErrorMetadata;
use aws_smithy_async::rt::sleep::TokioSleep;
use aws_smithy_runtime_api::client::http::SharedHttpClient;
use aws_smithy_types::timeout::TimeoutConfig;

use crate::transport::AwsTransport;
use crate::{Config, ConfigError, IdentityError, IdentitySource, IdentityToken};

pub(crate) const AUDIENCE: &str = "https://api.anthropic.com";
const LIFETIME_SECONDS: i32 = 900;
const TIMEOUT: Duration = Duration::from_secs(10);

/// Signs a new identity token for each exchange, on the configured region's STS endpoint.
pub struct StsIdentity {
    client: aws_sdk_sts::Client,
}

impl StsIdentity {
    /// The host role's AWS credentials come from the default provider chain, the one ambient
    /// input. The region and the endpoint do not.
    ///
    /// Supported sources are keys in the environment or a profile, a web identity token or an
    /// assumed role on the configured region's STS, and the container and instance metadata
    /// services. A source that needs any other endpoint fails.
    pub async fn new(config: &Config) -> Result<Self, ConfigError> {
        config.check()?;
        let roots = geekofio_fetch::roots(&config.root_certificates)?;
        let sts = format!("sts.{}.amazonaws.com", config.sts_region);
        let http = SharedHttpClient::new(AwsTransport::new(roots, sts)?);
        let provider = ProviderConfig::without_region()
            .with_http_client(http.clone())
            .with_sleep_impl(TokioSleep::new());
        let region = Region::new(config.sts_region.clone());
        let chain = DefaultCredentialsChain::builder()
            .region(region.clone())
            .configure(provider)
            .build()
            .await;
        let credentials = SharedCredentialsProvider::new(chain);
        Ok(Self::with(region, credentials, http))
    }

    // Built from nothing, so that no AWS_* variable or profile can move the endpoint.
    fn with(
        region: Region,
        credentials: SharedCredentialsProvider,
        http: SharedHttpClient,
    ) -> Self {
        let timeouts = TimeoutConfig::builder().operation_timeout(TIMEOUT).build();
        let config = aws_sdk_sts::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(region)
            .credentials_provider(credentials)
            .http_client(http)
            .sleep_impl(TokioSleep::new())
            .timeout_config(timeouts)
            .build();
        Self {
            client: aws_sdk_sts::Client::from_conf(config),
        }
    }
}

impl IdentitySource for StsIdentity {
    async fn identity_token(&self) -> Result<IdentityToken, IdentityError> {
        let output = self
            .client
            .get_web_identity_token()
            .audience(AUDIENCE)
            .signing_algorithm("RS256")
            .duration_seconds(LIFETIME_SECONDS)
            .send()
            .await
            .map_err(|error| IdentityError::new(error.code().unwrap_or("Unreachable")))?;
        output
            .web_identity_token()
            .filter(|token| !token.is_empty())
            .map(IdentityToken::new)
            .ok_or_else(|| IdentityError::new("Empty"))
    }
}

#[cfg(test)]
mod tests;
