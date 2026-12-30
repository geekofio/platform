//! Who `act` takes on: a few calls of one agent at a time, each holding its key on a connection
//! kept for that.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

/// The most calls of one agent that [`crate::Gateway::act`] runs at once.
pub const MAX_CALLS_PER_AGENT: u32 = 2;

/// The fewest connections that hold keys, so that one agent at its cap leaves most of them to
/// the others.
pub const MIN_KEY_CONNECTIONS: u32 = 4 * MAX_CALLS_PER_AGENT;

// How long a call waits for one of them.
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("at least {MIN_KEY_CONNECTIONS} connections are needed to hold keys, not {0}")]
pub struct TooFewKeyConnections(pub u32);

/// The connections that hold keys copy the gateway pool's connect options when first used. A
/// later change to that pool does not reach them.
pub(crate) struct Admission {
    connections: u32,
    pool: OnceLock<PgPool>,
    running: Mutex<HashMap<String, u32>>,
}

impl Admission {
    pub(crate) fn new(connections: u32) -> Result<Self, TooFewKeyConnections> {
        if connections < MIN_KEY_CONNECTIONS {
            return Err(TooFewKeyConnections(connections));
        }
        Ok(Self {
            connections,
            pool: OnceLock::new(),
            running: Mutex::default(),
        })
    }

    /// Made on first use, which is inside the runtime a pool needs.
    pub(crate) fn pool(&self, like: &PgPool) -> &PgPool {
        self.pool.get_or_init(|| {
            PgPoolOptions::new()
                .max_connections(self.connections)
                .acquire_timeout(PATIENCE)
                .connect_lazy_with(like.connect_options().as_ref().clone())
        })
    }

    /// A place among `agent`'s running calls, given back when dropped, or none at the cap.
    pub(crate) fn place(&self, agent: &str) -> Option<Place<'_>> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let count = running.entry(agent.to_owned()).or_insert(0);
        if *count >= MAX_CALLS_PER_AGENT {
            return None;
        }
        *count += 1;
        Some(Place(self, agent.to_owned()))
    }
}

pub(crate) struct Place<'a>(&'a Admission, String);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut running = self
            .0
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = running.get_mut(&self.1) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                running.remove(&self.1);
            }
        }
    }
}
