//! A connection that is the steward's role, or none.

use std::ffi::OsString;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection, PgPool};

use crate::Setup;
use crate::failure::Failure;

/// The environment variable that holds the database URL.
pub const URL_VARIABLE: &str = "GEEKOFIO_STEWARD_DATABASE_URL";

pub(crate) const ASSUME: &str = "set role geekofio_steward";
const ROLE: &str = "geekofio_steward";
const PATIENCE: Duration = Duration::from_secs(10);

// No message here holds the URL, any part of it or an error that might quote it.

pub(crate) fn url(file: Option<&Path>, variable: Option<OsString>) -> Result<String, Failure> {
    let url = match file {
        Some(file) => std::fs::read_to_string(file).map_err(|error| {
            Failure::Usage(format!(
                "cannot read the file given to --url-file: {}",
                error.kind()
            ))
        })?,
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

/// A pool of one connection on which `current_user` is the steward's role. `assume` runs on
/// each connection ahead of the check.
pub(crate) async fn open(url: &str, setup: Setup) -> Result<PgPool, Failure> {
    let options = PgConnectOptions::from_str(url)
        .map_err(|_| Failure::Usage("the database URL cannot be read".to_owned()))?;
    // The pool retries a failing `after_connect` until it times out, and loses the reason.
    let mut first = tokio::time::timeout(PATIENCE, PgConnection::connect_with(&options))
        .await
        .map_err(|_| Failure::Database("the database did not answer".to_owned()))?
        .map_err(|error| unreachable_because(&error))?;
    adopt(&mut first, setup).await?;
    let _ = first.close().await;
    Ok(PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(PATIENCE)
        .after_connect(move |connection, _| {
            Box::pin(async move {
                adopt(connection, setup)
                    .await
                    .map_err(|_| sqlx::Error::Protocol("not the steward".to_owned()))
            })
        })
        .connect_lazy_with(options))
}

fn unreachable_because(error: &sqlx::Error) -> Failure {
    let why = match error {
        sqlx::Error::Io(error) => error.kind().to_string(),
        sqlx::Error::Tls(_) => "TLS failed".to_owned(),
        sqlx::Error::Database(error) => format!(
            "the server refused with SQLSTATE {}",
            error.code().unwrap_or_default()
        ),
        _ => "the connection failed".to_owned(),
    };
    Failure::Database(format!("could not connect to the database: {why}"))
}

async fn adopt(connection: &mut PgConnection, setup: Setup) -> Result<(), Failure> {
    let refused = |_| {
        Failure::Database(format!(
            "this login cannot become {ROLE}: grant it that role, or check the database is migrated"
        ))
    };
    sqlx::raw_sql(setup.assume)
        .execute(&mut *connection)
        .await
        .map_err(refused)?;
    sqlx::query("select pg_catalog.set_config('statement_timeout', $1, false)")
        .bind(setup.statement_timeout.as_millis().to_string())
        .execute(&mut *connection)
        .await
        .map_err(refused)?;
    let current: String = sqlx::query_scalar("select current_user::pg_catalog.text")
        .fetch_one(connection)
        .await
        .map_err(refused)?;
    if current == ROLE {
        Ok(())
    } else {
        Err(Failure::Database(format!(
            "the session is not {ROLE}, so nothing is done"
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
