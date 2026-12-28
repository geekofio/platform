//! Builds a context from the JSON an agent sent.

use std::fmt;

use cedar_policy::Context;
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::limits::check_context;
use crate::{DenyReason, MAX_CONTEXT_BYTES, MAX_CONTEXT_DEPTH};

// The record around the context, and the two objects of an `__entity` escape inside the
// deepest value.
const MAX_JSON_NESTING: usize = MAX_CONTEXT_DEPTH + 3;

/// The context in `json`, which is in Cedar's JSON format with no schema, so entities are
/// written with `__entity`. Every key is taken as written.
///
/// A refusal is the reason to deny with. Log it with an empty context.
pub fn context_from_json(json: &[u8]) -> Result<Context, Box<DenyReason>> {
    let nesting = nesting(json);
    if nesting > MAX_JSON_NESTING {
        let depth = nesting - 1;
        return Err(DenyReason::ContextTooDeep { depth }.into());
    }
    if json.len() > MAX_CONTEXT_BYTES {
        let bytes = json.len();
        return Err(DenyReason::ContextTooLarge { bytes }.into());
    }
    let invalid = |message: String| Box::new(DenyReason::InvalidContext { message });
    let value = parse(json).map_err(|error| invalid(error.to_string()))?;
    let context =
        Context::from_json_value(value, None).map_err(|error| invalid(error.to_string()))?;
    check_context(&context)?;
    Ok(context)
}

/// How many arrays and objects are open at the deepest point, found without recursion.
fn nesting(json: &[u8]) -> usize {
    let (mut open, mut deepest) = (0_usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for &byte in json {
        if in_string {
            in_string = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                open += 1;
                deepest = deepest.max(open);
            }
            b']' | b'}' => open = open.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

// `Value`'s own `Deserialize` swaps an object that starts with a key private to `serde_json`
// for the text under it, and Cedar's `from_json_str` goes through it.
fn parse(json: &[u8]) -> Result<Value, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_slice(json);
    let value = Tree.deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

#[derive(Clone, Copy)]
struct Tree;

impl<'de> DeserializeSeed<'de> for Tree {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Tree {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = sequence.next_element_seed(self)? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            // Readers differ on which of two equal keys counts.
            if object.contains_key(&name) {
                return Err(A::Error::custom(format_args!(
                    "the key `{name}` occurs twice"
                )));
            }
            object.insert(name, map.next_value_seed(self)?);
        }
        Ok(Value::Object(object))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every kind of JSON is accepted, so no error asks what was expected.
    #[test]
    fn the_reader_says_it_expects_json() {
        let expected: &dyn serde::de::Expected = &Tree;
        assert_eq!(expected.to_string(), "JSON");
    }
}
