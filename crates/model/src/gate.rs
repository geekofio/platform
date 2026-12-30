//! Holds back every message request of a call until the caller says yes.
//!
//! The transport asks, so the token is already in hand and the SDK's own resend is seen too.

use std::future::{Future, poll_fn};
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use tokio::time::Instant;
use tracing::Dispatch;
use tracing::instrument::WithSubscriber;

use crate::ModelError;

type Answer = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
type Check = Box<dyn FnMut() -> Answer + Send>;

tokio::task_local! {
    /// The gate of the call whose attempt is running, and when [`send_by`] that attempt ends.
    pub(crate) static GATE: (Arc<Gate>, Instant);
}

/// The last moment, itself included, at which a request may be let go in an attempt that starts
/// now and has `timeout`: at least a tenth of it must be left, or the request is likely to be
/// billed and its reply never read.
pub(crate) fn send_by(timeout: Duration) -> Instant {
    Instant::now() + (timeout - timeout / 10)
}

pub(crate) struct Gate {
    check: tokio::sync::Mutex<Check>,
    state: Mutex<State>,
    /// Gone once nobody waits for the call.
    caller: Weak<()>,
    /// The caller's subscriber, for the check. An attempt runs with none.
    dispatch: Dispatch,
}

#[derive(Default)]
struct State {
    /// Whether any request of the call has been let go.
    ever_sent: bool,
    /// Whether the attempt in hand has sent a request.
    sent: bool,
    /// Whether an attempt has ended.
    retrying: bool,
    asking: bool,
    held: Option<Held>,
}

enum Held {
    Refused(String),
    CallerLeft,
}

impl Gate {
    pub(crate) fn new<F>(
        mut may_send: impl FnMut() -> F + Send + 'static,
        caller: Weak<()>,
    ) -> Arc<Self>
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        // The closure runs inside the future, so that one panic guard covers both.
        let check: Check = Box::new(
            move || match catch_unwind(AssertUnwindSafe(&mut may_send)) {
                Ok(answer) => Box::pin(answer),
                Err(_) => Box::pin(async { Err(PANICKED.to_owned()) }),
            },
        );
        Arc::new(Self {
            check: tokio::sync::Mutex::new(check),
            state: Mutex::default(),
            caller,
            dispatch: tracing::dispatcher::get_default(Dispatch::clone),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the request about to be written may go.
    pub(crate) async fn pass(&self, by: Instant) -> bool {
        self.state().asking = true;
        let answer = self.ask().await;
        let mut state = self.state();
        state.asking = false;
        // A call already on its way is sent for a caller that has gone, but not sent again.
        let again = state.ever_sent || state.retrying;
        state.held = match answer {
            Err(reason) => Some(Held::Refused(reason)),
            Ok(()) if Instant::now() > by => Some(Held::Refused(TOO_LATE.to_owned())),
            Ok(()) if again && self.caller.strong_count() == 0 => Some(Held::CallerLeft),
            Ok(()) => None,
        };
        let go = state.held.is_none();
        state.sent |= go;
        state.ever_sent |= go;
        go
    }

    async fn ask(&self) -> Result<(), String> {
        let mut check = self.check.lock().await;
        let mut answer = pin!((*check)().with_subscriber(self.dispatch.clone()));
        poll_fn(|context| {
            catch_unwind(AssertUnwindSafe(|| answer.as_mut().poll(context)))
                .unwrap_or_else(|_| Poll::Ready(Err(PANICKED.to_owned())))
        })
        .await
    }

    /// Ends an attempt. If a request was held back, this is how the call ends, whatever the SDK
    /// made of it. `previous` is how the attempt before this one failed.
    pub(crate) fn close(&self, previous: Option<ModelError>) -> Option<ModelError> {
        let mut state = self.state();
        state.retrying = true;
        let sent = mem::take(&mut state.sent);
        let reason = match state.held.take() {
            Some(Held::Refused(reason)) => Some(reason),
            Some(Held::CallerLeft) => None,
            // The attempt's clock ran out with the check unanswered.
            None if state.asking => Some("the check did not answer in time".to_owned()),
            None => return None,
        };
        // Within one attempt the SDK sends again only after a 401.
        let last = if sent {
            Some(ModelError::Unauthorized { request_id: None })
        } else {
            previous
        };
        match reason {
            Some(reason) => Some(ModelError::SendRefused {
                reason,
                after: last.filter(|_| state.ever_sent).map(Box::new),
            }),
            None => last,
        }
    }
}

const PANICKED: &str = "the check panicked";
const TOO_LATE: &str = "too little of the attempt's time was left to send";

#[cfg(test)]
mod tests;
