//! What a request's digest covers: a domain tag, then each chain element, the action, the
//! resource and the context as JSON with sorted keys. Every string leads with its length
//! and the chain with its count, as big-endian `u64`.

use std::collections::BTreeMap;

use geekofio_gateway::cedar_policy::{Context, EvalResult};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::StoreError;

const DOMAIN: &[u8] = b"geekofio.approval.request.v1\0";

// A stored context has to parse again, and `serde_json` stops at 128 levels of JSON. A
// record takes two.
const MAX_DEPTH: usize = 32;

/// A request as it is stored.
pub(super) struct Rendered {
    pub chain: Vec<String>,
    pub action: String,
    pub resource: String,
    pub context: Value,
}

impl Rendered {
    /// The context as hashed.
    pub(super) fn context_json(&self) -> String {
        sorted(&self.context).to_string()
    }

    pub(super) fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(length(self.chain.len()));
        let context = self.context_json();
        for text in self
            .chain
            .iter()
            .chain([&self.action, &self.resource, &context])
        {
            hash.update(length(text.len()));
            hash.update(text.as_bytes());
        }
        hash.finalize().into()
    }
}

// No Rust target has a `usize` wider than 64 bits.
fn length(length: usize) -> [u8; 8] {
    (length as u64).to_be_bytes()
}

// `serde_json` keeps insertion order if any crate in the build turns `preserve_order` on.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(sorted).collect(),
        Value::Object(map) => {
            let ordered: BTreeMap<_, _> = map.iter().collect();
            Value::Object(
                ordered
                    .into_iter()
                    .map(|(name, value)| (name.clone(), sorted(value)))
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}

/// The context as JSON. A string, number or boolean stands for itself and a set is an
/// array. Entities, records and extension values are objects that name their kind.
pub(super) fn context_value(context: &Context) -> Result<Value, StoreError> {
    let mut record = Map::new();
    for (name, _) in context.clone() {
        let Some(value) = context.get(&name) else {
            return Err(StoreError::Context(name));
        };
        record.insert(name, value_of(&value, 0)?);
    }
    Ok(Value::Object(record))
}

/// `depth` counts the sets and records around `value`.
fn value_of(value: &EvalResult, depth: usize) -> Result<Value, StoreError> {
    let inner = depth + 1;
    if matches!(value, EvalResult::Set(_) | EvalResult::Record(_)) && inner > MAX_DEPTH {
        return Err(StoreError::Depth);
    }
    Ok(match value {
        EvalResult::Bool(value) => Value::from(*value),
        EvalResult::Long(value) => Value::from(*value),
        EvalResult::String(value) => Value::from(value.as_str()),
        EvalResult::EntityUid(uid) => json!({ "entity": uid.to_string() }),
        EvalResult::Set(set) => Value::Array(
            set.iter()
                .map(|item| value_of(item, inner))
                .collect::<Result<_, _>>()?,
        ),
        EvalResult::Record(record) => {
            let fields = record
                .iter()
                .map(|(name, value)| Ok((name.clone(), value_of(value, inner)?)))
                .collect::<Result<Map<_, _>, StoreError>>()?;
            json!({ "record": fields })
        }
        EvalResult::ExtensionValue(value) => json!({ "extension": value }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(chain: &[&str], action: &str, resource: &str, context: &str) -> Rendered {
        Rendered {
            chain: chain.iter().map(|&agent| agent.to_owned()).collect(),
            action: action.to_owned(),
            resource: resource.to_owned(),
            context: serde_json::from_str(context).unwrap(),
        }
    }

    #[test]
    fn the_digest_is_of_the_documented_bytes() {
        let request = rendered(
            &[r#"A::"root""#, r#"A::"worker""#],
            r#"Action::"publish""#,
            r#"Export::"q3""#,
            r#"{"b":{"entity":"A::\"root\""},"a":[1,2]}"#,
        );
        // SHA-256 of those bytes, computed with Python's hashlib.
        let expected = "68aacb04c5e24048e000e039cb2e7dc90adf6a34dbeb97e4ffb0fec3f457d3e0";
        let actual: String = request
            .digest()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn moving_text_between_fields_changes_the_digest() {
        let requests = [
            rendered(&["ab", "c"], "d", "e", "{}"),
            rendered(&["a", "bc"], "d", "e", "{}"),
            rendered(&["ab"], "cd", "e", "{}"),
            rendered(&["ab", "c"], "de", "", "{}"),
            rendered(&["ab", "c", "d"], "e", "", "{}"),
        ];
        let digests: std::collections::HashSet<_> = requests.iter().map(Rendered::digest).collect();
        assert_eq!(digests.len(), requests.len());
    }
}
