use std::sync::Arc;

use anthropic::transport::{AttemptOptions, Body, HttpClient, TransportErrorKind};
use aws_smithy_runtime_api::client::http::HttpConnector as _;
use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
use http::{Request, Uri};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{RootCertStore, ServerConfig};

use super::{ApiTransport, AwsTransport, ExchangeWait};

fn identity() -> rcgen::CertifiedKey<rcgen::KeyPair> {
    rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap()
}

/// A TLS server that says `ok` once it is trusted, and reports its port.
async fn serve(identity: &rcgen::CertifiedKey<rcgen::KeyPair>) -> u16 {
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let tls = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], PrivateKeyDer::from(key))
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let Ok(mut stream) = acceptor.accept(stream).await else {
                continue;
            };
            let mut buffer = [0; 1024];
            let _ = stream.read(&mut buffer).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await;
            let _ = stream.shutdown().await;
        }
    });
    port
}

fn trusting(identity: &rcgen::CertifiedKey<rcgen::KeyPair>) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add(identity.cert.der().clone()).unwrap();
    roots
}

fn to(origin: Uri, roots: RootCertStore) -> ApiTransport {
    ApiTransport::new(origin, roots, 1_000, ExchangeWait::default()).unwrap()
}

async fn send(transport: &ApiTransport, url: &str) -> Result<u16, TransportErrorKind> {
    let request = Request::get(url).body(Body::empty()).unwrap();
    transport
        .send(request, AttemptOptions::default())
        .await
        .map(|response| response.status().as_u16())
        .map_err(|error| error.kind())
}

#[tokio::test]
async fn only_the_given_roots_are_trusted() {
    let server = identity();
    let port = serve(&server).await;
    let url = format!("https://localhost:{port}/");
    let origin: Uri = url.parse().unwrap();
    let trusted = to(origin.clone(), trusting(&server));
    assert_eq!(send(&trusted, &url).await, Ok(200));
    let other = to(origin, trusting(&identity()));
    assert_eq!(send(&other, &url).await, Err(TransportErrorKind::Connect));
}

#[tokio::test]
async fn nothing_is_sent_to_another_scheme_host_or_port() {
    let server = identity();
    let port = serve(&server).await;
    let url = format!("https://localhost:{port}/");
    // The server answers all of these, so only the origin check can stop them.
    for origin in [
        "https://api.anthropic.com".to_owned(),
        format!("http://localhost:{port}"),
        format!("https://127.0.0.1:{port}"),
        format!("https://localhost:{}", port - 1),
    ] {
        let transport = to(origin.parse().unwrap(), trusting(&server));
        assert_eq!(
            send(&transport, &url).await,
            Err(TransportErrorKind::Connect),
            "{origin}"
        );
    }
}

#[tokio::test]
async fn the_aws_connector_trusts_the_same_roots_and_gives_up_in_time() {
    let server = identity();
    let port = serve(&server).await;
    let get = |url: String| HttpRequest::get(url).unwrap();
    let url = format!("https://localhost:{port}/");
    let trusted = AwsTransport::new(trusting(&server)).unwrap();
    let response = trusted.call(get(url.clone())).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let other = AwsTransport::new(trusting(&identity())).unwrap();
    assert!(other.call(get(url)).await.unwrap_err().is_io());

    // Accepts and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", silent.local_addr().unwrap());
    let impatient = AwsTransport {
        read_timeout: Some(std::time::Duration::from_millis(100)),
        ..trusted
    };
    assert!(impatient.call(get(url)).await.unwrap_err().is_timeout());
}
