//! A loopback stand-in for the token endpoint and the Messages API.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::convert::Infallible;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use geekofio_model::anthropic::types::beta::messages::BetaContentBlock;
use geekofio_model::{
    Client, Config, Effort, IdentityError, IdentitySource, IdentityToken, LongPrompt, Message,
    Model, ModelError, Prices, Recorded, Reply, Request, ServiceTier, UserBlock,
};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;

pub const ACCESS_TOKEN: &str = "sk-ant-oat01-PLANTED-ACCESS";
pub const JWT: &str = "eyJPLANTED.JWT";
pub const SECRET_TEXT: &str = "PLANTED-AGENT-TEXT";

#[derive(Clone)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: String,
    pub delay: Duration,
    /// Close the connection instead of answering.
    pub hang_up: bool,
    /// Send the headers and then no body.
    pub stall: bool,
    /// Do not answer until the test says so.
    pub held: Option<Arc<Notify>>,
}

impl Answer {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("content-type", "application/json".into())],
            body: body.into(),
            delay: Duration::ZERO,
            hang_up: false,
            stall: false,
            held: None,
        }
    }

    pub fn ok(body: &Value) -> Self {
        Self::new(200, body.to_string())
    }

    /// An error that quotes the planted secrets, as a careless server might.
    pub fn error(status: u16) -> Self {
        let body = json!({
            "type": "error",
            "error": {"type": "api_error", "message": format!("{JWT} {ACCESS_TOKEN} {SECRET_TEXT}")},
        });
        Self::new(status, body.to_string()).header("request-id", "req_123")
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Answered once `release` is notified, before or after the request arrives.
    pub fn held(mut self, release: &Arc<Notify>) -> Self {
        self.held = Some(release.clone());
        self
    }

    pub fn stall() -> Self {
        Self {
            stall: true,
            ..Self::new(200, "{}")
        }
    }

    pub fn hang_up() -> Self {
        Self {
            hang_up: true,
            ..Self::new(200, "")
        }
    }

    pub fn sse(events: &[(&str, Value)]) -> Self {
        let body: String = events
            .iter()
            .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
            .collect();
        let mut answer = Self::new(200, body).header("request-id", "req_stream");
        answer.headers[0].1 = "text/event-stream".into();
        answer
    }
}

#[derive(Clone)]
pub struct Seen {
    pub path: String,
    pub headers: hyper::HeaderMap,
    pub body: Value,
}

#[derive(Default)]
struct State {
    seen: Vec<Seen>,
    exchanges: VecDeque<Answer>,
    messages: VecDeque<Answer>,
}

pub struct Server {
    pub url: String,
    state: Arc<Mutex<State>>,
    listener: tokio::task::JoinHandle<()>,
}

impl Server {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let listener = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = shared.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| handle(state.clone(), request));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            url,
            state,
            listener,
        }
    }

    /// Stops listening, so that later connections are refused.
    pub async fn stop(&mut self) {
        self.listener.abort();
        let _ = (&mut self.listener).await;
    }

    pub fn answer(&self, answer: Answer) {
        self.state.lock().unwrap().messages.push_back(answer);
    }

    pub fn answer_exchange(&self, answer: Answer) {
        self.state.lock().unwrap().exchanges.push_back(answer);
    }

    fn seen(&self, path: &str) -> Vec<Seen> {
        let state = self.state.lock().unwrap();
        state
            .seen
            .iter()
            .filter(|s| s.path == path)
            .cloned()
            .collect()
    }

    pub fn messages(&self) -> Vec<Seen> {
        self.seen("/v1/messages")
    }

    pub fn exchanges(&self) -> Vec<Seen> {
        self.seen("/v1/oauth/token")
    }

    pub fn requests(&self) -> usize {
        self.state.lock().unwrap().seen.len()
    }
}

struct Stalled;

impl hyper::body::Body for Stalled {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Pending
    }
}

async fn handle(
    state: Arc<Mutex<State>>,
    request: hyper::Request<Incoming>,
) -> Result<Response<BoxBody<Bytes, Infallible>>, std::io::Error> {
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let answer = {
        let mut state = state.lock().unwrap();
        state.seen.push(Seen {
            path: path.clone(),
            headers,
            body,
        });
        if path == "/v1/oauth/token" {
            state.exchanges.pop_front().unwrap_or_else(|| {
                Answer::ok(&json!({
                    "access_token": ACCESS_TOKEN,
                    "token_type": "Bearer",
                    "expires_in": 600,
                }))
            })
        } else {
            state
                .messages
                .pop_front()
                .unwrap_or_else(|| Answer::ok(&reply("claude-haiku-5-5", usage(1, 1))))
        }
    };
    tokio::time::sleep(answer.delay).await;
    if let Some(release) = answer.held {
        release.notified().await;
    }
    if answer.hang_up {
        return Err(std::io::Error::other("hang up"));
    }
    let mut response = Response::builder().status(StatusCode::from_u16(answer.status).unwrap());
    for (name, value) in answer.headers {
        response = response.header(name, value);
    }
    let body = if answer.stall {
        Stalled.boxed()
    } else {
        Full::new(Bytes::from(answer.body)).boxed()
    };
    Ok(response.body(body).unwrap())
}

/// Numbered tokens, so that a test can tell them apart.
#[derive(Clone, Default)]
pub struct Tokens {
    pub calls: Arc<AtomicUsize>,
    pub same: bool,
    pub fail: Option<&'static str>,
}

impl IdentitySource for Tokens {
    async fn identity_token(&self) -> Result<IdentityToken, IdentityError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(code) = self.fail {
            return Err(IdentityError::new(code));
        }
        let n = if self.same { 0 } else { n };
        Ok(IdentityToken::new(format!("{JWT}.{n}")))
    }
}

pub fn roots() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let certificate = rcgen::generate_simple_self_signed(vec!["a.test".to_owned()]).unwrap();
        let name = format!("geekofio-model-roots-{}.pem", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, certificate.cert.pem()).unwrap();
        path
    })
    .clone()
}

pub fn prices(input: u64, output: u64, read: u64, five: u64, hour: u64) -> Prices {
    Prices {
        input,
        output,
        cache_read: read,
        cache_write_5m: five,
        cache_write_1h: hour,
    }
}

pub fn table() -> Vec<Model> {
    vec![
        Model {
            id: "claude-haiku-5-5".into(),
            prices: prices(100_000, 500_000, 10_000, 125_000, 200_000),
            long_prompt: Some(LongPrompt {
                above_tokens: 100_000,
                prices: prices(500_000, 2_500_000, 50_000, 625_000, 1_000_000),
            }),
        },
        Model {
            id: "claude-sonnet-5-6".into(),
            prices: prices(2_000_000, 10_000_000, 100_000, 2_500_000, 4_000_000),
            long_prompt: None,
        },
        Model {
            id: "claude-opus-5-6".into(),
            prices: prices(4_000_000, 20_000_000, 200_000, 5_000_000, 8_000_000),
            long_prompt: None,
        },
    ]
}

pub fn config() -> Config {
    Config {
        organization_id: "00000000-1111-2222-3333-444444444444".into(),
        federation_rule_id: "fdrl_01example".into(),
        service_account_id: "svac_01example".into(),
        workspace_id: "wrkspc_01example".into(),
        sts_region: "eu-west-1".into(),
        root_certificates: roots(),
        request_timeout: Duration::from_secs(5),
        max_retries: 0,
        max_output_tokens: 64_000,
        largest_output_tokens: 128_000,
        max_request_bytes: 100_000,
        max_reply_bytes: 100_000,
        models: table(),
        fallbacks: true,
        ceiling_price: 20_000_000,
        fast_mode_factor: 2,
        inference_geo: "global".into(),
        service_tier: ServiceTier::StandardOnly,
    }
}

pub fn client(server: &Server) -> Client {
    with(server, config(), Tokens::default())
}

pub fn with(server: &Server, config: Config, tokens: Tokens) -> Client {
    Client::with_insecure_test_server(config, tokens, &server.url).unwrap()
}

/// An earlier reply that carries no token count.
pub fn said(content: Vec<BetaContentBlock>) -> Message {
    Message::Assistant {
        content,
        output_tokens: None,
    }
}

/// A check that lets every retry go.
pub async fn yes() -> Result<(), String> {
    Ok(())
}

/// A call whose caller stays for the result.
pub trait Ask {
    async fn ask(&self, request: Request) -> Result<Reply, ModelError>;
}

impl Ask for Client {
    /// Also checks that the callback for an abandoned call is not the way the result arrives.
    async fn ask(&self, request: Request) -> Result<Reply, ModelError> {
        let called = Arc::new(AtomicBool::new(false));
        let seen = called.clone();
        let result = self
            .complete(request, yes, move |_| {
                seen.store(true, Ordering::SeqCst);
                Recorded::durably()
            })
            .await;
        assert!(!called.load(Ordering::SeqCst), "reported as abandoned");
        result
    }
}

pub fn request(model: &str) -> Request {
    Request {
        model: model.into(),
        system: Some(format!("system {SECRET_TEXT}")),
        messages: vec![Message::User(vec![UserBlock::Text(SECRET_TEXT.into())])],
        max_tokens: 1_000,
        effort: Effort::High,
        tools: Vec::new(),
    }
}

pub fn usage(input: i64, output: i64) -> Value {
    json!({"input_tokens": input, "output_tokens": output})
}

pub fn reply(model: &str, usage: Value) -> Value {
    json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": "Hi"}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": usage,
    })
}
