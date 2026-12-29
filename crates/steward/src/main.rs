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
use std::process::ExitCode;

use geekofio_steward::Setup;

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

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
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
