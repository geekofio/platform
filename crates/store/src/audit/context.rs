//! The `context` column: a JSON object whose every value is tagged with its type, so that a
//! string, an entity uid and an extension value with the same text stay apart.

use std::collections::BTreeMap;

use geekofio_audit::ContextValue;
use serde_json::{Map, Value};

pub(super) fn encode(context: &BTreeMap<String, ContextValue>) -> String {
    Value::Object(object(context)).to_string()
}

/// Accepts only the exact text `encode` writes, so no change to the column goes unseen.
pub(super) fn decode(text: &str) -> Option<BTreeMap<String, ContextValue>> {
    let Value::Object(object) = serde_json::from_str(text).ok()? else {
        return None;
    };
    let context = record(object)?;
    (encode(&context) == text).then_some(context)
}

fn object(record: &BTreeMap<String, ContextValue>) -> Map<String, Value> {
    record
        .iter()
        .map(|(name, value)| (name.clone(), tagged(value)))
        .collect()
}

fn tagged(value: &ContextValue) -> Value {
    let (tag, value) = match value {
        ContextValue::Bool(value) => ("bool", Value::from(*value)),
        ContextValue::Long(value) => ("long", Value::from(*value)),
        ContextValue::String(value) => ("string", Value::from(value.as_str())),
        ContextValue::Entity(uid) => ("entity", Value::from(uid.as_str())),
        ContextValue::Set(items) => ("set", items.iter().map(tagged).collect()),
        ContextValue::Record(record) => ("record", Value::Object(object(record))),
        ContextValue::Extension(value) => ("extension", Value::from(value.as_str())),
    };
    Value::Object(Map::from_iter([(tag.to_owned(), value)]))
}

fn record(object: Map<String, Value>) -> Option<BTreeMap<String, ContextValue>> {
    object
        .into_iter()
        .map(|(name, value)| Some((name, untagged(value)?)))
        .collect()
}

fn untagged(value: Value) -> Option<ContextValue> {
    let Value::Object(object) = value else {
        return None;
    };
    let mut fields = object.into_iter();
    let (Some((tag, value)), None) = (fields.next(), fields.next()) else {
        return None;
    };
    match (tag.as_str(), value) {
        ("bool", Value::Bool(value)) => Some(ContextValue::Bool(value)),
        ("long", Value::Number(value)) => value.as_i64().map(ContextValue::Long),
        ("string", Value::String(value)) => Some(ContextValue::String(value)),
        ("entity", Value::String(uid)) => Some(ContextValue::Entity(uid)),
        ("set", Value::Array(items)) => items
            .into_iter()
            .map(untagged)
            .collect::<Option<_>>()
            .map(ContextValue::Set),
        ("record", Value::Object(object)) => record(object).map(ContextValue::Record),
        ("extension", Value::String(value)) => Some(ContextValue::Extension(value)),
        _ => None,
    }
}
