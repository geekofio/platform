//! How much one caller may take of the server.

use std::time::Duration;

use crate::route::Base;

pub const PEOPLE_BODY_BYTES: usize = 64 * 1024;
pub const AGENTS_BODY_BYTES: usize = 2 * 1024 * 1024;
/// The request line and the headers together.
pub const HEADER_BYTES: usize = 16 * 1024;
pub const HANDSHAKE_WAIT: Duration = Duration::from_secs(5);
pub const HEADER_WAIT: Duration = Duration::from_secs(5);
pub const BODY_WAIT: Duration = Duration::from_secs(10);
/// A stop is written without its note where the note takes longer than this.
pub const STOP_NOTE_WAIT: Duration = Duration::from_secs(2);
pub const REQUEST_WAIT: Duration = Duration::from_secs(30);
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
    pub request: Duration,
    pub connections: usize,
}

impl Limits {
    pub fn of(base: Base) -> Self {
        Self {
            body_bytes: match base {
                Base::Agents => AGENTS_BODY_BYTES,
                Base::People => PEOPLE_BODY_BYTES,
            },
            header_bytes: HEADER_BYTES,
            handshake: HANDSHAKE_WAIT,
            header: HEADER_WAIT,
            body: BODY_WAIT,
            stop_note: STOP_NOTE_WAIT,
            request: REQUEST_WAIT,
            connections: CONNECTIONS,
        }
    }
}
