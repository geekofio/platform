use crate::{AuditError, Entry};

/// The length and last hash of a log, to be kept where the log's writer cannot change
/// it. A chain alone cannot show that its tail was cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub count: u64,
    /// The last entry's hash, all zero for an empty log.
    pub hash: [u8; 32],
}

impl Head {
    /// The head of the log that ends in `last`, or of the empty log.
    pub fn of(last: Option<&Entry>) -> Result<Self, AuditError> {
        let Some(last) = last else {
            return Ok(Self {
                count: 0,
                hash: [0; 32],
            });
        };
        let count = last
            .sequence
            .checked_add(1)
            .ok_or(AuditError::SequenceOverflow {
                sequence: last.sequence,
            })?;
        Ok(Self {
            count,
            hash: last.hash,
        })
    }
}

/// Checks that `entries` is the whole log that `expected` names, unaltered and in order.
pub fn verify(entries: &[Entry], expected: &Head) -> Result<(), AuditError> {
    let mut found = 0;
    let mut previous_hash = [0; 32];
    for entry in entries {
        let sequence = found;
        if entry.sequence != sequence {
            return Err(AuditError::WrongSequence {
                sequence,
                found: entry.sequence,
            });
        }
        if entry.previous_hash != previous_hash {
            return Err(AuditError::BrokenLink { sequence });
        }
        if entry.computed_hash() != entry.hash {
            return Err(AuditError::AlteredEntry { sequence });
        }
        previous_hash = entry.hash;
        found += 1;
    }

    if found != expected.count {
        return Err(AuditError::CountMismatch {
            sequence: found.min(expected.count),
            expected: expected.count,
            found,
        });
    }
    if previous_hash != expected.hash {
        return Err(AuditError::HeadMismatch {
            sequence: found.saturating_sub(1),
        });
    }
    Ok(())
}
