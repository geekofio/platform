//! The server's lines never hold up whoever writes one.

use std::io::{self, Write};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use geekofio_server::log::{WAITING_LINES, bounded};

/// A pipe nobody drains until it is told to.
struct Stuck {
    go: Receiver<()>,
    taken: Sender<String>,
    open: bool,
}

impl Write for Stuck {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.open {
            let _ = self.go.recv();
            self.open = true;
        }
        let _ = self.taken.send(String::from_utf8_lossy(bytes).into_owned());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_reader_that_stops_holds_up_nothing_and_loses_what_has_no_room() {
    let (go, waiting) = channel();
    let (taken, read) = channel();
    let log = bounded(
        Stuck {
            go: waiting,
            taken,
            open: false,
        },
        3,
    );
    let (done, finished) = channel();
    std::thread::spawn(move || {
        for line in 0..100 {
            log(&format!("line {line}"));
        }
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(5))
        .expect("a line was waited for");
    go.send(()).unwrap();

    let written: String =
        std::iter::from_fn(|| read.recv_timeout(Duration::from_secs(1)).ok()).collect();
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines[0], "geekofiod: line 0");
    // What was written, and what is said to be lost, make up every line.
    let (lost, kept): (Vec<&str>, Vec<&str>) = lines
        .iter()
        .partition(|line| line.ends_with("for want of room"));
    // One may be with the writer and three waiting.
    assert!((3..=4).contains(&kept.len()), "{lines:?}");
    let said = format!(
        "geekofiod: {} lines were dropped for want of room",
        100 - kept.len()
    );
    assert_eq!(lost, [said]);
    assert_eq!(WAITING_LINES, 1024);
}
