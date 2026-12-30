//! An entry as its row holds it.

use geekofio_audit::{Entry, Outcome};
use geekofio_gateway::MAX_CONTEXT_DEPTH;

use crate::{StoreError, context};

// Every column is optional here, so that a NULL is reported against its entry.
#[derive(sqlx::FromRow)]
pub(super) struct Row {
    pub(super) sequence: Option<i64>,
    time_micros: Option<i64>,
    chain: Option<Vec<Option<String>>>,
    action: Option<String>,
    resource: Option<String>,
    context: Option<String>,
    outcome: Option<String>,
    reason: Option<String>,
    detail: Option<Vec<u8>>,
    previous_hash: Option<Vec<u8>>,
    hash: Option<Vec<u8>>,
}

impl Row {
    /// Rebuilds the entry exactly, or names the column that will not.
    pub(super) fn entry(self) -> Result<Entry, StoreError> {
        let sequence = self.sequence;
        let bad = |column| StoreError::Row { sequence, column };
        let number = |value: Option<i64>, column| {
            value
                .and_then(|value| u64::try_from(value).ok())
                .ok_or_else(|| bad(column))
        };
        let hash = |value: Option<Vec<u8>>, column| {
            value
                .and_then(|value| <[u8; 32]>::try_from(value).ok())
                .ok_or_else(|| bad(column))
        };
        let why = |reason: String, detail: Vec<u8>| {
            Ok::<_, StoreError>((
                reason.parse().map_err(|_| bad("reason"))?,
                String::from_utf8(detail).map_err(|_| bad("detail"))?,
            ))
        };
        let outcome = match (self.outcome.as_deref(), self.reason, self.detail) {
            (Some("allow"), None, None) => Outcome::Allow,
            (Some("needs_approval"), None, None) => Outcome::NeedsApproval,
            (Some("deny"), Some(reason), Some(detail)) => {
                let (reason, detail) = why(reason, detail)?;
                Outcome::Deny { reason, detail }
            }
            (Some("done"), None, None) => Outcome::Done,
            (Some("failed"), Some(reason), Some(detail)) => {
                let (reason, detail) = why(reason, detail)?;
                Outcome::Failed { reason, detail }
            }
            _ => return Err(bad("outcome")),
        };
        Ok(Entry {
            sequence: number(self.sequence, "sequence")?,
            time_micros: number(self.time_micros, "time_micros")?,
            chain: self
                .chain
                .and_then(|chain| chain.into_iter().collect())
                .ok_or_else(|| bad("chain"))?,
            action: self.action.ok_or_else(|| bad("action"))?,
            resource: self.resource.ok_or_else(|| bad("resource"))?,
            context: self
                .context
                // A row can be written past the engine. The context record is one level more.
                .and_then(|text| context::decode(&text, MAX_CONTEXT_DEPTH + 1))
                .ok_or_else(|| bad("context"))?,
            outcome,
            previous_hash: hash(self.previous_hash, "previous_hash")?,
            hash: hash(self.hash, "hash")?,
        })
    }
}

/// The `outcome`, `reason` and `detail` columns.
pub(super) fn outcome_columns(
    outcome: &Outcome,
) -> (&'static str, Option<&'static str>, Option<&[u8]>) {
    match outcome {
        Outcome::Allow => ("allow", None, None),
        Outcome::NeedsApproval => ("needs_approval", None, None),
        Outcome::Deny { reason, detail } => {
            ("deny", Some(reason.as_str()), Some(detail.as_bytes()))
        }
        Outcome::Done => ("done", None, None),
        Outcome::Failed { reason, detail } => {
            ("failed", Some(reason.as_str()), Some(detail.as_bytes()))
        }
    }
}
