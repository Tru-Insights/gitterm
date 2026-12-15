//! Order-preserving JSON comparison for byte goldens that contain
//! `HashMap` fields (`env`, `env_overrides`, `session_commands`). Their
//! iteration order is random per process, so the entries of those maps are
//! sorted; every other object keeps its serialized field order.
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;

const HASH_MAP_FIELDS: [&str; 3] = ["env", "env_overrides", "session_commands"];

#[derive(Debug, PartialEq)]
pub enum Ordered {
    Scalar(serde_json::Value),
    Array(Vec<Ordered>),
    Object(Vec<(String, Ordered)>),
}

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedVisitor;
        impl<'de> Visitor<'de> for OrderedVisitor {
            type Value = Ordered;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }
            fn visit_str<E>(self, v: &str) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(v.into()))
            }
            fn visit_unit<E>(self) -> Result<Ordered, E> {
                Ok(Ordered::Scalar(serde_json::Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Ordered, A::Error> {
                let mut items = vec![];
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Ordered::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered, A::Error> {
                let mut entries: Vec<(String, Ordered)> = vec![];
                while let Some((key, mut value)) = map.next_entry::<String, Ordered>()? {
                    if HASH_MAP_FIELDS.contains(&key.as_str()) {
                        if let Ordered::Object(inner) = &mut value {
                            inner.sort_by(|a, b| a.0.cmp(&b.0));
                        }
                    }
                    entries.push((key, value));
                }
                Ok(Ordered::Object(entries))
            }
        }
        deserializer.deserialize_any(OrderedVisitor)
    }
}

/// `actual` and `expected` hold the same JSON with the same field order,
/// apart from the entry order of the `HashMap` fields above.
pub fn assert_same_json(actual: &[u8], expected: &[u8], label: &str) {
    let actual: Ordered = serde_json::from_slice(actual).unwrap();
    let expected: Ordered = serde_json::from_slice(expected).unwrap();
    assert!(actual == expected, "{label}: JSON or field order differs");
}
