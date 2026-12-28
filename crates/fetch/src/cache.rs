use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hyper::header::{
    CACHE_CONTROL, ETAG, HeaderMap, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED,
    VARY,
};
use tokio::time::Instant;

use crate::{Config, Page};

#[derive(Clone)]
pub(crate) struct Entry {
    pub(crate) page: Page,
    headers: HeaderMap,
    fresh_until: Instant,
    stored: u64,
}

impl Entry {
    pub(crate) fn is_fresh(&self) -> bool {
        Instant::now() < self.fresh_until
    }

    /// The conditional headers that revalidate this entry.
    pub(crate) fn validators(&self) -> HeaderMap {
        let mut request = HeaderMap::new();
        for (from, to) in [(ETAG, IF_NONE_MATCH), (LAST_MODIFIED, IF_MODIFIED_SINCE)] {
            if let Some(value) = self.headers.get(from) {
                request.insert(to, value.clone());
            }
        }
        request
    }

    /// The stored headers as a 304 updates them.
    pub(crate) fn updated_headers(&self, fresh: &HeaderMap) -> HeaderMap {
        let mut headers = self.headers.clone();
        for name in [CACHE_CONTROL, ETAG, LAST_MODIFIED, VARY] {
            if fresh.contains_key(&name) {
                headers.remove(&name);
                for value in fresh.get_all(&name) {
                    headers.append(name.clone(), value.clone());
                }
            }
        }
        headers
    }
}

#[derive(Default)]
struct Entries {
    by_url: HashMap<String, Entry>,
    bytes: usize,
    stored: u64,
}

impl Entries {
    fn remove(&mut self, url: &str) {
        if let Some(old) = self.by_url.remove(url) {
            self.bytes = self.bytes.saturating_sub(old.page.body.len());
        }
    }
}

#[derive(Default)]
pub(crate) struct Cache(Mutex<Entries>);

/// How long a response stays fresh, or `None` if it must not be kept.
fn freshness(headers: &HeaderMap, ttl: Duration) -> Option<Duration> {
    let text = |value: &HeaderValue| String::from_utf8_lossy(value.as_bytes()).to_ascii_lowercase();
    if headers.get_all(VARY).iter().any(|v| text(v).contains('*')) {
        return None;
    }
    let mut fresh = ttl;
    for value in headers.get_all(CACHE_CONTROL) {
        for directive in text(value).split(',') {
            let (name, argument) = directive.split_once('=').unwrap_or((directive, ""));
            match name.trim() {
                "no-store" | "private" => return None,
                "no-cache" => fresh = Duration::ZERO,
                "max-age" => {
                    let seconds = argument.trim().trim_matches('"').parse().unwrap_or(0);
                    fresh = fresh.min(Duration::from_secs(seconds));
                }
                _ => {}
            }
        }
    }
    let revalidates = headers.contains_key(ETAG) || headers.contains_key(LAST_MODIFIED);
    (!fresh.is_zero() || revalidates).then_some(fresh)
}

impl Cache {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn get(&self, url: &str) -> Option<Entry> {
        self.entries().by_url.get(url).cloned()
    }

    pub(crate) fn remove(&self, url: &str) {
        self.entries().remove(url);
    }

    /// Replaces what is held for the page's URL, evicting the oldest entries to make room.
    pub(crate) fn put(&self, page: &Page, headers: HeaderMap, config: &Config) {
        let mut entries = self.entries();
        entries.remove(&page.url);
        let size = page.body.len();
        let fits = size <= config.cache_max_bytes && config.cache_max_entries > 0;
        let fresh_until = freshness(&headers, config.cache_ttl)
            .and_then(|fresh| Instant::now().checked_add(fresh));
        let (true, Some(fresh_until)) = (fits, fresh_until) else {
            return;
        };
        while entries.by_url.len() >= config.cache_max_entries
            || entries.bytes.saturating_add(size) > config.cache_max_bytes
        {
            let oldest = entries.by_url.iter().min_by_key(|(_, entry)| entry.stored);
            let Some(url) = oldest.map(|(url, _)| url.clone()) else {
                break;
            };
            entries.remove(&url);
        }
        entries.stored = entries.stored.wrapping_add(1);
        entries.bytes = entries.bytes.saturating_add(size);
        let entry = Entry {
            page: page.clone(),
            headers,
            fresh_until,
            stored: entries.stored,
        };
        entries.by_url.insert(page.url.clone(), entry);
    }
}
