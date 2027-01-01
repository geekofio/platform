//! The last look before a permit or an effect, after the last write and with a fresh clock
//! reading.

use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_gateway::{Decision, DenyReason};
use geekofio_store::approval::{self, RequestId};
use geekofio_store::charter::RecordId;
use geekofio_store::lease::{LeaseReading, LeaseState};
use geekofio_store::stop::StopId;
use geekofio_store::{StoreError, agents, lease};
use sqlx::PgConnection;

use crate::charter::Policies;
use crate::logged::Logged;
use crate::{Call, Gateway, RedeemRefusal, ServiceError};

/// How the subordinate a call is about has to stand, besides the acting agent's chain.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Subordinate<'a> {
    Proposed(&'a EntityUid),
    Active(&'a EntityUid),
    /// The call is about none, or has just retired it.
    None,
}

impl<'a> Subordinate<'a> {
    /// As the call finds it, before anything is carried out.
    pub(crate) fn of(call: &Call, resource: &'a EntityUid) -> Self {
        match call {
            Call::CreateSubordinate { .. } => Self::Proposed(resource),
            Call::FundSubordinate { .. } | Call::RetireSubordinate { .. } => Self::Active(resource),
            _ => Self::None,
        }
    }
}

/// What the last look found a permit to rest on.
pub(crate) struct Holds {
    pub(crate) until: SystemTime,
    pub(crate) stop: Option<StopId>,
    pub(crate) record: RecordId,
    /// The database's clock at the lease's read.
    pub(crate) now: SystemTime,
}

impl Gateway {
    /// What a permit for `call` rests on. If it holds no longer, that is logged, naming the
    /// `allow` entry it cancels, the `doomed` subordinate is retired and the reason comes
    /// back.
    pub(crate) async fn recheck(
        &self,
        agent: &EntityUid,
        call: &Call,
        logged: &Logged,
        claim: Option<RequestId>,
        allowed: Option<&Entry>,
        doomed: Option<&EntityUid>,
    ) -> Result<Result<Holds, DenyReason>, ServiceError> {
        let subordinate = Subordinate::of(call, &logged.resource);
        let current = match self.pool.acquire().await {
            // One connection for every read, so that no wait for the pool comes between them.
            Ok(mut connection) => {
                let stop = logged.stop();
                current(&mut connection, &self.policies, agent, subordinate, stop).await
            }
            Err(error) => Err(RedeemRefusal::unreadable(error.into())),
        };
        match current {
            Ok(holds) => Ok(Ok(holds)),
            Err(why) => self
                .overtaken(logged, claim, allowed, doomed, why.to_string())
                .await
                .map(Err),
        }
    }

    /// Files the steward's request for a held call, unless something the last look reads no
    /// longer holds in the transaction that files it. Then nothing is filed and why comes back.
    pub(crate) async fn file_held(
        &self,
        agent: &EntityUid,
        call: &Call,
        logged: &Logged,
    ) -> Result<Result<RequestId, String>, StoreError> {
        let mut transaction = approval::filing(&self.pool).await?;
        let proposal = logged.proposal();
        let wait = self.config.approval_wait;
        let id = approval::request_in(&mut transaction, &proposal, wait).await?;
        let subordinate = Subordinate::of(call, &logged.resource);
        let stop = logged.stop();
        if let Err(why) = current(&mut transaction, &self.policies, agent, subordinate, stop).await
        {
            return Ok(Err(why.to_string()));
        }
        transaction.commit().await?;
        Ok(Ok(id))
    }

    /// Logs that the call was overtaken, retires the `doomed` subordinate and gives the reason.
    pub(crate) async fn overtaken(
        &self,
        logged: &Logged,
        claim: Option<RequestId>,
        allowed: Option<&Entry>,
        doomed: Option<&EntityUid>,
        message: String,
    ) -> Result<DenyReason, ServiceError> {
        let reason = DenyReason::Overtaken { message };
        let decision = Decision::Deny(reason.clone());
        if let Err(error) = self.append(logged, claim, allowed, &decision).await {
            // The log's error is the one to report.
            let _ = self.withdraw(doomed).await;
            return Err(error);
        }
        self.withdraw(doomed).await?;
        Ok(reason)
    }
}

/// The earliest of the lease's expiry and those of the acting agent's chain and the
/// subordinate's, or why one of them, or the charter in force, is not current. `stop` is the
/// latest stop when the call was decided.
pub(crate) async fn current(
    connection: &mut PgConnection,
    policies: &Policies,
    agent: &EntityUid,
    subordinate: Subordinate<'_>,
    stop: Option<StopId>,
) -> Result<Holds, RedeemRefusal> {
    let why = |error: StoreError| match error {
        StoreError::Database(_)
        | StoreError::Time
        | StoreError::AgentUid(_)
        | StoreError::KindUnreadable(_) => RedeemRefusal::unreadable(error),
        _ => RedeemRefusal::Agent(error.to_string()),
    };
    let chain = agents::chain(&mut *connection, agent).await.map_err(why)?;
    let mut until = chain.valid_until();
    let subordinate = match subordinate {
        Subordinate::Proposed(resource) => {
            let proposal = agents::proposal(&mut *connection, resource)
                .await
                .map_err(why)?;
            Some(proposal.valid_until())
        }
        Subordinate::Active(resource) => {
            let chain = agents::chain(&mut *connection, resource)
                .await
                .map_err(why)?;
            Some(chain.valid_until())
        }
        Subordinate::None => None,
    };
    if let Some(subordinate) = subordinate {
        until = until.min(subordinate);
    }
    let (record, lease) = charter_and_lease(connection, policies, stop).await?;
    if lease.now >= until {
        let why = "an agent the call depends on has expired".to_owned();
        return Err(RedeemRefusal::Agent(why));
    }
    Ok(Holds {
        until: until.min(lease.expires_at),
        stop: lease.stop,
        record,
        now: lease.now,
    })
}

/// The record of the charter in force and then the lease, or why they no longer allow what was
/// decided under `stop`. The lease is read last, so that nothing that ends it during the other
/// read is missed, and so that its clock also judges any expiry read before this.
async fn charter_and_lease(
    connection: &mut PgConnection,
    policies: &Policies,
    stop: Option<StopId>,
) -> Result<(RecordId, LeaseReading), RedeemRefusal> {
    let record = policies
        .matching(&mut *connection)
        .await
        .map_err(|unmatched| {
            let why = format!("no matching charter is in force: {}", unmatched.why);
            if unmatched.unread {
                RedeemRefusal::Unreadable(why)
            } else {
                RedeemRefusal::Charter(why)
            }
        })?;
    let lease = lease::read(&mut *connection).await;
    match lease.state() {
        LeaseState::Current => {}
        LeaseState::Lapsed => return Err(RedeemRefusal::LeaseLapsed),
        LeaseState::Stopped => return Err(RedeemRefusal::Stopped),
        LeaseState::StopInFlight => {
            return Err(RedeemRefusal::unreadable(StoreError::StopInFlight));
        }
        LeaseState::NeverCheckedIn => return Err(RedeemRefusal::NeverCheckedIn),
        LeaseState::Unreadable(error) => {
            let why = format!("the lease could not be read: {error}");
            return Err(RedeemRefusal::Unreadable(why));
        }
    }
    // A stop that has been resumed since the decision.
    if lease.stop != stop {
        return Err(RedeemRefusal::Stopped);
    }
    Ok((record, lease))
}
