use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use geekofio_gateway::{ActionRequest, Decision, DenyReason, check_context};

use crate::context::record_context;
use crate::{AuditError, ContextValue, Outcome, ReasonCode, encode};

/// One record in the log. The fields are public so that storage can rebuild an
/// entry, which means an entry is only trustworthy once [`crate::verify`] accepts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Starts at 0.
    pub sequence: u64,
    /// Microseconds since 1970.
    pub time_micros: u64,
    /// Entity uids, ordered from the root agent to the acting agent.
    pub chain: Vec<String>,
    pub action: String,
    pub resource: String,
    pub context: BTreeMap<String, ContextValue>,
    pub outcome: Outcome,
    /// All zero for entry 0.
    pub previous_hash: [u8; 32],
    pub hash: [u8; 32],
}

impl Entry {
    /// Builds the entry that follows `previous`, or the first one. `time` is cut to
    /// whole microseconds.
    pub fn record(
        previous: Option<&Entry>,
        time: SystemTime,
        request: &ActionRequest<'_>,
        decision: &Decision,
    ) -> Result<Self, AuditError> {
        Self::follow(previous, time, request, &Outcome::from(decision))
    }

    /// [`Entry::record`] for any outcome, the ones no decision gives included.
    pub fn follow(
        previous: Option<&Entry>,
        time: SystemTime,
        request: &ActionRequest<'_>,
        outcome: &Outcome,
    ) -> Result<Self, AuditError> {
        let (sequence, previous_hash) = match previous {
            Some(previous) => (
                previous
                    .sequence
                    .checked_add(1)
                    .ok_or(AuditError::SequenceOverflow {
                        sequence: previous.sequence,
                    })?,
                previous.hash,
            ),
            None => (0, [0; 32]),
        };
        let since_epoch = time
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AuditError::TimeBeforeEpoch { sequence })?;
        let time_micros = u64::try_from(since_epoch.as_micros())
            .map_err(|_| AuditError::TimeOverflow { sequence })?;

        // Recording a context recurses, so one past the limits goes in empty, under the
        // denial that says so, and under no other outcome.
        let context = match check_context(request.context) {
            Err(reason) if past_the_limits(&reason) => match outcome {
                Outcome::Deny {
                    reason: ReasonCode::ContextTooDeep | ReasonCode::ContextTooLarge,
                    ..
                } => BTreeMap::new(),
                _ => return Err(AuditError::UnrecordableContext { sequence }),
            },
            _ => record_context(request.context)?,
        };

        let mut entry = Self {
            sequence,
            time_micros,
            chain: request.chain.iter().map(ToString::to_string).collect(),
            action: request.action.to_string(),
            resource: request.resource.to_string(),
            context,
            outcome: outcome.clone(),
            previous_hash,
            hash: [0; 32],
        };
        entry.hash = entry.computed_hash();
        Ok(entry)
    }

    /// The hash of every field but `hash`.
    #[must_use]
    pub fn computed_hash(&self) -> [u8; 32] {
        encode::hash(self)
    }
}

fn past_the_limits(reason: &DenyReason) -> bool {
    matches!(
        reason,
        DenyReason::ContextTooDeep { .. } | DenyReason::ContextTooLarge { .. }
    )
}
