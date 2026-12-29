//! Makes a model call for an agent and charges it to the agent's budget, within the month's cap.
//!
//! A call is governed by budget alone. It gets no policy decision and no audit entry, and the
//! ledger is its record. The caller vouches for who the acting agent is.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing
    )
)]

mod refusal;
mod settler;

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_model::{Abandoned, Client, ModelError, Recorded, Reply, Request};
use geekofio_store::lease::{self, LeaseReading};
use geekofio_store::ledger::Micros;
use geekofio_store::reservation::{self, Charge, Token, Tokens};
use geekofio_store::{StoreError, agents};
use sqlx::PgPool;

use settler::Settler;

pub use refusal::Refusal;
pub use settler::{Record, Settlement, Shortfall, StartError};

/// A reply and what it cost.
///
/// To send the reply back in a later turn, the caller keeps its content with the count from
/// [`Reply::reported_output`] in its own durable record, and restores that count with
/// `ReportedOutput::from_own_record` for that exact content only. A count lower than the one
/// given lowers the bound that is reserved.
#[derive(Debug)]
pub struct Answer {
    pub reply: Reply,
    pub charged_micro_usd: u64,
    pub record: Record,
}

pub struct Billing {
    pool: PgPool,
    client: Client,
    settler: Settler,
}

impl Billing {
    /// Every connection of `pool` and of `settlement` must hold the gateway's role. The
    /// settlement connection is opened now, on a thread of its own.
    pub async fn start(
        pool: PgPool,
        settlement: Settlement,
        client: Client,
    ) -> Result<Self, StartError> {
        let settler = Settler::start(settlement).await?;
        Ok(Self {
            pool,
            client,
            settler,
        })
    }

    /// What settlements above their reservation failed to record since the start. While there
    /// is any, every call is refused.
    pub fn shortfall(&self) -> Shortfall {
        self.settler.shortfall()
    }

    /// Reserves the most `request` can cost, sends it, and charges what it did cost. Nothing is
    /// sent unless the reservation is on disk.
    ///
    /// Dropped part way, it still charges the call, or leaves the reservation open, which counts
    /// as spent. The lease is not read again after the call: the money is spent either way.
    pub async fn ask(&self, agent: &EntityUid, request: Request) -> Result<Answer, Refusal> {
        if self.shortfall().calls > 0 || self.client.unrecorded().calls > 0 {
            return Err(Refusal::LedgerShort);
        }
        self.current(agent).await?;
        let bound = self.client.cost_bound(&request)?;
        let amount = i64::try_from(bound)
            .ok()
            .and_then(|micros| Micros::new(micros).ok())
            .ok_or(Refusal::NoRoomUnderCap)?;
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(|error| Refusal::Unavailable(error.to_string()))?;
        let agent = agent.to_string();
        let id = reservation::reserve(&self.pool, &agent, Token(token), amount).await?;

        let settler = self.settler.clone();
        let on_abandoned = move |call: Abandoned| {
            let charge = charge(&call.outcome, call.charge_micro_usd);
            settler.settle_blocking(id, bound, charge);
            Recorded::durably()
        };
        let outcome = self.client.complete(request, on_abandoned).await;

        // Handed over before the next await, so a caller that leaves from here on is charged.
        let charged_micro_usd = geekofio_model::charge(&outcome, bound);
        let charge = charge(&outcome, charged_micro_usd);
        let record = self.settler.settle(id, bound, charge).await;
        match outcome {
            Ok(reply) => Ok(Answer {
                reply,
                charged_micro_usd,
                record,
            }),
            Err(error) => Err(Refusal::Failed {
                error,
                charged_micro_usd,
                record,
            }),
        }
    }

    /// Refuses unless the lease is current and the agent and all above it may act.
    async fn current(&self, agent: &EntityUid) -> Result<(), Refusal> {
        // Every field is named, so that a new way for a lease to refuse does not go unread.
        let LeaseReading {
            now,
            expires_at,
            error,
        } = lease::read(&self.pool).await;
        match error {
            None if now < expires_at => {}
            None | Some(StoreError::NoCheckIn) => return Err(Refusal::LeaseNotCurrent),
            Some(error) => return Err(Refusal::Unavailable(error.to_string())),
        }
        agents::chain(&self.pool, agent).await?;
        Ok(())
    }
}

/// What the ledger is told about a call that is charged `micro_usd`.
fn charge(outcome: &Result<Reply, ModelError>, micro_usd: u64) -> Charge {
    let (model, usage) = match outcome {
        Ok(reply) => (Some(reply.model.as_str()), Some(reply.usage)),
        Err(ModelError::Unusable { usage, .. } | ModelError::UnsafeToolInput { usage, .. }) => {
            (None, Some(*usage))
        }
        Err(_) => (None, None),
    };
    // A name the ledger would not take must not lose the charge with it.
    let model = model.filter(|name| {
        name.len() <= 100
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    });
    let whole = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
    Charge {
        micro_usd: whole(micro_usd),
        model: model.map(str::to_owned),
        tokens: usage.map(|usage| Tokens {
            input: whole(usage.input),
            output: whole(usage.output),
            cache_read: whole(usage.cache_read),
            cache_write_5m: whole(usage.cache_write_5m),
            cache_write_1h: whole(usage.cache_write_1h),
        }),
    }
}
