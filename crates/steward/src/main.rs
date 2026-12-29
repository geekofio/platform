//! The steward's command-line tool.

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

use std::fs::File;
use std::io::{Write, stderr, stdout};
use std::os::fd::AsFd;
use std::panic::Location;
use std::process::ExitCode;

use geekofio_steward::{PANICKED, Setup};

/// Never the panic's message: a dependency's can quote what the database holds.
fn describe_panic(location: Option<&Location<'_>>, out: &mut impl Write) {
    let place = location.map_or_else(|| "an unknown place".to_owned(), ToString::to_string);
    let _ = writeln!(
        out,
        "geekofio-steward stopped on a fault of its own at {place}. A write already sent may \
         or may not have happened: check before running it again. A `stop` is safe to run again."
    );
}

/// Ends the program from the hook, whichever thread panicked.
fn exit_on_panic() {
    std::panic::set_hook(Box::new(|panic| {
        describe_panic(panic.location(), &mut stderr());
        std::process::exit(i32::from(PANICKED));
    }));
}

fn width_of(file: impl AsFd) -> Option<u16> {
    let size = rustix::termios::tcgetwinsize(file).ok()?;
    Some(size.ws_col).filter(|&columns| columns > 0)
}

/// The width of the terminal the output is read on. A pipe can end in a pager, so without a
/// terminal on standard output it is that of standard error or the controlling terminal.
fn columns() -> Option<u16> {
    width_of(stdout())
        .or_else(|| width_of(stderr()))
        .or_else(|| width_of(File::open("/dev/tty").ok()?))
}

fn main() -> ExitCode {
    start(program)
}

/// What is in place before anything else runs.
fn start(program: impl FnOnce() -> ExitCode) -> ExitCode {
    exit_on_panic();
    program()
}

#[tokio::main(flavor = "current_thread")]
async fn program() -> ExitCode {
    let url = std::env::var_os(geekofio_steward::URL_VARIABLE);
    let setup = Setup {
        columns: columns(),
        ..Setup::default()
    };
    let args = std::env::args_os().collect();
    let output = geekofio_steward::run_into(setup, args, url, &mut stdout()).await;
    let _ = stderr().write_all(output.err.as_bytes());
    ExitCode::from(output.code)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    // Run again as a program of its own, which the hook is free to end.
    #[test]
    fn a_panic_tells_where_and_not_what() {
        const CHILD: &str = "GEEKOFIO_STEWARD_PANIC_TEST";
        if std::env::var_os(CHILD).is_some() {
            let _ = start(|| panic!("stored text"));
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::a_panic_tells_where_and_not_what"])
            .arg("--nocapture")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(i32::from(PANICKED)));
        let printed = [output.stdout, output.stderr].concat();
        let printed = String::from_utf8(printed).unwrap();
        assert!(printed.contains("main.rs:"), "{printed}");
        assert!(
            printed.contains("may or may not have happened"),
            "{printed}"
        );
        assert!(!printed.contains("stored text"), "{printed}");
    }
}
