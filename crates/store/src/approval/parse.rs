//! Reads stored JSON with every object key taken as written. `Value`'s own `Deserialize`
//! swaps an object that starts with a key private to `serde_json` for the text under it.

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

pub(super) fn parse(text: &str) -> Result<Value, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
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
            object.insert(name, map.next_value_seed(self)?);
        }
        Ok(Value::Object(object))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "$serde_json::private::RawValue";

    /// `KEY` in every place an object can have it, next to the same text with another key.
    fn documents(key: &str) -> [String; 6] {
        [
            format!(r#"{{"{key}":"{{\"amount\":1}}"}}"#),
            format!(r#"{{"{key}":"[1]","b":2,"cc":3}}"#),
            format!(r#"{{"a":{{"record":{{"{key}":"2"}}}}}}"#),
            format!(r#"{{"a":[{{"record":{{"{key}":"{{}}"}}}},{{"record":{{"{key}":"x"}}}}]}}"#),
            format!(r#"{{"{key}":7,"b":null,"c":true,"d":-1,"e":1.5,"f":"é"}}"#),
            format!(r#"[{{"{key}":{{"{key}":"3"}}}}]"#),
        ]
    }

    #[test]
    fn no_key_is_read_differently_from_any_other() {
        for (special, plain) in documents(KEY).iter().zip(documents("an ordinary key")) {
            let parsed = parse(special).unwrap();
            let renamed = parsed.to_string().replace(KEY, "an ordinary key");
            assert_eq!(renamed, parse(&plain).unwrap().to_string(), "{special}");
            assert_eq!(parsed.to_string(), *special);
        }
    }

    #[test]
    fn text_after_the_value_and_values_too_deep_are_refused() {
        assert!(parse("{} {}").is_err());
        assert!(parse(&format!("{}{}", "[".repeat(200), "]".repeat(200))).is_err());
    }
}
