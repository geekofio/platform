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
pub mod log;
pub mod reason;
pub mod route;
pub mod start;
mod stop;

use hyper::HeaderMap;
use sqlx::PgPool;

use answer::Refusal;
use auth::{People, Person};
use limits::Limits;
use log::Log;
use route::Base;

pub use handle::APPROVAL_THRESHOLD_MICROS;

/// Why a process did not start. No message holds a URL, a token or a digest.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("{0}")]
    Refused(String),
}

/// One base URL's server, made by [`start::agents`] or [`start::people`].
pub struct Server {
    base: Base,
    gateway: PgPool,
    holder: Option<PgPool>,
    people: Option<People>,
    lease_holders_stops: stop::Queue,
    role_holders_stops: stop::Queue,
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
            lease_holders_stops: stop::Queue::default(),
            role_holders_stops: stop::Queue::default(),
            limits: Limits::default(),
            log: log::bounded(std::io::stderr(), log::WAITING_LINES),
        }
    }

    /// How many callers wait on a stop of `person`'s that is not being written yet. Tests
    /// order their callers by it.
    #[doc(hidden)]
    pub fn callers_waiting(&self, person: Person) -> usize {
        self.queue(person).callers_waiting()
    }

    fn authenticate(&self, headers: &HeaderMap) -> Option<Person> {
        self.people.as_ref()?.authenticate(headers)
    }

    fn queue(&self, person: Person) -> &stop::Queue {
        match person {
            Person::LeaseHolder => &self.lease_holders_stops,
            Person::RoleHolder => &self.role_holders_stops,
        }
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
