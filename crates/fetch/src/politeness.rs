use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use hyper::header::{HeaderMap, RETRY_AFTER};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::{Instant, sleep_until};

use crate::config::{DEFAULT_BACKOFF, MAX_BACKOFF};
use crate::{Config, FetchError};

/// What the fetcher remembers about one allowed host.
pub(crate) struct HostLimits {
    slots: Semaphore,
    last_start: tokio::sync::Mutex<Option<Instant>>,
    blocked_until: Mutex<Option<Instant>>,
}

pub(crate) struct Permits<'a> {
    _host: SemaphorePermit<'a>,
    _all: SemaphorePermit<'a>,
}

impl HostLimits {
    pub(crate) fn new(concurrent: usize) -> Self {
        Self {
            slots: Semaphore::new(concurrent),
            last_start: tokio::sync::Mutex::new(None),
            blocked_until: Mutex::new(None),
        }
    }

    fn check_backoff(&self, host: &str) -> Result<(), FetchError> {
        let until = *self
            .blocked_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match until.and_then(|until| until.checked_duration_since(Instant::now())) {
            Some(retry_after) if !retry_after.is_zero() => Err(FetchError::BackingOff {
                host: host.to_owned(),
                retry_after,
            }),
            _ => Ok(()),
        }
    }

    /// Waits for this host's turn. The caller holds the permits until the response is read.
    pub(crate) async fn turn<'a>(
        &'a self,
        host: &str,
        all: &'a Semaphore,
        config: &Config,
    ) -> Result<Permits<'a>, FetchError> {
        self.check_backoff(host)?;
        // Neither semaphore is ever closed.
        let closed = |_| FetchError::Connect(host.to_owned());
        // The shared slot comes last, so that nothing waiting on one host holds it.
        let own = self.slots.acquire().await.map_err(closed)?;
        let mut last = self.last_start.lock().await;
        if let Some(next) = last.and_then(|last| last.checked_add(config.min_host_interval)) {
            sleep_until(next).await;
        }
        let shared = all.acquire().await.map_err(closed)?;
        self.check_backoff(host)?;
        *last = Some(Instant::now());
        Ok(Permits {
            _host: own,
            _all: shared,
        })
    }

    /// Records a 429 or 503 and returns the error for it.
    pub(crate) fn back_off(&self, host: &str, headers: &HeaderMap) -> FetchError {
        let retry_after = retry_after(headers);
        let until = Instant::now().checked_add(retry_after);
        let mut blocked = self
            .blocked_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *blocked = (*blocked).max(until);
        FetchError::BackingOff {
            host: host.to_owned(),
            retry_after,
        }
    }
}

fn retry_after(headers: &HeaderMap) -> Duration {
    let value = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    let asked = value.and_then(|value| {
        if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
            Some(value.parse().map_or(MAX_BACKOFF, Duration::from_secs))
        } else {
            let date = httpdate::parse_http_date(value).ok()?;
            Some(date.duration_since(SystemTime::now()).unwrap_or_default())
        }
    });
    asked.unwrap_or(DEFAULT_BACKOFF).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hyper::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use tokio::time::advance;

    use super::HostLimits;

    #[tokio::test(start_paused = true)]
    async fn the_back_off_is_over_at_the_instant_it_names() {
        let limits = HostLimits::new(1);
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("2"));
        limits.back_off("a.test", &headers);

        advance(Duration::from_millis(1999)).await;
        assert!(limits.check_backoff("a.test").is_err());
        advance(Duration::from_millis(1)).await;
        assert_eq!(limits.check_backoff("a.test"), Ok(()));
    }
}
