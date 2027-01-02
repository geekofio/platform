//! A real store, real logins under their real roles and a real socket.

#![allow(dead_code, unused_imports)]

pub mod interface;
pub mod proxy;
pub mod tls;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use geekofio_gateway::cedar_policy::{Context, EntityUid};
use geekofio_server::auth::{Digest, People};
use geekofio_server::{Server, listen, start};
use geekofio_store::approval::{self, Proposal, RequestId};
use geekofio_store::{instance, lease};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);
pub const LEASE_HOLDER: &str = "test-lease-holder-token";
pub const ROLE_HOLDER: &str = "test-role-holder-token";

pub fn hex(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn people() -> People {
    let digest = |token| Digest::parse(&hex(token)).unwrap();
    People::new(digest(LEASE_HOLDER), digest(ROLE_HOLDER)).unwrap()
}

/// A login role of one test's. Roles outlive the test's database, so it is dropped however the
/// test ends.
pub struct Login {
    pub name: String,
    pub url: String,
}

/// The URL of the test's own database as `user`.
pub fn url_as(pool: &PgPool, user: &str, password: &str) -> String {
    let server = std::env::var("DATABASE_URL").unwrap();
    let (scheme, rest) = server.split_once("://").unwrap();
    let (_, address) = rest.rsplit_once('@').unwrap();
    let address = address.split_once('/').map_or(address, |(host, _)| host);
    let database = pool.connect_options().get_database().unwrap().to_owned();
    format!("{scheme}://{user}:{password}@{address}/{database}")
}

impl Login {
    pub async fn new(owner: &PgPool, member_of: &[&str]) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "server_test_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let password: String = sqlx::query_scalar("select gen_random_uuid()::text")
            .fetch_one(owner)
            .await
            .unwrap();
        let mut sql = format!(
            "drop role if exists {name};
             create role {name} login password '{password}'"
        );
        if !member_of.is_empty() {
            sql.push_str(&format!(" in role {}", member_of.join(", ")));
        }
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(owner)
            .await
            .unwrap();
        let url = url_as(owner, &name, &password);
        Self { name, url }
    }
}

impl Drop for Login {
    // A thread of its own, because the test's runtime is busy running this.
    fn drop(&mut self) {
        let sql = format!(
            "select pg_terminate_backend(pid, 5000) from pg_stat_activity where usename = '{0}';
             drop role {0}",
            self.name
        );
        let dropped = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let url = std::env::var("DATABASE_URL").unwrap();
                let mut server = PgConnection::connect(&url).await?;
                sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(&mut server)
                    .await?;
                Ok::<_, sqlx::Error>(())
            })
        })
        .join();
        if !matches!(dropped, Ok(Ok(()))) {
            eprintln!("the login role {} was not dropped", self.name);
        }
    }
}

/// A store, and a login for each role the server takes.
pub struct Store {
    pub owner: PgPool,
    pub gateway_login: Login,
    pub holder_login: Login,
    /// Sessions under the roles, for the test's own reads and writes.
    pub gateway: PgPool,
    pub steward: PgPool,
}

pub async fn session(pool: &PgPool, assume: &'static str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::raw_sql(assume).execute(connection).await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

impl Store {
    pub async fn new(owner: &PgPool, marked: bool) -> Self {
        geekofio_store::migrate(owner).await.unwrap();
        if marked {
            instance::mark(owner).await.unwrap();
        }
        Self {
            owner: owner.clone(),
            gateway_login: Login::new(owner, &["geekofio_gateway"]).await,
            holder_login: Login::new(owner, &["geekofio_role_holder"]).await,
            gateway: session(owner, "set role geekofio_gateway").await,
            steward: session(owner, "set role geekofio_steward").await,
        }
    }

    pub async fn agents(&self) -> Server {
        self.agents_server(None).await
    }

    pub async fn agents_server(&self, people: Option<People>) -> Server {
        let gateway = &self.gateway_login.url;
        start::agents(gateway, None, people).await.unwrap()
    }

    pub async fn people_server(&self, people: Option<People>) -> Server {
        let (holder, gateway) = (&self.holder_login.url, &self.gateway_login.url);
        start::people(holder, gateway, None, people).await.unwrap()
    }

    pub async fn check_in(&self) {
        lease::check_in(&self.steward, DAY).await.unwrap();
    }

    /// A request that waits for a person.
    pub async fn file_request(&self) -> RequestId {
        let uid = |text: &str| -> EntityUid { text.parse().unwrap() };
        let chain = [uid(r#"Geekofio::Agent::"root""#)];
        let action = uid(r#"Geekofio::Action::"publishExport""#);
        let resource = uid(r#"Geekofio::Export::"q3""#);
        let proposal = Proposal {
            chain: &chain,
            action: &action,
            resource: &resource,
            context: &Context::empty(),
        };
        approval::request(&self.gateway, &proposal, DAY)
            .await
            .unwrap()
    }

    /// The role each stop was made as, oldest first.
    pub async fn stops(&self) -> Vec<String> {
        sqlx::query_scalar("select by_role from geekofio.steward_stop order by id")
            .fetch_all(&self.owner)
            .await
            .unwrap()
    }

    pub async fn run(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(&self.owner).await.unwrap();
    }

    /// Holds `table` against every reader and writer until the transaction is dropped.
    pub async fn lock(&self, table: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let mut held = self.owner.begin().await.unwrap();
        let sql = format!("lock table {table} in access exclusive mode");
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut *held)
            .await
            .unwrap();
        held
    }

    /// How many sessions of `login` wait for a lock.
    pub async fn waiting(&self, login: &Login) -> i64 {
        sqlx::query_scalar(
            "select count(*) from pg_stat_activity
              where usename = $1 and wait_event_type = 'Lock'",
        )
        .bind(&login.name)
        .fetch_one(&self.owner)
        .await
        .unwrap()
    }
}

/// Waits up to ten seconds for `holds`.
pub async fn until<F: Future<Output = bool>>(what: &str, mut holds: impl FnMut() -> F) {
    let end = Instant::now() + Duration::from_secs(10);
    while !holds().await {
        assert!(Instant::now() < end, "never {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A server on a port of its own, with what it logged.
pub struct Running {
    pub address: SocketAddr,
    pub server: Arc<Server>,
    logged: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Running {
    pub fn logged(&self) -> Vec<String> {
        self.logged.lock().unwrap().clone()
    }
}

pub async fn serve(mut server: Server) -> Running {
    let logged = Arc::new(Mutex::new(Vec::new()));
    let lines = Arc::clone(&logged);
    server.log = Arc::new(move |line| lines.lock().unwrap().push(line.to_owned()));
    let mut running = listening(server).await;
    running.logged = logged;
    running
}

/// [`serve`] with the server's log left as it is.
pub async fn listening(server: Server) -> Running {
    let listener = listen::bind("127.0.0.1:0".parse().unwrap(), false)
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = Arc::new(server);
    let task = tokio::spawn(listen::serve(Arc::clone(&server), listener, None));
    Running {
        address,
        server,
        logged: Arc::default(),
        task,
    }
}

#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Answer {
    /// The status and, for a refusal, its reason.
    pub fn said(&self) -> (u16, &str) {
        (
            self.status,
            self.body["reason"].as_str().unwrap_or_default(),
        )
    }
}

/// A request's bytes, with `headers` as whole lines.
pub fn request(
    method: &str,
    path: &str,
    token: Option<&str>,
    headers: &[&str],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: test\r\n");
    if let Some(token) = token {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for header in headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// The answer on a stream the server closes after it, or none if it closed without one.
pub async fn answer(mut stream: impl AsyncRead + Unpin) -> Option<Answer> {
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut bytes));
    let _ = read.await.expect("the server did not close the connection");
    let text = String::from_utf8_lossy(&bytes);
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body).unwrap()
    };
    Some(Answer { status, body })
}

pub async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    bytes: &[u8],
) -> Option<Answer> {
    // A server that has seen enough may close before the last byte is written.
    let _ = stream.write_all(bytes).await;
    answer(stream).await
}

pub async fn open(address: SocketAddr, bytes: &[u8]) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(bytes).await.unwrap();
    stream
}

pub async fn send(
    address: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> Answer {
    let stream = TcpStream::connect(address).await.unwrap();
    let bytes = request(method, path, token, &[], body);
    exchange(stream, &bytes).await.expect("no answer")
}

/// Every byte the server sends before it closes.
pub async fn everything(mut stream: impl AsyncRead + Unpin) -> String {
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut bytes));
    let _ = read.await.expect("the server did not close the connection");
    String::from_utf8_lossy(&bytes).into_owned()
}
