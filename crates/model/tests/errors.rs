mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use geekofio_model::{ModelError, Refused};
use serde_json::json;

const MODEL: &str = "claude-haiku-5-5";

fn assert_clean(error: &ModelError) {
    for shown in [
        format!("{error:?}"),
        format!("{error:#?}"),
        error.to_string(),
    ] {
        for secret in ["PLANTED", "eyJ", "sk-ant"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
    assert!(std::error::Error::source(error).is_none_or(|s| !s.to_string().contains("PLANTED")));
}

async fn fails(server: &Server) -> ModelError {
    let error = client(server).complete(request(MODEL)).await.unwrap_err();
    assert_clean(&error);
    error
}

fn id() -> Option<String> {
    Some("req_123".into())
}

#[tokio::test]
async fn each_status_of_the_api_has_its_own_error() {
    let cases = [
        (
            400,
            ModelError::Rejected {
                status: 400,
                request_id: id(),
            },
            false,
        ),
        (403, ModelError::ScopeForbidden { request_id: id() }, false),
        (
            429,
            ModelError::RateLimited {
                retry_after: None,
                request_id: id(),
            },
            false,
        ),
        (
            529,
            ModelError::Overloaded {
                retry_after: None,
                request_id: id(),
            },
            false,
        ),
        (
            500,
            ModelError::ServerErrorMayHaveBilled {
                status: 500,
                request_id: id(),
            },
            true,
        ),
        (
            503,
            ModelError::ServerErrorMayHaveBilled {
                status: 503,
                request_id: id(),
            },
            true,
        ),
        (
            302,
            ModelError::Rejected {
                status: 302,
                request_id: id(),
            },
            false,
        ),
    ];
    for (status, expected, billed) in cases {
        let server = Server::start().await;
        server.answer(Answer::error(status).header("location", "/elsewhere"));
        let error = fails(&server).await;
        assert_eq!(error, expected);
        assert_eq!(error.may_have_been_billed(), billed, "{status}");
        assert_eq!(server.requests(), 2, "{status}: one exchange and one call");
    }
}

#[tokio::test]
async fn a_rate_limit_says_how_long_to_wait() {
    let server = Server::start().await;
    server.answer(Answer::error(429).header("retry-after", "7"));
    let ModelError::RateLimited { retry_after, .. } = fails(&server).await else {
        panic!("not a rate limit");
    };
    assert_eq!(retry_after, Some(Duration::from_secs(7)));
}

#[tokio::test]
async fn a_rejected_access_token_is_replaced_once_with_a_new_identity_token() {
    let server = Server::start().await;
    server.answer(Answer::error(401));
    server.answer(Answer::error(401));
    let error = fails(&server).await;
    assert_eq!(error, ModelError::Unauthorized { request_id: id() });
    let assertions: Vec<_> = server
        .exchanges()
        .iter()
        .map(|seen| seen.body["assertion"].clone())
        .collect();
    assert_eq!(assertions, [format!("{JWT}.0"), format!("{JWT}.1")]);
}

#[tokio::test]
async fn each_failure_of_the_exchange_has_its_own_error() {
    let cases = [
        (403, ModelError::ScopeForbidden { request_id: id() }),
        (
            429,
            ModelError::RateLimited {
                retry_after: None,
                request_id: id(),
            },
        ),
        (
            529,
            ModelError::Overloaded {
                retry_after: None,
                request_id: id(),
            },
        ),
        (
            500,
            ModelError::ExchangeFailed {
                status: Some(500),
                request_id: id(),
            },
        ),
        (
            400,
            ModelError::ExchangeFailed {
                status: Some(400),
                request_id: id(),
            },
        ),
    ];
    for (status, expected) in cases {
        let server = Server::start().await;
        server.answer_exchange(Answer::error(status));
        let error = fails(&server).await;
        assert_eq!(error, expected);
        assert!(!error.may_have_been_billed());
        assert_eq!(server.requests(), 1, "{status}: not resent, not followed");
    }
}

#[tokio::test]
async fn an_exchange_that_is_turned_away_says_how_long_to_wait() {
    for (name, value, wait) in [
        ("retry-after", "7", Duration::from_secs(7)),
        ("retry-after-ms", "250", Duration::from_millis(250)),
    ] {
        for status in [429, 529] {
            let server = Server::start().await;
            server.answer_exchange(Answer::error(status).header(name, value));
            let asked = match fails(&server).await {
                ModelError::RateLimited { retry_after, .. }
                | ModelError::Overloaded { retry_after, .. } => retry_after,
                other => panic!("{other:?}"),
            };
            assert_eq!(asked, Some(wait), "{status} {name}");
        }
    }
}

#[tokio::test]
async fn a_reply_longer_than_the_limit_is_cut_off() {
    let server = Server::start().await;
    let mut long = reply(MODEL, usage(1, 1));
    long["content"] = json!([{"type": "text", "text": "x".repeat(100_000)}]);
    server.answer(Answer::ok(&long));
    let error = fails(&server).await;
    assert_eq!(error, ModelError::ConnectionLostMayHaveBilled);

    // Exactly the limit is read whole.
    let server = Server::start().await;
    let body = reply(MODEL, usage(1, 1)).to_string();
    for (limit, whole) in [(body.len(), true), (body.len() - 1, false)] {
        server.answer(Answer::new(200, body.clone()));
        let mut config = config();
        config.max_reply_bytes = limit.max(100);
        let result = with(&server, config, Tokens::default())
            .complete(request(MODEL))
            .await;
        assert_eq!(result.is_ok(), whole, "{limit}: {result:?}");
    }
}

#[tokio::test]
async fn a_refused_exchange_is_tried_again_only_with_a_new_identity_token() {
    let server = Server::start().await;
    server.answer_exchange(Answer::error(401));
    server.answer_exchange(Answer::error(401));
    let error = fails(&server).await;
    assert_eq!(error, ModelError::ExchangeRefused { request_id: id() });
    assert_eq!(server.exchanges().len(), 2);
    assert!(server.messages().is_empty());

    // A source that repeats itself is never sent twice.
    let server = Server::start().await;
    server.answer_exchange(Answer::error(401));
    let tokens = Tokens {
        same: true,
        ..Tokens::default()
    };
    let client = with(&server, config(), tokens.clone());
    let error = client.complete(request(MODEL)).await.unwrap_err();
    assert_eq!(error, ModelError::ExchangeRefused { request_id: id() });
    assert_eq!(server.exchanges().len(), 1);
    let error = client.complete(request(MODEL)).await.unwrap_err();
    assert!(
        matches!(&error, ModelError::Identity(e) if e.code() == "Reused"),
        "{error:?}"
    );
    assert_eq!(server.exchanges().len(), 1);
    assert!(tokens.calls.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn an_exchange_with_an_unreadable_answer_fails() {
    let server = Server::start().await;
    server.answer_exchange(Answer::ok(
        &json!({"token_type": "Bearer", "note": ACCESS_TOKEN}),
    ));
    let error = fails(&server).await;
    assert_eq!(
        error,
        ModelError::ExchangeFailed {
            status: None,
            request_id: None
        }
    );
}

#[tokio::test]
async fn a_failing_identity_source_sends_nothing() {
    let server = Server::start().await;
    let tokens = Tokens {
        fail: Some("AccessDenied"),
        ..Tokens::default()
    };
    let error = with(&server, config(), tokens)
        .complete(request(MODEL))
        .await
        .unwrap_err();
    assert_clean(&error);
    assert!(
        matches!(&error, ModelError::Identity(e) if e.code() == "AccessDenied"),
        "{error:?}"
    );
    assert_eq!(server.requests(), 0);
}

#[tokio::test]
async fn timeouts_say_whether_the_call_was_sent() {
    let mut config = config();
    config.request_timeout = Duration::from_millis(300);

    let server = Server::start().await;
    server.answer(Answer::ok(&json!({})).after(Duration::from_secs(2)));
    let error = with(&server, config.clone(), Tokens::default())
        .complete(request(MODEL))
        .await
        .unwrap_err();
    assert_eq!(error, ModelError::TimedOutMayHaveBilled);
    assert!(error.may_have_been_billed());

    let server = Server::start().await;
    server.answer_exchange(Answer::ok(&json!({})).after(Duration::from_secs(2)));
    let error = with(&server, config, Tokens::default())
        .complete(request(MODEL))
        .await
        .unwrap_err();
    assert_eq!(error, ModelError::TimedOut);
    assert!(!error.may_have_been_billed());
    assert!(server.messages().is_empty());
}

#[tokio::test]
async fn a_dropped_connection_after_sending_may_have_been_billed() {
    let server = Server::start().await;
    server.answer(Answer::hang_up());
    let error = fails(&server).await;
    assert_eq!(error, ModelError::ConnectionLostMayHaveBilled);
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn a_server_that_is_not_there_fails_the_exchange() {
    let gone = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let client =
        geekofio_model::Client::with_insecure_test_server(config(), Tokens::default(), &gone, drop)
            .unwrap();
    let error = client.complete(request(MODEL)).await.unwrap_err();
    // The exchange is the first thing that cannot connect.
    assert_eq!(
        error,
        ModelError::ExchangeFailed {
            status: None,
            request_id: None
        }
    );
    assert!(!error.may_have_been_billed());
}

#[tokio::test]
async fn an_undecodable_reply_may_have_been_billed() {
    for body in [
        "not json",
        "{}",
        r#"{"type":"error","error":{"type":"overloaded_error"}}"#,
    ] {
        let server = Server::start().await;
        server.answer(Answer::new(200, body).header("request-id", "req_123"));
        let error = fails(&server).await;
        assert_eq!(
            error,
            ModelError::UndecodableMayHaveBilled { request_id: id() },
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_request_id_that_is_not_one_is_dropped() {
    let server = Server::start().await;
    server.answer(Answer::new(403, "{}").header("request-id", "sk-ant-oat01-PLANTED-ACCESS"));
    assert_eq!(
        fails(&server).await,
        ModelError::ScopeForbidden { request_id: None }
    );
}

#[tokio::test]
async fn failures_known_not_to_be_billed_are_retried() {
    for status in [429, 529] {
        let server = Server::start().await;
        server.answer(Answer::error(status).header("retry-after-ms", "1"));
        server.answer(Answer::error(status).header("retry-after-ms", "1"));
        let mut config = config();
        config.max_retries = 2;
        let reply = with(&server, config.clone(), Tokens::default())
            .complete(request(MODEL))
            .await;
        assert!(reply.is_ok(), "{reply:?}");
        assert_eq!(server.messages().len(), 3);

        let server = Server::start().await;
        for _ in 0..3 {
            server.answer(Answer::error(status).header("retry-after-ms", "1"));
        }
        config.max_retries = 1;
        let result = with(&server, config, Tokens::default())
            .complete(request(MODEL))
            .await;
        assert!(result.is_err());
        assert_eq!(server.messages().len(), 2);
    }
}

#[tokio::test]
async fn a_call_that_may_have_been_billed_is_never_retried() {
    let answers = [
        Answer::error(500).header("x-should-retry", "true"),
        Answer::error(503),
        Answer::hang_up(),
        Answer::new(200, "not json"),
    ];
    for answer in answers {
        let server = Server::start().await;
        server.answer(answer);
        let mut config = config();
        config.max_retries = 3;
        let result = with(&server, config, Tokens::default())
            .complete(request(MODEL))
            .await;
        assert!(result.is_err());
        assert_eq!(server.messages().len(), 1);
    }
}

#[tokio::test]
async fn a_wait_longer_than_the_timeout_is_not_waited() {
    let server = Server::start().await;
    server.answer(Answer::error(429).header("retry-after", "6"));
    let mut config = config();
    config.max_retries = 3;
    let error = with(&server, config, Tokens::default())
        .complete(request(MODEL))
        .await
        .unwrap_err();
    assert!(matches!(error, ModelError::RateLimited { .. }), "{error:?}");
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn an_api_that_stops_listening_is_unreachable_and_retried() {
    let mut server = Server::start().await;
    let mut config = config();
    config.max_retries = 1;
    let client = with(&server, config, Tokens::default());
    client.complete(request(MODEL)).await.unwrap();
    server.stop().await;
    let started = std::time::Instant::now();
    let error = client.complete(request(MODEL)).await.unwrap_err();
    assert_eq!(error, ModelError::Unreachable);
    assert!(!error.may_have_been_billed());
    // One backoff of half a second.
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn a_call_turned_down_and_then_timed_out_was_not_billed() {
    for status in [401, 429, 529] {
        let server = Server::start().await;
        server.answer(Answer::error(status).header("retry-after-ms", "1"));
        server.answer(Answer::ok(&json!({})).after(Duration::from_secs(2)));
        let mut config = config();
        config.request_timeout = Duration::from_millis(400);
        config.max_retries = 1;
        if status == 401 {
            // The second exchange hangs, so nothing billable is in flight at the timeout.
            server.answer_exchange(Answer::ok(&json!({
                "access_token": ACCESS_TOKEN, "expires_in": 600
            })));
            server.answer_exchange(Answer::ok(&json!({})).after(Duration::from_secs(2)));
            let error = with(&server, config, Tokens::default())
                .complete(request(MODEL))
                .await
                .unwrap_err();
            assert_eq!(error, ModelError::TimedOut);
        } else {
            // The retry is sent and hangs, so that one may have been billed.
            let error = with(&server, config, Tokens::default())
                .complete(request(MODEL))
                .await
                .unwrap_err();
            assert_eq!(error, ModelError::TimedOutMayHaveBilled);
        }
    }
}

#[tokio::test]
async fn an_access_token_near_its_end_is_replaced_with_a_new_identity_token() {
    let server = Server::start().await;
    for _ in 0..2 {
        server.answer_exchange(Answer::ok(&json!({
            "access_token": ACCESS_TOKEN, "expires_in": 1
        })));
    }
    let tokens = Tokens::default();
    let client = with(&server, config(), tokens.clone());
    client.complete(request(MODEL)).await.unwrap();
    client.complete(request(MODEL)).await.unwrap();
    assert_eq!(tokens.calls.load(Ordering::SeqCst), 2);
    let assertions: Vec<_> = server
        .exchanges()
        .iter()
        .map(|seen| seen.body["assertion"].clone())
        .collect();
    assert_eq!(assertions, [format!("{JWT}.0"), format!("{JWT}.1")]);
}

#[tokio::test]
async fn nothing_is_refused_that_is_within_the_limits() {
    let server = Server::start().await;
    assert!(client(&server).complete(request(MODEL)).await.is_ok());
    let error = client(&server).complete(request("x")).await.unwrap_err();
    assert_eq!(error, ModelError::Refused(Refused::UnknownModel));
}

#[tokio::test]
async fn a_reply_that_stops_after_its_headers_may_have_been_billed() {
    let server = Server::start().await;
    server.answer(Answer::stall());
    let mut config = config();
    config.request_timeout = Duration::from_millis(300);
    let error = with(&server, config, Tokens::default())
        .complete(request(MODEL))
        .await
        .unwrap_err();
    assert_eq!(error, ModelError::TimedOutMayHaveBilled);
}
