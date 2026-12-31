//! A stored `context` column: a JSON array of `[name, tag, payload]` nodes, each set or record
//! ahead of its members and counting them. No name from a request is a JSON key, and the JSON
//! is two arrays deep however deep the value is.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use geekofio_audit::ContextValue;
use serde::de::{Deserialize, Deserializer, Error, Visitor};
use serde_json::Value;

/// A record member's name, a tag and a scalar or a count of members.
type Node = (Option<String>, String, Payload);

// It has no object form, so no key that `serde_json` treats as its own is ever read.
enum Payload {
    Bool(bool),
    Integer(i64),
    Text(String),
}

impl<'de> Deserialize<'de> for Payload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PayloadVisitor)
    }
}

struct PayloadVisitor;

impl Visitor<'_> for PayloadVisitor {
    type Value = Payload;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a boolean, an integer or a string")
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<Payload, E> {
        Ok(Payload::Bool(value))
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<Payload, E> {
        Ok(Payload::Integer(value))
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<Payload, E> {
        i64::try_from(value)
            .map(Payload::Integer)
            .map_err(E::custom)
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Payload, E> {
        Ok(Payload::Text(value.to_owned()))
    }
}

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
            ("bool", Payload::Bool(value)) => ContextValue::Bool(value),
            ("long", Payload::Integer(value)) => ContextValue::Long(value),
            ("string", Payload::Text(value)) => ContextValue::String(value),
            ("entity", Payload::Text(uid)) => ContextValue::Entity(uid),
            ("extension", Payload::Text(value)) => ContextValue::Extension(value),
            (tag @ ("set" | "record"), Payload::Integer(count)) => {
                let members = members(&mut built, count)?;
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

fn members(built: &mut Vec<Built>, count: i64) -> Option<Vec<Built>> {
    let count = usize::try_from(count).ok()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_is_a_boolean_an_integer_or_a_string() {
        let node = |payload: &str| {
            serde_json::from_str::<Node>(&format!(r#"[null,"long",{payload}]"#)).is_ok()
        };
        for payload in ["true", "-1", "9223372036854775807", r#""1""#] {
            assert!(node(payload), "{payload}");
        }
        for payload in [
            r#"{"$serde_json::private::RawValue":"1"}"#,
            r#"{"a":1}"#,
            "[1]",
            "null",
            "1.0",
            "9223372036854775808",
        ] {
            assert!(!node(payload), "{payload}");
        }
    }

    #[test]
    fn a_payload_of_another_type_says_what_was_expected() {
        for payload in ["null", "1.0", "[1]", r#"{"a":1}"#] {
            let json = format!(r#"[null,"long",{payload}]"#);
            let error = serde_json::from_str::<Node>(&json).err().unwrap();
            assert!(
                error
                    .to_string()
                    .contains("a boolean, an integer or a string"),
                "{payload}: {error}"
            );
        }
    }

    #[test]
    fn the_ends_of_a_long_read_back() {
        let context: BTreeMap<_, _> = [i64::MIN, -1, i64::MAX]
            .map(|long| (long.to_string(), ContextValue::Long(long)))
            .into();
        assert_eq!(decode(&encode(&context), 1), Some(context));
    }

    // The engine refuses such a context, and the column's format does not depend on that.
    #[test]
    fn a_context_far_deeper_than_json_parsers_go_round_trips() {
        // The type itself recurses, and needs more than a test thread's stack.
        let deep = || {
            let value = (0..1000).fold(ContextValue::Long(1), |inner, level| match level % 2 {
                0 => ContextValue::Set([inner].into()),
                _ => ContextValue::Record([("a".to_owned(), inner)].into()),
            });
            let context = BTreeMap::from([("deep".to_owned(), value)]);
            assert_eq!(decode(&encode(&context), usize::MAX), Some(context));
        };
        let thread = std::thread::Builder::new().stack_size(64 << 20);
        thread.spawn(deep).unwrap().join().unwrap();
    }
}
