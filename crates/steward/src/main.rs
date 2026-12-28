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

use std::io::{Write, stderr, stdout};
use std::process::ExitCode;

use geekofio_steward::Setup;

/// The width of the terminal the output goes to, if it goes to one.
fn columns() -> Option<u16> {
    let size = rustix::termios::tcgetwinsize(stdout()).ok()?;
    Some(size.ws_col).filter(|&columns| columns > 0)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let url = std::env::var_os(geekofio_steward::URL_VARIABLE);
    let setup = Setup {
        columns: columns(),
        ..Setup::default()
    };
    let output = geekofio_steward::run_with(setup, std::env::args_os().collect(), url).await;
    // A closed pipe changes nothing about what was done, which the exit code still says.
    let _ = stdout().write_all(output.out.as_bytes());
    let _ = stderr().write_all(output.err.as_bytes());
    ExitCode::from(output.code)
}
