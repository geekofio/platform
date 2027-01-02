//! How much one caller may take of the server.

use std::time::Duration;

/// The body of a stop. The other operations that are built take none.
pub const BODY_BYTES: usize = 64 * 1024;
/// The request line and the headers together.
pub const HEADER_BYTES: usize = 16 * 1024;
pub const HANDSHAKE_WAIT: Duration = Duration::from_secs(5);
pub const HEADER_WAIT: Duration = Duration::from_secs(5);
pub const BODY_WAIT: Duration = Duration::from_secs(10);
/// A stop is written without its note where the note takes longer than this.
pub const STOP_NOTE_WAIT: Duration = Duration::from_secs(2);
/// One try at writing a stop. A connection that gives no answer must not hold up the next.
pub const STOP_ATTEMPT_WAIT: Duration = Duration::from_secs(20);
/// Reading the lease back once a stop is written.
pub const READ_BACK_WAIT: Duration = Duration::from_secs(5);
pub const REQUEST_WAIT: Duration = Duration::from_secs(30);
/// Past a request's own limit, so that its answer can still be sent.
pub const SEND_WAIT: Duration = Duration::from_secs(5);
/// Open at once on one listener. Further ones wait to be accepted.
pub const CONNECTIONS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub body_bytes: usize,
    pub header_bytes: usize,
    pub handshake: Duration,
    pub header: Duration,
    pub body: Duration,
    pub stop_note: Duration,
    pub stop_attempt: Duration,
    pub read_back: Duration,
    pub request: Duration,
    pub send: Duration,
    pub connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            body_bytes: BODY_BYTES,
            header_bytes: HEADER_BYTES,
            handshake: HANDSHAKE_WAIT,
            header: HEADER_WAIT,
            body: BODY_WAIT,
            stop_note: STOP_NOTE_WAIT,
            stop_attempt: STOP_ATTEMPT_WAIT,
            read_back: READ_BACK_WAIT,
            request: REQUEST_WAIT,
            send: SEND_WAIT,
            connections: CONNECTIONS,
        }
    }
}
