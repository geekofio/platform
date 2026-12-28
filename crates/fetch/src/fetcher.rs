use std::collections::HashMap;

use hyper::StatusCode;
use hyper::header::{HeaderMap, LOCATION};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};
use url::{Position, Url};

use crate::cache::Cache;
use crate::config::{MAX_REDIRECTS, MAX_ROBOTS_BYTES, ROBOTS_TTL};
use crate::politeness::{HostLimits, Permits};
use crate::robots::Rules;
use crate::transport::{self, Exchange, Transport};
use crate::{AddressPolicy, Config, ConfigError, FetchError, body, target};

/// A page as it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// The URL that answered, after redirects.
    pub url: String,
    pub status: u16,
    pub content_type: String,
    /// The bytes after decompression.
    pub body: Vec<u8>,
    pub from_cache: bool,
}

struct Host {
    limits: HostLimits,
    robots: tokio::sync::Mutex<Option<(Instant, Rules)>>,
}

pub struct Fetcher {
    config: Config,
    hosts: HashMap<String, Host>,
    all: Semaphore,
    cache: Cache,
    transport: Transport,
}

fn redirect(url: &Url, status: StatusCode, headers: &HeaderMap) -> Result<Option<Url>, FetchError> {
    if ![301, 302, 303, 307, 308].contains(&status.as_u16()) {
        return Ok(None);
    }
    let location = headers
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .ok_or(FetchError::BadRedirect)?;
    url.join(location)
        .map(Some)
        .map_err(|_| FetchError::BadRedirect)
}

impl Fetcher {
    /// Reads the root certificates named by the config. Nothing comes from the environment.
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        Self::build(config, AddressPolicy::public())
    }

    /// A fetcher whose policy, resolver and dialling a test chooses.
    #[cfg(feature = "insecure-test-hooks")]
    pub fn with_test_hooks(config: Config, hooks: crate::TestHooks) -> Result<Self, ConfigError> {
        let mut fetcher = Self::build(config, hooks.policy)?;
        fetcher.transport.hooks = Some(hooks);
        Ok(fetcher)
    }

    /// How many root certificates are trusted, for the operator's log.
    pub fn trust_anchors(&self) -> usize {
        self.transport.anchors
    }

    fn build(config: Config, policy: AddressPolicy) -> Result<Self, ConfigError> {
        let roots = transport::roots(&config.root_certificates)?;
        Self::assemble(config, Transport::new(policy, roots)?)
    }

    fn assemble(config: Config, transport: Transport) -> Result<Self, ConfigError> {
        let caps = 1..=Semaphore::MAX_PERMITS;
        if !caps.contains(&config.max_concurrent) || !caps.contains(&config.max_concurrent_per_host)
        {
            return Err(ConfigError::Concurrency);
        }
        let mut hosts = HashMap::new();
        for entry in &config.allowed_hosts {
            let host = Host {
                limits: HostLimits::new(config.max_concurrent_per_host),
                robots: tokio::sync::Mutex::new(None),
            };
            hosts.insert(target::allowed_name(entry)?, host);
        }
        Ok(Self {
            all: Semaphore::new(config.max_concurrent),
            cache: Cache::default(),
            config,
            hosts,
            transport,
        })
    }

    /// Reads one page with a GET.
    pub async fn get(&self, url: &str) -> Result<Page, FetchError> {
        let url = target::parse(url)?;
        timeout(self.config.total_timeout, self.page(url))
            .await
            .map_err(|_| FetchError::Timeout)?
    }

    /// Every URL, given or redirected to, passes here before any use of the network.
    fn admit(&self, url: Url) -> Result<(Url, String, &Host), FetchError> {
        let (url, name) = target::admit(url)?;
        match self.hosts.get(&name) {
            Some(host) => Ok((url, name, host)),
            None => Err(FetchError::HostNotAllowed(name)),
        }
    }

    /// One request to one host, after its turn. A 429 or 503 ends here.
    async fn send<'a>(
        &'a self,
        url: &Url,
        name: &str,
        host: &'a Host,
        validators: HeaderMap,
    ) -> Result<(Exchange, Permits<'a>), FetchError> {
        let permits = host.limits.turn(name, &self.all, &self.config).await?;
        let exchange = self
            .transport
            .get(url, name, validators, &self.config)
            .await?;
        if [429, 503].contains(&exchange.response.status().as_u16()) {
            return Err(host.limits.back_off(name, exchange.response.headers()));
        }
        Ok((exchange, permits))
    }

    async fn page(&self, mut url: Url) -> Result<Page, FetchError> {
        for _ in 0..=MAX_REDIRECTS {
            let (admitted, name, host) = self.admit(url)?;
            url = admitted;
            let held = self.cache.get(url.as_str());
            if let Some(entry) = held.as_ref().filter(|entry| entry.is_fresh()) {
                return Ok(Page {
                    from_cache: true,
                    ..entry.page.clone()
                });
            }
            self.check_robots(&url, &name, host).await?;

            let validators = held.as_ref().map(|e| e.validators()).unwrap_or_default();
            let conditional = !validators.is_empty();
            let (exchange, _permits) = self.send(&url, &name, host, validators).await?;
            let status = exchange.response.status();
            let headers = exchange.response.headers().clone();

            if let Some(next) = redirect(&url, status, &headers)? {
                self.cache.remove(url.as_str());
                url = next;
                continue;
            }
            if status == StatusCode::NOT_MODIFIED {
                let entry = held
                    .filter(|_| conditional)
                    .ok_or_else(|| FetchError::Protocol(name.clone()))?;
                self.cache
                    .put(&entry.page, entry.updated_headers(&headers), &self.config);
                return Ok(Page {
                    from_cache: true,
                    ..entry.page
                });
            }

            self.cache.remove(url.as_str());
            let content_type = body::content_type(&headers)?;
            let body = body::read(exchange, &name, self.config.max_body_bytes).await?;
            let page = Page {
                url: url.to_string(),
                status: status.as_u16(),
                content_type,
                body,
                from_cache: false,
            };
            if status == StatusCode::OK {
                self.cache.put(&page, headers, &self.config);
            }
            return Ok(page);
        }
        Err(FetchError::TooManyRedirects(MAX_REDIRECTS))
    }

    async fn check_robots(&self, url: &Url, name: &str, host: &Host) -> Result<(), FetchError> {
        if url.path() == "/robots.txt" {
            return Ok(());
        }
        // Held across the fetch, so that a host's robots.txt is asked for once at a time.
        let mut held = host.robots.lock().await;
        let current = held
            .as_ref()
            .filter(|(fetched, _)| fetched.elapsed() < ROBOTS_TTL);
        let allowed =
            |rules: &Rules| rules.allows(&url[Position::BeforePath..Position::AfterQuery]);
        let allowed = match current {
            Some((_, rules)) => allowed(rules),
            None => {
                let rules = self.robots(url, name).await?;
                let answer = allowed(&rules);
                *held = Some((Instant::now(), rules));
                answer
            }
        };
        if allowed {
            Ok(())
        } else {
            Err(FetchError::RobotsDisallowed(url.to_string()))
        }
    }

    // A missing file allows everything. Any other failure to read it refuses the page.
    async fn robots(&self, page: &Url, origin: &str) -> Result<Rules, FetchError> {
        let mut url = page
            .join("/robots.txt")
            .map_err(|_| FetchError::InvalidUrl)?;
        for _ in 0..=MAX_REDIRECTS {
            let (admitted, name, host) = self.admit(url)?;
            url = admitted;
            let (exchange, _permits) = self.send(&url, &name, host, HeaderMap::new()).await?;
            let status = exchange.response.status();
            if let Some(next) = redirect(&url, status, exchange.response.headers())? {
                url = next;
                continue;
            }
            return match status.as_u16() {
                200 => {
                    let text = body::read(exchange, &name, MAX_ROBOTS_BYTES).await?;
                    Ok(Rules::parse(&String::from_utf8_lossy(&text)))
                }
                404 | 410 => Ok(Rules::default()),
                status => Err(FetchError::RobotsUnavailable {
                    host: origin.to_owned(),
                    status,
                }),
            };
        }
        Err(FetchError::TooManyRedirects(MAX_REDIRECTS))
    }
}

#[cfg(all(test, feature = "insecure-test-hooks"))]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::time::{Instant, advance};
    use tokio_rustls::rustls::RootCertStore;
    use url::Url;

    use super::Fetcher;
    use crate::config::ROBOTS_TTL;
    use crate::robots::Rules;
    use crate::transport::Transport;
    use crate::{AddressPolicy, Config, FetchError, TestHooks};

    #[tokio::test(start_paused = true)]
    async fn the_rules_are_stale_from_the_instant_their_time_is_up() {
        // A name with no address, so that asking again shows as an error without any traffic.
        let policy = AddressPolicy::public();
        let mut transport = Transport::new(policy, RootCertStore::empty()).unwrap();
        transport.hooks = Some(TestHooks {
            policy,
            resolve: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })),
            port: 443,
            reroute: None,
        });
        let config = Config::new(["a.test"], "unread.pem");
        let fetcher = Fetcher::assemble(config, transport).unwrap();
        let host = &fetcher.hosts["a.test"];
        let fetched = Instant::now();
        let rules = Rules::parse("User-agent: *\nDisallow: /");
        *host.robots.lock().await = Some((fetched, rules));
        let url = Url::parse("https://a.test/x").unwrap();
        let check = || fetcher.check_robots(&url, "a.test", host);

        advance(ROBOTS_TTL - Duration::from_millis(1)).await;
        let disallowed = FetchError::RobotsDisallowed(url.to_string());
        assert_eq!(check().await, Err(disallowed));
        advance(Duration::from_millis(1)).await;
        assert_eq!(fetched.elapsed(), ROBOTS_TTL);
        assert_eq!(check().await, Err(FetchError::Resolve("a.test".into())));
    }
}
