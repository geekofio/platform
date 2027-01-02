//! The server's lines. A reader that stops taking them holds up nothing.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;

/// Where the server's lines go.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The most lines that wait to be written.
pub const WAITING_LINES: usize = 1024;

/// Writes to `out` from a thread of its own, and drops a line where `room` lines wait. How
/// many were dropped is written once there is room to.
pub fn bounded(mut out: impl Write + Send + 'static, room: usize) -> Log {
    let (send, lines) = sync_channel::<String>(room);
    let dropped = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&dropped);
    std::thread::spawn(move || {
        for line in lines {
            let _ = writeln!(out, "geekofiod: {line}");
            let lost = counted.swap(0, Ordering::Relaxed);
            if lost > 0 {
                let _ = writeln!(out, "geekofiod: {lost} lines were dropped for want of room");
            }
        }
    });
    Arc::new(move |line| {
        if send.try_send(line.to_owned()).is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    })
}
