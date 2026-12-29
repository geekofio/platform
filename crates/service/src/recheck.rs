//! The last look before a permit, after the last write and with a fresh clock reading.

use std::time::SystemTime;

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_gateway::{Decision, DenyReason};
use geekofio_store::approval::RequestId;
use geekofio_store::lease::LeaseState;
use geekofio_store::stop::StopId;
use geekofio_store::{StoreError, agents, lease};

use crate::logged::Logged;
use crate::{Call, Gateway, ServiceError};

impl Gateway {
    /// Until when a permit for `call` holds, and the latest stop it was decided under. If it holds no longer, that is logged, naming
    /// the `allow` entry it cancels, the `doomed` subordinate is retired and the reason
    /// comes back.
    pub(crate) async fn recheck(
        &self,
        agent: &EntityUid,
        call: &Call,
        logged: &Logged,
        claim: Option<RequestId>,
        allowed: Option<&Entry>,
        doomed: Option<&EntityUid>,
    ) -> Result<Result<(SystemTime, Option<StopId>), DenyReason>, ServiceError> {
        let message = match self.current(agent, call, logged).await {
            Ok(holds) => return Ok(Ok(holds)),
            Err(message) => message,
        };
        let reason = DenyReason::Overtaken { message };
        let decision = Decision::Deny(reason.clone());
        if let Err(error) = self.append(logged, claim, allowed, &decision).await {
            // The log's error is the one to report.
            let _ = self.withdraw(doomed).await;
            return Err(error);
        }
        self.withdraw(doomed).await?;
        Ok(Err(reason))
    }

    /// The earliest of the lease's expiry and those of the acting agent's chain and the
    /// subordinate's, or why one of them is not current.
    async fn current(
        &self,
        agent: &EntityUid,
        call: &Call,
        logged: &Logged,
    ) -> Result<(SystemTime, Option<StopId>), String> {
        let resource = &logged.resource;
        let why = |error: StoreError| error.to_string();
        // One connection for every read, so that no wait for the pool comes between them.
        let mut connection = self.pool.acquire().await.map_err(|e| why(e.into()))?;
        let chain = agents::chain(&mut *connection, agent).await.map_err(why)?;
        let mut until = chain.valid_until();
        let subordinate = match call {
            Call::CreateSubordinate { .. } => {
                let proposal = agents::proposal(&mut *connection, resource)
                    .await
                    .map_err(why)?;
                Some(proposal.valid_until())
            }
            Call::FundSubordinate { .. } | Call::RetireSubordinate { .. } => {
                let chain = agents::chain(&mut *connection, resource)
                    .await
                    .map_err(why)?;
                Some(chain.valid_until())
            }
            _ => None,
        };
        if let Some(subordinate) = subordinate {
            until = until.min(subordinate);
        }
        // The lease is read last, so that its clock also judges the expiries read above.
        let lease = lease::read(&mut *connection).await;
        match lease.state() {
            LeaseState::Current => {}
            LeaseState::Lapsed => return Err("the lease has lapsed".to_owned()),
            LeaseState::Stopped => return Err("the steward has stopped the system".to_owned()),
            LeaseState::NeverCheckedIn => return Err("the steward has never checked in".to_owned()),
            LeaseState::Unreadable(error) => {
                return Err(format!("the lease could not be read: {error}"));
            }
        }
        // A stop that has been resumed since the decision.
        if lease.stop != logged.stop() {
            return Err("the steward has stopped the system".to_owned());
        }
        if lease.now >= until {
            return Err("an agent the call depends on has expired".to_owned());
        }
        Ok((until.min(lease.expires_at), lease.stop))
    }
}
