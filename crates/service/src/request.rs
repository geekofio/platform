//! Builds a request from a call and the gateway's own records. Nothing an agent says about
//! its parents, its flag or its budget is read.

use geekofio_gateway::DenyReason;
use geekofio_gateway::cedar_policy::{Context, Entity, EntityUid, RestrictedExpression};
use geekofio_store::approval::RequestId;
use geekofio_store::lease::{LeaseReading, LeaseState};
use geekofio_store::ledger::{self, Account};
use geekofio_store::{agents, lease};
use sqlx::PgPool;

use crate::Call;
use crate::call::check_actor;
use crate::charter::Policies;
use crate::error::{ledger as ledger_refusal, registry, registry_refused};

/// Whether a proposed subordinate is registered now or was by the call that is claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Call,
    Claim(RequestId),
}

/// What a request holds, filled in as far as the records could be read.
pub(crate) struct Draft {
    /// From the root agent to the acting agent.
    pub(crate) chain: Vec<EntityUid>,
    /// The call's parameters and what the gateway worked out, for the log and the steward.
    pub(crate) record: Vec<(String, RestrictedExpression)>,
    /// The proposed subordinate this call registered, to be retired if it is refused.
    pub(crate) registered: Option<EntityUid>,
}

/// What the engine is asked about, apart from the lease.
pub(crate) struct Asked {
    pub(crate) context: Context,
    pub(crate) entities: Vec<Entity>,
}

pub(crate) struct Records<'a> {
    pub(crate) pool: &'a PgPool,
    pub(crate) policies: &'a Policies,
    pub(crate) approval_threshold_micros: i64,
}

impl Records<'_> {
    pub(crate) async fn gather(
        &self,
        actor: &EntityUid,
        call: &Call,
        stage: Stage,
        draft: &mut Draft,
    ) -> Result<Asked, Box<DenyReason>> {
        check_actor(actor)?;
        let chain = agents::chain(self.pool, actor).await.map_err(registry)?;
        draft.chain = chain.uids();
        // Ahead of the one write, so that no name is spent without a charter in force.
        let _ = self
            .policies
            .in_force(self.pool)
            .await
            .map_err(|message| DenyReason::NoCharterInForce { message })?;
        let resource = call.resource()?;
        let mut entities = chain.entities().map_err(registry)?;
        let mut context = Vec::new();
        // Each subordinate arm sets it, and refuses when the target is not the actor's child.
        let mut parentage = None;
        match call {
            Call::CreateSubordinate {
                expires_at,
                budget_micros,
                ..
            } => {
                positive(*budget_micros)?;
                if stage == Stage::Call {
                    // A registered name is spent for good, so nothing is written for a
                    // call that the lease or the ledger already refuses.
                    let lease = lease::read(self.pool).await;
                    if lease.now >= lease.expires_at {
                        return Err(lapsed(&lease).into());
                    }
                }
                let (held, flags) = self.budget(actor, *budget_micros).await?;
                context = flags;
                if stage == Stage::Call {
                    let micros = *budget_micros;
                    if micros > held {
                        draft.record.extend(context);
                        return Err(DenyReason::OverBudget { micros, held }.into());
                    }
                    agents::propose_subordinate(self.pool, actor, &resource, *expires_at)
                        .await
                        .map_err(|error| registry_refused(&error))?;
                    draft.registered = Some(resource.clone());
                }
                parentage = Some(self.own_child(actor, &resource, draft).await?);
                let proposal = agents::proposal(self.pool, &resource)
                    .await
                    .map_err(registry)?;
                entities.extend(proposal.entities().map_err(registry)?);
            }
            Call::FundSubordinate { amount_micros, .. } => {
                positive(*amount_micros)?;
                parentage = Some(self.own_child(actor, &resource, draft).await?);
                entities.extend(self.subordinate(&resource).await?);
                context = self.budget(actor, *amount_micros).await?.1;
            }
            Call::RetireSubordinate { .. } => {
                parentage = Some(self.own_child(actor, &resource, draft).await?);
                entities.extend(self.subordinate(&resource).await?);
            }
            Call::ProposeAmendment { .. } => {
                context = call.parameters();
                entities.push(Entity::new_no_attrs(resource, Default::default()));
            }
            _ => entities.push(Entity::new_no_attrs(resource, Default::default())),
        }
        if matches!(
            call,
            Call::CreateSubordinate { .. } | Call::FundSubordinate { .. }
        ) {
            draft.record.extend(context.iter().cloned());
        }
        // For the log and the steward. The schema gives the engine no such key.
        draft.record.extend(parentage);
        Ok(Asked {
            context: to_context(context)?,
            entities,
        })
    }

    /// An active subordinate and all above it.
    async fn subordinate(&self, agent: &EntityUid) -> Result<Vec<Entity>, Box<DenyReason>> {
        let chain = agents::chain(self.pool, agent).await.map_err(registry)?;
        chain.entities().map_err(registry)
    }

    /// What the record says of a target that is the actor's own child. Any other registered
    /// target is written into the record as such and refused, whatever state it is in.
    async fn own_child(
        &self,
        actor: &EntityUid,
        target: &EntityUid,
        draft: &mut Draft,
    ) -> Result<(String, RestrictedExpression), Box<DenyReason>> {
        let line = agents::lineage(self.pool, target).await.map_err(registry)?;
        let is_child = line.iter().rev().nth(1) == Some(actor);
        let flag = (
            "actorIsParent".to_owned(),
            RestrictedExpression::new_bool(is_child),
        );
        if is_child {
            return Ok(flag);
        }
        draft.record.push(flag);
        let agent = target.to_string();
        Err(DenyReason::ForeignSubordinate { agent }.into())
    }

    /// What the actor holds, and the two facts about money, from the ledger and the
    /// configuration.
    async fn budget(
        &self,
        actor: &EntityUid,
        micros: i64,
    ) -> Result<(i64, Vec<(String, RestrictedExpression)>), Box<DenyReason>> {
        let account = actor.to_string();
        let held = ledger::balance(self.pool, Account::Agent(&account))
            .await
            .map_err(|error| ledger_refusal(&error))?;
        let flag = |name: &str, value| (name.to_owned(), RestrictedExpression::new_bool(value));
        let flags = vec![
            flag("withinParentBudget", micros <= held),
            flag(
                "aboveApprovalBudget",
                micros > self.approval_threshold_micros,
            ),
        ];
        Ok((held, flags))
    }
}

/// Why a lease that is not current refuses. A database fault must not read in the log as
/// the steward letting the lease run out.
pub(crate) fn lapsed(lease: &LeaseReading) -> DenyReason {
    match lease.state() {
        LeaseState::Current | LeaseState::Lapsed | LeaseState::NeverCheckedIn => {
            DenyReason::LeaseLapsed
        }
        LeaseState::Stopped => DenyReason::Stopped,
        LeaseState::Unreadable(error) => {
            let message = error.to_string();
            DenyReason::LeaseUnreadable { message }
        }
    }
}

pub(crate) fn to_context(
    pairs: Vec<(String, RestrictedExpression)>,
) -> Result<Context, Box<DenyReason>> {
    Context::from_pairs(pairs).map_err(|error| {
        let message = error.to_string();
        DenyReason::InvalidContext { message }.into()
    })
}

fn positive(micros: i64) -> Result<(), Box<DenyReason>> {
    if micros < 1 {
        return Err(DenyReason::InvalidAmount { micros }.into());
    }
    Ok(())
}
