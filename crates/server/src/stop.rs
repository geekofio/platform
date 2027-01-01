//! The stop, charter 3.6. Nothing in the request's body can get one refused.

use std::sync::Arc;
use std::time::Duration;

use geekofio_store::stop;
use hyper::body::Incoming;
use serde_json::Value;
use sqlx::PgPool;

use crate::Server;
use crate::answer::{Refusal, kind_of};
use crate::auth::Person;
use crate::body;
use crate::lease;

/// The most the store keeps of a note.
const NOTE_CHARS: usize = 500;
/// The most connections the role holder's pool holds.
pub(crate) const HOLDER_CONNECTIONS: u32 = 3;
/// One try for each connection that may have died since the last stop, and one more.
const ATTEMPTS: u32 = HOLDER_CONNECTIONS + 1;
/// A connection that gives no answer must not keep a credential from stopping.
const ATTEMPT: Duration = Duration::from_secs(20);

/// The body's `note`, cut to what is kept, or none for a body that cannot be used.
fn note_of(body: &[u8]) -> Option<String> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let note = body.get("note")?.as_str()?;
    Some(note.chars().take(NOTE_CHARS).collect())
}

/// Writes the stop and answers with the lease as it then reads. It runs as a task of its own,
/// so that a caller that goes away cannot cancel it.
pub(crate) async fn run(
    server: Arc<Server>,
    person: Person,
    body: Incoming,
) -> Result<Value, Refusal> {
    let body = body::read(body, server.limits.body_bytes, server.limits.stop_note).await;
    let note = body.as_deref().and_then(note_of);
    // One at a time for each credential, so that one cannot fill the pool.
    let _turn = server.turn(person).lock().await;
    let holder = server.holder()?;
    write(&server, holder, note.as_deref()).await?;
    // The role holder's role cannot read the lease.
    lease::read(&server.gateway).await
}

async fn write(server: &Server, holder: &PgPool, note: Option<&str>) -> Result<(), Refusal> {
    let mut why = String::new();
    for _ in 0..ATTEMPTS {
        match tokio::time::timeout(ATTEMPT, stop::stop(holder, note)).await {
            Ok(Ok(made)) => {
                if made.note_lost.is_some() {
                    server.log("a stop was written without its note");
                }
                return Ok(());
            }
            // A second stop does no harm, so even one that may have been written is retried.
            Ok(Err(error)) => {
                why = match error {
                    stop::StopError::Busy => "the stop record was busy".to_owned(),
                    stop::StopError::Database(error) | stop::StopError::Unknown(error) => {
                        kind_of(&error)
                    }
                };
            }
            Err(_) => "no answer in time".clone_into(&mut why),
        }
        server.log(&format!("a try at a stop failed: {why}"));
    }
    Err(Refusal::unavailable(why))
}
