use std::path::PathBuf;
use std::time::Duration;

use geekofio_timing::LONGEST_CALL;

/// Everything the client is configured with. Nothing is read from the environment.
#[derive(Clone, Debug)]
pub struct Config {
    pub organization_id: String,
    pub federation_rule_id: String,
    pub service_account_id: String,
    pub workspace_id: String,
    /// The region whose STS endpoint signs the identity token.
    pub sts_region: String,
    /// A PEM bundle of root certificates, read once. It is the only source of trust, as for
    /// `geekofio_fetch::Config::root_certificates`.
    pub root_certificates: PathBuf,
    /// Covers one attempt, from the token to the last byte of the reply.
    pub request_timeout: Duration,
    /// Retries of attempts that are known not to be billed: 429, 529 and failures to connect.
    pub max_retries: u32,
    pub max_output_tokens: u32,
    /// The most output any listed model can write in one reply, at least `max_output_tokens`.
    /// [`Client::cost_bound`](crate::Client::cost_bound) allows at most this much for each earlier
    /// reply whose thinking is sent back, and this much for one that carries no count.
    pub largest_output_tokens: u32,
    /// The largest request body, in bytes.
    pub max_request_bytes: usize,
    /// The most that is read of any reply, streamed or not. A reply cut off by it may have been
    /// billed.
    pub max_reply_bytes: usize,
    /// The only models that may be asked for.
    pub models: Vec<Model>,
    /// Lets the API answer a refusal with another model. On by default.
    pub fallbacks: bool,
    /// Charged for every token of a reply that cannot be priced from the table, such as one from a
    /// model that is not in it. Set it to the dearest price of any model a fallback can reach: the
    /// crate can only check that it covers the table.
    pub ceiling_price: u64,
    /// How many times its price a fast-mode token may cost, at least 2. Fast mode is never asked
    /// for, so this only prices a reply that reports it anyway.
    pub fast_mode_factor: u64,
    /// Where inference may run. The table holds `global` prices, so a reply from anywhere else is
    /// an upper estimate. A workspace that does not allow the value refuses the call with a 400.
    pub inference_geo: String,
    pub service_tier: ServiceTier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceTier {
    /// Standard capacity only, which is what the table prices.
    StandardOnly,
    /// Priority capacity where the organization has it. Such a reply is an upper estimate.
    Auto,
}

/// Millionths of a US dollar per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prices {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl Prices {
    pub(crate) fn all(&self) -> [u64; 5] {
        [
            self.input,
            self.output,
            self.cache_read,
            self.cache_write_5m,
            self.cache_write_1h,
        ]
    }
}

/// The prices of a request whose prompt, cached tokens included, is over `above_tokens`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LongPrompt {
    pub above_tokens: u64,
    pub prices: Prices,
}

#[derive(Clone, Debug)]
pub struct Model {
    /// The exact id the API uses.
    pub id: String,
    pub prices: Prices,
    pub long_prompt: Option<LongPrompt>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("`{0}` is missing or has the wrong shape")]
    Shape(&'static str),
    #[error("`{0}` must be above zero")]
    Zero(&'static str),
    #[error(
        "a call could take {worst:?} with this `request_timeout` and `max_retries`, above the \
         {bound:?} allowed"
    )]
    CallTooLong { worst: Duration, bound: Duration },
    #[error("the model table is empty")]
    NoModels,
    #[error("a model id is listed twice")]
    DuplicateModel,
    #[error("a model has a price of zero")]
    ZeroPrice,
    #[error("the ceiling price is below a price in the table")]
    Ceiling,
    #[error("the largest output is below `max_output_tokens`")]
    LargestOutput,
    #[error("the fast-mode factor is below 2")]
    FastMode,
    #[error("the test server must be an http or https URL on a loopback address")]
    NotLoopback,
    #[error("root certificates: {0}")]
    Roots(#[from] geekofio_fetch::ConfigError),
    #[error("the TLS or API client could not be built")]
    Build,
}

fn tagged(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|group| group.bytes().all(|b| b.is_ascii_hexdigit()))
}

// The region becomes part of a host name, so only the shape of a region name passes.
fn region(value: &str) -> bool {
    let mut parts = value.split('-').rev();
    let number = parts.next().unwrap_or_default();
    let names: Vec<&str> = parts.collect();
    !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
        && names.len() >= 2
        && names
            .iter()
            .all(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase()))
}

impl Config {
    /// A ten minute timeout, two retries, 16,000 output tokens, 4 MiB requests, fallbacks on and
    /// global, standard-tier inference.
    #[allow(
        clippy::too_many_arguments,
        reason = "each one has no sensible default"
    )]
    pub fn new(
        organization_id: impl Into<String>,
        federation_rule_id: impl Into<String>,
        service_account_id: impl Into<String>,
        workspace_id: impl Into<String>,
        sts_region: impl Into<String>,
        root_certificates: impl Into<PathBuf>,
        models: Vec<Model>,
        ceiling_price: u64,
    ) -> Self {
        Self {
            organization_id: organization_id.into(),
            federation_rule_id: federation_rule_id.into(),
            service_account_id: service_account_id.into(),
            workspace_id: workspace_id.into(),
            sts_region: sts_region.into(),
            root_certificates: root_certificates.into(),
            request_timeout: Duration::from_secs(600),
            max_retries: 2,
            max_output_tokens: 16_000,
            largest_output_tokens: 128_000,
            max_request_bytes: 4_194_304,
            max_reply_bytes: 33_554_432,
            models,
            fallbacks: true,
            ceiling_price,
            fast_mode_factor: 2,
            inference_geo: "global".to_owned(),
            service_tier: ServiceTier::StandardOnly,
        }
    }

    pub(crate) fn check(&self) -> Result<(), ConfigError> {
        let shapes = [
            ("organization_id", uuid(&self.organization_id)),
            (
                "federation_rule_id",
                tagged(&self.federation_rule_id, "fdrl_"),
            ),
            (
                "service_account_id",
                tagged(&self.service_account_id, "svac_"),
            ),
            ("workspace_id", tagged(&self.workspace_id, "wrkspc_")),
            ("sts_region", region(&self.sts_region)),
            ("inference_geo", !self.inference_geo.is_empty()),
        ];
        if let Some((name, _)) = shapes.iter().find(|(_, good)| !good) {
            return Err(ConfigError::Shape(name));
        }
        let zeros = [
            ("request_timeout", self.request_timeout.is_zero()),
            ("max_output_tokens", self.max_output_tokens == 0),
            ("max_request_bytes", self.max_request_bytes == 0),
            ("max_reply_bytes", self.max_reply_bytes == 0),
        ];
        if let Some((name, _)) = zeros.iter().find(|(_, zero)| *zero) {
            return Err(ConfigError::Zero(name));
        }
        // Every attempt may run to the timeout, and each wait between two may be as long.
        let spans = self.max_retries.saturating_mul(2).saturating_add(1);
        let worst = self.request_timeout.saturating_mul(spans);
        if worst > LONGEST_CALL {
            return Err(ConfigError::CallTooLong {
                worst,
                bound: LONGEST_CALL,
            });
        }
        if self.largest_output_tokens < self.max_output_tokens {
            return Err(ConfigError::LargestOutput);
        }
        if self.fast_mode_factor < 2 {
            return Err(ConfigError::FastMode);
        }
        if self.models.is_empty() {
            return Err(ConfigError::NoModels);
        }
        for (index, model) in self.models.iter().enumerate() {
            if model.id.is_empty() {
                return Err(ConfigError::Shape("models.id"));
            }
            if self.models.iter().skip(index + 1).any(|m| m.id == model.id) {
                return Err(ConfigError::DuplicateModel);
            }
            let long = model.long_prompt.map(|long| long.prices.all());
            let standard = model.prices.all();
            let mut every = standard.iter().chain(long.iter().flatten());
            if every.clone().any(|&price| price == 0) {
                return Err(ConfigError::ZeroPrice);
            }
            if every.any(|&price| price > self.ceiling_price) {
                return Err(ConfigError::Ceiling);
            }
        }
        Ok(())
    }
}
