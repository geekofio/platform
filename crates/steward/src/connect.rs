//! A connection that is the role a command asks for, or none.

use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool, Row};
use tokio::sync::mpsc;

use crate::Setup;
use crate::failure::Failure;
use crate::target;
use crate::text::escape;

/// The environment variable that holds the database URL.
pub const URL_VARIABLE: &str = "GEEKOFIO_STEWARD_DATABASE_URL";

/// The role a command runs as, and what takes a session there.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Role {
    pub(crate) name: &'static str,
    pub(crate) assume: &'static str,
}

pub(crate) const STEWARD: Role = Role {
    name: "geekofio_steward",
    assume: "set role geekofio_steward",
};
pub(crate) const AUDITOR: Role = Role {
    name: "geekofio_auditor",
    assume: "set role geekofio_auditor",
};

// No message here holds the URL, any part of it or an error that might quote it.
pub(crate) fn url(file: Option<&Path>, variable: Option<OsString>) -> Result<String, Failure> {
    let url = match file {
        Some(file) => private(file)?,
        None => variable
            .ok_or_else(|| Failure::Usage(format!("set {URL_VARIABLE} or use --url-file")))?
            .into_string()
            .map_err(|_| Failure::Usage(format!("{URL_VARIABLE} is not text")))?,
    };
    let url = url.trim();
    if url.is_empty() {
        return Err(Failure::Usage("the database URL is empty".to_owned()));
    }
    Ok(url.to_owned())
}

/// The text of a file that holds a password, refused if others can get at it.
fn private(path: &Path) -> Result<String, Failure> {
    let unread = |error: std::io::Error| {
        Failure::Usage(format!(
            "cannot read the file given to --url-file: {}",
            error.kind()
        ))
    };
    let mut file = File::open(path).map_err(unread)?;
    if file.metadata().map_err(unread)?.permissions().mode() & 0o077 != 0 {
        return Err(Failure::Usage(
            "the file given to --url-file is open to group or others: chmod 600 it".to_owned(),
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(unread)?;
    Ok(text)
}

/// A pool of at most `connections`, on each of which `current_user` is `role`. Its `assume`
/// runs on each ahead of the check.
pub(crate) async fn open(
    url: &str,
    roots: Option<&Path>,
    setup: Setup,
    connections: u32,
    role: Role,
) -> Result<PgPool, Failure> {
    let options = target::options(url, roots, |name| std::env::var_os(name).is_some())?;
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
    let pool = PgPoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(setup.connect_timeout)
        .test_before_acquire(false)
        .after_connect(move |connection, _| {
            let refused = refused.clone();
            Box::pin(async move {
                adopt(connection, role).await.map_err(|failure| {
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
        Ok(_) => Ok(pool),
        Err(sqlx::Error::PoolTimedOut) => Err(unreachable_because(&why_not(&options).await)),
        Err(error) => Err(unreachable_because(&error)),
    }
}

/// What one more attempt says, the pool having dropped the reason for those it retried.
async fn why_not(options: &PgConnectOptions) -> sqlx::Error {
    let attempt = PgConnection::connect_with(options);
    match tokio::time::timeout(Duration::from_secs(1), attempt).await {
        Ok(Err(error)) => error,
        _ => sqlx::Error::PoolTimedOut,
    }
}

fn unreachable_because(error: &sqlx::Error) -> Failure {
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
    Failure::Database(format!("could not connect to the database: {why}"))
}

/// Whether the server says the role is one this login may not have, or does not exist.
fn role_refused(error: &sqlx::Error) -> bool {
    let code = error.as_database_error().and_then(|server| server.code());
    matches!(code.as_deref(), Some("42501" | "22023"))
}

async fn adopt(connection: &mut PgConnection, role: Role) -> Result<(), Failure> {
    let Role { name, assume } = role;
    let refused = |error: sqlx::Error| {
        if role_refused(&error) {
            Failure::Database(format!(
                "this login cannot become {name}: grant it that role, or check the database is \
                 migrated"
            ))
        } else {
            unreachable_because(&error)
        }
    };
    // One message, so that the role and the check of it take one round trip.
    let both = format!("{assume}; select current_user::pg_catalog.text");
    let rows = sqlx::raw_sql(AssertSqlSafe(both))
        .fetch_all(connection)
        .await
        .map_err(refused)?;
    let current: Option<String> = rows
        .last()
        .map(|row| row.try_get(0))
        .transpose()
        .map_err(refused)?;
    if current.as_deref() == Some(name) {
        Ok(())
    } else {
        Err(Failure::Database(format!(
            "the session is not {name}, so nothing is done"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(failure: Failure) -> String {
        failure.report().1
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
        let url = url(None, Some(" postgres://x\n".into())).unwrap();
        assert_eq!(url, "postgres://x");
    }
}
