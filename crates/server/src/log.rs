//! The server's lines. A reader that stops taking them holds up nothing.

use std::io::Write;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;

/// Where the server's lines go.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The most lines that wait to be written.
pub const WAITING_LINES: usize = 1024;

/// Writes to `out` from a thread of its own, and drops a line where `room` lines wait.
pub fn bounded(mut out: impl Write + Send + 'static, room: usize) -> Log {
    let (send, lines) = sync_channel::<String>(room);
    std::thread::spawn(move || {
        for line in lines {
            let _ = writeln!(out, "geekofiod: {line}");
        }
    });
    Arc::new(move |line| {
        let _ = send.try_send(line.to_owned());
    })
}
