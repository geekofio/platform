use std::collections::VecDeque;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anthropic::credentials::{IdentityToken, SignInError, WorkloadIdentity};
use anthropic::error::{ApiError, CredentialsError, RequestError};
use anthropic::types::beta::messages::{BetaMessage, MessageCreateParams};
use anthropic::{CallError, ClientBuilder};
use http::{StatusCode, Uri};
use tracing::instrument::WithSubscriber;
use tracing::subscriber::NoSubscriber;

use crate::account::{InFlight, Losses};
use crate::cost::{self, Floor};
use crate::gate::{GATE, Gate, send_by};
use crate::reply::{self, request_id};
use crate::transport::{ApiTransport, ExchangeWait, SENT, overloaded};
use crate::{
    Abandoned, Config, ConfigError, IdentityError, IdentitySource, ModelError, Recorded, Refused,
    Reply, Request, ServiceTier, Unrecorded,
};

const ORIGIN: &str = "https://api.anthropic.com";
/// Above this the SDK wants a streamed reply.
const MAX_UNSTREAMED_TOKENS: u32 = 21_333;
const FIRST_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(8);
const REMEMBERED_TOKENS: usize = 64;

/// Makes model calls with an access token got by workload identity federation.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    api: anthropic::Client,
    config: Config,
    exchange_wait: ExchangeWait,
    losses: Losses,
}

/// Which identity tokens have been used, without keeping them.
#[derive(Default)]
struct Used {
    hasher: RandomState,
    seen: Mutex<VecDeque<u64>>,
}

impl Used {
    fn first_time(&self, token: &str) -> bool {
        let print = self.hasher.hash_one(token);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.contains(&print) {
            return false;
        }
        seen.truncate(REMEMBERED_TOKENS - 1);
        seen.push_front(print);
        true
    }
}

fn federation<S: IdentitySource>(config: &Config, source: S) -> WorkloadIdentity {
    let source = Arc::new(source);
    let used = Arc::new(Used::default());
    let token = IdentityToken::from_fn(move || async move {
        // An AWS reply holds the token, and its SDK can log replies.
        let token = source
            .identity_token()
            .with_subscriber(NoSubscriber::default())
            .await?
            .into_secret();
        if used.first_time(&token) {
            Ok(token)
        } else {
            Err(IdentityError::new("Reused"))
        }
    });
    WorkloadIdentity::builder()
        .identity_token(token)
        .federation_rule_id(config.federation_rule_id.clone())
        .organization_id(config.organization_id.clone())
        .service_account_id(config.service_account_id.clone())
        .workspace_id(config.workspace_id.clone())
        .build()
}

impl Client {
    pub fn new(config: Config, source: impl IdentitySource) -> Result<Self, ConfigError> {
        Self::at(config, source, ORIGIN)
    }

    /// For tests only: talks to a server on this machine instead of the API.
    #[cfg(feature = "insecure-test-hooks")]
    pub fn with_insecure_test_server(
        config: Config,
        source: impl IdentitySource,
        url: &str,
    ) -> Result<Self, ConfigError> {
        let loopback = url.parse::<Uri>().is_ok_and(|uri| {
            matches!(uri.scheme_str(), Some("http" | "https"))
                && matches!(uri.host(), Some("127.0.0.1" | "[::1]" | "localhost"))
                && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
                && uri.path() == "/"
        });
        if !loopback {
            return Err(ConfigError::NotLoopback);
        }
        Self::at(config, source, url)
    }

    // Built without `from_env`, so no ANTHROPIC_* variable or profile file is read.
    fn at(config: Config, source: impl IdentitySource, url: &str) -> Result<Self, ConfigError> {
        config.check()?;
        let roots = geekofio_fetch::roots(&config.root_certificates)?;
        let origin: Uri = url.parse().map_err(|_| ConfigError::Build)?;
        let exchange_wait = ExchangeWait::default();
        let transport =
            ApiTransport::new(origin, roots, config.max_reply_bytes, exchange_wait.clone())?;
        let api = ClientBuilder::new()
            .base_url(url)
            .credentials(federation(&config, source))
            .http_client(transport)
            // The SDK would retry requests that may have been billed, and resend identity tokens.
            .max_retries(0)
            .max_redirects(0)
            // `attempt` holds the one clock.
            .timeout(None)
            .build()
            .map_err(|_| ConfigError::Build)?;
        let inner = Inner {
            api,
            config,
            exchange_wait,
            losses: Losses::default(),
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }
}

impl Inner {
    // Everything that refuses a request, so that nothing is sent for one that fails it.
    fn prepare(&self, request: &Request) -> Result<(MessageCreateParams, u64), Refused> {
        let config = &self.config;
        if !config.models.iter().any(|model| model.id == request.model) {
            return Err(Refused::UnknownModel);
        }
        if request.max_tokens == 0 || request.max_tokens > config.max_output_tokens {
            return Err(Refused::MaxTokens);
        }
        let params = request.params(config)?;
        let bytes = serde_json::to_vec(&params)
            .map_err(|_| Refused::Invalid)?
            .len();
        if bytes > config.max_request_bytes {
            return Err(Refused::TooLarge);
        }
        let floor = Floor {
            request_bytes: u64::try_from(bytes).unwrap_or(u64::MAX),
            replayed: request.replayed_thinking(u64::from(config.largest_output_tokens)),
            max_output: u64::from(request.max_tokens),
        };
        let list =
            config.inference_geo == "global" && config.service_tier == ServiceTier::StandardOnly;
        // The API's default routing goes one model deep.
        let attempts = if config.fallbacks { 2 } else { 1 };
        let tenths = if list { 10 } else { 11 };
        let bound = cost::bound(floor, attempts, config.ceiling_price, tenths);
        Ok((params, bound))
    }
}

impl Client {
    /// A bound on what one `complete` of `request` is billed, in millionths of a US dollar. Record
    /// it for a failure that [`ModelError::may_have_been_billed`] and that carries no cost.
    ///
    /// ```text
    /// prompt = body bytes + 1,000 + replayed
    /// tokens = attempts * (prompt + max_tokens) + (attempts - 1) * max_tokens
    /// bound  = tokens * ceiling_price * tariff / 1,000,000, rounded up
    /// ```
    ///
    /// `attempts` is 2 with fallbacks on and 1 without. `tariff` is 1.1 when the request asks for
    /// anything but the global standard tier, and 1 otherwise. `replayed` adds, for each assistant
    /// message of the request that holds a thinking or redacted thinking block, the
    /// `output_tokens` it carries, or [`Config::largest_output_tokens`] if that is less or it
    /// carries none.
    ///
    /// It assumes, and holds only as far as:
    /// - Apart from thinking, a prompt token is at least one byte of the request body. A request
    ///   holds text and earlier replies, never an image or a link that the API expands.
    /// - An assumption the vendor does not state: thinking sent back, whose bytes need not show
    ///   its length, is never billed above the output tokens of the reply that wrote it.
    /// - Each count carried is the value this crate gave for that exact content, kept in the
    ///   caller's own record and never taken from an agent or anything an agent can write. A lower
    ///   number lowers the bound and can break a cap.
    /// - No reply is longer than [`Config::largest_output_tokens`].
    /// - The API adds at most 1,000 tokens of its own. Its published tool prompt is under 700.
    /// - One attempt writes at most `max_tokens`, thinking included.
    /// - There are at most two attempts, the second reading the request and what the first wrote.
    ///   That is the API's default routing today.
    /// - No token costs more than [`Config::ceiling_price`] before the tariff. Fast mode is never
    ///   asked for.
    /// - Retries follow only failures that are not billed, and no server tool can be asked for.
    ///
    /// It is low if a ceiling is set below the price of an unlisted fallback model, or the API
    /// changes its routing or surcharges.
    pub fn cost_bound(&self, request: &Request) -> Result<u64, Refused> {
        Ok(self.inner.prepare(request)?.1)
    }

    /// What abandoned calls were charged by callbacks that panicked instead of recording it.
    pub fn unrecorded(&self) -> Unrecorded {
        *self
            .inner
            .losses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes one model call, on a task of its own, so that a caller that stops waiting does not
    /// stop the account of it. A call already on its way is still sent, and is not retried.
    ///
    /// `may_send` is asked before every message request: the first, each retry, and the SDK's
    /// resend after a 401. It is asked with the token in hand. An error, a panic, no answer
    /// before the attempt's [`Config::request_timeout`] runs out, or a yes with less than a tenth
    /// of it left ends the call in [`ModelError::SendRefused`] with nothing more sent.
    ///
    /// `on_abandoned` is called only if this future is dropped before it has returned the result.
    /// It is then the only record of that spend: ignoring it loses money. It belongs to this one
    /// call, so it can hold whoever is to be charged. If the runtime shuts down mid-call, it gets
    /// the bound for a call that was sent. [`Abandoned`] says what it has to do.
    ///
    /// The callback says it has stored the charge by returning [`Recorded`]:
    ///
    /// ```
    /// use geekofio_model::{Client, Recorded, Request};
    ///
    /// async fn call(client: Client, request: Request) {
    ///     let store = |_micro_usd| {};
    ///     let may_send = || async { Ok(()) };
    ///     let _ = client
    ///         .complete(request, may_send, move |abandoned| {
    ///             store(abandoned.charge_micro_usd);
    ///             Recorded::durably()
    ///         })
    ///         .await;
    /// }
    /// ```
    ///
    /// A function that merely discards it does not compile:
    ///
    /// ```compile_fail
    /// use geekofio_model::{Client, Request};
    ///
    /// async fn call(client: Client, request: Request) {
    ///     let _ = client.complete(request, || async { Ok(()) }, drop).await;
    /// }
    /// ```
    pub async fn complete<F>(
        &self,
        request: Request,
        may_send: impl FnMut() -> F + Send + 'static,
        on_abandoned: impl FnOnce(Abandoned) -> Recorded + Send + 'static,
    ) -> Result<Reply, ModelError>
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        let (params, bound) = self.inner.prepare(&request)?;
        let stream = request.max_tokens > MAX_UNSTREAMED_TOKENS;
        let inner = self.inner.clone();
        let (on_abandoned, losses) = (Box::new(on_abandoned), inner.losses.clone());
        let (mut flight, result) = InFlight::new(on_abandoned, losses, request.model, bound);
        // Held by this future, so that the gate can tell when it is dropped.
        let caller = Arc::new(());
        let gate = Gate::new(may_send, Arc::downgrade(&caller));
        tokio::spawn(async move {
            let outcome = inner.call(params, stream, bound, gate, &mut flight).await;
            flight.finish(outcome);
        });
        // The task answers even when it is cancelled, so neither arm is expected to fail.
        let owed = result.await.ok().and_then(|mut owed| owed.take());
        drop(caller);
        owed.unwrap_or(Err(ModelError::ConnectionLostMayHaveBilled))
    }
}

impl Inner {
    async fn call(
        &self,
        params: MessageCreateParams,
        stream: bool,
        bound: u64,
        gate: Arc<Gate>,
        flight: &mut InFlight,
    ) -> Result<Reply, ModelError> {
        // The range bounds the retries, whatever is decided about each one.
        let mut retries = 0..self.config.max_retries;
        let mut previous = None;
        loop {
            let attempt = self.attempt(params.clone(), stream, &flight.sent, &gate);
            let outcome = attempt.await;
            if let Some(held) = gate.close(previous.take()) {
                return Err(held);
            }
            let error = match outcome {
                Ok((message, id)) => {
                    let id = request_id(id.as_deref());
                    return reply::read(message, id, &self.config, bound);
                }
                Err(error) => error,
            };
            let wait = retries
                .next()
                .and_then(|taken| self.wait_before_retry(&error, taken));
            let Some(wait) = wait else {
                return Err(error);
            };
            tokio::time::sleep(wait).await;
            if flight.abandoned() {
                return Err(error);
            }
            previous = Some(error);
        }
    }

    // Only failures that are known not to be billed are retried.
    fn wait_before_retry(&self, error: &ModelError, taken: u32) -> Option<Duration> {
        let asked = match error {
            ModelError::RateLimited { retry_after, .. }
            | ModelError::Overloaded { retry_after, .. } => *retry_after,
            ModelError::Unreachable => None,
            _ => return None,
        };
        let backoff = FIRST_BACKOFF
            .saturating_mul(2_u32.saturating_pow(taken))
            .min(MAX_BACKOFF);
        let wait = asked.unwrap_or(backoff);
        (wait <= self.config.request_timeout).then_some(wait)
    }

    async fn attempt(
        &self,
        params: MessageCreateParams,
        stream: bool,
        sent: &Arc<AtomicBool>,
        gate: &Arc<Gate>,
    ) -> Result<(BetaMessage, Option<String>), ModelError> {
        let call = async {
            let messages = self.api.beta().messages();
            if !stream {
                let message = messages
                    .create(params)
                    .await
                    .map_err(|error| Failure::Call(Box::new(error)))?;
                let id = message.request_id().map(str::to_owned);
                return Ok((message, id));
            }
            let reply = messages
                .create_stream(params)
                .accumulate()
                .await
                .map_err(|error| Failure::Call(Box::new(error)))?;
            let id = reply.request_id().map(str::to_owned);
            match reply.final_message().await {
                Ok(message) => Ok((message, id)),
                Err(_) => Err(Failure::Stream(id)),
            }
        };
        // The SDK logs request bodies at trace level, and they hold what the agent wrote. This
        // covers the call itself. A token exchange finishes on a task of the SDK's own, under the
        // global subscriber, where it logs no token body and redacts the headers.
        let call = call.with_subscriber(NoSubscriber::default());
        let by = send_by(self.config.request_timeout);
        let timed = tokio::time::timeout(self.config.request_timeout, call);
        let outcome = GATE
            .scope((Arc::clone(gate), by), SENT.scope(Arc::clone(sent), timed))
            .await;
        let sent = sent.load(Ordering::Relaxed);
        match outcome {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(Failure::Call(error))) => {
                let wait = *self
                    .exchange_wait
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Err(classify(&error, sent, wait))
            }
            Ok(Err(Failure::Stream(id))) => Err(ModelError::StreamFailedMayHaveBilled {
                request_id: request_id(id.as_deref()),
            }),
            Err(_) if sent => Err(ModelError::TimedOutMayHaveBilled),
            Err(_) => Err(ModelError::TimedOut),
        }
    }
}

enum Failure {
    Call(Box<CallError>),
    Stream(Option<String>),
}

fn classify(error: &CallError, sent: bool, exchange_wait: Option<Duration>) -> ModelError {
    match error {
        CallError::Api(error) => classify_api(error),
        CallError::Request(RequestError::Credentials(error)) => {
            classify_token(error, exchange_wait)
        }
        CallError::Decode(error) => ModelError::UndecodableMayHaveBilled {
            request_id: request_id(error.request_id()),
        },
        _ if sent => ModelError::ConnectionLostMayHaveBilled,
        _ => ModelError::Unreachable,
    }
}

fn classify_api(error: &ApiError) -> ModelError {
    let request_id = request_id(error.request_id());
    let status = error.status();
    match status {
        StatusCode::UNAUTHORIZED => ModelError::Unauthorized { request_id },
        StatusCode::FORBIDDEN => ModelError::ScopeForbidden { request_id },
        StatusCode::TOO_MANY_REQUESTS => ModelError::RateLimited {
            retry_after: error.retry_after(),
            request_id,
        },
        _ if status == overloaded() => ModelError::Overloaded {
            retry_after: error.retry_after(),
            request_id,
        },
        _ if status.is_server_error() => ModelError::ServerErrorMayHaveBilled {
            status: status.as_u16(),
            request_id,
        },
        // A success status with an error body: the API had started on the reply.
        _ if status.is_success() => ModelError::UndecodableMayHaveBilled { request_id },
        _ => ModelError::Rejected {
            status: status.as_u16(),
            request_id,
        },
    }
}

// A connection that fails during the exchange is `ExchangeFailed`, and is not retried.
fn classify_token(error: &CredentialsError, retry_after: Option<Duration>) -> ModelError {
    if let Some(identity) = error.downcast_ref::<IdentityError>() {
        return identity.clone().into();
    }
    let request_id = request_id(error.request_id());
    let status = match error.downcast_ref::<SignInError>() {
        Some(SignInError::ErrorResponse { status, .. }) => Some(*status),
        _ => None,
    };
    match status {
        Some(StatusCode::UNAUTHORIZED) => ModelError::ExchangeRefused { request_id },
        Some(StatusCode::FORBIDDEN) => ModelError::ScopeForbidden { request_id },
        Some(StatusCode::TOO_MANY_REQUESTS) => ModelError::RateLimited {
            retry_after,
            request_id,
        },
        Some(status) if status == overloaded() => ModelError::Overloaded {
            retry_after,
            request_id,
        },
        _ => ModelError::ExchangeFailed {
            status: status.map(|status| status.as_u16()),
            request_id,
        },
    }
}

#[cfg(test)]
pub(crate) mod tests;
