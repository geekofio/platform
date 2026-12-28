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

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let url = std::env::var_os(geekofio_steward::URL_VARIABLE);
    let output = geekofio_steward::run(std::env::args_os().collect(), url).await;
    // A closed pipe changes nothing about what was done, which the exit code still says.
    let _ = stdout().write_all(output.out.as_bytes());
    let _ = stderr().write_all(output.err.as_bytes());
    ExitCode::from(output.code)
}
