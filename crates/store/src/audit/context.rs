//! The `context` column: a JSON array of `[name, tag, payload]` nodes, each set or record
//! ahead of its members and counting them. No name from a request is a JSON key, and the JSON
//! is two arrays deep however deep the value is.

use std::collections::{BTreeMap, BTreeSet};

use geekofio_audit::ContextValue;
use serde_json::Value;

/// A record member's name, a tag and a scalar or a count of members.
type Node = (Option<String>, String, Value);

pub(super) fn encode(context: &BTreeMap<String, ContextValue>) -> String {
    let mut nodes = vec![node(None, "record", context.len())];
    // Loops rather than recursion, so depth costs no stack. The last pushed is written first.
    let mut pending: Vec<(Option<&str>, &ContextValue)> = Vec::new();
    push_record(&mut pending, context);
    while let Some((name, value)) = pending.pop() {
        nodes.push(match value {
            ContextValue::Bool(value) => node(name, "bool", *value),
            ContextValue::Long(value) => node(name, "long", *value),
            ContextValue::String(value) => node(name, "string", value.as_str()),
            ContextValue::Entity(uid) => node(name, "entity", uid.as_str()),
            ContextValue::Extension(value) => node(name, "extension", value.as_str()),
            ContextValue::Set(items) => {
                pending.extend(items.iter().rev().map(|item| (None, item)));
                node(name, "set", items.len())
            }
            ContextValue::Record(record) => {
                push_record(&mut pending, record);
                node(name, "record", record.len())
            }
        });
    }
    Value::Array(nodes).to_string()
}

fn node(name: Option<&str>, tag: &str, payload: impl Into<Value>) -> Value {
    Value::Array(vec![name.into(), tag.into(), payload.into()])
}

fn push_record<'a>(
    pending: &mut Vec<(Option<&'a str>, &'a ContextValue)>,
    record: &'a BTreeMap<String, ContextValue>,
) {
    let members = record.iter().rev();
    pending.extend(members.map(|(name, value)| (Some(name.as_str()), value)));
}

/// Accepts only the exact text `encode` writes, so no change to the column goes unseen.
pub(super) fn decode(text: &str) -> Option<BTreeMap<String, ContextValue>> {
    let nodes: Vec<Node> = serde_json::from_str(text).ok()?;
    // Read backwards, a set or record finds its members finished, the first one on top.
    let mut built: Vec<(Option<String>, ContextValue)> = Vec::new();
    for (name, tag, payload) in nodes.into_iter().rev() {
        let value = match (tag.as_str(), payload) {
            ("bool", Value::Bool(value)) => ContextValue::Bool(value),
            ("long", Value::Number(value)) => ContextValue::Long(value.as_i64()?),
            ("string", Value::String(value)) => ContextValue::String(value),
            ("entity", Value::String(uid)) => ContextValue::Entity(uid),
            ("extension", Value::String(value)) => ContextValue::Extension(value),
            ("set", count) => ContextValue::Set(set(members(&mut built, &count)?)?),
            ("record", count) => ContextValue::Record(record(members(&mut built, &count)?)?),
            _ => return None,
        };
        built.push((name, value));
    }
    let (Some((None, ContextValue::Record(context))), None) = (built.pop(), built.pop()) else {
        return None;
    };
    (encode(&context) == text).then_some(context)
}

fn members(
    built: &mut Vec<(Option<String>, ContextValue)>,
    count: &Value,
) -> Option<Vec<(Option<String>, ContextValue)>> {
    let count = usize::try_from(count.as_u64()?).ok()?;
    let first = built.len().checked_sub(count)?;
    let mut members = built.split_off(first);
    members.reverse();
    Some(members)
}

fn set(members: Vec<(Option<String>, ContextValue)>) -> Option<BTreeSet<ContextValue>> {
    members
        .into_iter()
        .map(|(name, value)| name.is_none().then_some(value))
        .collect()
}

fn record(members: Vec<(Option<String>, ContextValue)>) -> Option<BTreeMap<String, ContextValue>> {
    members
        .into_iter()
        .map(|(name, value)| Some((name?, value)))
        .collect()
}
