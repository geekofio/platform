use std::collections::VecDeque;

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

/// A head that a later log must begin with. No ordinary anchor is empty, so a [`Head`] of
/// no entries cannot stand in for one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor(Head);

impl Anchor {
    /// Refuses a head that counts no entries.
    pub fn new(head: Head) -> Result<Self, AuditError> {
        if head.count == 0 {
            return Err(AuditError::EmptyAnchor);
        }
        Ok(Self(head))
    }

    /// For a log that has never been anchored. It proves nothing about history: do not use
    /// it when a stored head is missing or unreadable.
    #[must_use]
    pub const fn never_anchored() -> Self {
        Self(Chain::EMPTY.0)
    }
}

/// Checks that `entries` is the whole log that `expected` names, unaltered and in order.
pub fn verify(entries: &[Entry], expected: &Head) -> Result<(), AuditError> {
    let mut chain = Chain::EMPTY;
    for entry in entries {
        chain.push(entry)?;
    }

    let found = chain.0.count;
    if found != expected.count {
        return Err(AuditError::CountMismatch {
            sequence: found.min(expected.count),
            expected: expected.count,
            found,
        });
    }
    if chain.0.hash != expected.hash {
        return Err(AuditError::HeadMismatch {
            sequence: found.saturating_sub(1),
        });
    }
    Ok(())
}

/// Checks that `entries` is a sound log that begins with the one `anchored` names, and
/// returns its head, to be anchored next.
pub fn verify_from(entries: &[Entry], anchored: &Anchor) -> Result<Head, AuditError> {
    Verifier::new(anchored)?.run(entries)
}

/// [`verify_from`] for heads taken at several times, oldest first.
pub fn verify_from_all(entries: &[Entry], anchored: &[Anchor]) -> Result<Head, AuditError> {
    Verifier::with_anchors(anchored)?.run(entries)
}

/// [`verify_from`] for a log too large to hold in memory: push every entry from the first
/// one on, then call [`Verifier::finish`]. After an error it accepts nothing more.
#[derive(Debug)]
#[must_use = "a log is not verified until `finish` returns its head"]
pub struct Verifier {
    chain: Chain,
    /// The anchored heads the log has not reached yet, oldest first.
    pending: VecDeque<Head>,
    failed: Option<AuditError>,
}

impl Verifier {
    pub fn new(anchored: &Anchor) -> Result<Self, AuditError> {
        Self::with_anchors(std::slice::from_ref(anchored))
    }

    /// `anchored` must hold at least one anchor, with counts that never go down.
    /// [`Anchor::never_anchored`] may only be the first.
    pub fn with_anchors(anchored: &[Anchor]) -> Result<Self, AuditError> {
        if anchored.is_empty() {
            return Err(AuditError::NoAnchor);
        }
        let mut earlier = Chain::EMPTY.0;
        for (position, Anchor(head)) in anchored.iter().enumerate() {
            if head.count < earlier.count || (position > 0 && head.count == 0) {
                return Err(AuditError::AnchorOutOfOrder {
                    count: head.count,
                    after: earlier.count,
                });
            }
            if head.count == earlier.count && head.hash != earlier.hash {
                return Err(AuditError::ConflictingAnchors { count: head.count });
            }
            earlier = *head;
        }
        Ok(Self {
            chain: Chain::EMPTY,
            // Every log begins with the empty one.
            pending: anchored
                .iter()
                .map(|anchor| anchor.0)
                .filter(|head| head.count > 0)
                .collect(),
            failed: None,
        })
    }

    pub fn push(&mut self, entry: &Entry) -> Result<(), AuditError> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        self.check(entry)
            .inspect_err(|error| self.failed = Some(error.clone()))
    }

    /// The head of everything pushed, if every anchored head is a prefix of it.
    pub fn finish(self) -> Result<Head, AuditError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        if let Some(anchor) = self.pending.front() {
            return Err(AuditError::Truncated {
                sequence: self.chain.0.count,
                anchored: anchor.count,
            });
        }
        Ok(self.chain.0)
    }

    fn check(&mut self, entry: &Entry) -> Result<(), AuditError> {
        self.chain.push(entry)?;
        while let Some(anchor) = self.pending.front() {
            if anchor.count != self.chain.0.count {
                break;
            }
            if anchor.hash != self.chain.0.hash {
                return Err(AuditError::Rewritten {
                    sequence: entry.sequence,
                });
            }
            self.pending.pop_front();
        }
        Ok(())
    }

    fn run(mut self, entries: &[Entry]) -> Result<Head, AuditError> {
        for entry in entries {
            self.push(entry)?;
        }
        self.finish()
    }
}

/// The head of the sound chain read so far.
#[derive(Debug)]
struct Chain(Head);

impl Chain {
    const EMPTY: Self = Self(Head {
        count: 0,
        hash: [0; 32],
    });

    fn push(&mut self, entry: &Entry) -> Result<(), AuditError> {
        let sequence = self.0.count;
        if entry.sequence != sequence {
            return Err(AuditError::WrongSequence {
                sequence,
                found: entry.sequence,
            });
        }
        if entry.previous_hash != self.0.hash {
            return Err(AuditError::BrokenLink { sequence });
        }
        if entry.computed_hash() != entry.hash {
            return Err(AuditError::AlteredEntry { sequence });
        }
        self.0 = Head {
            count: sequence + 1,
            hash: entry.hash,
        };
        Ok(())
    }
}
