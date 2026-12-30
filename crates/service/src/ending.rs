//! How an action under a key ends with nothing made, and how an ended one is answered.

use geekofio_audit::{Outcome, ReasonCode};
use geekofio_gateway::cedar_policy::EntityUid;
use geekofio_gateway::{Decision, DenyReason};
use geekofio_store::action::{self, ActionError, ActionId, Ending, State};
use geekofio_store::{Transaction, transaction};

use crate::act::Acting;
use crate::logged::Judged;
use crate::{Acted, Gateway, ServiceError};

impl Gateway {
    /// Ends an action with nothing made, and then retires `doomed`, the subordinate that was
    /// only proposed for it.
    pub(crate) async fn refuse(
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
        let (ending, reason) = ended_as(outcome)?;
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
    pub(crate) async fn or_ended(
        &self,
        id: ActionId,
        error: ServiceError,
    ) -> Result<Acted, ServiceError> {
        match action::state(&self.pool, id).await {
            Ok(State::Ended {
                ending,
                sequence,
                result,
            }) => replay(ending, sequence, result.as_deref()),
            _ => Err(error),
        }
    }
}

/// Ends the action by the way it came: held, or carried through by the call that began it.
pub(crate) async fn end(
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

pub(crate) fn denied(reason: DenyReason) -> Outcome {
    Outcome::from(&Decision::Deny(reason))
}

/// How an outcome with a reason ends an action.
pub(crate) fn ended_as(outcome: &Outcome) -> Result<(Ending, ReasonCode), ServiceError> {
    match outcome {
        Outcome::Deny { reason, .. } => Ok((Ending::Refused, *reason)),
        Outcome::Failed { reason, .. } => Ok((Ending::Failed, *reason)),
        _ => Err(ServiceError::Action(ActionError::Unreadable("outcome"))),
    }
}

/// The answer an ended action gave. A refusal's result is its reason as a JSON string.
pub(crate) fn replay(
    ending: Ending,
    sequence: u64,
    result: Option<&str>,
) -> Result<Acted, ServiceError> {
    if ending == Ending::Done {
        return Ok(Acted::Done { sequence });
    }
    let reason = result
        .and_then(|json| json.strip_prefix('"')?.strip_suffix('"'))
        .and_then(|code| code.parse().ok())
        .ok_or(ServiceError::Action(ActionError::Unreadable("result")))?;
    Ok(Acted::Refused { sequence, reason })
}
