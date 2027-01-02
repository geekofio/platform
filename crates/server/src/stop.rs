//! The stop, charter 3.6. Nothing in the request's body can get one refused.

//! A credential has at most one stop being written and one waiting, which later callers
//! share, so that none is refused and none piles up.

use std::sync::{Arc, Mutex, PoisonError};

use geekofio_store::stop;
use hyper::body::Incoming;
use serde_json::Value;
use tokio::sync::watch;

use crate::Server;
use crate::answer::kind_of;
use crate::auth::Person;
use crate::body;

/// The most the store keeps of a note.
const NOTE_CHARS: usize = 500;
/// The most connections the role holder's pool holds.
pub(crate) const HOLDER_CONNECTIONS: u32 = 3;
/// One try for each connection that may have died since the last stop, and one more.
const ATTEMPTS: u32 = HOLDER_CONNECTIONS + 1;

/// The stop that was written, by its id, or why none was.
pub(crate) type Written = Result<i64, String>;

/// Where a caller learns what became of the write it waits on.
pub(crate) type Turn = watch::Receiver<Option<Written>>;

#[derive(Default)]
pub(crate) struct Queue {
    slot: Mutex<Slot>,
}

#[derive(Default)]
struct Slot {
    writing: bool,
    waiting: Option<Waiting>,
}

struct Waiting {
    note: Option<String>,
    done: watch::Sender<Option<Written>>,
}

/// The body's `note`, cut to what is kept, or none for a body that cannot be used. A blank
/// one is none, so that it takes no other's place in a shared write.
fn note_of(body: &[u8]) -> Option<String> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let note = body.get("note")?.as_str()?;
    let note: String = note.chars().take(NOTE_CHARS).collect();
    (!note.trim().is_empty()).then_some(note)
}

/// Takes the note from the body and joins the credential's queue. It runs as a task of its
/// own, so that a caller that goes away cannot cancel it.
pub(crate) async fn receive(server: Arc<Server>, person: Person, body: Incoming) -> Turn {
    // The body is gone before there is anything to wait for.
    let note = body::read(body, server.limits.body_bytes, server.limits.stop_note)
        .await
        .as_deref()
        .and_then(note_of);
    join(&server, person, note)
}

fn join(server: &Arc<Server>, person: Person, note: Option<String>) -> Turn {
    let mut slot = locked(server.queue(person));
    let turn = match &mut slot.waiting {
        // Its write has not begun, so it stops the system after this request as well.
        Some(waiting) => {
            if waiting.note.is_none() {
                waiting.note = note;
            } else if note.is_some() {
                server.log("a stop shared another's write, so its note was not kept");
            }
            waiting.done.subscribe()
        }
        None => {
            let (done, turn) = watch::channel(None);
            slot.waiting = Some(Waiting { note, done });
            turn
        }
    };
    if !slot.writing {
        slot.writing = true;
        tokio::spawn(write_each(Arc::clone(server), person));
    }
    turn
}

impl Queue {
    pub(crate) fn callers_waiting(&self) -> usize {
        let slot = locked(self);
        let waiting = slot.waiting.as_ref();
        waiting.map_or(0, |waiting| waiting.done.receiver_count())
    }
}

fn locked(queue: &Queue) -> std::sync::MutexGuard<'_, Slot> {
    queue.slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes what waits, one at a time, until nothing does.
async fn write_each(server: Arc<Server>, person: Person) {
    loop {
        let next = {
            let mut slot = locked(server.queue(person));
            let next = slot.waiting.take();
            slot.writing = next.is_some();
            next
        };
        let Some(Waiting { note, done }) = next else {
            return;
        };
        // A task of its own, so that a write that panics does not leave `writing` set with
        // nothing to write what waits.
        let writer = Arc::clone(&server);
        let write = tokio::spawn(async move { write(&writer, note.as_deref()).await });
        let written = write.await;
        done.send_replace(Some(
            written.unwrap_or_else(|_| Err("the write of a stop failed".to_owned())),
        ));
    }
}

async fn write(server: &Server, note: Option<&str>) -> Written {
    let Some(holder) = &server.holder else {
        return Err("this server holds no role holder's login".to_owned());
    };
    let mut kept = note;
    let mut why = String::new();
    for _ in 0..ATTEMPTS {
        let attempt = stop::stop(holder, kept);
        match tokio::time::timeout(server.limits.stop_attempt, attempt).await {
            Ok(Ok(made)) => {
                if made.note_lost.is_some() || kept != note {
                    server.log("a stop was written without its note");
                }
                return Ok(made.id.0);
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
            // Whatever held it up may be the note's, so the stop is tried alone.
            Err(_) => {
                "no answer in time".clone_into(&mut why);
                kept = None;
            }
        }
        server.log(&format!("a try at a stop failed: {why}"));
    }
    Err(why)
}
