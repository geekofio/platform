//! The sockets: TLS, or plain HTTP/1.1 on this machine.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

use crate::{Server, StartError, handle};

/// Past a request's own limit, so that its answer can still be sent.
const SEND_WAIT: Duration = Duration::from_secs(5);

/// The certificate chain and key in two PEM files.
pub fn tls(certificate: &Path, key: &Path) -> Result<Arc<ServerConfig>, StartError> {
    let unread = |what: &str| StartError::Refused(format!("cannot read the TLS {what}"));
    let chain = CertificateDer::pem_file_iter(certificate)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|_| unread("certificate"))?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(|_| unread("key"))?;
    // Named, since two providers are built into this program's dependencies.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_no_client_auth().with_single_cert(chain, key))
        .map_err(|_| unread("certificate and key, which must belong together"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Binds `address`, which without TLS must be a loopback address.
pub async fn bind(address: SocketAddr, tls: bool) -> Result<TcpListener, StartError> {
    if !tls && !address.ip().is_loopback() {
        return Err(StartError::Refused(
            "plain HTTP is served only on a loopback address: give --tls-cert and --tls-key"
                .to_owned(),
        ));
    }
    TcpListener::bind(address)
        .await
        .map_err(|error| StartError::Refused(format!("cannot listen: {}", error.kind())))
}

/// Serves until the task is dropped.
pub async fn serve(server: Arc<Server>, listener: TcpListener, tls: Option<Arc<ServerConfig>>) {
    let open = Arc::new(Semaphore::new(server.limits.connections));
    let tls = tls.map(TlsAcceptor::from);
    loop {
        let Ok(permit) = Arc::clone(&open).acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                refused_accept(&server, &error).await;
                continue;
            }
        };
        let server = Arc::clone(&server);
        let tls = tls.clone();
        tokio::spawn(async move {
            connection(server, stream, tls).await;
            drop(permit);
        });
    }
}

async fn refused_accept(server: &Server, error: &io::Error) {
    server.log(&format!("a connection was not accepted: {}", error.kind()));
    tokio::time::sleep(Duration::from_millis(100)).await;
}

async fn connection(server: Arc<Server>, stream: TcpStream, tls: Option<TlsAcceptor>) {
    match tls {
        None => http(server, stream).await,
        Some(tls) => {
            let within = server.limits.handshake;
            if let Ok(Ok(stream)) = tokio::time::timeout(within, tls.accept(stream)).await {
                http(server, stream).await;
            }
        }
    }
}

/// One request, and the connection closes, so that none is held past its request.
async fn http(server: Arc<Server>, stream: impl AsyncRead + AsyncWrite + Unpin) {
    let limits = server.limits;
    let service = service_fn(move |request| {
        let answer = handle::respond(Arc::clone(&server), request);
        async move { Ok::<_, std::convert::Infallible>(answer.await) }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .keep_alive(false)
        .header_read_timeout(limits.header)
        .max_buf_size(limits.header_bytes)
        .serve_connection(TokioIo::new(stream), service);
    // The header wait comes ahead of the request's own limit.
    let whole = limits.header + limits.request + SEND_WAIT;
    // A caller that goes away or breaks the protocol is not this server's fault.
    let _ = tokio::time::timeout(whole, connection).await;
}
