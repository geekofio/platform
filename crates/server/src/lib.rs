//! The gateway's HTTP interface, as far as it is built: the published numbers and the stop.
//! Every other operation checks the caller and answers that it is not built.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing
    )
)]

mod answer;
pub mod auth;
mod body;
mod handle;
mod lease;
pub mod limits;
pub mod listen;
pub mod reason;
pub mod route;
pub mod start;
mod stop;

use std::io::Write;
use std::sync::Arc;

use hyper::HeaderMap;
use sqlx::PgPool;
use tokio::sync::Mutex;

use answer::Refusal;
use auth::{People, Person};
use limits::Limits;
use route::Base;

pub use handle::APPROVAL_THRESHOLD_MICROS;

/// Why a process did not start. No message holds a URL, a token or a digest.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("{0}")]
    Refused(String),
}

/// Where the server's lines go.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// One base URL's server, made by [`start::agents`] or [`start::people`].
pub struct Server {
    base: Base,
    gateway: PgPool,
    holder: Option<PgPool>,
    people: Option<People>,
    lease_holders_turn: Mutex<()>,
    role_holders_turn: Mutex<()>,
    pub limits: Limits,
    pub log: Log,
}

impl Server {
    fn new(base: Base, gateway: PgPool, holder: Option<PgPool>, people: Option<People>) -> Self {
        Self {
            base,
            gateway,
            holder,
            people,
            lease_holders_turn: Mutex::new(()),
            role_holders_turn: Mutex::new(()),
            limits: Limits::of(base),
            // A closed stderr must not end a task, as `eprintln` would.
            log: Arc::new(|line| {
                let _ = writeln!(std::io::stderr(), "geekofiod: {line}");
            }),
        }
    }

    fn authenticate(&self, headers: &HeaderMap) -> Option<Person> {
        self.people.as_ref()?.authenticate(headers)
    }

    fn turn(&self, person: Person) -> &Mutex<()> {
        match person {
            Person::LeaseHolder => &self.lease_holders_turn,
            Person::RoleHolder => &self.role_holders_turn,
        }
    }

    fn holder(&self) -> Result<&PgPool, Refusal> {
        let missing = || Refusal::unavailable("this server holds no role holder's login");
        self.holder.as_ref().ok_or_else(missing)
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    fn log_refusal(&self, method: &str, operation: &str, refusal: &Refusal) {
        let reason = refusal.reason;
        let cause = refusal.cause.as_deref();
        let cause = cause.map_or_else(String::new, |cause| format!(": {cause}"));
        self.log(&format!(
            "{method} {operation} {} {}{cause}",
            reason.status(),
            reason.name()
        ));
    }
}
