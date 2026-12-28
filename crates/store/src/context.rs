//! A stored `context` column: a JSON array of `[name, tag, payload]` nodes, each set or record
//! ahead of its members and counting them. No name from a request is a JSON key, and the JSON
//! is two arrays deep however deep the value is.

use std::collections::{BTreeMap, BTreeSet};

use geekofio_audit::ContextValue;
use serde_json::Value;

/// A record member's name, a tag and a scalar or a count of members.
type Node = (Option<String>, String, Value);

pub(crate) fn encode(context: &BTreeMap<String, ContextValue>) -> String {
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
/// Sets and records, the context itself included, nest at most `max_height` high. Comparing,
/// hashing and dropping a value recurse, so a caller bounds what it did not write.
pub(crate) fn decode(text: &str, max_height: usize) -> Option<BTreeMap<String, ContextValue>> {
    let nodes: Vec<Node> = serde_json::from_str(text).ok()?;
    // Read backwards, a set or record finds its members finished, on top of the stack.
    let mut built: Vec<Built> = Vec::new();
    for (name, tag, payload) in nodes.into_iter().rev() {
        let mut height = 0;
        let value = match (tag.as_str(), payload) {
            ("bool", Value::Bool(value)) => ContextValue::Bool(value),
            ("long", Value::Number(value)) => ContextValue::Long(value.as_i64()?),
            ("string", Value::String(value)) => ContextValue::String(value),
            ("entity", Value::String(uid)) => ContextValue::Entity(uid),
            ("extension", Value::String(value)) => ContextValue::Extension(value),
            (tag @ ("set" | "record"), count) => {
                let members = members(&mut built, &count)?;
                height = 1 + members.iter().map(|member| member.2).max().unwrap_or(0);
                if height > max_height {
                    return None;
                }
                if tag == "set" {
                    ContextValue::Set(set(members)?)
                } else {
                    ContextValue::Record(record(members)?)
                }
            }
            _ => return None,
        };
        built.push((name, value, height));
    }
    let (Some((None, ContextValue::Record(context), _)), None) = (built.pop(), built.pop()) else {
        return None;
    };
    (encode(&context) == text).then_some(context)
}

/// A finished value, under its name in a record, with the height of its sets and records.
type Built = (Option<String>, ContextValue, usize);

fn members(built: &mut Vec<Built>, count: &Value) -> Option<Vec<Built>> {
    let count = usize::try_from(count.as_u64()?).ok()?;
    let first = built.len().checked_sub(count)?;
    Some(built.split_off(first))
}

fn set(members: Vec<Built>) -> Option<BTreeSet<ContextValue>> {
    members
        .into_iter()
        .map(|(name, value, _)| name.is_none().then_some(value))
        .collect()
}

fn record(members: Vec<Built>) -> Option<BTreeMap<String, ContextValue>> {
    members
        .into_iter()
        .map(|(name, value, _)| Some((name?, value)))
        .collect()
}
