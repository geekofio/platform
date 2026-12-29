mod common;

use common::*;
use geekofio_model::{ModelError, StopReason};
use serde_json::{Value, json};

const MODEL: &str = "claude-haiku-5-5";

fn events(stop: &str) -> Vec<(&'static str, Value)> {
    let mut start = reply(MODEL, usage(7, 1));
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    vec![
        (
            "message_start",
            json!({"type": "message_start", "message": start}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "Hi"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta",
            "delta": {"stop_reason": stop, "stop_sequence": null},
            "usage": {"output_tokens": 30}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]
}

async fn streamed(answer: Answer) -> (Server, Result<geekofio_model::Reply, ModelError>) {
    let server = Server::start().await;
    server.answer(answer);
    let mut asked = request(MODEL);
    asked.max_tokens = 21_334;
    let result = client(&server).complete(asked).await;
    (server, result)
}

#[tokio::test]
async fn a_large_reply_is_streamed_and_priced_from_the_final_counts() {
    let (server, result) = streamed(Answer::sse(&events("end_turn"))).await;
    let reply = result.unwrap();
    assert_eq!(server.messages()[0].body["stream"], true);
    assert_eq!(reply.stop_reason, StopReason::EndTurn);
    assert_eq!((reply.usage.input, reply.usage.output), (7, 30));
    // 7 * 0.1 + 30 * 0.5, rounded up.
    assert_eq!(reply.cost.micro_usd, 16);
    assert_eq!(reply.request_id.as_deref(), Some("req_stream"));
}

#[tokio::test]
async fn a_stream_longer_than_the_limit_is_cut_off() {
    let mut long = events("end_turn");
    let delta = (
        "content_block_delta",
        json!({"type": "content_block_delta", "index": 0,
               "delta": {"type": "text_delta", "text": "x".repeat(1_000)}}),
    );
    long.splice(3..3, std::iter::repeat_n(delta, 200));
    let (server, result) = streamed(Answer::sse(&long)).await;
    let error = result.unwrap_err();
    assert!(
        matches!(error, ModelError::StreamFailedMayHaveBilled { .. }),
        "{error:?}"
    );
    assert_eq!(server.messages().len(), 1);
}

#[tokio::test]
async fn the_largest_unstreamed_reply_is_not_streamed() {
    let server = Server::start().await;
    let mut asked = request(MODEL);
    asked.max_tokens = 21_333;
    client(&server).complete(asked).await.unwrap();
    assert!(server.messages()[0].body.get("stream").is_none());
}

#[tokio::test]
async fn a_stream_that_stops_short_may_have_been_billed() {
    let mut cut = events("end_turn");
    cut.pop();
    cut.pop();
    let mut broken = events("end_turn");
    broken.truncate(2);
    broken.push((
        "error",
        json!({"type": "error",
        "error": {"type": "overloaded_error", "message": "PLANTED"}}),
    ));
    for short in [cut, broken] {
        let (server, result) = streamed(Answer::sse(&short)).await;
        let error = result.unwrap_err();
        assert_eq!(
            error,
            ModelError::StreamFailedMayHaveBilled {
                request_id: Some("req_stream".into())
            }
        );
        assert!(!format!("{error:?} {error}").contains("PLANTED"));
        assert_eq!(server.messages().len(), 1);
    }
}

#[tokio::test]
async fn a_stream_turned_down_before_it_starts_is_not_billed() {
    let (_, result) = streamed(Answer::error(429)).await;
    let error = result.unwrap_err();
    assert!(matches!(error, ModelError::RateLimited { .. }), "{error:?}");
    assert!(!error.may_have_been_billed());
}
