//! Asks the caller whether a failed call may be sent again.

use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

/// Only a yes within `within` lets the retry go. A panic is a no.
pub(super) async fn ask<F>(
    may_retry: &mut impl FnMut() -> F,
    within: Duration,
) -> Result<(), String>
where
    F: Future<Output = Result<(), String>>,
{
    let mut check = pin!(async move { may_retry().await });
    let caught = poll_fn(|context| {
        catch_unwind(AssertUnwindSafe(|| check.as_mut().poll(context)))
            .unwrap_or_else(|_| Poll::Ready(Err("the check panicked".to_owned())))
    });
    tokio::time::timeout(within, caught)
        .await
        .unwrap_or_else(|_| Err("the check did not answer in time".to_owned()))
}
