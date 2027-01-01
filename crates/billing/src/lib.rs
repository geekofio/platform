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

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_model::{Abandoned, Client, ModelError, Recorded, Reply, Request};
use geekofio_store::lease::{self, LeaseState};
use geekofio_store::ledger::Micros;
use geekofio_store::reservation::{self, Charge, ReservationId, Token, Tokens};
use geekofio_store::stop::StopId;
use geekofio_store::{StoreError, agents};
use sqlx::PgPool;

use settler::{Settler, Writer};

pub use refusal::Refusal;
pub use settler::{Record, Settlement, StartError, Unwritten};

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
    writer: Writer,
}

impl Billing {
    /// Every connection of `pool` and of `settlement` must hold the gateway's role. The
    /// settlement connection is opened now, on a thread of its own.
    pub async fn start(
        pool: PgPool,
        settlement: Settlement,
        client: Client,
    ) -> Result<Self, StartError> {
        let (settler, writer) = Settler::start(settlement).await?;
        Ok(Self {
            pool,
            client,
            settler,
            writer,
        })
    }

    /// The charges not yet written. While there is any, every call is refused.
    pub fn unwritten(&self) -> Unwritten {
        self.settler.unwritten()
    }

    /// Takes no more calls, waits up to `within` for the calls still in flight and for every
    /// charge to be written, and ends the settlement thread.
    ///
    /// On an error the thread is still trying, for as long as the process lives. The counts are
    /// what is known to be unwritten, without the calls still in flight.
    pub async fn shutdown(self, within: Duration) -> Result<(), Unwritten> {
        let Self {
            client,
            settler,
            writer,
            ..
        } = self;
        // Calls in flight hold settlers of their own, and the thread ends after the last.
        drop(client);
        drop(settler);
        writer.join(within).await
    }

    /// Reserves the most `request` can cost, sends it, and charges what it did cost. Nothing is
    /// sent unless the reservation is on disk.
    ///
    /// Dropped before the call is handed to the model client, it releases the reservation.
    /// From then on the request may still be sent, and is charged. A reservation that is being
    /// committed as the future is dropped, or whose answer is lost on the way back, is left
    /// open for a call that was never sent, and counts as spent. The lease is not read after
    /// the call: the money is spent either way. It is read again, with the agent and the ledger,
    /// before each request the model client sends, the first included.
    pub async fn ask(&self, agent: &EntityUid, request: Request) -> Result<Answer, Refusal> {
        self.ledger_whole()?;
        // Before the reservation, so that an expired subordinate's money is back.
        if let Err(error) = agents::retire_expired(&self.pool).await {
            tracing::warn!(%error, "expired agents were not retired");
        }
        let stop = current(&self.pool, agent).await?;
        let bound = self.client.cost_bound(&request)?;
        let amount = i64::try_from(bound)
            .ok()
            .and_then(|micros| Micros::new(micros).ok())
            .ok_or(Refusal::NoRoomUnderCap)?;
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(|error| Refusal::Unavailable(error.to_string()))?;
        let name = agent.to_string();
        let id = reservation::reserve(&self.pool, &name, Token(token), amount)
            .await
            .inspect_err(|error| {
                // With the answer lost, the reservation may be there. This is how to find it.
                tracing::warn!(
                    agent = %name,
                    token = %format_args!("{:032x}", u128::from_be_bytes(token)),
                    %error,
                    "a reservation was refused or not confirmed"
                );
            })?;
        let unsent = Unsent {
            settler: &self.settler,
            id,
            bound,
            armed: true,
        };
        // The waits for a connection and for the month's total can be long.
        let admission = Admission {
            pool: self.pool.clone(),
            client: self.client.clone(),
            settler: self.settler.clone(),
            agent: agent.clone(),
            stop,
        };
        if let Err(refusal) = admission.still().await {
            unsent.disarm();
            self.settler.settle(id, bound, nothing()).await;
            return Err(refusal);
        }

        let settler = self.settler.clone();
        let on_abandoned = move |call: Abandoned| {
            let charge = charge(&call.outcome, call.charge_micro_usd);
            settler.settle_blocking(id, bound, charge);
            Recorded::durably()
        };
        // Nothing is awaited between here and the client's first poll, from which on it calls
        // `on_abandoned` if this future is dropped.
        unsent.disarm();
        // The client only carries words back, so the refusal itself is kept here.
        let refused = Arc::new(Mutex::new(None));
        let may_send = {
            let refused = refused.clone();
            move || {
                let (admission, refused) = (admission.clone(), refused.clone());
                async move {
                    admission.still().await.map_err(|refusal| {
                        let reason = refusal.to_string();
                        *refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(refusal);
                        reason
                    })
                }
            }
        };
        let outcome = self.client.complete(request, may_send, on_abandoned).await;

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
            Err(error) => {
                // With no refusal of its own, the check panicked or did not answer.
                let why = |reason: &str| {
                    let mut kept = refused.lock().unwrap_or_else(PoisonError::into_inner);
                    kept.take()
                        .unwrap_or_else(|| Refusal::Unavailable(reason.to_owned()))
                };
                Err(match error {
                    // Nothing was sent, so it is refused as by the check before this one.
                    ModelError::SendRefused {
                        reason,
                        after: None,
                    } => why(&reason),
                    ModelError::SendRefused { ref reason, .. } => Refusal::RetryRefused {
                        why: Box::new(why(reason)),
                        error,
                        charged_micro_usd,
                        record,
                    },
                    _ => Refusal::Failed {
                        error,
                        charged_micro_usd,
                        record,
                    },
                })
            }
        }
    }

    /// Refuses while this process knows of a cost that is not in the ledger.
    fn ledger_whole(&self) -> Result<(), Refusal> {
        ledger_whole(&self.settler, &self.client)
    }
}

fn ledger_whole(settler: &Settler, client: &Client) -> Result<(), Refusal> {
    if settler.unwritten().calls > 0 || client.unrecorded().calls > 0 {
        return Err(Refusal::LedgerShort);
    }
    Ok(())
}

/// Refuses unless the lease is current and the agent and all above it may act. It gives the
/// latest stop there has been.
async fn current(pool: &PgPool, agent: &EntityUid) -> Result<Option<StopId>, Refusal> {
    // One connection for both reads, so that no wait for the pool comes between them.
    let mut connection = pool
        .acquire()
        .await
        .map_err(|error| Refusal::Unavailable(error.to_string()))?;
    let chain = agents::chain(&mut *connection, agent).await?;
    // The lease is read last, so that a stop committed during the waits above is seen.
    let lease = lease::read(&mut *connection).await;
    match lease.state() {
        LeaseState::Current => {}
        LeaseState::Lapsed | LeaseState::NeverCheckedIn => {
            return Err(Refusal::LeaseNotCurrent);
        }
        LeaseState::Stopped => return Err(Refusal::Stopped(lease.stop)),
        LeaseState::StopInFlight => return Err(Refusal::Busy),
        LeaseState::Unreadable(error) => {
            return Err(Refusal::Unavailable(error.to_string()));
        }
    }
    // By the lease's clock, which is the database's, as the chain's expiry is.
    if lease.now >= chain.valid_until() {
        return Err(StoreError::AgentExpired(agent.to_string()).into());
    }
    Ok(lease.stop)
}

/// What a call was let in on, to be read again before each time it is sent.
#[derive(Clone)]
struct Admission {
    pool: PgPool,
    client: Client,
    settler: Settler,
    agent: EntityUid,
    stop: Option<StopId>,
}

impl Admission {
    async fn still(&self) -> Result<(), Refusal> {
        let latest = current(&self.pool, &self.agent).await?;
        // A stop that was recorded and resumed since the call was let in.
        if latest != self.stop {
            return Err(Refusal::Stopped(latest));
        }
        ledger_whole(&self.settler, &self.client)
    }
}

/// A reservation for a request not yet sent, which is released if this is dropped armed.
struct Unsent<'a> {
    settler: &'a Settler,
    id: ReservationId,
    bound: u64,
    armed: bool,
}

impl Unsent<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Unsent<'_> {
    fn drop(&mut self) {
        if self.armed {
            // The charge is handed over at once, and there is no one to wait for the write.
            drop(self.settler.settle(self.id, self.bound, nothing()));
        }
    }
}

/// The charge of a call that was not sent.
fn nothing() -> Charge {
    Charge {
        micro_usd: 0,
        model: None,
        tokens: None,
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
