//! A way to the database that can go silent, as a lost network does: the sockets stay open and
//! nothing more is carried.

use std::net::SocketAddr;

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::Login;

pub struct Proxy {
    address: SocketAddr,
    silenced: watch::Sender<u32>,
    accepting: tokio::task::JoinHandle<()>,
}

impl Proxy {
    /// Before the server at `login`'s URL.
    pub async fn before(login: &Login) -> Self {
        let upstream = server_of(&login.url).to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (silenced, receiver) = watch::channel(0);
        let accepting = tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                let mut silenced = receiver.clone();
                silenced.mark_unchanged();
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    let mut far = TcpStream::connect(upstream).await.unwrap();
                    tokio::select! {
                        _ = copy_bidirectional(&mut near, &mut far) => {}
                        Ok(()) = silenced.changed() => std::future::pending().await,
                    }
                });
            }
        });
        Self {
            address,
            silenced,
            accepting,
        }
    }

    /// `login`'s URL by way of this proxy.
    pub fn url(&self, login: &Login) -> String {
        login
            .url
            .replace(server_of(&login.url), &self.address.to_string())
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

fn server_of(url: &str) -> &str {
    let (_, rest) = url.rsplit_once('@').unwrap();
    rest.split_once('/').unwrap().0
}
