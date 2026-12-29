//! Sees that the cost of every call reaches someone, whether or not its caller waits for it.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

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
///
/// The callback runs on a runtime worker thread, or inline where the caller drops the future of
/// `complete`, or wherever a runtime that is shutting down drops its tasks. So it:
/// - records the charge durably before it returns;
/// - calls neither `block_on` nor the runtime's blocking functions, and needs no runtime;
/// - takes no lock that a caller may hold while it drops that future;
/// - does not panic. A panic is caught, and the charge is counted in [`Client::unrecorded`] and
///   is otherwise lost.
///
/// The safe shape is to hand the write to a thread of its own over a channel and wait there for
/// its acknowledgement.
///
/// A process that exits or crashes loses the calls in flight. To enforce a hard cap, persist a
/// reservation of [`Client::cost_bound`] before calling `complete`, and settle it afterwards.
/// A reservation that was never settled, after a crash, a restart or a future dropped before its
/// first poll, stays counted as spent: never release it on a timeout or a restart.
/// Settle the reported cost in full even when it is above the reservation, as a fast reply's can
/// be: its price carries the fast factor, and the bound does not.
///
/// [`Client::unrecorded`]: crate::Client::unrecorded
/// [`Client::cost_bound`]: crate::Client::cost_bound
#[derive(Debug)]
pub struct Abandoned {
    pub model: String,
    /// What to record against the call: its cost if it returned one, the bound if it may have
    /// been billed without saying how much, and otherwise nothing.
    pub charge_micro_usd: u64,
    pub outcome: Result<Reply, ModelError>,
}

pub(crate) type OnAbandoned = Box<dyn FnOnce(Abandoned) -> Recorded + Send>;

/// What callbacks that panicked were given to record. Above zero, the ledger is short.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unrecorded {
    pub calls: u64,
    pub micro_usd: u64,
}

pub(crate) type Losses = Arc<Mutex<Unrecorded>>;

/// What to record for a call that ended in `outcome`, where `bound` is what
/// [`Client::cost_bound`](crate::Client::cost_bound) gave for its request.
pub fn charge(outcome: &Result<Reply, ModelError>, bound: u64) -> u64 {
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
    losses: Losses,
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
            let charged = charge(&outcome, self.bound);
            let abandoned = Abandoned {
                model: self.model.clone(),
                charge_micro_usd: charged,
                outcome,
            };
            // A panic here may be a second one, during an unwind, which would end the process.
            let run = AssertUnwindSafe(|| on_abandoned(abandoned));
            if catch_unwind(run).is_err() {
                let mut lost = self.losses.lock().unwrap_or_else(PoisonError::into_inner);
                lost.calls = lost.calls.saturating_add(1);
                lost.micro_usd = lost.micro_usd.saturating_add(charged);
                drop(lost);
                // A subscriber that panics here, during an unwind, would end the process.
                drop(catch_unwind(AssertUnwindSafe(|| {
                    // Numbers and the model's id only: nothing the call said may be logged.
                    tracing::error!(
                        micro_usd = charged,
                        model = %self.model,
                        "a charge was lost because the callback given it panicked"
                    );
                })));
            }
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
        losses: Losses,
        model: String,
        bound: u64,
    ) -> (Self, oneshot::Receiver<Owed>) {
        let (sender, receiver) = oneshot::channel();
        let owed = Owed {
            on_abandoned: Some(on_abandoned),
            losses,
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
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    use super::{InFlight, Losses, Recorded, charge};
    use crate::{Cost, ModelError, Usage};

    /// A call in flight whose callback lists what it is charged.
    fn watched() -> (
        InFlight,
        tokio::sync::oneshot::Receiver<super::Owed>,
        Arc<Mutex<Vec<u64>>>,
    ) {
        let charged = Arc::new(Mutex::new(Vec::new()));
        let seen = charged.clone();
        let on_abandoned = Box::new(move |call: super::Abandoned| {
            seen.lock().unwrap().push(call.charge_micro_usd);
            Recorded::durably()
        });
        let (flight, result) = InFlight::new(on_abandoned, Losses::default(), "m".into(), 100);
        (flight, result, charged)
    }

    /// Every field of every event, as `name=value`.
    #[derive(Clone, Default)]
    struct Events(Arc<Mutex<Vec<Vec<String>>>>);

    struct Fields<'a>(&'a mut Vec<String>);

    impl Visit for Fields<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }

    impl Subscriber for Events {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            assert_eq!(*event.metadata().level(), Level::ERROR);
            let mut fields = Vec::new();
            event.record(&mut Fields(&mut fields));
            fields.sort();
            self.0.lock().unwrap().push(fields);
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    #[test]
    fn a_lost_charge_is_logged_with_its_amount_and_model_and_nothing_else() {
        let events = Events::default();
        let losses = Losses::default();
        let on_abandoned = Box::new(|_| -> Recorded { panic!("what the call said") });
        let (flight, result) = InFlight::new(on_abandoned, losses.clone(), "m".into(), 100);
        tracing::subscriber::with_default(events.clone(), || {
            flight.finish(Err(ModelError::ConnectionLostMayHaveBilled));
            drop(result);
        });
        assert_eq!(losses.lock().unwrap().micro_usd, 100);
        let expected = [
            "message=a charge was lost because the callback given it panicked",
            "micro_usd=100",
            "model=m",
        ];
        assert_eq!(*events.0.lock().unwrap(), [expected]);
    }

    struct Broken;

    impl Subscriber for Broken {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, _: &Event<'_>) {
            panic!("the subscriber is broken");
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    #[test]
    fn a_subscriber_that_panics_does_not_take_the_drop_with_it() {
        let losses = Losses::default();
        let on_abandoned = Box::new(|_| -> Recorded { panic!("the ledger is down") });
        let (flight, result) = InFlight::new(on_abandoned, losses.clone(), "m".into(), 100);
        tracing::subscriber::with_default(Broken, || {
            flight.finish(Err(ModelError::ConnectionLostMayHaveBilled));
            drop(result);
        });
        assert_eq!(losses.lock().unwrap().micro_usd, 100);
    }

    // The window a failed send does not see: the caller leaves with the result already sent.
    #[test]
    fn a_result_dropped_after_it_was_sent_is_charged_once() {
        let (flight, result, charged) = watched();
        flight.finish(Err(ModelError::ConnectionLostMayHaveBilled));
        assert!(charged.lock().unwrap().is_empty());
        drop(result);
        assert_eq!(*charged.lock().unwrap(), [100]);
    }

    #[test]
    fn a_result_that_was_taken_is_charged_to_nobody_else() {
        let (flight, mut result, charged) = watched();
        flight.finish(Err(ModelError::ConnectionLostMayHaveBilled));
        let mut owed = result.try_recv().unwrap();
        let taken = owed.take().unwrap();
        assert_eq!(taken.unwrap_err(), ModelError::ConnectionLostMayHaveBilled);
        drop(owed);
        drop(result);
        assert!(charged.lock().unwrap().is_empty());
    }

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
