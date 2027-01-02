//! What the steward does to a running instance, as the database role `geekofio_steward`.
//! `schema` reads it as `geekofio_auditor`, and `stop` also runs as `geekofio_role_holder`.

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
mod cap;
mod charter;
mod checkout;
mod cli;
mod failure;
mod flagged;
mod kinds;
mod lease;
mod log;
mod parse;
mod pilot;
mod report;
mod requests;
mod reservations;
mod schema;
mod status;
mod stop;
mod text;

use std::ffi::OsString;
use std::io;
use std::time::Duration;

use clap::Parser;
use clap::error::ErrorKind;
use geekofio_connect as connect;
use geekofio_store::reservation::ReservationId;
use geekofio_store::stop::StopId;
use sqlx::PgPool;

use cli::{
    AgentsCommand, AllowanceCommand, AuditCommand, CapCommand, CharterCommand, Cli, Command,
    KindsCommand, PilotCommand, ReservationsCommand, SchemaCommand,
};
use failure::Failure;
use report::{Progress, Report};
use text::say;

/// The environment variable that holds the database URL.
pub const URL_VARIABLE: &str = "GEEKOFIO_STEWARD_DATABASE_URL";

const NOT_STOPPED: &str = "THIS DID NOT STOP THE SYSTEM.";

pub const DONE: u8 = 0;
pub const REFUSED: u8 = 1;
pub const USAGE: u8 = 2;
/// The database could not be reached, or what it holds or who it takes us for cannot be trusted.
pub const UNTRUSTED: u8 = 3;
/// A `stop` that may not have stopped anything. Run it again.
pub const UNCONFIRMED: u8 = 4;
/// The program panicked. A write it had sent may or may not have happened.
pub const PANICKED: u8 = 5;
/// `schema check` found the database's protections unlike the release's.
pub const DIFFERS: u8 = 6;

/// What one run of the tool prints and returns.
#[derive(Debug)]
pub struct Output {
    pub code: u8,
    pub out: String,
    pub err: String,
}

/// How a run goes about it. Tests vary what the program takes as it finds it.
#[derive(Debug, Clone, Copy)]
pub struct Setup {
    /// Runs on each connection ahead of the role check.
    #[doc(hidden)]
    pub assume: &'static str,
    /// The same for `schema`, which runs as the auditor.
    #[doc(hidden)]
    pub assume_auditor: &'static str,
    /// The terminal's width, or none when there is no terminal.
    pub columns: Option<u16>,
    /// The longest connecting and checking the role may take.
    pub connect_timeout: Duration,
    /// The longest a statement may wait for a lock, where the store sets no bound of its own.
    pub lock_timeout: Duration,
    /// The longest the server may spend on one statement. Longer than any wait for a lock, so
    /// that a write kept waiting is told apart from one that is lost.
    pub statement_timeout: Duration,
    /// The longest a transaction may sit idle before the server ends the session.
    pub idle_timeout: Duration,
    /// The longest a command may take once connected.
    pub command_timeout: Duration,
    /// The longest `flagged` waits for its summary before it goes on to the list. Shorter
    /// than `command_timeout`, and longer than `statement_timeout`, so the server's word
    /// comes first where it can.
    pub summary_timeout: Duration,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            assume: connect::STEWARD.assume,
            assume_auditor: connect::AUDITOR.assume,
            columns: None,
            connect_timeout: Duration::from_secs(10),
            lock_timeout: Duration::from_secs(10),
            // The store waits up to 15 seconds for the approval queue.
            statement_timeout: Duration::from_secs(20),
            idle_timeout: Duration::from_secs(3),
            command_timeout: Duration::from_secs(60),
            summary_timeout: Duration::from_secs(25),
        }
    }
}

/// Runs one command. `args` starts with the program's name, `url` is the value of
/// [`URL_VARIABLE`].
pub async fn run(args: Vec<OsString>, url: Option<OsString>) -> Output {
    run_with(Setup::default(), args, url).await
}

/// [`run`] with another [`Setup`].
pub async fn run_with(setup: Setup, args: Vec<OsString>, url: Option<OsString>) -> Output {
    let mut screen = Vec::new();
    let mut output = run_into(setup, args, url, &mut screen).await;
    output.out = String::from_utf8_lossy(&screen).into_owned();
    output
}

/// [`run_with`], printing to `screen` as it goes and leaving [`Output::out`] empty.
pub async fn run_into(
    setup: Setup,
    args: Vec<OsString>,
    url: Option<OsString>,
    screen: &mut dyn io::Write,
) -> Output {
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => {
            let mut output = usage(&args, &error);
            let _ = screen.write_all(std::mem::take(&mut output.out).as_bytes());
            return output;
        }
    };
    let stopping = matches!(cli.command, Command::Stop { .. });
    let mut report = Report::new(setup.columns, screen);
    let done = async {
        let url = connect::url("--url-file", cli.url_file.as_deref(), URL_VARIABLE, url)?;
        // `flagged` reads its list past a summary that may still be waiting on the first. A
        // `stop` takes one, so that nothing more stands between it and its write.
        let connections = match cli.command {
            Command::Flagged(_) => 2,
            _ => 1,
        };
        let roots = cli.root_certificates.as_deref();
        // `schema` writes nothing, and takes the role that can do the least.
        let role = match cli.command {
            Command::Schema { .. } => connect::Role {
                assume: setup.assume_auditor,
                ..connect::AUDITOR
            },
            _ => connect::Role {
                assume: setup.assume,
                ..connect::STEWARD
            },
        };
        // Whoever holds a role must be able to stop.
        let fallback = stopping.then_some(connect::ROLE_HOLDER);
        let settings = connect::Settings {
            application: "geekofio-steward",
            connect_timeout: setup.connect_timeout,
            lock_timeout: setup.lock_timeout,
            statement_timeout: setup.statement_timeout,
            idle_timeout: setup.idle_timeout,
            release_wait: None,
        };
        let (pool, holder) =
            connect::open(&url, roots, settings, connections, role, fallback).await?;
        report.holder = holder;
        let command = dispatch(&pool, cli.command, setup, &mut report);
        let done = match tokio::time::timeout(setup.command_timeout, command).await {
            Ok(done) => done,
            Err(_) => overdue(&mut report),
        };
        // A connection stuck on a statement does not close.
        let _ = tokio::time::timeout(Duration::from_secs(1), pool.close()).await;
        done
    }
    .await;
    let mut err = std::mem::take(&mut report.notes);
    let code = match done {
        Ok(()) => DONE,
        Err(failure) => {
            let (code, message) = failure.report();
            err.push_str(&message);
            code
        }
    };
    if stopping && !matches!(code, DONE | UNCONFIRMED) {
        // The plan of a stop, standing alone on the screen, can pass for the deed.
        if !report.text.is_empty() || report.progress != Progress::Reading {
            say!(report, "{NOT_STOPPED}");
        }
        err.push_str(NOT_STOPPED);
        err.push('\n');
    }
    report.show();
    Output {
        code,
        out: String::new(),
        err,
    }
}

/// What to say of a command that ran out of time, by how far it had got.
fn overdue(report: &mut Report<'_>) -> Result<(), Failure> {
    let why = "the database did not answer in time";
    match report.progress {
        Progress::Written if report.stopping => Err(stop::unconfirmed(report, why)),
        Progress::Sending if report.stopping => {
            Err(failure::unsure_stop(Failure::Database(why.to_owned())))
        }
        Progress::Reading => Err(Failure::Database(format!("{why}: nothing was written"))),
        Progress::Sending => Err(failure::unsure(Failure::Database(why.to_owned()))),
        Progress::Written => {
            report.unconfirmed(Failure::Database(why.to_owned()));
            Ok(())
        }
    }
}

fn usage(args: &[OsString], error: &clap::Error) -> Output {
    let asked = matches!(error.kind(), ErrorKind::DisplayHelp);
    // clap quotes the arguments it refuses, and one of them may be a connection string.
    let secret = args.iter().any(|arg| {
        let arg = arg.to_string_lossy();
        arg.contains("://") || arg.contains("password=")
    });
    let mut message = if secret {
        format!(
            "error: an argument looks like a database URL, so none is repeated here. Set \
             {URL_VARIABLE} or use --url-file.\n"
        )
    } else {
        error.render().to_string()
    };
    if !asked && args.iter().any(|arg| arg == "stop") {
        message.push_str(NOT_STOPPED);
        message.push('\n');
    }
    let (code, out, err) = if asked {
        (DONE, message, String::new())
    } else {
        (USAGE, String::new(), message)
    };
    Output { code, out, err }
}

async fn dispatch(
    pool: &PgPool,
    command: Command,
    setup: Setup,
    out: &mut Report<'_>,
) -> Result<(), Failure> {
    match command {
        Command::Status => status::show(pool, out).await,
        Command::CheckIn {
            period,
            resume,
            shorten,
            yes,
        } => {
            let allowed = lease::Allowed { resume, shorten };
            lease::check_in(pool, period, allowed, yes, out).await
        }
        Command::Stop { note, yes } => stop::stop(pool, note.as_deref(), yes, out).await,
        Command::Resume {
            id,
            seen,
            reason,
            yes,
        } => stop::resume(pool, StopId(id), seen, &reason, yes, out).await,
        Command::Pending => requests::list(pool, out).await,
        Command::Show { id, full } => requests::show(pool, id, full, out).await,
        Command::Approve(decision) => requests::decide(pool, &decision, true, out).await,
        Command::Refuse(decision) => requests::decide(pool, &decision, false, out).await,
        Command::Agents { command: None } => agents::list(pool, out).await,
        Command::Agents {
            command: Some(AgentsCommand::CreateRoot(new)),
        } => agents::create_root(pool, &new, out).await,
        Command::Agents {
            command: Some(AgentsCommand::Retire { name, yes }),
        } => agents::retire(pool, &name, yes, out).await,
        Command::Kinds {
            command: KindsCommand::List,
        } => kinds::list(pool, out).await,
        Command::Kinds {
            command: KindsCommand::Retire { name, yes },
        } => kinds::retire(pool, &name, yes, out).await,
        Command::Allowance {
            command: AllowanceCommand::Set { agent, amount, yes },
        } => agents::set_allowance(pool, &agent, amount, yes, out).await,
        Command::Cap {
            command: CapCommand::Show,
        } => cap::show(pool, out).await,
        Command::Cap {
            command: CapCommand::Set { amount, yes },
        } => cap::set(pool, amount, yes, out).await,
        Command::Reservations { command: None } => reservations::list(pool, out).await,
        Command::Reservations {
            command: Some(ReservationsCommand::Close { id, reason, yes }),
        } => reservations::close(pool, ReservationId(id), &reason, yes, out).await,
        Command::Pilot {
            command: PilotCommand::Status,
        } => pilot::status(pool, out).await,
        Command::Pilot {
            command: PilotCommand::End { gates, yes },
        } => pilot::end(pool, &gates, yes, out).await,
        Command::Charter {
            command: CharterCommand::Status,
        } => charter::status(pool, out).await,
        Command::Charter {
            command:
                CharterCommand::Adopt {
                    version,
                    checkout,
                    yes,
                },
        } => charter::adopt(pool, &version, checkout.as_deref(), yes, out).await,
        Command::Flagged(asked) => flagged::list(pool, &asked, setup.summary_timeout, out).await,
        Command::Schema {
            command: SchemaCommand::Check,
        } => schema::check(pool, out).await,
        Command::Schema {
            command: SchemaCommand::Show,
        } => schema::show(pool, out).await,
        Command::Schema {
            command: SchemaCommand::Fingerprint,
        } => schema::fingerprint(pool, out).await,
        Command::Audit {
            command: AuditCommand::Verify { from },
        } => log::verify(pool, from, out).await,
    }
}
