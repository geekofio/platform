//! Sees that the cost of every call reaches someone, whether or not its caller waits for it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::oneshot;

use crate::{ModelError, Reply};

/// What a callback returns to say it has stored what a call cost.
///
/// It exists so that a callback that does nothing with the charge has to say in so many words that
/// it did.
#[must_use]
pub struct Recorded(());

impl Recorded {
    pub fn durably() -> Self {
        Self(())
    }
}

/// A call whose caller stopped waiting before taking its result. The callback that receives it is
/// the only record of that spend: ignoring it loses money.
#[derive(Debug)]
pub struct Abandoned {
    pub model: String,
    /// What to record against the call: its cost if it returned one, the bound if it may have
    /// been billed without saying how much, and otherwise nothing.
    pub charge_micro_usd: u64,
    pub outcome: Result<Reply, ModelError>,
}

pub(crate) type OnAbandoned = Box<dyn FnOnce(Abandoned) -> Recorded + Send>;

pub(crate) fn charge(outcome: &Result<Reply, ModelError>, bound: u64) -> u64 {
    match outcome {
        Ok(reply) => reply.cost.micro_usd,
        Err(ModelError::Unusable { cost, .. } | ModelError::UnsafeToolInput { cost, .. }) => {
            cost.micro_usd
        }
        Err(error) if error.may_have_been_billed() => bound,
        Err(_) => 0,
    }
}

/// A result on its way to the caller. Dropped before the caller takes it, it is reported.
pub(crate) struct Owed {
    on_abandoned: Option<OnAbandoned>,
    model: String,
    bound: u64,
    outcome: Option<Result<Reply, ModelError>>,
}

impl Owed {
    pub(crate) fn take(&mut self) -> Option<Result<Reply, ModelError>> {
        self.outcome.take()
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if let (Some(outcome), Some(on_abandoned)) = (self.outcome.take(), self.on_abandoned.take())
        {
            let Recorded(()) = on_abandoned(Abandoned {
                model: std::mem::take(&mut self.model),
                charge_micro_usd: charge(&outcome, self.bound),
                outcome,
            });
        }
    }
}

/// Held by the task that makes the call.
pub(crate) struct InFlight {
    owing: Option<(oneshot::Sender<Owed>, Owed)>,
    /// Set while a message request may have reached the API and been billed.
    pub(crate) sent: Arc<AtomicBool>,
}

impl InFlight {
    pub(crate) fn new(
        on_abandoned: OnAbandoned,
        model: String,
        bound: u64,
    ) -> (Self, oneshot::Receiver<Owed>) {
        let (sender, receiver) = oneshot::channel();
        let owed = Owed {
            on_abandoned: Some(on_abandoned),
            model,
            bound,
            outcome: None,
        };
        let flight = Self {
            owing: Some((sender, owed)),
            sent: Arc::default(),
        };
        (flight, receiver)
    }

    /// Whether the caller has gone.
    pub(crate) fn abandoned(&self) -> bool {
        self.owing
            .as_ref()
            .is_some_and(|(sender, _)| sender.is_closed())
    }

    pub(crate) fn finish(mut self, outcome: Result<Reply, ModelError>) {
        self.deliver(outcome);
    }

    fn deliver(&mut self, outcome: Result<Reply, ModelError>) {
        if let Some((sender, mut owed)) = self.owing.take() {
            owed.outcome = Some(outcome);
            // A caller that has gone hands it back, and dropping it reports it.
            drop(sender.send(owed));
        }
    }
}

// Reached with a result still owed only if the task is cancelled or panics.
impl Drop for InFlight {
    fn drop(&mut self) {
        let lost = if self.sent.load(Ordering::Relaxed) {
            ModelError::ConnectionLostMayHaveBilled
        } else {
            ModelError::Unreachable
        };
        self.deliver(Err(lost));
    }
}

#[cfg(test)]
mod tests {
    use super::charge;
    use crate::{Cost, ModelError, Usage};

    #[test]
    fn a_known_cost_is_charged_and_an_unknown_one_is_the_bound() {
        let cost = Cost {
            micro_usd: 7,
            upper_estimate: Vec::new(),
        };
        let unusable = ModelError::Unusable {
            cost: cost.clone(),
            usage: Usage::default(),
            request_id: None,
        };
        let unsafe_input = ModelError::UnsafeToolInput {
            cost,
            usage: Usage::default(),
            request_id: None,
        };
        for (error, charged) in [
            (unusable, 7),
            (unsafe_input, 7),
            (ModelError::TimedOutMayHaveBilled, 100),
            (ModelError::CostOverflow, 100),
            (ModelError::TimedOut, 0),
            (ModelError::Unreachable, 0),
        ] {
            assert_eq!(charge(&Err(error.clone()), 100), charged, "{error:?}");
        }
    }
}
