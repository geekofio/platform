/// Why an entry could not be recorded, or a log failed verification. `sequence` is
/// the position in the log where the problem is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuditError {
    #[error("`{code}` is not a reason code")]
    UnknownReasonCode { code: String },
    #[error("no sequence number follows {sequence}")]
    SequenceOverflow { sequence: u64 },
    #[error("the time of entry {sequence} is before 1970")]
    TimeBeforeEpoch { sequence: u64 },
    #[error("the time of entry {sequence} does not fit in 64 bits of microseconds")]
    TimeOverflow { sequence: u64 },
    #[error("the context value `{name}` cannot be read")]
    UnreadableContext { name: String },
    #[error("entry {sequence} is numbered {found}")]
    WrongSequence { sequence: u64, found: u64 },
    #[error("entry {sequence} does not link to the entry before it")]
    BrokenLink { sequence: u64 },
    #[error("entry {sequence} does not match its hash")]
    AlteredEntry { sequence: u64 },
    #[error("the head counts {expected} entries and the log has {found}, from entry {sequence} on")]
    CountMismatch {
        sequence: u64,
        expected: u64,
        found: u64,
    },
    #[error("entry {sequence} is not the one the head names")]
    HeadMismatch { sequence: u64 },
}
