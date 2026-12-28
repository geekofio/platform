//! The pipeline. The order is the point: nothing is permitted, held or claimed unless its
//! decision is already in the log.

use std::time::{Duration, SystemTime};

use geekofio_audit::Entry;
use geekofio_gateway::cedar_policy::{Context, Entities, EntityUid};
use geekofio_gateway::{ActionRequest, Decision, DenyReason, Engine};
use geekofio_store::approval::{self, Claim, Proposal, RequestId};
use geekofio_store::lease::LeaseReading;
use geekofio_store::{agents, audit, lease};
use sqlx::PgPool;

use crate::call::check_length;
use crate::error::registry;
use crate::request::{Asked, Draft, Records, Stage, to_context};
use crate::{ApprovalRefusal, Call, Outcome, Permit, Refusal, ServiceError};

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Creating or funding a subordinate with more than this needs the steward.
    pub approval_threshold_cents: i64,
    /// How long the steward has to decide a request and the agent to claim it.
    pub approval_wait: Duration,
}

pub struct Gateway {
    engine: Engine,
    pool: PgPool,
    config: Config,
}

/// A decision that is in the log.
struct Logged {
    entry: Entry,
    decision: Decision,
    action: EntityUid,
    resource: EntityUid,
    record: Context,
    registered: Option<EntityUid>,
}

/// What the request the engine judges and the one the log records have in common.
struct Subject<'a> {
    chain: &'a [EntityUid],
    action: &'a EntityUid,
    resource: &'a EntityUid,
    reading: &'a LeaseReading,
}

impl<'a> Subject<'a> {
    fn request(&self, context: &'a Context, entities: &'a Entities) -> ActionRequest<'a> {
        ActionRequest {
            chain: self.chain,
            action: self.action,
            resource: self.resource,
            context,
            entities,
            now: self.reading.now,
            lease_expires_at: self.reading.expires_at,
        }
    }
}

impl Logged {
    fn proposal<'a>(&'a self, chain: &'a [EntityUid]) -> Proposal<'a> {
        Proposal {
            chain,
            action: &self.action,
            resource: &self.resource,
            context: &self.record,
        }
    }
}

impl Gateway {
    /// Every connection in `pool` must hold the gateway's role.
    pub fn new(engine: Engine, pool: PgPool, config: Config) -> Self {
        Self {
            engine,
            pool,
            config,
        }
    }

    /// Decides what `agent` asks, logs the decision, and permits, holds or refuses it.
    ///
    /// Drive the future to its end. Dropped part way, it can leave a proposed subordinate
    /// registered, which only a [`Permit`] may start.
    pub async fn call(&self, agent: &EntityUid, call: Call) -> Result<Outcome, ServiceError> {
        let (chain, logged) = self.decide(agent, &call, Stage::Call).await?;
        match &logged.decision {
            Decision::Allow => Ok(Outcome::Permitted(Permit::new(
                agent.clone(),
                call,
                &logged.entry,
            ))),
            Decision::NeedsApproval => {
                let proposal = logged.proposal(&chain);
                match approval::request(&self.pool, &proposal, self.config.approval_wait).await {
                    Ok(id) => Ok(Outcome::Held(id)),
                    Err(error) => {
                        // The filing error is the one to report.
                        let _ = self.withdraw(logged.registered.as_ref()).await;
                        Err(ServiceError::Approval(error))
                    }
                }
            }
            Decision::Deny(reason) => {
                self.withdraw(logged.registered.as_ref()).await?;
                Ok(Outcome::Refused(Refusal::Denied(reason.clone())))
            }
        }
    }

    /// Uses the steward's approval of request `id`, which [`Gateway::call`] filed for this
    /// agent and call. Everything is read and decided again first.
    pub async fn claim(
        &self,
        agent: &EntityUid,
        call: Call,
        id: RequestId,
    ) -> Result<Outcome, ServiceError> {
        let (chain, logged) = self.decide(agent, &call, Stage::Claim).await?;
        if let Decision::Deny(reason) = &logged.decision {
            return Ok(Outcome::Refused(Refusal::Denied(reason.clone())));
        }
        let refusal = match approval::claim(&self.pool, id, &logged.proposal(&chain)).await {
            Claim::Approved => {
                let permit = Permit::new(agent.clone(), call, &logged.entry);
                return Ok(Outcome::Permitted(permit));
            }
            Claim::Pending => ApprovalRefusal::Pending,
            Claim::Refused => ApprovalRefusal::Refused,
            Claim::Expired => ApprovalRefusal::Expired,
            Claim::AlreadyUsed => ApprovalRefusal::AlreadyUsed,
            Claim::Unknown => ApprovalRefusal::Unknown,
            Claim::Unreadable(error) => ApprovalRefusal::Unreadable(error.to_string()),
        };
        // These two are final, so a subordinate held on this request never starts.
        if matches!(call, Call::CreateSubordinate { .. })
            && matches!(refusal, ApprovalRefusal::Refused | ApprovalRefusal::Expired)
        {
            self.withdraw(Some(&logged.resource)).await?;
        }
        Ok(Outcome::Refused(Refusal::Approval(refusal)))
    }

    /// Reads the records, asks the engine and appends its answer to the log. A refusal
    /// met on the way is logged the same way.
    async fn decide(
        &self,
        agent: &EntityUid,
        call: &Call,
        stage: Stage,
    ) -> Result<(Vec<EntityUid>, Logged), ServiceError> {
        let records = Records {
            pool: &self.pool,
            approval_threshold_cents: self.config.approval_threshold_cents,
        };
        let mut draft = Draft {
            chain: Vec::new(),
            record: call.parameters(),
            registered: None,
        };
        let asked = records.gather(agent, call, stage, &mut draft).await;
        let reading = lease::read(&self.pool).await;
        let asked = match asked {
            Ok(asked) => self.still_acting(agent, reading.now).await.map(|()| asked),
            Err(reason) => Err(reason),
        };
        if draft.chain.is_empty() {
            draft.chain = self.claimed_chain(agent).await;
        }

        let action = call.action_uid().map_err(ServiceError::Name)?;
        let resource = call.logged_resource().map_err(ServiceError::Name)?;
        let record = to_context(draft.record).map_err(ServiceError::Name)?;

        let subject = Subject {
            chain: &draft.chain,
            action: &action,
            resource: &resource,
            reading: &reading,
        };
        let decision = match asked.and_then(entities) {
            Ok((context, entities)) => self.engine.decide(&subject.request(&context, &entities)),
            Err(reason) => Decision::Deny(*reason),
        };
        let none = Entities::empty();
        let appended = audit::append(&self.pool, &subject.request(&record, &none), &decision).await;
        let entry = match appended {
            Ok(entry) => entry,
            Err(error) => {
                // The log's error is the one to report.
                let _ = self.withdraw(draft.registered.as_ref()).await;
                return Err(ServiceError::Log(error));
            }
        };
        let logged = Logged {
            entry,
            decision,
            action,
            resource,
            record,
            registered: draft.registered,
        };
        Ok((draft.chain, logged))
    }

    /// Reads the chain again, last of all, so that a retirement or an expiry during the
    /// other reads is seen.
    async fn still_acting(
        &self,
        agent: &EntityUid,
        now: SystemTime,
    ) -> Result<(), Box<DenyReason>> {
        let chain = agents::chain(&self.pool, agent).await.map_err(registry)?;
        if now >= chain.valid_until() {
            let agent = agent.to_string();
            return Err(DenyReason::ExpiredAgent { agent }.into());
        }
        Ok(())
    }

    /// The chain to log when no chain may act: the registry's line, or else the agent the
    /// caller named, if that is short enough to write down.
    async fn claimed_chain(&self, agent: &EntityUid) -> Vec<EntityUid> {
        if check_length(agent).is_err() {
            return Vec::new();
        }
        agents::lineage(&self.pool, agent)
            .await
            .unwrap_or_else(|_| vec![agent.clone()])
    }

    /// Retires a proposed subordinate that must not start.
    async fn withdraw(&self, proposed: Option<&EntityUid>) -> Result<(), ServiceError> {
        match proposed {
            Some(agent) => agents::retire(&self.pool, agent)
                .await
                .map_err(ServiceError::Retire),
            None => Ok(()),
        }
    }
}

fn entities(asked: Asked) -> Result<(Context, Entities), Box<DenyReason>> {
    let entities = Entities::from_entities(asked.entities, None).map_err(|error| {
        let message = error.to_string();
        DenyReason::InvalidEntities { message }
    })?;
    Ok((asked.context, entities))
}
