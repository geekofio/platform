use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anthropic::transport::{AttemptOptions, Body, HttpClient, TransportErrorKind};
use aws_smithy_runtime_api::client::http::HttpConnector as _;
use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
use http::{Method, Request, Uri};
use http_body_util::BodyExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{RootCertStore, ServerConfig};

use super::{ApiTransport, AwsTransport, ExchangeWait, permitted, pool};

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
    let sts = format!("localhost:{port}");
    let trusted = AwsTransport::new(trusting(&server), sts.clone()).unwrap();
    let response = trusted.call(get(url.clone())).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let other = AwsTransport::new(trusting(&identity()), sts).unwrap();
    assert!(other.call(get(url)).await.unwrap_err().is_io());

    // Accepts and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", silent.local_addr().unwrap());
    let impatient = AwsTransport {
        read_timeout: Some(std::time::Duration::from_millis(100)),
        ..trusted
    };
    assert!(impatient.call(get(url)).await.unwrap_err().is_timeout());

    // Refused before anything is sent.
    let posted = HttpRequest::try_from(
        Request::post(format!("http://127.0.0.1:{port}/"))
            .body(aws_smithy_types::body::SdkBody::empty())
            .unwrap(),
    )
    .unwrap();
    assert!(impatient.call(posted).await.unwrap_err().is_user());
}

#[test]
fn aws_may_send_to_sts_and_the_metadata_services_and_nowhere_else() {
    let sts = "sts.eu-west-1.amazonaws.com";
    let may = |method: Method, url: &str| permitted(&method, &url.parse().unwrap(), sts);
    let (get, put, post) = (Method::GET, Method::PUT, Method::POST);
    for (method, url) in [
        (&post, "https://sts.eu-west-1.amazonaws.com/"),
        (&put, "http://169.254.169.254/latest/api/token"),
        (&get, "http://169.254.169.254:80/latest/meta-data/"),
        (&get, "http://[fd00:ec2::254]/latest/meta-data/"),
        (&get, "http://169.254.170.2/v2/credentials/x"),
        (&get, "http://169.254.170.23/v1/credentials"),
        (&get, "http://[fd00:ec2::23]/v1/credentials"),
        (&get, "http://127.0.0.1:8080/credentials"),
        (&get, "http://[::1]:8080/credentials"),
        (&get, "http://localhost:8080/credentials"),
    ] {
        assert!(may(method.clone(), url), "{method} {url}");
    }
    for (method, url) in [
        (&post, "http://sts.eu-west-1.amazonaws.com/"),
        (&post, "https://sts.amazonaws.com/"),
        (&post, "https://sts.us-east-1.amazonaws.com/"),
        (&post, "https://sts.eu-west-1.amazonaws.com:8443/"),
        (&post, "https://evil.test/"),
        (&get, "https://169.254.170.2/"),
        (&get, "http://evil.test/"),
        (&get, "http://10.0.0.1/"),
        (&post, "http://127.0.0.1:8080/"),
        (&put, "http://127.0.0.1:8080/"),
        (&post, "http://169.254.169.254/"),
        (&post, "http://169.254.170.2/"),
        (&put, "http://169.254.170.23/"),
        (&get, "http://169.254.169.254:8080/"),
        (&get, "http://169.254.170.2:8080/"),
        (&get, "http://localhost.evil.test/"),
        (&get, "ftp://169.254.169.254/"),
    ] {
        assert!(!may(method.clone(), url), "{method} {url}");
    }
}

/// Keeps each connection open, and counts them.
async fn count_connections() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buffer = [0; 1024];
                while stream.read(&mut buffer).await.is_ok_and(|n| n > 0) {
                    let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    stream.write_all(reply).await.unwrap();
                }
            });
        }
    });
    (url, accepted)
}

#[tokio::test]
async fn a_message_request_outside_an_attempt_is_not_sent() {
    let (url, accepted) = count_connections().await;
    let transport = to(url.parse().unwrap(), RootCertStore::empty());
    let sent = send(&transport, &format!("{url}v1/messages")).await;
    assert_eq!(sent, Err(TransportErrorKind::Connect));
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn no_connection_is_used_twice() {
    let (url, accepted) = count_connections().await;
    let transport = to(url.parse().unwrap(), RootCertStore::empty());
    for _ in 0..3 {
        let request = Request::get(&url).body(Body::empty()).unwrap();
        let response = transport
            .send(request, AttemptOptions::default())
            .await
            .unwrap();
        response.into_body().collect().await.unwrap();
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_connection_that_is_not_taken_up_is_given_up() {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(1).unwrap();
    let address = listener.local_addr().unwrap();
    // Fills the queue of connections nobody accepts, after which a new one gets no answer.
    let mut held = Vec::new();
    loop {
        let attempt = tokio::net::TcpStream::connect(address);
        match tokio::time::timeout(Duration::from_millis(500), attempt).await {
            Ok(stream) => held.push(stream.unwrap()),
            Err(_) => break,
        }
        assert!(held.len() < 100, "the queue did not fill");
    }
    let client = pool::<Body>(RootCertStore::empty(), Duration::from_millis(300)).unwrap();
    let request = Request::get(format!("http://{address}/"))
        .body(Body::empty())
        .unwrap();
    let started = std::time::Instant::now();
    let error = client.request(request).await.unwrap_err();
    assert!(error.is_connect(), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}
