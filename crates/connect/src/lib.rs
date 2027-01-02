//! A connection that is the role a program asks for, or none.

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

mod target;

use std::ffi::OsString;
use std::fmt::Write;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool, Row};
use tokio::sync::mpsc;

/// Why there is no connection. No message holds the URL or any part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// What the program was given cannot be used.
    Usage(String),
    /// The database could not be reached, or it takes us for someone else.
    Database(String),
}

impl Error {
    pub fn message(&self) -> &str {
        match self {
            Self::Usage(message) | Self::Database(message) => message,
        }
    }
}

/// Who connects and how long it waits.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// The name the session gives the server.
    pub application: &'static str,
    /// The longest connecting and checking the role may take.
    pub connect_timeout: Duration,
    /// The longest a statement may wait for a lock.
    pub lock_timeout: Duration,
    /// The longest the server may spend on one statement.
    pub statement_timeout: Duration,
    /// The longest a transaction may sit idle before the server ends the session.
    pub idle_timeout: Duration,
    /// The longest a connection going back to its pool may take to answer. One that takes
    /// longer is dropped and gives up its place. With none, sqlx waits as long as it is kept.
    pub release_wait: Option<Duration>,
}

/// The role a program runs as, and what takes a session there.
#[derive(Debug, Clone, Copy)]
pub struct Role {
    pub name: &'static str,
    pub assume: &'static str,
}

pub const GATEWAY: Role = Role {
    name: "geekofio_gateway",
    assume: "set role geekofio_gateway",
};
pub const STEWARD: Role = Role {
    name: "geekofio_steward",
    assume: "set role geekofio_steward",
};
pub const ROLE_HOLDER: Role = Role {
    name: "geekofio_role_holder",
    assume: "set role geekofio_role_holder",
};
pub const AUDITOR: Role = Role {
    name: "geekofio_auditor",
    assume: "set role geekofio_auditor",
};

/// The database URL, from the file given to `flag` or else from the environment variable
/// `name`, whose value is `variable`.
// No message here holds the URL, any part of it or an error that might quote it.
pub fn url(
    flag: &str,
    file: Option<&Path>,
    name: &str,
    variable: Option<OsString>,
) -> Result<String, Error> {
    let url = match file {
        Some(file) => private(flag, file)?,
        None => variable
            .ok_or_else(|| Error::Usage(format!("set {name} or use {flag}")))?
            .into_string()
            .map_err(|_| Error::Usage(format!("{name} is not text")))?,
    };
    let url = url.trim();
    if url.is_empty() {
        return Err(Error::Usage("the database URL is empty".to_owned()));
    }
    Ok(url.to_owned())
}

/// The text of the file given to `flag`, refused if others can get at it.
pub fn private(flag: &str, path: &Path) -> Result<String, Error> {
    let unread = |error: std::io::Error| {
        Error::Usage(format!(
            "cannot read the file given to {flag}: {}",
            error.kind()
        ))
    };
    let mut file = File::open(path).map_err(unread)?;
    if file.metadata().map_err(unread)?.permissions().mode() & 0o077 != 0 {
        return Err(Error::Usage(format!(
            "the file given to {flag} is open to group or others: chmod 600 it"
        )));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(unread)?;
    Ok(text)
}

/// A pool of at most `connections`, on each of which `current_user` is `role`, or `fallback`
/// where the login cannot become `role`, and whether it is the latter. The `assume` runs on each
/// ahead of the check.
pub async fn open(
    url: &str,
    roots: Option<&Path>,
    setup: Settings,
    connections: u32,
    role: Role,
    fallback: Option<Role>,
) -> Result<(PgPool, bool), Error> {
    let options = self::options(url, roots, setup.application)?;
    // Sent as the session starts, so that it holds before anything runs.
    let options = options.options([
        ("lock_timeout", setup.lock_timeout.as_millis().to_string()),
        (
            "statement_timeout",
            setup.statement_timeout.as_millis().to_string(),
        ),
        (
            "idle_in_transaction_session_timeout",
            setup.idle_timeout.as_millis().to_string(),
        ),
    ]);
    // The pool retries a failing `after_connect` until it times out, and loses the reason.
    let (refused, mut refusals) = mpsc::unbounded_channel();
    let fell_back = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&fell_back);
    let mut pool = PgPoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(setup.connect_timeout)
        .test_before_acquire(false);
    if let Some(wait) = setup.release_wait {
        pool = pool.after_release(move |connection, _| {
            Box::pin(async move {
                // A query that was abandoned is still being answered, and this reads it out.
                match tokio::time::timeout(wait, connection.ping()).await {
                    Ok(answered) => answered.map(|()| true),
                    Err(_) => Err(sqlx::Error::PoolTimedOut),
                }
            })
        });
    }
    let pool = pool
        .after_connect(move |connection, _| {
            let refused = refused.clone();
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                let adopted = adopt(connection, role, fallback).await;
                let adopted = adopted.map(|other| seen.store(other, Ordering::Relaxed));
                adopted.map_err(|failure| {
                    // Only the first reason is read.
                    let _ = refused.send(failure);
                    sqlx::Error::Protocol("not the role".to_owned())
                })
            })
        })
        .connect_lazy_with(options.clone());
    // `acquire_timeout` bounds the connection and the check of it together.
    let first = tokio::select! {
        biased;
        Some(failure) = refusals.recv() => return Err(failure),
        first = pool.acquire() => first,
    };
    match first {
        Ok(_) => Ok((pool, fell_back.load(Ordering::Relaxed))),
        Err(sqlx::Error::PoolTimedOut) => Err(unreachable_because(&why_not(&options).await)),
        Err(error) => Err(unreachable_because(&error)),
    }
}

/// The options for `url`, with nothing taken from the environment.
pub fn options(
    url: &str,
    roots: Option<&Path>,
    application: &str,
) -> Result<PgConnectOptions, Error> {
    let is_set = |name: &str| std::env::var_os(name).is_some();
    target::options(url, roots, application, is_set)
}

/// What one more attempt says, the pool having dropped the reason for those it retried.
async fn why_not(options: &PgConnectOptions) -> sqlx::Error {
    let attempt = PgConnection::connect_with(options);
    match tokio::time::timeout(Duration::from_secs(1), attempt).await {
        Ok(Err(error)) => error,
        _ => sqlx::Error::PoolTimedOut,
    }
}

fn unreachable_because(error: &sqlx::Error) -> Error {
    let why = match error {
        sqlx::Error::Io(error) => error.kind().to_string(),
        sqlx::Error::Tls(_) => "TLS failed".to_owned(),
        sqlx::Error::PoolTimedOut => "no answer in time".to_owned(),
        sqlx::Error::Database(error) => format!(
            "the server refused with SQLSTATE {}",
            escape(&error.code().unwrap_or_default())
        ),
        _ => "the connection failed".to_owned(),
    };
    Error::Database(format!("could not connect to the database: {why}"))
}

/// Printable ASCII as it is, everything else as `\u{hex}`. For text that already writes its
/// own backslashes unambiguously.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            ' '..='~' => out.push(character),
            _ => drop(write!(out, "\\u{{{:x}}}", u32::from(character))),
        }
    }
    out
}

/// [`printable`], with each backslash doubled so that no two strings read the same. Letters
/// outside ASCII are escaped, so none passes for another, and so are the spaces at either end,
/// which would not be seen.
pub fn escape(text: &str) -> String {
    let inner = text.trim_matches(' ');
    let leading = text.len() - text.trim_start_matches(' ').len();
    let trailing = text.len() - leading - inner.len();
    format!(
        "{}{}{}",
        r"\u{20}".repeat(leading),
        printable(&inner.replace('\\', r"\\")),
        r"\u{20}".repeat(trailing)
    )
}

/// Whether the server says the role is one this login may not have, or does not exist.
fn role_refused(error: &sqlx::Error) -> bool {
    let code = error.as_database_error().and_then(|server| server.code());
    matches!(code.as_deref(), Some("42501" | "22023"))
}

/// Runs `assume` and says who the session then is.
async fn assumed(
    connection: &mut PgConnection,
    assume: &str,
) -> Result<Option<String>, sqlx::Error> {
    // One message, so that the role and the check of it take one round trip.
    let both = format!("{assume}; select current_user::pg_catalog.text");
    let rows = sqlx::raw_sql(AssertSqlSafe(both))
        .fetch_all(connection)
        .await?;
    rows.last().map(|row| row.try_get(0)).transpose()
}

async fn adopt(
    connection: &mut PgConnection,
    role: Role,
    fallback: Option<Role>,
) -> Result<bool, Error> {
    let mut name = role.name.to_owned();
    let mut wanted = role.name;
    let mut current = assumed(connection, role.assume).await;
    if let (Err(error), Some(other)) = (&current, fallback)
        && role_refused(error)
    {
        name = format!("{name} or {}", other.name);
        wanted = other.name;
        current = assumed(connection, other.assume).await;
    }
    let fell_back = wanted != role.name;
    let current = current.map_err(|error| {
        if role_refused(&error) {
            Error::Database(format!(
                "this login cannot become {name}: grant it that role, or check the database is \
                 migrated"
            ))
        } else {
            unreachable_because(&error)
        }
    })?;
    if current.as_deref() == Some(wanted) {
        Ok(fell_back)
    } else {
        Err(Error::Database(format!(
            "the session is not {wanted}, so nothing is done"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(failure: Error) -> String {
        failure.message().to_owned()
    }

    #[test]
    fn a_failed_connection_is_described_without_its_error_text() {
        let secret = "hunter2";
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, secret);
        let cases = [
            (sqlx::Error::Io(io), "connection refused"),
            (sqlx::Error::Tls(secret.into()), "TLS failed"),
            (
                sqlx::Error::Protocol(secret.to_owned()),
                "the connection failed",
            ),
        ];
        for (error, expected) in cases {
            let message = message(unreachable_because(&error));
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains(secret), "{message}");
        }
    }

    #[test]
    fn the_url_comes_trimmed_from_the_variable() {
        let url = url("--url-file", None, "URL", Some(" postgres://x\n".into())).unwrap();
        assert_eq!(url, "postgres://x");
    }
}
