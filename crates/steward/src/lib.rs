//! What the steward does to a running instance, as the database role `geekofio_steward`.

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

mod agents;
mod cli;
mod connect;
mod failure;
mod lease;
mod log;
mod parse;
mod requests;
mod status;
mod text;

use std::ffi::OsString;

use clap::Parser;
use clap::error::ErrorKind;
use sqlx::PgPool;

use cli::{AgentsCommand, AuditCommand, Cli, Command};
use failure::Failure;

pub use connect::URL_VARIABLE;

pub const DONE: u8 = 0;
pub const REFUSED: u8 = 1;
pub const USAGE: u8 = 2;
/// The database could not be reached, or what it holds or who it takes us for cannot be trusted.
pub const UNTRUSTED: u8 = 3;

/// What one run of the tool prints and returns.
#[derive(Debug)]
pub struct Output {
    pub code: u8,
    pub out: String,
    pub err: String,
}

/// Runs one command. `args` starts with the program's name, `url` is the value of
/// [`URL_VARIABLE`].
pub async fn run(args: Vec<OsString>, url: Option<OsString>) -> Output {
    run_as(connect::ASSUME, args, url).await
}

/// [`run`] with another statement in place of `set role`, for tests of the role check that
/// follows it.
#[doc(hidden)]
pub async fn run_as(assume: &'static str, args: Vec<OsString>, url: Option<OsString>) -> Output {
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => return usage(&args, &error),
    };
    let mut out = String::new();
    let done = async {
        let url = connect::url(cli.url_file.as_deref(), url)?;
        let pool = connect::open(&url, assume).await?;
        let done = dispatch(&pool, cli.command, &mut out).await;
        pool.close().await;
        done
    }
    .await;
    let (code, err) = match done {
        Ok(()) => (DONE, String::new()),
        Err(failure) => failure.report(),
    };
    Output { code, out, err }
}

fn usage(args: &[OsString], error: &clap::Error) -> Output {
    let asked = matches!(error.kind(), ErrorKind::DisplayHelp);
    // clap quotes the arguments it refuses, and one of them may be a connection string.
    let secret = args.iter().any(|arg| {
        let arg = arg.to_string_lossy();
        arg.contains("://") || arg.contains("password=")
    });
    let message = if secret {
        format!(
            "error: an argument looks like a database URL, so none is repeated here. Set \
             {URL_VARIABLE} or use --url-file.\n"
        )
    } else {
        error.render().to_string()
    };
    let (code, out, err) = if asked {
        (DONE, message, String::new())
    } else {
        (USAGE, String::new(), message)
    };
    Output { code, out, err }
}

async fn dispatch(pool: &PgPool, command: Command, out: &mut String) -> Result<(), Failure> {
    match command {
        Command::Status => status::show(pool, out).await,
        Command::CheckIn { period, yes } => lease::check_in(pool, period, yes, out).await,
        Command::Stop { yes } => lease::stop(pool, yes, out).await,
        Command::Pending => requests::list(pool, out).await,
        Command::Show { id, full } => requests::show(pool, id, full, out).await,
        Command::Approve(decision) => requests::decide(pool, &decision, true, out).await,
        Command::Refuse(decision) => requests::decide(pool, &decision, false, out).await,
        Command::Agents { command: None } => agents::list(pool, out).await,
        Command::Agents {
            command: Some(AgentsCommand::CreateRoot(new)),
        } => agents::create_root(pool, &new, out).await,
        Command::Fund(funding) => agents::fund(pool, &funding, out).await,
        Command::Audit {
            command: AuditCommand::Verify { from },
        } => log::verify(pool, from, out).await,
    }
}
