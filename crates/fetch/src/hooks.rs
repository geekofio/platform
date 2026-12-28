use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

use tokio_rustls::rustls::pki_types::CertificateDer;

use crate::AddressPolicy;

pub type Lookup = Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send>>;

/// The parts of the network a test stands in for. Every check stays in place.
pub struct TestHooks {
    pub policy: AddressPolicy,
    pub resolve: Arc<dyn Fn(String) -> Lookup + Send + Sync>,
    /// Given the address that passed the policy, returns the address to dial.
    pub reroute: Arc<dyn Fn(SocketAddr) -> SocketAddr + Send + Sync>,
    /// The only roots trusted.
    pub roots: Vec<CertificateDer<'static>>,
}
