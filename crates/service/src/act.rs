//! Carries out what it permits. The effect, the log's account of it and the action's end commit
//! together or not at all, and the lease is read after the last of them.
//!
//! Only the steward's approval waits between two transactions. A held action keeps its approval
//! unused until the one that carries it out.

use std::time::Duration;

use geekofio_audit::{Outcome, ReasonCode};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_gateway::{Decision, DenyReason};
use geekofio_store::action::{self, ActionError, ActionId, Begun, Caller, Ending, Key, State};
use geekofio_store::approval::{self, Claim, RequestId, Standing};
use geekofio_store::ledger::LedgerError;
use geekofio_store::{StoreError, Transaction, transaction};

use crate::call::check_actor;
use crate::effect::{Effect, EffectError};
use crate::logged::{Judged, approval_named, completed};
use crate::recheck::{Subordinate, current};
use crate::request::{Stage, to_context};
use crate::{ApprovalRefusal, Call, Gateway, ServiceError, Tier};

/// Another session writing the agent registry turns funding away at once.
const BUSY_PAUSES: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
];

/// What an action has come to. `Done` and `Refused` are final, and the same key gets the same
/// answer again, unless the call is forbidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Acted {
    /// The effect is made. `sequence` is the log's `done` entry.
    Done { sequence: u64 },
    /// Nothing is made yet. The steward has not decided, or has approved and the action cannot
    /// be carried out now. Ask again with the same key.
    Held(RequestId),
    /// Nothing was made. `sequence` is the log's entry that says why.
    Refused { sequence: u64, reason: ReasonCode },
}

/// One action under a caller's key.
#[derive(Clone, Copy)]
struct Acting<'a> {
    id: ActionId,
    agent: &'a EntityUid,
    call: &'a Call,
    /// The request the action was held for.
    held: Option<RequestId>,
}

/// How far a transaction that carries an action out got before its commit.
enum Step {
    Ready(Transaction, u64),
    Overtaken(String),
    Unclaimed(Claim),
}

impl Gateway {
    /// Decides what `agent` asks under `key`, logs it, and carries it out, holds it for the
    /// steward or refuses it. One key has at most one effect.
    ///
    /// A forbidden call is refused, flagged and logged each time it is made, and takes no key.
    /// For any other, a key that another call is acting on, in this process or another, gives
    /// [`ServiceError::InFlight`], and a key that names a different request is a conflict.
    /// Neither is logged.
    ///
    /// Only the three subordinate actions can be carried out. Any other that the policies would
    /// permit or hold is refused as `no_executor`, and nothing is filed for it.
    ///
    /// A held action is carried out by asking again with the same key once the steward has
    /// approved it.
    ///
    /// An error means that nothing may be taken as done. Ask again with the same key to find
    /// out. A create that failed after its name was registered is then refused, the name being
    /// spent.
    pub async fn act(
        &self,
        agent: &EntityUid,
        key: &Key,
        call: Call,
    ) -> Result<Acted, ServiceError> {
        // Neither is recorded under a key: a forbidden call is flagged whatever its key has
        // done, and the action table cannot hold a name that is no agent's.
        if call.tier() == Tier::Forbidden || check_actor(agent).is_err() {
            return self.unkeyed(agent, &call).await;
        }
        let caller = agent.to_string();
        let entered = action::enter(self.locks(), Caller::Agent(&caller), key)
            .await
            .map_err(ServiceError::Action)?
            .ok_or(ServiceError::InFlight)?;
        let acted = self.keyed(agent, &caller, key, &call).await;
        // A release that fails leaves a broken connection, and the right goes with it.
        let _ = entered.release().await;
        acted
    }

    /// Refuses and logs a call that no key is recorded for.
    async fn unkeyed(&self, agent: &EntityUid, call: &Call) -> Result<Acted, ServiceError> {
        let logged = self.decide(agent, call, Stage::Call).await?;
        let outcome = Outcome::from(&logged.decision);
        let (_, reason) = ending(&outcome)?;
        let sequence = logged.entry.sequence;
        Ok(Acted::Refused { sequence, reason })
    }

    /// The call, with the right to act on its key held.
    async fn keyed(
        &self,
        agent: &EntityUid,
        caller: &str,
        key: &Key,
        call: &Call,
    ) -> Result<Acted, ServiceError> {
        let parameters = to_context(call.parameters()).map_err(ServiceError::Name)?;
        let digest = action::digest(call.action(), call.identifier(), &parameters)
            .map_err(ServiceError::Request)?;
        let begun = action::begin(&self.pool, Caller::Agent(caller), key, &digest)
            .await
            .map_err(ServiceError::Action)?;
        let acting = |id, held| Acting {
            id,
            agent,
            call,
            held,
        };
        match begun {
            Begun::New(id) | Begun::Seen(id, State::Begun) => self.first(acting(id, None)).await,
            Begun::Seen(id, State::Held(request)) => {
                self.resume(acting(id, Some(request)), request).await
            }
            Begun::Seen(
                _,
                State::Ended {
                    ending,
                    sequence,
                    result,
                },
            ) => replay(ending, sequence, result.as_deref()),
            // Nothing carried out here is allowed ahead of its effect.
            Begun::Seen(_, State::Allowed { .. }) => {
                Err(ServiceError::Action(ActionError::Unreadable("state")))
            }
        }
    }

    /// An action that has nothing recorded past its key.
    async fn first(&self, acting: Acting<'_>) -> Result<Acted, ServiceError> {
        let judged = self.judge(acting.agent, acting.call, Stage::Call).await?;
        let doomed = judged.registered.as_ref();
        let reason = match (judged.decision.clone(), Effect::of(acting.call)) {
            (Decision::Allow, Some(effect)) => {
                return self.carry_out(acting, judged, effect).await;
            }
            (Decision::NeedsApproval, Some(_)) => return self.hold(acting, &judged).await,
            (Decision::Deny(reason), _) => reason,
            (_, None) => DenyReason::NoExecutor {
                action: acting.call.action().to_owned(),
            },
        };
        self.refuse(acting, &judged, denied(reason), doomed).await
    }

    /// An action held for request `request`.
    async fn resume(&self, acting: Acting<'_>, request: RequestId) -> Result<Acted, ServiceError> {
        let Some(effect) = Effect::of(acting.call) else {
            return Err(ServiceError::Action(ActionError::Unreadable("request")));
        };
        let standing = approval::standing(&self.pool, request)
            .await
            .map_err(ServiceError::Approval)?;
        let over = match standing {
            Standing::Pending => return Ok(Acted::Held(request)),
            Standing::Approved => None,
            Standing::Refused => Some(ApprovalRefusal::Refused),
            Standing::Expired => Some(ApprovalRefusal::Expired),
            Standing::Used => Some(ApprovalRefusal::AlreadyUsed),
            Standing::Ended => Some(ApprovalRefusal::Ended),
        };
        let judged = self
            .judge(acting.agent, acting.call, Stage::Claim(request))
            .await?;
        if let Some(over) = over {
            return self.end_held(acting, judged, request, &over).await;
        }
        if let Decision::Deny(reason) = &judged.decision {
            return self.wait(&judged, request, reason.clone()).await;
        }
        self.carry_out(acting, judged, effect).await
    }

    /// Ends a held action whose approval can no longer be had.
    async fn end_held(
        &self,
        acting: Acting<'_>,
        mut judged: Judged,
        request: RequestId,
        over: &ApprovalRefusal,
    ) -> Result<Acted, ServiceError> {
        judged.record.push(approval_named(request));
        let reason = DenyReason::Unclaimed {
            request: request.0,
            why: over.to_string(),
        };
        // A held create's name was registered by this action and by nothing else.
        let doomed = matches!(acting.call, Call::CreateSubordinate { .. })
            .then(|| judged.subject.resource.clone());
        self.refuse(acting, &judged, denied(reason), doomed.as_ref())
            .await
    }

    /// Logs why an approved action cannot be carried out now, and leaves its approval unused.
    async fn wait(
        &self,
        judged: &Judged,
        request: RequestId,
        reason: DenyReason,
    ) -> Result<Acted, ServiceError> {
        let mut record = judged.record.clone();
        record.push(approval_named(request));
        let decision = Decision::Deny(reason);
        judged
            .subject
            .append(&self.pool, &record, &decision)
            .await?;
        Ok(Acted::Held(request))
    }

    /// Ends an action with nothing made, and then retires `doomed`, the subordinate that was
    /// only proposed for it.
    async fn refuse(
        &self,
        acting: Acting<'_>,
        judged: &Judged,
        outcome: Outcome,
        doomed: Option<&EntityUid>,
    ) -> Result<Acted, ServiceError> {
        match self.write_refusal(acting, judged, &outcome).await {
            Ok(acted) => {
                self.withdraw(doomed).await?;
                Ok(acted)
            }
            Err(error) => {
                // Only this call's own proposal: another may have carried the action out.
                let _ = self.withdraw(judged.registered.as_ref()).await;
                self.or_ended(acting.id, error).await
            }
        }
    }

    async fn write_refusal(
        &self,
        acting: Acting<'_>,
        judged: &Judged,
        outcome: &Outcome,
    ) -> Result<Acted, ServiceError> {
        let (ending, reason) = ending(outcome)?;
        let mut transaction = transaction(&self.pool).await.map_err(ServiceError::Log)?;
        let entry = judged
            .subject
            .append_in(&mut transaction, &judged.record, outcome)
            .await?;
        let sequence = entry.sequence;
        let result = format!("\"{}\"", reason.as_str());
        end(&mut transaction, acting, ending, sequence, Some(&result)).await?;
        transaction.commit().await.map_err(ServiceError::Log)?;
        Ok(Acted::Refused { sequence, reason })
    }

    /// The recorded end of an action that a failed write turns out to have, or `error`.
    async fn or_ended(&self, id: ActionId, error: ServiceError) -> Result<Acted, ServiceError> {
        match action::state(&self.pool, id).await {
            Ok(State::Ended {
                ending,
                sequence,
                result,
            }) => replay(ending, sequence, result.as_deref()),
            _ => Err(error),
        }
    }

    /// Files the request, logs that it waits and records the action as held, together.
    async fn hold(&self, acting: Acting<'_>, judged: &Judged) -> Result<Acted, ServiceError> {
        let doomed = judged.registered.as_ref();
        match self.file(acting, judged).await {
            Ok(Ok((transaction, request))) => match transaction.commit().await {
                Ok(()) => Ok(Acted::Held(request)),
                // The request may have been filed, so its proposal is left alone.
                Err(error) => {
                    self.or_ended(acting.id, ServiceError::Approval(error))
                        .await
                }
            },
            Ok(Err(message)) => {
                let reason = DenyReason::Overtaken { message };
                self.refuse(acting, judged, denied(reason), doomed).await
            }
            Err(error) => {
                // The first error is the one to report.
                let _ = self.withdraw(doomed).await;
                self.or_ended(acting.id, error).await
            }
        }
    }

    /// The transaction [`Gateway::hold`] commits, or why nothing may be filed.
    async fn file(
        &self,
        acting: Acting<'_>,
        judged: &Judged,
    ) -> Result<Result<(Transaction, RequestId), String>, ServiceError> {
        let context = to_context(judged.record.clone()).map_err(ServiceError::Name)?;
        let mut transaction = transaction(&self.pool).await.map_err(ServiceError::Log)?;
        let proposal = judged.proposal(&context);
        let wait = self.config.approval_wait;
        let request = match approval::request_in(&mut transaction, &proposal, wait).await {
            Ok(request) => request,
            Err(StoreError::Stopped) => {
                return Ok(Err("the steward has stopped the system".to_owned()));
            }
            Err(error) => return Err(ServiceError::Approval(error)),
        };
        judged
            .subject
            .append_in(&mut transaction, &judged.record, &Outcome::NeedsApproval)
            .await?;
        action::held_in(&mut transaction, acting.id, request)
            .await
            .map_err(ServiceError::Action)?;
        let subordinate = Subordinate::of(acting.call, &judged.subject.resource);
        let stop = judged.subject.reading.stop;
        let current = current(&mut transaction, acting.agent, subordinate, stop).await;
        Ok(current.map(|_| (transaction, request)))
    }

    /// Makes the effect of an action that is permitted, or approved.
    async fn carry_out(
        &self,
        acting: Acting<'_>,
        mut judged: Judged,
        effect: Effect,
    ) -> Result<Acted, ServiceError> {
        let registered = judged.registered.clone();
        let registered = registered.as_ref();
        // A held create's name was registered by this action and by nothing else.
        let proposed =
            matches!(effect, Effect::Create(_)).then(|| judged.subject.resource.clone());
        let mut pauses = BUSY_PAUSES.into_iter();
        loop {
            match self.make(acting, &judged, effect).await {
                Ok(Step::Ready(transaction, sequence)) => {
                    return match transaction.commit().await {
                        Ok(()) => Ok(Acted::Done { sequence }),
                        // The effect may be made, so nothing is retired.
                        Err(error) => self.or_ended(acting.id, ServiceError::Log(error)).await,
                    };
                }
                Ok(Step::Overtaken(message)) => {
                    let reason = DenyReason::Overtaken { message };
                    return match acting.held {
                        Some(request) => self.wait(&judged, request, reason).await,
                        None => {
                            self.refuse(acting, &judged, denied(reason), registered)
                                .await
                        }
                    };
                }
                Ok(Step::Unclaimed(answer)) => {
                    return self.unclaimed(acting, judged, answer).await;
                }
                Err(ServiceError::Effect(error)) if error.is_busy() => {
                    if let Some(pause) = pauses.next() {
                        tokio::time::sleep(pause).await;
                        continue;
                    }
                    let _ = self.withdraw(registered).await;
                    return self.or_ended(acting.id, ServiceError::Effect(error)).await;
                }
                Err(ServiceError::Effect(error)) if error.is_final() => {
                    if let Some(request) = acting.held {
                        // An approved action waits for money as it does for the lease.
                        if matches!(error, EffectError::Ledger(LedgerError::WouldOverdraw)) {
                            let message = error.to_string();
                            let reason = DenyReason::Overtaken { message };
                            return self.wait(&judged, request, reason).await;
                        }
                        judged.record.push(approval_named(request));
                    }
                    let outcome = Outcome::Failed {
                        reason: ReasonCode::EffectFailed,
                        detail: error.to_string(),
                    };
                    let doomed = proposed.as_ref();
                    return self.refuse(acting, &judged, outcome, doomed).await;
                }
                Err(error) => {
                    // The first error is the one to report.
                    let _ = self.withdraw(registered).await;
                    return self.or_ended(acting.id, error).await;
                }
            }
        }
    }

    /// The approval was not there to use after all.
    async fn unclaimed(
        &self,
        acting: Acting<'_>,
        judged: Judged,
        answer: Claim,
    ) -> Result<Acted, ServiceError> {
        let unreadable = || ServiceError::Action(ActionError::Unreadable("request"));
        let request = acting.held.ok_or_else(unreadable)?;
        let over = match answer {
            Claim::Pending => return Ok(Acted::Held(request)),
            Claim::Unreadable(error) => return Err(ServiceError::Approval(error)),
            Claim::Approved => return Err(unreadable()),
            Claim::Refused => ApprovalRefusal::Refused,
            Claim::Expired => ApprovalRefusal::Expired,
            Claim::AlreadyUsed => ApprovalRefusal::AlreadyUsed,
            Claim::Ended => ApprovalRefusal::Ended,
            Claim::Unknown => ApprovalRefusal::Unknown,
        };
        self.end_held(acting, judged, request, &over).await
    }

    /// The transaction [`Gateway::carry_out`] commits. In it the approval is used, the effect
    /// made, the permission and then the result logged and the action ended, and the lease is
    /// read last.
    async fn make(
        &self,
        acting: Acting<'_>,
        judged: &Judged,
        effect: Effect,
    ) -> Result<Step, ServiceError> {
        let mut transaction = transaction(&self.pool).await.map_err(ServiceError::Log)?;
        let mut record = judged.record.clone();
        if let Some(request) = acting.held {
            let context = to_context(record.clone()).map_err(ServiceError::Name)?;
            let proposal = judged.proposal(&context);
            match approval::claim_in(&mut transaction, request, &proposal).await {
                Claim::Approved => record.push(approval_named(request)),
                answer => return Ok(Step::Unclaimed(answer)),
            }
        }
        let child = &judged.subject.resource;
        effect
            .make(&mut transaction, acting.id, acting.agent, child)
            .await
            .map_err(ServiceError::Effect)?;
        let allow = judged
            .subject
            .append_in(&mut transaction, &record, &Outcome::Allow)
            .await?;
        record.extend(completed(&allow)?);
        let done = judged
            .subject
            .append_in(&mut transaction, &record, &Outcome::Done)
            .await?;
        let sequence = done.sequence;
        end(&mut transaction, acting, Ending::Done, sequence, None).await?;
        let subordinate = effect.leaves(child);
        let stop = judged.subject.reading.stop;
        match current(&mut transaction, acting.agent, subordinate, stop).await {
            Ok(_) => Ok(Step::Ready(transaction, sequence)),
            Err(message) => Ok(Step::Overtaken(message)),
        }
    }
}

/// Ends the action by the way it came: held, or carried through by the call that began it.
async fn end(
    transaction: &mut Transaction,
    acting: Acting<'_>,
    ending: Ending,
    sequence: u64,
    result: Option<&str>,
) -> Result<(), ServiceError> {
    let id = acting.id;
    match acting.held {
        Some(_) => action::end_held_in(transaction, id, ending, sequence, result).await,
        None => action::end_in(transaction, id, ending, sequence, result).await,
    }
    .map_err(ServiceError::Action)
}

fn denied(reason: DenyReason) -> Outcome {
    Outcome::from(&Decision::Deny(reason))
}

/// How an outcome with a reason ends an action.
fn ending(outcome: &Outcome) -> Result<(Ending, ReasonCode), ServiceError> {
    match outcome {
        Outcome::Deny { reason, .. } => Ok((Ending::Refused, *reason)),
        Outcome::Failed { reason, .. } => Ok((Ending::Failed, *reason)),
        _ => Err(ServiceError::Action(ActionError::Unreadable("outcome"))),
    }
}

/// The answer an ended action gave. A refusal's result is its reason as a JSON string.
fn replay(ending: Ending, sequence: u64, result: Option<&str>) -> Result<Acted, ServiceError> {
    if ending == Ending::Done {
        return Ok(Acted::Done { sequence });
    }
    let reason = result
        .and_then(|json| json.strip_prefix('"')?.strip_suffix('"'))
        .and_then(|code| code.parse().ok())
        .ok_or(ServiceError::Action(ActionError::Unreadable("result")))?;
    Ok(Acted::Refused { sequence, reason })
}
