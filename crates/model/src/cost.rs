//! What a reply cost, in millionths of a US dollar, never less than it was billed.

use anthropic::types::beta::messages::{
    BetaCacheCreation, BetaIterationsUsageItem, BetaSpeed, BetaUsage, BetaUsageServiceTier,
};

use crate::{Model, Prices};

/// Why a cost is an upper estimate and not the exact figure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EstimateReason {
    /// A model that ran is not in the table.
    UnknownModel,
    /// An entry of `usage.iterations` is of a kind this crate cannot price.
    UnknownIteration,
    /// A token count was below zero.
    NegativeCount,
    /// Cache writes were reported without saying how long they are kept.
    CacheLifetimeMissing,
    /// Server tool use that the table has no price for. Its own fee is not in the figure.
    ServerTool,
    /// Fast mode, US-only inference or a priority tier, which the table does not price.
    Surcharge,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cost {
    /// Rounded up.
    pub micro_usd: u64,
    /// Empty when the figure is exact.
    pub upper_estimate: Vec<EstimateReason>,
}

impl Cost {
    pub fn is_upper_estimate(&self) -> bool {
        !self.upper_estimate.is_empty()
    }
}

/// Token counts, summed over every attempt the API made for one request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl Usage {
    fn all(&self) -> [u64; 5] {
        [
            self.input,
            self.output,
            self.cache_read,
            self.cache_write_5m,
            self.cache_write_1h,
        ]
    }

    // The order of `Prices::all`.
    fn numerator(&self, prices: &Prices) -> Option<u128> {
        self.all()
            .iter()
            .zip(prices.all())
            .try_fold(0_u128, |sum, (&tokens, price)| {
                sum.checked_add(u128::from(tokens).checked_mul(u128::from(price))?)
            })
    }

    fn total(&self) -> Option<u128> {
        self.all()
            .iter()
            .try_fold(0_u128, |sum, &n| sum.checked_add(u128::from(n)))
    }

    fn plus(&self, other: &Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_add(other.input)?,
            output: self.output.checked_add(other.output)?,
            cache_read: self.cache_read.checked_add(other.cache_read)?,
            cache_write_5m: self.cache_write_5m.checked_add(other.cache_write_5m)?,
            cache_write_1h: self.cache_write_1h.checked_add(other.cache_write_1h)?,
        })
    }
}

/// What a request says about the most it can be billed.
#[derive(Clone, Copy)]
pub(crate) struct Floor {
    pub(crate) request_bytes: u64,
    /// Allowed for the thinking sent back, which is billed at its full length and not its bytes.
    pub(crate) replayed: u64,
    pub(crate) max_output: u64,
}

/// Tokens that the API adds to a prompt that offers tools.
const HIDDEN_PROMPT_TOKENS: u64 = 1_000;

const MILLION: u128 = 1_000_000;

struct Raw {
    input: i64,
    output: i64,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    lifetimes: Option<(i64, i64)>,
}

#[derive(Default)]
struct Reasons(Vec<EstimateReason>);

impl Reasons {
    fn add(&mut self, reason: EstimateReason) {
        if !self.0.contains(&reason) {
            self.0.push(reason);
        }
    }

    fn count(&mut self, n: i64) -> u64 {
        u64::try_from(n).unwrap_or_else(|_| {
            self.add(EstimateReason::NegativeCount);
            0
        })
    }

    fn usage(&mut self, raw: &Raw) -> Usage {
        let total = self.count(raw.cache_write.unwrap_or(0));
        let (five, hour) = raw.lifetimes.unwrap_or((0, 0));
        let (five, mut hour) = (self.count(five), self.count(hour));
        let split = five.saturating_add(hour);
        if total > split {
            self.add(EstimateReason::CacheLifetimeMissing);
            hour = hour.saturating_add(total - split);
        }
        Usage {
            input: self.count(raw.input),
            output: self.count(raw.output),
            cache_read: self.count(raw.cache_read.unwrap_or(0)),
            cache_write_5m: five,
            cache_write_1h: hour,
        }
    }
}

fn lifetimes(creation: Option<&BetaCacheCreation>) -> Option<(i64, i64)> {
    creation.map(|c| (c.ephemeral_5m_input_tokens, c.ephemeral_1h_input_tokens))
}

struct Attempt {
    model: Option<String>,
    usage: Usage,
}

/// The model that wrote the reply.
pub(crate) fn answering_model(usage: &BetaUsage, named: &str) -> String {
    usage
        .iterations
        .iter()
        .flatten()
        .rev()
        .find_map(|item| match item {
            BetaIterationsUsageItem::FallbackMessage(it) => Some(it.model.as_str().to_owned()),
            _ => None,
        })
        .unwrap_or_else(|| named.to_owned())
}

/// Whether the list of attempts has one by a model that took over.
pub(crate) fn fell_back(usage: &BetaUsage) -> bool {
    usage
        .iterations
        .iter()
        .flatten()
        .any(|item| matches!(item, BetaIterationsUsageItem::FallbackMessage(_)))
}

fn attempts(usage: &BetaUsage, answered: &str, reasons: &mut Reasons) -> Vec<Attempt> {
    let items: &[BetaIterationsUsageItem] = usage.iterations.as_deref().unwrap_or_default();
    let fell_back = fell_back(usage);
    macro_rules! attempt {
        ($it:expr, $model:expr) => {
            Attempt {
                model: $model,
                usage: reasons.usage(&Raw {
                    input: $it.input_tokens,
                    output: $it.output_tokens,
                    cache_read: Some($it.cache_read_input_tokens),
                    cache_write: Some($it.cache_creation_input_tokens),
                    lifetimes: lifetimes($it.cache_creation.as_ref()),
                }),
            }
        };
    }
    let mut attempts = Vec::new();
    for item in items {
        match item {
            BetaIterationsUsageItem::Message(it) => {
                // Without a fallback, only one model can have run.
                let model = it
                    .model
                    .as_ref()
                    .map(|m| m.as_str().to_owned())
                    .or_else(|| (!fell_back).then(|| answered.to_owned()));
                attempts.push(attempt!(it, model));
            }
            BetaIterationsUsageItem::FallbackMessage(it) => {
                attempts.push(attempt!(it, Some(it.model.as_str().to_owned())));
            }
            // Compaction, advice and any newer kind: none is asked for, and each says what it used.
            _ => {
                reasons.add(EstimateReason::UnknownIteration);
                attempts.push(Attempt {
                    model: None,
                    usage: reasons.usage(&Raw {
                        input: item.input_tokens().unwrap_or(0),
                        output: item.output_tokens().unwrap_or(0),
                        cache_read: item.cache_read_input_tokens(),
                        cache_write: item.cache_creation_input_tokens(),
                        lifetimes: lifetimes(item.cache_creation().as_deref()),
                    }),
                });
            }
        }
    }
    attempts
}

fn prices<'a>(table: &'a [Model], id: &str, usage: &Usage) -> Option<&'a Prices> {
    let model = table.iter().find(|model| model.id == id)?;
    let prompt = [usage.cache_read, usage.cache_write_5m, usage.cache_write_1h]
        .iter()
        .fold(usage.input, |sum, &n| sum.saturating_add(n));
    Some(match &model.long_prompt {
        Some(long) if prompt > long.above_tokens => &long.prices,
        _ => &model.prices,
    })
}

/// The most a call could be billed, for one that returned no figure. Each attempt reads the whole
/// request and writes `max_output`, and a later one reads what the earlier ones wrote.
pub(crate) fn bound(floor: Floor, attempts: u64, ceiling: u64, tenths: u128) -> u64 {
    let prompt = u128::from(floor.request_bytes)
        + u128::from(floor.replayed)
        + u128::from(HIDDEN_PROMPT_TOKENS);
    let output = u128::from(floor.max_output);
    let attempts = u128::from(attempts);
    let tokens = prompt
        .saturating_mul(attempts)
        .saturating_add(output.saturating_mul(attempts.saturating_sub(1)))
        .saturating_add(output.saturating_mul(attempts));
    let numerator = tokens
        .saturating_mul(u128::from(ceiling))
        .saturating_mul(tenths)
        .div_ceil(10);
    u64::try_from(numerator.div_ceil(MILLION)).unwrap_or(u64::MAX)
}

/// The multiple of list price that a surcharge the table cannot express may reach, in tenths.
fn surcharge(usage: &BetaUsage, asked_global: bool, reasons: &mut Reasons) -> u128 {
    let abroad = match usage.inference_geo.as_deref() {
        Some("global") => false,
        // Silence is taken for what was asked.
        None | Some("not_available" | "") => !asked_global,
        Some(_) => true,
    };
    let priority = usage
        .service_tier
        .as_ref()
        .is_some_and(|t| *t != BetaUsageServiceTier::Standard);
    if abroad || priority {
        reasons.add(EstimateReason::Surcharge);
        11
    } else {
        10
    }
}

/// What a reply is priced against.
#[derive(Clone, Copy)]
pub(crate) struct Tariff<'a> {
    pub(crate) table: &'a [Model],
    pub(crate) ceiling: u64,
    /// Whether the request asked for global inference.
    pub(crate) asked_global: bool,
    pub(crate) fast_factor: u64,
    /// What `bound` gives for the request. A reply that cannot be priced is never charged less.
    pub(crate) bound: u64,
}

/// Prices a reply from the model the API says answered it, and gives the most output either
/// account reports, if the counts are known. `None` means the figure overflows.
pub(crate) fn price(
    usage: &BetaUsage,
    named: &str,
    tariff: Tariff<'_>,
) -> Option<(Cost, Usage, Option<u64>)> {
    let Tariff {
        table,
        ceiling,
        asked_global,
        fast_factor,
        bound,
    } = tariff;
    let answered = answering_model(usage, named);
    let mut reasons = Reasons::default();
    let top = reasons.usage(&Raw {
        input: usage.input_tokens,
        output: usage.output_tokens,
        cache_read: usage.cache_read_input_tokens,
        cache_write: usage.cache_creation_input_tokens,
        lifetimes: lifetimes(usage.cache_creation.as_ref()),
    });
    let attempts = attempts(usage, &answered, &mut reasons);
    if usage
        .server_tool_use
        .as_ref()
        .is_some_and(|tools| tools.web_search_requests != 0)
    {
        reasons.add(EstimateReason::ServerTool);
    }
    let tenths = surcharge(usage, asked_global, &mut reasons);
    // Fast mode is never asked for, so no table price is known to hold for a reply that reports it.
    let fast = usage
        .speed
        .as_ref()
        .is_some_and(|s| *s != BetaSpeed::Standard);
    if fast {
        reasons.add(EstimateReason::Surcharge);
    }

    let summed = attempts
        .iter()
        .try_fold(Usage::default(), |sum, a| sum.plus(&a.usage))?;
    let used = if summed.total()? > top.total()? {
        summed
    } else {
        top
    };

    // The top-level counts are one attempt's, and the list is every attempt. Either may be the
    // fuller account, so the dearer of the two is charged.
    let mut exact =
        |model: Option<&str>, usage: &Usage| match model.and_then(|id| prices(table, id, usage)) {
            Some(prices) => usage.numerator(prices),
            None => {
                reasons.add(EstimateReason::UnknownModel);
                Some(0)
            }
        };
    let by_top = exact(Some(&answered), &top)?;
    let mut by_attempt = 0_u128;
    for attempt in &attempts {
        by_attempt = by_attempt.checked_add(exact(attempt.model.as_deref(), &attempt.usage)?)?;
    }

    // Whether an entry of the list cannot be priced: then neither it nor the totals can be taken
    // to include the other.
    let unlisted = attempts.iter().any(|attempt| {
        attempt
            .model
            .as_deref()
            .is_none_or(|id| !table.iter().any(|model| model.id == id))
    });
    let entry = unlisted || reasons.0.contains(&EstimateReason::UnknownIteration);
    let unpriceable = entry || fast || reasons.0.contains(&EstimateReason::NegativeCount);

    let numerator = if reasons.0.is_empty() {
        by_top.max(by_attempt)
    } else {
        let tokens = if entry {
            top.total()?.checked_add(summed.total()?)?
        } else {
            used.total()?
        };
        tokens
            .checked_mul(u128::from(ceiling))?
            .checked_mul(tenths)?
            .checked_mul(u128::from(if fast { fast_factor } else { 1 }))?
            .div_ceil(10)
    };
    let mut micro_usd = u64::try_from(numerator.div_ceil(MILLION)).ok()?;
    if unpriceable {
        micro_usd = micro_usd.max(bound);
    }
    // A price can be an estimate while the counts are not. These two reasons are about counts.
    let counted = !reasons.0.contains(&EstimateReason::NegativeCount)
        && !reasons.0.contains(&EstimateReason::UnknownIteration);
    let output = counted.then(|| top.output.max(summed.output));
    let cost = Cost {
        micro_usd,
        upper_estimate: reasons.0,
    };
    Some((cost, used, output))
}

#[cfg(test)]
mod tests;
