//! What goes back to a caller.

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use hyper::{Response, StatusCode};
use serde_json::{Value, json};

use crate::reason::Reason;

/// A request that gets no `200`.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) reason: Reason,
    /// For the server's own log, and never sent.
    pub(crate) cause: Option<String>,
    /// Sent in place of what the reason says by itself.
    pub(crate) detail: Option<&'static str>,
}

impl From<Reason> for Refusal {
    fn from(reason: Reason) -> Self {
        Self {
            reason,
            cause: None,
            detail: None,
        }
    }
}

impl Refusal {
    pub(crate) fn unavailable(cause: impl Into<String>) -> Self {
        Self {
            reason: Reason::Unavailable,
            cause: Some(cause.into()),
            detail: None,
        }
    }
}

// An error's own text can quote what the database holds, so only its kind is named.
pub(crate) fn kind_of(error: &sqlx::Error) -> String {
    match error {
        sqlx::Error::Database(error) => format!(
            "SQLSTATE {}",
            error
                .code()
                .unwrap_or_default()
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>()
        ),
        sqlx::Error::Io(error) => format!("the connection: {}", error.kind()),
        sqlx::Error::PoolTimedOut => "no connection in time".to_owned(),
        _ => "the database".to_owned(),
    }
}

fn detail(reason: Reason) -> &'static str {
    match reason {
        Reason::NotFound => "there is nothing at this address",
        Reason::Unauthenticated => "no token, or one that is not known",
        Reason::WrongCaller => "this caller may not use the operation",
        Reason::NoExecutor => "the operation is not built",
        Reason::MalformedRequest => "the body is too large or did not arrive in time",
        Reason::Stopped => "the system is stopped",
        Reason::ReviewRequired => "the system is stopped until the stop is reviewed",
        _ => "the gateway could not read or record",
    }
}

pub(crate) fn json_response(status: u16, body: &Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn refused(refusal: &Refusal) -> Response<Full<Bytes>> {
    let reason = refusal.reason;
    let detail = refusal.detail.unwrap_or_else(|| detail(reason));
    json_response(
        reason.status(),
        &json!({"outcome": "refused", "reason": reason.name(), "detail": detail}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_reason_the_server_answers_says_what_it_means() {
        for (reason, said) in [
            (Reason::NotFound, "there is nothing at this address"),
            (
                Reason::Unauthenticated,
                "no token, or one that is not known",
            ),
            (Reason::WrongCaller, "this caller may not use the operation"),
            (Reason::NoExecutor, "the operation is not built"),
            (
                Reason::MalformedRequest,
                "the body is too large or did not arrive in time",
            ),
            (Reason::Stopped, "the system is stopped"),
            (
                Reason::ReviewRequired,
                "the system is stopped until the stop is reviewed",
            ),
            (Reason::Unavailable, "the gateway could not read or record"),
        ] {
            assert_eq!(detail(reason), said);
        }
    }

    #[test]
    fn a_database_failure_is_named_by_its_kind_and_quotes_nothing() {
        let secret = "hunter2";
        let lost = std::io::Error::new(std::io::ErrorKind::ConnectionReset, secret);
        for (error, said) in [
            (sqlx::Error::Io(lost), "the connection: connection reset"),
            (sqlx::Error::PoolTimedOut, "no connection in time"),
            (sqlx::Error::Protocol(secret.to_owned()), "the database"),
        ] {
            assert_eq!(kind_of(&error), said);
        }
    }
}
