//! Nothing secret reaches a subscriber that records everything.

mod common;

use std::fmt::Write;
use std::sync::{Arc, Mutex};

use common::*;
use geekofio_model::{IdentityError, IdentitySource, IdentityToken};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

#[derive(Clone, Default)]
struct Everything(Arc<Mutex<String>>);

impl Visit for Everything {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        writeln!(self.0.lock().unwrap(), "{}={value:?}", field.name()).unwrap();
    }
}

impl Subscriber for Everything {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &Attributes<'_>) -> Id {
        span.record(&mut self.clone());
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, values: &Record<'_>) {
        values.record(&mut self.clone());
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// Logs its token, as an AWS client can at trace level.
struct Chatty;

impl IdentitySource for Chatty {
    async fn identity_token(&self) -> Result<IdentityToken, IdentityError> {
        // The rest runs where the SDK finishes a token fetch, away from the call that began it.
        tokio::task::yield_now().await;
        tracing::trace!(reply = %JWT, "from the source");
        Ok(IdentityToken::new(JWT))
    }
}

#[tokio::test]
async fn neither_tokens_nor_what_the_agent_wrote_is_logged() {
    let log = Everything::default();
    tracing::subscriber::set_global_default(log.clone()).unwrap();
    let server = Server::start().await;
    server.answer(Answer::ok(&reply("claude-haiku-5-5", usage(1, 1))));
    server.answer(Answer::error(400));
    let client =
        geekofio_model::Client::with_insecure_test_server(config(), Chatty, &server.url, drop)
            .unwrap();
    client.complete(request("claude-haiku-5-5")).await.unwrap();
    client
        .complete(request("claude-haiku-5-5"))
        .await
        .unwrap_err();

    let logged = log.0.lock().unwrap().clone();
    // The token exchange finishes in a task of its own, so its answer is recorded.
    assert!(logged.contains("received response"), "nothing was recorded");
    for secret in [JWT, ACCESS_TOKEN, SECRET_TEXT] {
        assert!(!logged.contains(secret), "{logged}");
    }
}
