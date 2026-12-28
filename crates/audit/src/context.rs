use std::collections::{BTreeMap, BTreeSet};

use geekofio_gateway::cedar_policy::{Context, EvalResult};

use crate::AuditError;

/// A context value as the log records it. Sets and records have one order.
// The variant order is hashed, because it orders the elements of a set.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContextValue {
    Bool(bool),
    Long(i64),
    String(String),
    /// An entity uid in Cedar's text syntax.
    Entity(String),
    Set(BTreeSet<ContextValue>),
    Record(BTreeMap<String, ContextValue>),
    /// An extension value in Cedar's text syntax.
    Extension(String),
}

impl From<&EvalResult> for ContextValue {
    fn from(value: &EvalResult) -> Self {
        match value {
            EvalResult::Bool(value) => Self::Bool(*value),
            EvalResult::Long(value) => Self::Long(*value),
            EvalResult::String(value) => Self::String(value.clone()),
            EvalResult::EntityUid(uid) => Self::Entity(uid.to_string()),
            EvalResult::Set(set) => Self::Set(set.iter().map(Self::from).collect()),
            EvalResult::Record(record) => Self::Record(
                record
                    .iter()
                    .map(|(name, value)| (name.clone(), Self::from(value)))
                    .collect(),
            ),
            EvalResult::ExtensionValue(value) => Self::Extension(value.clone()),
        }
    }
}

/// A request's context as the log records it.
pub fn record_context(context: &Context) -> Result<BTreeMap<String, ContextValue>, AuditError> {
    context
        .clone()
        .into_iter()
        .map(|(name, _)| match context.get(&name) {
            Some(value) => Ok((name, ContextValue::from(&value))),
            None => Err(AuditError::UnreadableContext { name }),
        })
        .collect()
}
