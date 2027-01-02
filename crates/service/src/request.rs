//! Builds a request from a call and the gateway's own records. Nothing an agent says about
//! its parents, its flag or its budget is read.

use geekofio_gateway::DenyReason;
use geekofio_gateway::cedar_policy::{Context, Entity, EntityUid, RestrictedExpression};
use geekofio_store::agents::Chain;
use geekofio_store::approval::{ALLOWANCE_AFTER_MICROS, RequestId};
use geekofio_store::lease::{LeaseReading, LeaseState};
use geekofio_store::ledger::{self, Account, LedgerError};
use geekofio_store::{StoreError, agents, lease};
use sqlx::PgPool;

use crate::call::check_actor;
use crate::charter::Policies;
use crate::error::{ledger as ledger_refusal, registry, registry_refused};
use crate::{BUSY_PAUSES, Call, flag, kind as kinds};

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
    /// Whether the call is about a subordinate of a kind wider than the actor's.
    pub(crate) wider_kind: bool,
    /// The subordinate's monthly allowance if a create or a fund is carried out.
    pub(crate) allowance_after: Option<i64>,
}

/// What the engine is asked about, apart from the lease.
pub(crate) struct Asked {
    pub(crate) context: Context,
    pub(crate) entities: Vec<Entity>,
}

impl Asked {
    /// A call judged by an action that takes no facts.
    fn without_facts(entities: Vec<Entity>) -> Result<Self, Box<DenyReason>> {
        Ok(Self {
            context: Context::empty(),
            entities,
        })
    }
}

fn flag_of(name: &str, value: bool) -> (String, RestrictedExpression) {
    (name.to_owned(), RestrictedExpression::new_bool(value))
}

/// The agent a forbidden action names, which the registry is not asked to hold. One in the
/// acting agent's chain is there already.
fn add_unregistered(entities: &mut Vec<Entity>, agent: &EntityUid) -> Result<(), Box<DenyReason>> {
    if entities.iter().any(|entity| entity.uid() == *agent) {
        return Ok(());
    }
    let flag = flag_of("orchestrator", false);
    let entity =
        Entity::new(agent.clone(), [flag].into(), Default::default()).map_err(|error| {
            let message = error.to_string();
            DenyReason::InvalidEntities { message }
        })?;
    entities.push(entity);
    Ok(())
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
        // Before any budget is read, so that an expired subordinate's money is back.
        // It decides nothing: an expired agent is refused whether or not it has been swept.
        if let Err(error) = agents::retire_expired(self.pool).await {
            tracing::warn!(%error, "expired agents were not retired");
        }
        let read = agents::chain(self.pool, actor).await;
        let funded = self.funded(call).await;
        let below = match &funded {
            Some(read) => read.as_ref().ok().map(Chain::agents),
            None => Some(&[][..]),
        };
        // Ahead of every other refusal, so that a wider kind is flagged whatever else is wrong.
        draft.wider_kind = if let (Ok(chain), Some(below)) = (&read, below) {
            kinds::wider(call, chain.agents(), below)
        } else {
            // The registry keeps the kind of an agent that may no longer act.
            self.wider_kind(actor, call).await.unwrap_or(false)
        };
        let chain = read.map_err(registry)?;
        draft.chain = chain.uids();
        // Ahead of the one write, so that no name is spent without a charter in force.
        let _ = self
            .policies
            .in_force(self.pool)
            .await
            .map_err(|message| DenyReason::NoCharterInForce { message })?;
        let resource = call.resource()?;
        let mut entities = chain.entities().map_err(registry)?;
        kinds::permits(&chain, call.action())?;
        // What the policies are told, besides what is copied into the record as it stands.
        let mut context = Vec::new();
        // Facts the record gets apart from `context`.
        let mut facts = Vec::new();
        // Each subordinate arm sets it, and refuses when the target is not the actor's child.
        let mut parentage = None;
        match call {
            Call::CreateSubordinate {
                expires_at,
                budget_micros,
                kind,
                ..
            } => {
                positive(*budget_micros)?;
                if stage == Stage::Call && !draft.wider_kind {
                    // A registered name is spent for good, so nothing is written for a
                    // call that the lease or the ledger already refuses.
                    let lease = lease::read(self.pool).await;
                    if lease.now >= lease.expires_at {
                        return Err(lapsed(&lease).into());
                    }
                }
                // Before anything is written, so that a wider kind takes no name and reads
                // no budget. The action it becomes takes no facts.
                let within = kinds::within_parent(Some(kind), &chain, draft);
                if !within {
                    add_unregistered(&mut entities, &resource)?;
                    return Asked::without_facts(entities);
                }
                facts.push(("kindWithinParentKind", within));
                let (held, flags) = self.budget(actor, *budget_micros, *budget_micros).await?;
                draft.allowance_after = Some(*budget_micros);
                context = flags;
                if stage == Stage::Call {
                    let micros = *budget_micros;
                    if micros > held {
                        draft.record.extend(context);
                        return Err(DenyReason::OverBudget { micros, held }.into());
                    }
                    agents::propose_subordinate(self.pool, actor, &resource, *expires_at, kind)
                        .await
                        .map_err(|error| registry_refused(&error))?;
                    draft.registered = Some(resource.clone());
                }
                parentage = Some(self.own_child(actor, &resource, draft).await?);
                let proposal = agents::proposal(self.pool, &resource)
                    .await
                    .map_err(registry)?;
                if proposal.kind() != Some(kind) {
                    let other = StoreError::KindDiffers(kind.name().to_owned());
                    return Err(registry_refused(&other));
                }
                entities.extend(proposal.entities().map_err(registry)?);
                let approved = kinds::approved(self.pool, kind, stage, draft).await?;
                facts.push(("kindApproved", approved));
            }
            Call::FundSubordinate { amount_micros, .. } => {
                positive(*amount_micros)?;
                parentage = Some(self.own_child(actor, &resource, draft).await?);
                let child = match funded {
                    Some(read) => read?,
                    None => self.subordinate(&resource).await?,
                };
                entities.extend(child.entities().map_err(registry)?);
                let kind = child.agents().last().map(|agent| &agent.kind);
                let within = kinds::within_parent(kind, &chain, draft);
                let Some(kind) = kind.filter(|_| within) else {
                    return Asked::without_facts(entities);
                };
                facts.push(("kindWithinParentKind", within));
                let approved = kinds::approved(self.pool, kind, stage, draft).await?;
                facts.push(("kindApproved", approved));
                let after = self.allowance_after(&resource, *amount_micros).await?;
                context = self.budget(actor, *amount_micros, after).await?.1;
                draft.allowance_after = Some(after);
            }
            Call::RetireSubordinate { .. } => {
                parentage = Some(self.own_child(actor, &resource, draft).await?);
                let child = self.subordinate(&resource).await?;
                entities.extend(child.entities().map_err(registry)?);
            }
            Call::ProposeAmendment { .. } => {
                // One to the core is judged as the action that takes no layer.
                if flag::action(call, false) == call.action() {
                    context = call.parameters();
                }
                entities.push(Entity::new_no_attrs(resource, Default::default()));
            }
            Call::CreateWiderSubordinate { .. } | Call::FundWiderSubordinate { .. } => {
                add_unregistered(&mut entities, &resource)?;
            }
            _ => entities.push(Entity::new_no_attrs(resource, Default::default())),
        }
        if matches!(
            call,
            Call::CreateSubordinate { .. } | Call::FundSubordinate { .. }
        ) {
            draft.record.extend(context.iter().cloned());
            // Filed with the request, so that an approval is of this allowance and no other.
            draft.record.extend(draft.allowance_after.map(|after| {
                let after = RestrictedExpression::new_long(after);
                (ALLOWANCE_AFTER_MICROS.to_owned(), after)
            }));
        }
        if let Some(parentage) = parentage {
            draft.record.push(parentage.clone());
            context.push(parentage);
        }
        // Added to what is sent only here, as the record has them already.
        context.extend(facts.into_iter().map(|(name, value)| flag_of(name, value)));
        Ok(Asked {
            context: to_context(context)?,
            entities,
        })
    }

    /// [`kinds::wider`] from what the registry holds, whether or not the agents may still
    /// act. An agent it does not hold has no kind to compare.
    pub(crate) async fn wider_kind(
        &self,
        actor: &EntityUid,
        call: &Call,
    ) -> Result<bool, StoreError> {
        let funded = match call {
            Call::CreateSubordinate { .. } => Vec::new(),
            Call::FundSubordinate { .. } => match call.resource() {
                Ok(agent) => agents::registered(self.pool, &agent).await?,
                Err(_) => Vec::new(),
            },
            _ => return Ok(false),
        };
        let line = agents::registered(self.pool, actor).await?;
        Ok(kinds::wider(call, &line, &funded))
    }

    /// The line of the agent a funding call names, and nothing for any other call.
    async fn funded(&self, call: &Call) -> Option<Result<Chain, Box<DenyReason>>> {
        let Call::FundSubordinate { .. } = call else {
            return None;
        };
        Some(match call.resource() {
            Ok(agent) => self.subordinate(&agent).await,
            Err(refusal) => Err(refusal),
        })
    }

    /// An active subordinate and all above it.
    async fn subordinate(&self, agent: &EntityUid) -> Result<Chain, Box<DenyReason>> {
        agents::chain(self.pool, agent).await.map_err(registry)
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
        let flag = flag_of("actorIsParent", is_child);
        if is_child {
            return Ok(flag);
        }
        draft.record.push(flag);
        let agent = target.to_string();
        Err(DenyReason::ForeignSubordinate { agent }.into())
    }

    /// Makes the month's balances if they are due, trying again while another writer is in the
    /// way, since a refusal here ends the action under its key.
    async fn roll(&self) -> Result<(), Box<DenyReason>> {
        let mut pauses = BUSY_PAUSES.into_iter();
        loop {
            match ledger::roll_month(self.pool).await {
                Ok(()) => return Ok(()),
                Err(LedgerError::Busy) => match pauses.next() {
                    Some(pause) => tokio::time::sleep(pause).await,
                    None => return Err(ledger_refusal(&LedgerError::Busy)),
                },
                Err(error) => return Err(ledger_refusal(&error)),
            }
        }
    }

    /// The subordinate's monthly allowance with `micros` added.
    async fn allowance_after(
        &self,
        child: &EntityUid,
        micros: i64,
    ) -> Result<i64, Box<DenyReason>> {
        let before = ledger::allowance(self.pool, &child.to_string())
            .await
            .map_err(|error| ledger_refusal(&error))?;
        Ok(before.saturating_add(micros))
    }

    /// What the actor holds, and the two facts about money, from the ledger and the
    /// configuration. `after` is the subordinate's monthly allowance if the call is made.
    async fn budget(
        &self,
        actor: &EntityUid,
        micros: i64,
        after: i64,
    ) -> Result<(i64, Vec<(String, RestrictedExpression)>), Box<DenyReason>> {
        let account = actor.to_string();
        self.roll().await?;
        let held = ledger::balance(self.pool, Account::Agent(&account))
            .await
            .map_err(|error| ledger_refusal(&error))?;
        let flags = vec![
            flag_of("withinParentBudget", micros <= held),
            flag_of(
                "aboveApprovalBudget",
                after > self.approval_threshold_micros,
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
        // As for a stop that lands mid-call.
        LeaseState::StopInFlight => DenyReason::Overtaken {
            message: StoreError::StopInFlight.to_string(),
        },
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
