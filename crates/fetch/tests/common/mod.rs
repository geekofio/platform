//! A real HTTPS server on loopback, its certificate authority, and a fetcher wired to it.

#![allow(dead_code)]

pub mod ranges;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use geekofio_fetch::{AddressPolicy, Config, FetchError, Fetcher, Page, TestHooks};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, date_time_ymd};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

pub const HOSTS: [&str; 5] = ["a.test", "b.test", "c.test", "d.test", "xn--bcher-kva.test"];

#[derive(Clone, Debug)]
pub struct Seen {
    pub host: String,
    pub path: String,
    /// Names in lower case, in the order sent.
    pub headers: Vec<(String, String)>,
    pub at: Instant,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.as_str())
    }
}

pub enum Reply {
    Bytes(Vec<u8>),
    After(Duration, Vec<u8>),
    /// Sends the bytes and then nothing, keeping the connection open.
    Stall(Vec<u8>),
    /// Sends the head and then chunks for as long as they are read.
    Endless(Vec<u8>),
}

pub fn response(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} X\r\n");
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    let mut out = out.into_bytes();
    out.extend_from_slice(body);
    out
}

/// A response with a Content-Length and `text/plain`.
pub fn text(status: u16, extra: &[(&str, &str)], body: &[u8]) -> Reply {
    let length = body.len().to_string();
    let mut headers = vec![("content-type", "text/plain"), ("content-length", &length)];
    headers.extend_from_slice(extra);
    Reply::Bytes(response(status, &headers, body))
}

pub fn ok(body: &str) -> Reply {
    text(200, &[], body.as_bytes())
}

#[derive(Default)]
struct Load {
    now: HashMap<String, usize>,
    peak: HashMap<String, usize>,
    total: usize,
    total_peak: usize,
}

pub struct Server {
    pub port: u16,
    /// The certificate authority, in PEM.
    pub root: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    load: Arc<Mutex<Load>>,
}

/// What the server's certificate is, and what `root` holds to trust it.
#[derive(Clone, Copy)]
pub enum Chain {
    Issued,
    Expired,
    ExpiredAuthority,
    /// `root` is the server's own certificate, which is not a CA.
    SelfSigned,
    /// `root` signs the server's certificate without being a CA.
    LeafAsAuthority,
}

type Handler = dyn Fn(&Seen) -> Reply + Send + Sync;

impl Server {
    /// A server that has no robots.txt and answers everything else with `handler`.
    pub async fn start(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
        Self::raw(move |seen| {
            if seen.path == "/robots.txt" {
                text(404, &[], b"")
            } else {
                handler(seen)
            }
        })
        .await
    }

    /// A server whose `handler` answers robots.txt too.
    pub async fn raw(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
        Self::with_names(&HOSTS, handler).await
    }

    pub async fn with_names(
        names: &[&str],
        handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let address = (Ipv4Addr::LOCALHOST, 0).into();
        Self::listening(address, names, handler).await.unwrap()
    }

    pub async fn listening(
        address: SocketAddr,
        names: &[&str],
        handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::presenting(Chain::Issued, address, names, handler).await
    }

    pub async fn presenting(
        chain: Chain,
        address: SocketAddr,
        names: &[&str],
        handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let past = date_time_ymd(2020, 1, 1);
        let mut authority = CertificateParams::new(Vec::new()).unwrap();
        authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        if let Chain::LeafAsAuthority = chain {
            authority.is_ca = IsCa::NoCa;
        }
        if let Chain::ExpiredAuthority = chain {
            authority.not_after = past;
        }
        let authority_key = KeyPair::generate().unwrap();
        let mut root = authority.self_signed(&authority_key).unwrap().pem();
        let issuer = Issuer::new(authority, authority_key);
        let key = KeyPair::generate().unwrap();
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        let mut leaf = CertificateParams::new(names).unwrap();
        if let Chain::Expired = chain {
            leaf.not_after = past;
        }
        let leaf = if let Chain::SelfSigned = chain {
            let leaf = leaf.self_signed(&key).unwrap();
            root = leaf.pem();
            leaf
        } else {
            leaf.signed_by(&key, &issuer).unwrap()
        };
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let tls = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone()], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(tls));

        let listener = TcpListener::bind(address).await?;
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let load = Arc::new(Mutex::new(Load::default()));
        let (log, counts, handler): (_, _, Arc<Handler>) =
            (seen.clone(), load.clone(), Arc::new(handler));
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let (acceptor, log, counts, handler) = (
                    acceptor.clone(),
                    log.clone(),
                    counts.clone(),
                    handler.clone(),
                );
                tokio::spawn(serve(socket, acceptor, log, counts, handler));
            }
        });
        Ok(Self {
            port,
            root,
            seen,
            load,
        })
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Requests other than robots.txt, as `host/path`.
    pub fn pages(&self) -> Vec<String> {
        let seen = self.seen().into_iter();
        seen.filter(|seen| seen.path != "/robots.txt")
            .map(|seen| format!("{}{}", seen.host, seen.path))
            .collect()
    }

    pub fn peak(&self, host: &str) -> usize {
        self.load
            .lock()
            .unwrap()
            .peak
            .get(host)
            .copied()
            .unwrap_or(0)
    }

    pub fn total_peak(&self) -> usize {
        self.load.lock().unwrap().total_peak
    }
}

async fn serve(
    socket: TcpStream,
    acceptor: TlsAcceptor,
    log: Arc<Mutex<Vec<Seen>>>,
    load: Arc<Mutex<Load>>,
    handler: Arc<Handler>,
) {
    let Ok(mut stream) = acceptor.accept(socket).await else {
        return;
    };
    let mut head = Vec::new();
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut buffer = [0; 1024];
        match stream.read(&mut buffer).await {
            Ok(n) if n > 0 => head.extend_from_slice(&buffer[..n]),
            _ => return,
        }
    }
    let head = String::from_utf8(head).unwrap();
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap();
    assert!(request.starts_with("GET "), "{request}");
    let path = request.split(' ').nth(1).unwrap().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_owned()))
        .collect();
    let host = headers.iter().find(|(n, _)| n == "host").unwrap().1.clone();
    let seen = Seen {
        host: host.clone(),
        path,
        headers,
        at: Instant::now(),
    };
    log.lock().unwrap().push(seen.clone());
    {
        let mut load = load.lock().unwrap();
        load.total += 1;
        load.total_peak = load.total_peak.max(load.total);
        let now = load.now.entry(host.clone()).or_default();
        *now += 1;
        let now = *now;
        let peak = load.peak.entry(host.clone()).or_default();
        *peak = (*peak).max(now);
    }
    let reply = handler(&seen);
    if let Reply::After(delay, _) = &reply {
        tokio::time::sleep(*delay).await;
    }
    {
        // Counted down before the answer leaves, so that the client's next request cannot overlap.
        let mut load = load.lock().unwrap();
        load.total -= 1;
        *load.now.get_mut(&host).unwrap() -= 1;
    }
    match reply {
        Reply::Bytes(bytes) | Reply::After(_, bytes) => {
            let _ = stream.write_all(&bytes).await;
            let _ = stream.shutdown().await;
        }
        Reply::Stall(bytes) => {
            let _ = stream.write_all(&bytes).await;
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        Reply::Endless(head) => {
            let _ = stream.write_all(&head).await;
            let chunk = format!("400\r\n{}\r\n", "x".repeat(1024));
            while stream.write_all(chunk.as_bytes()).await.is_ok() {}
        }
    }
}

/// Nothing is rerouted: what the policy passed is what is dialled, on the server's port.
pub fn unrouted(
    server: &Server,
    roots: Vec<String>,
    answers: impl Fn(&str, usize) -> Vec<IpAddr> + Send + Sync + 'static,
) -> Client {
    let mut client = hooks(AddressPolicy::public_and_loopback_for_tests(), answers);
    client.0.port = server.port;
    build(config(), roots, client)
}

type Answers = dyn Fn(&str, usize) -> Vec<IpAddr> + Send + Sync;

/// What the resolver was asked and what was dialled.
#[derive(Default)]
pub struct Network {
    pub lookups: Mutex<Vec<String>>,
    pub dials: Mutex<Vec<SocketAddr>>,
}

pub struct Client {
    pub fetcher: Fetcher,
    pub network: Arc<Network>,
}

impl Client {
    pub async fn get(&self, url: &str) -> Result<Page, FetchError> {
        self.fetcher.get(url).await
    }
}

/// A file that is removed when this is dropped.
pub struct Bundle(PathBuf);

impl Bundle {
    pub fn new(contents: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::SeqCst);
        let name = format!("geekofio-fetch-{}-{number}.pem", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, contents).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Bundle {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn config() -> Config {
    // The helpers that build a fetcher name the bundle.
    let mut config = Config::new(HOSTS, "");
    config.min_host_interval = Duration::ZERO;
    config.total_timeout = Duration::from_secs(20);
    config
}

/// Every name resolves to loopback and port 443 is the server's.
pub fn client(server: &Server, config: Config) -> Client {
    resolving(
        server,
        config,
        AddressPolicy::public_and_loopback_for_tests(),
        |_, _| vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
    )
}

/// `answers` gets the name and how many lookups came before. Every dial reaches the server.
pub fn resolving(
    server: &Server,
    config: Config,
    policy: AddressPolicy,
    answers: impl Fn(&str, usize) -> Vec<IpAddr> + Send + Sync + 'static,
) -> Client {
    let port = server.port;
    hooked(
        config,
        policy,
        vec![server.root.clone()],
        answers,
        move |_| SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
    )
}

pub fn hooked(
    config: Config,
    policy: AddressPolicy,
    roots: Vec<String>,
    answers: impl Fn(&str, usize) -> Vec<IpAddr> + Send + Sync + 'static,
    reroute: impl Fn(SocketAddr) -> SocketAddr + Send + Sync + 'static,
) -> Client {
    let (mut hooks, network) = hooks(policy, answers);
    let dials = network.clone();
    hooks.reroute = Some(Arc::new(move |checked| {
        dials.dials.lock().unwrap().push(checked);
        reroute(checked)
    }));
    build(config, roots, (hooks, network))
}

fn build(
    mut config: Config,
    roots: Vec<String>,
    (hooks, network): (TestHooks, Arc<Network>),
) -> Client {
    // Read at construction, so the file need not outlive this.
    let bundle = Bundle::new(&roots.concat());
    config.root_certificates = bundle.path().to_owned();
    Client {
        fetcher: Fetcher::with_test_hooks(config, hooks).unwrap(),
        network,
    }
}

fn hooks(
    policy: AddressPolicy,
    answers: impl Fn(&str, usize) -> Vec<IpAddr> + Send + Sync + 'static,
) -> (TestHooks, Arc<Network>) {
    let network = Arc::new(Network::default());
    let lookups = network.clone();
    let answers: Arc<Answers> = Arc::new(answers);
    let hooks = TestHooks {
        policy,
        resolve: Arc::new(move |name: String| {
            let mut asked = lookups.lookups.lock().unwrap();
            let found = answers(&name, asked.len());
            asked.push(name);
            Box::pin(async move { Ok(found) })
        }),
        port: 443,
        reroute: None,
    };
    (hooks, network)
}
