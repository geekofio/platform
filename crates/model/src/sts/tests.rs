use std::process::Command;
use std::sync::{Arc, Mutex};

use aws_credential_types::Credentials;
use aws_sdk_sts::config::{Region, SharedCredentialsProvider};
use aws_smithy_runtime_api::client::http as aws;
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;

use super::StsIdentity;
use crate::IdentitySource;

#[derive(Clone, Debug)]
struct Sts {
    status: u16,
    reply: &'static str,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl aws::HttpConnector for Sts {
    fn call(&self, request: HttpRequest) -> aws::HttpConnectorFuture {
        let body = String::from_utf8_lossy(request.body().bytes().unwrap()).into_owned();
        let mut seen = self.seen.lock().unwrap();
        seen.push((request.uri().to_owned(), body));
        let status = self.status.try_into().unwrap();
        aws::HttpConnectorFuture::ready(Ok(HttpResponse::new(status, SdkBody::from(self.reply))))
    }
}

impl aws::HttpClient for Sts {
    fn http_connector(
        &self,
        _: &aws::HttpConnectorSettings,
        _: &RuntimeComponents,
    ) -> aws::SharedHttpConnector {
        aws::SharedHttpConnector::new(self.clone())
    }
}

const ISSUED: &str = "<GetWebIdentityTokenResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\">\
<GetWebIdentityTokenResult><WebIdentityToken>eyJ.a.b</WebIdentityToken></GetWebIdentityTokenResult>\
</GetWebIdentityTokenResponse>";
const EMPTY: &str = "<GetWebIdentityTokenResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\">\
<GetWebIdentityTokenResult></GetWebIdentityTokenResult></GetWebIdentityTokenResponse>";
const DENIED: &str = "<ErrorResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><Error>\
<Type>Sender</Type><Code>AccessDenied</Code><Message>no</Message></Error></ErrorResponse>";

fn identity(status: u16, reply: &'static str) -> (StsIdentity, Sts) {
    let sts = Sts {
        status,
        reply,
        seen: Arc::default(),
    };
    let credentials = Credentials::new("AKIDEXAMPLE", "secret", None, None, "test");
    let identity = StsIdentity::with(
        Region::new("eu-west-1"),
        SharedCredentialsProvider::new(credentials),
        aws::SharedHttpClient::new(sts.clone()),
    );
    (identity, sts)
}

async fn token(identity: &StsIdentity) -> Result<String, String> {
    identity
        .identity_token()
        .await
        .map(crate::IdentityToken::into_secret)
        .map_err(|error| error.code().to_owned())
}

#[tokio::test]
async fn every_token_is_asked_of_the_regional_endpoint() {
    let (identity, sts) = identity(200, ISSUED);
    assert_eq!(token(&identity).await, Ok("eyJ.a.b".into()));
    assert_eq!(token(&identity).await, Ok("eyJ.a.b".into()));
    let seen = sts.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let (uri, body) = &seen[0];
    assert_eq!(uri, "https://sts.eu-west-1.amazonaws.com/");
    let mut fields: Vec<&str> = body.split('&').collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "Action=GetWebIdentityToken",
            "Audience.member.1=https%3A%2F%2Fapi.anthropic.com",
            "DurationSeconds=900",
            "SigningAlgorithm=RS256",
            "Version=2011-06-15",
        ]
    );
}

#[tokio::test]
async fn a_failure_is_a_short_code() {
    assert_eq!(
        token(&identity(403, DENIED).0).await,
        Err("AccessDenied".into())
    );
    assert_eq!(token(&identity(200, EMPTY).0).await, Err("Empty".into()));
}

const INNER: &str = "GEEKOFIO_MODEL_STS_TEST";

#[test]
fn no_variable_moves_the_endpoint() {
    if std::env::var_os(INNER).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(every_request_goes_to_the_region());
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sts::tests::no_variable_moves_the_endpoint",
            "--nocapture",
        ])
        .env(INNER, "1")
        .env("AWS_ENDPOINT_URL", "http://127.0.0.1:1")
        .env("AWS_ENDPOINT_URL_STS", "http://127.0.0.1:1")
        .env("AWS_REGION", "us-east-1")
        .env("AWS_STS_REGIONAL_ENDPOINTS", "legacy")
        .env("AWS_USE_FIPS_ENDPOINT", "true")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains("1 passed"),
        "{said}"
    );
}

async fn every_request_goes_to_the_region() {
    let (identity, sts) = identity(200, ISSUED);
    token(&identity).await.unwrap();
    let uri = sts.seen.lock().unwrap()[0].0.clone();
    assert_eq!(uri, "https://sts.eu-west-1.amazonaws.com/");
}

#[tokio::test]
async fn the_shipped_source_is_built_from_the_configuration() {
    let certificate = rcgen::generate_simple_self_signed(vec!["a.test".to_owned()]).unwrap();
    let name = format!("geekofio-model-sts-{}.pem", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, certificate.cert.pem()).unwrap();
    let mut config = crate::client::tests::config(path.clone());
    assert!(StsIdentity::new(&config).await.is_ok());
    config.sts_region = "evil.test".into();
    assert!(StsIdentity::new(&config).await.is_err());
    std::fs::remove_file(&path).unwrap();
}
