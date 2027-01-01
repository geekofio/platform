//! The pipeline. The order is the point: nothing is permitted, held or claimed unless its
//! decision is already in the log, and nothing is permitted on a lease or agents read
//! before the last write.

use std::time::Duration;

use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{Decision, DenyReason, PolicyFiles};
use geekofio_store::approval::{self, Claim, RequestId};
use geekofio_store::{StoreError, agents, lease};
use sqlx::PgPool;

use crate::admission::Admission;
use crate::call::{action_uid, check_length};
use crate::charter::Policies;
use crate::error::registry;
use crate::flag::{self, flagged};
use crate::logged::{Judged, Logged, Subject, approval_named};
use crate::request::{Asked, Draft, Records, Stage, lapsed};
use crate::{
    ApprovalRefusal, Call, ConstructionError, Outcome, Permit, Refusal, ServiceError, kind,
};

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Creating or funding a subordinate with more than this, in millionths of a US dollar,
    /// needs the steward.
    pub approval_threshold_micros: i64,
    /// How long the steward has to decide a request and the agent to claim it.
    pub approval_wait: Duration,
    /// The connections [`Gateway::act`] may open to hold callers' keys, one for each call it
    /// is running, apart from the gateway's pool. At least
    /// [`MIN_KEY_CONNECTIONS`](crate::MIN_KEY_CONNECTIONS).
    pub key_connections: u32,
}

pub struct Gateway {
    pub(crate) policies: Policies,
    pub(crate) pool: PgPool,
    pub(crate) config: Config,
    pub(crate) admission: Admission,
}

impl Gateway {
    /// Decides by `policies`, which in production are [`PolicyFiles::CARRIED`], and only while
    /// the latest record of the charter in force names their hash.
    ///
    /// Every connection in `pool` must hold the gateway's role. The connections that hold keys
    /// take `pool`'s connect options at the first [`Gateway::act`] and keep them, so a later
    /// change to `pool` does not reach them. While they cannot connect, `act` answers
    /// [`ServiceError::Keys`] and does nothing.
    pub fn new(
        policies: PolicyFiles<'_>,
        pool: PgPool,
        config: Config,
    ) -> Result<Self, ConstructionError> {
        Ok(Self {
            policies: Policies::load(policies)?,
            pool,
            admission: Admission::new(config.key_connections)?,
            config,
        })
    }

    /// Decides what `agent` asks, logs the decision, and permits, holds or refuses it.
    ///
    /// Drive the future to its end. Dropped part way, or cut off from the database, it can
    /// leave any of these:
    /// - a proposed subordinate registered, with no entry in the log
    /// - a `needs_approval` entry with no request in the queue
    /// - a filed request whose id the agent never gets, which the steward may still approve
    /// - an `allow` entry with no permit
    /// - a refused proposal not yet retired
    ///
    /// A held call gets its last look in the transaction that files its request, so that one
    /// refused there is never filed. A stop that commits before the filing has the database
    /// refuse it. That returns [`ServiceError::Approval`] of [`StoreError::Stopped`], after an
    /// `overtaken` entry that cancels the `needs_approval` one, unless the log cannot take it.
    /// A stop that commits between the last look and the filing's commit leaves the call
    /// [`Outcome::Held`] and already ended.
    ///
    /// An `allow` or a `needs_approval` also stays uncancelled when the `overtaken` entry cannot
    /// be written. The log then says more was permitted or filed than was, never less.
    pub async fn call(&self, agent: &EntityUid, call: Call) -> Result<Outcome, ServiceError> {
        let logged = self.decide(agent, &call, Stage::Call).await?;
        let registered = logged.registered.as_ref();
        match &logged.decision {
            Decision::Allow => match self
                .recheck(agent, &call, &logged, None, Some(&logged.entry), registered)
                .await?
            {
                Ok(holds) => Ok(Outcome::Permitted(Permit::new(
                    agent.clone(),
                    call,
                    logged.resource.clone(),
                    &logged.entry,
                    holds,
                ))),
                Err(reason) => Ok(refused(reason)),
            },
            Decision::NeedsApproval => {
                // Nothing is filed for the steward on a lease or agents that no longer hold.
                if let Err(reason) = self
                    .recheck(agent, &call, &logged, None, Some(&logged.entry), registered)
                    .await?
                {
                    return Ok(refused(reason));
                }
                match self.file_held(agent, &call, &logged).await {
                    Ok(Ok(id)) => Ok(Outcome::Held(id)),
                    Ok(Err(message)) => {
                        let cancels = Some(&logged.entry);
                        let overtaken = self.overtaken(&logged, None, cancels, registered, message);
                        overtaken.await.map(refused)
                    }
                    Err(error) => {
                        // The filing error is the one to report.
                        if matches!(error, StoreError::Stopped) {
                            let message = "the steward has stopped the system".to_owned();
                            let decision = Decision::Deny(DenyReason::Overtaken { message });
                            let cancels = Some(&logged.entry);
                            let _ = self.append(&logged, None, cancels, &decision).await;
                        }
                        let _ = self.withdraw(registered).await;
                        Err(ServiceError::Approval(error))
                    }
                }
            }
            Decision::Deny(reason) => {
                self.withdraw(registered).await?;
                Ok(refused(reason.clone()))
            }
        }
    }

    /// Uses the steward's approval of request `id`, which [`Gateway::call`] filed for this
    /// agent and call. Everything is read and decided again first. A call that needs no
    /// approval is refused here, to be asked with [`Gateway::call`].
    ///
    /// A held create that has since become free, through a change of policy or threshold,
    /// cannot be asked that way, because its name is taken. Its approval stays unused, a
    /// steward's refusal of it retires nothing here, and unless the old answer returns, the
    /// proposal stays registered with nothing to start it until it expires.
    ///
    /// The approval is used up before the permit's entry is written, so an error or an
    /// `overtaken` refusal after that spends it and permits nothing: it cannot be claimed
    /// again. Dropped part way, or cut off from the database, a claim can leave any of
    /// these:
    /// - the policies' answer with no entry after it
    /// - a spent approval with no entry naming it
    /// - a spent approval with no permit
    /// - for a create, a proposed subordinate that can then never start
    /// - an `allow` entry with no permit
    /// - a refused, expired or ended proposal not yet retired
    /// - a spent approval, its `allow` entry and any proposal, after a refused redeem
    ///
    /// As on [`Gateway::call`], an `allow` stays uncancelled when the `overtaken` entry
    /// cannot be written.
    pub async fn claim(
        &self,
        agent: &EntityUid,
        call: Call,
        id: RequestId,
    ) -> Result<Outcome, ServiceError> {
        let logged = self.decide(agent, &call, Stage::Claim(id)).await?;
        if let Decision::Deny(reason) = &logged.decision {
            return Ok(refused(reason.clone()));
        }
        // The subordinate that no permit can start once its request is over.
        let held = matches!(call, Call::CreateSubordinate { .. }).then_some(&logged.resource);
        let answered = match approval::claim(&self.pool, id, &logged.proposal()).await {
            Claim::Approved => return self.claimed(agent, call, id, &logged, held).await,
            Claim::Pending => Ok(ApprovalRefusal::Pending),
            Claim::Refused => Ok(ApprovalRefusal::Refused),
            Claim::Expired => Ok(ApprovalRefusal::Expired),
            Claim::AlreadyUsed => Ok(ApprovalRefusal::AlreadyUsed),
            Claim::Ended => Ok(ApprovalRefusal::Ended),
            Claim::Unknown => Ok(ApprovalRefusal::Unknown),
            Claim::Unreadable(error) => Err(error),
        };
        let why = match &answered {
            Ok(refusal) => refusal.to_string(),
            Err(error) => format!("unreadable: {error}"),
        };
        let request = id.0;
        let decision = Decision::Deny(DenyReason::Unclaimed { request, why });
        let appended = self.append(&logged, Some(id), None, &decision).await;
        let ended = matches!(
            answered,
            Ok(ApprovalRefusal::Refused | ApprovalRefusal::Expired | ApprovalRefusal::Ended)
        );
        if let Err(error) = appended {
            if ended {
                // The log's error is the one to report.
                let _ = self.withdraw(held).await;
            }
            return Err(error);
        }
        if ended {
            self.withdraw(held).await?;
        }
        match answered {
            Ok(refusal) => Ok(Outcome::Refused(Refusal::Approval(refusal))),
            Err(error) => Err(ServiceError::Approval(error)),
        }
    }

    /// Logs and permits a claim whose approval has just been used up.
    async fn claimed(
        &self,
        agent: &EntityUid,
        call: Call,
        id: RequestId,
        logged: &Logged,
        held: Option<&EntityUid>,
    ) -> Result<Outcome, ServiceError> {
        let checked = self
            .recheck(agent, &call, logged, Some(id), None, held)
            .await?;
        if let Err(reason) = checked {
            return Ok(refused(reason));
        }
        if let Err(reason) = kind::stands(&self.pool, &call, &logged.resource).await {
            let decision = Decision::Deny(*reason.clone());
            let appended = self.append(logged, Some(id), None, &decision).await;
            // The log's error is the one to report.
            let withdrawn = self.withdraw(held).await;
            appended?;
            withdrawn?;
            return Ok(refused(*reason));
        }
        let entry = match self.append(logged, Some(id), None, &Decision::Allow).await {
            Ok(entry) => entry,
            Err(error) => {
                // The log's error is the one to report.
                let _ = self.withdraw(held).await;
                return Err(error);
            }
        };
        // That write can wait for the log, so everything is read once more.
        match self
            .recheck(agent, &call, logged, Some(id), Some(&entry), held)
            .await?
        {
            Ok(holds) => {
                let resource = logged.resource.clone();
                let permit = Permit::new(agent.clone(), call, resource, &entry, holds);
                Ok(Outcome::Permitted(permit))
            }
            Err(reason) => Ok(refused(reason)),
        }
    }

    /// Judges the call and appends the answer to the log. A refusal met on the way is logged
    /// the same way.
    pub(crate) async fn decide(
        &self,
        agent: &EntityUid,
        call: &Call,
        stage: Stage,
    ) -> Result<Logged, ServiceError> {
        let Judged {
            subject,
            mut record,
            registered,
            decision,
            ..
        } = self.judge(agent, call, stage).await?;
        let decision = match (stage, decision) {
            // Logged as `allow`, it would stand for a permit that no claim gives.
            (Stage::Claim(id), Decision::Allow) => {
                record.push(approval_named(id));
                let why = "the call needs no approval".to_owned();
                Decision::Deny(DenyReason::Unclaimed { request: id.0, why })
            }
            (_, decision) => decision,
        };
        match subject.append(&self.pool, &record, &decision).await {
            Ok(entry) => Ok(Logged::new(subject, record, registered, entry, decision)?),
            Err(error) => {
                // The log's error is the one to report.
                let _ = self.withdraw(registered.as_ref()).await;
                Err(error)
            }
        }
    }

    /// Reads the records and asks the engine. The writes are the expiry sweep and a proposed
    /// subordinate.
    pub(crate) async fn judge(
        &self,
        agent: &EntityUid,
        call: &Call,
        stage: Stage,
    ) -> Result<Judged, ServiceError> {
        let records = self.records();
        let mut draft = Draft {
            chain: Vec::new(),
            record: call.parameters(),
            registered: None,
            wider_kind: false,
            allowance_after: None,
        };
        let asked = records.gather(agent, call, stage, &mut draft).await;
        let reading = lease::read(&self.pool).await;
        // Read again, so that a retirement or an expiry during the other reads is seen.
        let asked = match asked {
            Ok(asked) => agents::chain(&self.pool, agent)
                .await
                .map(|_| asked)
                .map_err(registry),
            Err(reason) => Err(reason),
        };
        if draft.chain.is_empty() {
            draft.chain = self.claimed_chain(agent).await;
        }

        let subject = Subject {
            chain: draft.chain,
            action: action_uid(flag::action(call, draft.wider_kind)).map_err(ServiceError::Name)?,
            resource: call.logged_resource().map_err(ServiceError::Name)?,
            reading,
        };
        let decision = match asked.and_then(entities) {
            Ok((context, entities)) => {
                match self
                    .policies
                    .engine
                    .decide(&subject.request(&context, &entities))
                {
                    // The same refusal, saying whether the lease was read at all.
                    Decision::Deny(DenyReason::LeaseLapsed) => {
                        Decision::Deny(lapsed(&subject.reading))
                    }
                    decided => decided,
                }
            }
            Err(reason) => Decision::Deny(*reason),
        };
        let tier = flag::tier(call, draft.wider_kind);
        // Added once the engine has answered, which takes no such fact.
        draft.record.extend(flag::named(call, draft.wider_kind));
        Ok(Judged {
            decision: flagged(agent, tier, decision),
            subject,
            record: draft.record,
            registered: draft.registered,
            allowance_after: draft.allowance_after,
        })
    }

    pub(crate) fn records(&self) -> Records<'_> {
        Records {
            pool: &self.pool,
            policies: &self.policies,
            approval_threshold_micros: self.config.approval_threshold_micros,
        }
    }

    /// The chain to log when no chain may act: the registry's line, or else the agent the
    /// caller named, if that is short enough to write down.
    pub(crate) async fn claimed_chain(&self, agent: &EntityUid) -> Vec<EntityUid> {
        if check_length(agent).is_err() {
            return Vec::new();
        }
        agents::lineage(&self.pool, agent)
            .await
            .unwrap_or_else(|_| vec![agent.clone()])
    }

    /// Retires a proposed subordinate that must not start.
    pub(crate) async fn withdraw(&self, proposed: Option<&EntityUid>) -> Result<(), ServiceError> {
        let Some(agent) = proposed else {
            return Ok(());
        };
        match agents::retire(&self.pool, agent).await {
            // Another call or claim got there first.
            Ok(()) | Err(StoreError::AgentRetired(_)) => Ok(()),
            Err(error) => Err(ServiceError::Retire(error)),
        }
    }
}

fn refused(reason: DenyReason) -> Outcome {
    Outcome::Refused(Refusal::Denied(reason))
}

fn entities(asked: Asked) -> Result<(Context, Entities), Box<DenyReason>> {
    let entities = Entities::from_entities(asked.entities, None).map_err(|error| {
        let message = error.to_string();
        DenyReason::InvalidEntities { message }
    })?;
    Ok((asked.context, entities))
}
