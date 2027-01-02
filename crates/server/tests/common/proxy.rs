//! A way to the database that can go silent, as a lost network does: the sockets stay open and
//! nothing more is carried.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::io::{self, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::Login;

pub struct Proxy {
    address: SocketAddr,
    silenced: watch::Sender<u32>,
    at_begin: Arc<AtomicUsize>,
    cut: Arc<AtomicBool>,
    accepting: tokio::task::JoinHandle<()>,
}

impl Proxy {
    /// Before the server at `login`'s URL.
    pub async fn before(login: &Login) -> Self {
        let upstream = server_of(&login.url).to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (silenced, receiver) = watch::channel(0);
        let at_begin = Arc::new(AtomicUsize::new(0));
        let left = Arc::clone(&at_begin);
        let cut = Arc::new(AtomicBool::new(false));
        let gone = Arc::clone(&cut);
        let accepting = tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                let mut silenced = receiver.clone();
                silenced.mark_unchanged();
                let upstream = upstream.clone();
                let left = Arc::clone(&left);
                let gone = gone.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    // Held open and never answered, for as long as the test runs.
                    if gone {
                        std::future::pending::<()>().await;
                    }
                    let mut far = TcpStream::connect(upstream).await.unwrap();
                    let (mut from_client, mut to_client) = near.split();
                    let (mut from_server, mut to_server) = far.split();
                    let sent = async {
                        let mut bytes = [0; 8192];
                        while let Ok(length @ 1..) = from_client.read(&mut bytes).await {
                            let sent = &bytes[..length];
                            if begins(sent) && spend(&left) {
                                std::future::pending::<()>().await;
                            }
                            if to_server.write_all(sent).await.is_err() {
                                break;
                            }
                        }
                    };
                    tokio::select! {
                        () = sent => {}
                        _ = io::copy(&mut from_server, &mut to_client) => {}
                        Ok(()) = silenced.changed() => std::future::pending().await,
                    }
                });
            }
        });
        Self {
            address,
            silenced,
            at_begin,
            cut,
            accepting,
        }
    }

    /// `login`'s URL by way of this proxy.
    pub fn url(&self, login: &Login) -> String {
        login
            .url
            .replace(server_of(&login.url), &self.address.to_string())
    }

    /// Silences each of the next `connections` to begin a write's transaction, as it does.
    pub fn silence_at_begin(&self, connections: usize) {
        self.at_begin.store(connections, Ordering::SeqCst);
    }

    /// Silences every connection there is and every one made from now on. A pool opens a new
    /// one whenever its own are busy, so only this leaves it none that answers.
    pub fn cut(&self) {
        self.cut.store(true, Ordering::SeqCst);
        self.silence();
    }

    /// Silences every connection there is. Those made afterwards are carried.
    pub fn silence(&self) {
        self.silenced.send_modify(|times| *times += 1);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

fn begins(sent: &[u8]) -> bool {
    let begin = b"begin isolation level read committed";
    sent.windows(begin.len()).any(|window| window == begin)
}

/// Takes one of what is left, if any is.
fn spend(left: &AtomicUsize) -> bool {
    left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
        left.checked_sub(1)
    })
    .is_ok()
}

fn server_of(url: &str) -> &str {
    let (_, rest) = url.rsplit_once('@').unwrap();
    rest.split_once('/').unwrap().0
}
