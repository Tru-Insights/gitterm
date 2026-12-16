//! Edit top-level members of a JSON object document in place: changed
//! members are replaced, new ones appended and removed ones cut, while every
//! other member keeps its exact bytes. Shared by the desktop settings writer
//! and the agent's Stage 4 record files (TRU-150).

use std::collections::BTreeMap;

use serde_json::value::RawValue;

/// One top-level change: `Some(json)` replaces or adds the member with that
/// already-encoded value, `None` removes it (absent members are ignored).
pub type Change = (String, Option<String>);

/// Apply `changes` to `original`, which must be a JSON object. Returns the
/// edited document; the caller validates and writes it.
pub fn splice_top_level(original: &str, changes: &[Change]) -> Result<String, String> {
    let parse = |error: serde_json::Error| format!("parse document: {error}");
    let encode = |error: serde_json::Error| format!("encode document: {error}");
    if !original.trim_start().starts_with('{') {
        return Err("document is not a JSON object".into());
    }
    let fields: BTreeMap<String, &RawValue> = serde_json::from_str(original).map_err(parse)?;
    let mut replacements = Vec::new();
    let mut additions = Vec::new();
    let mut removals = Vec::new();
    for (key, value) in changes {
        match (value, fields.get(key)) {
            (Some(value), Some(raw)) => {
                let start = raw.get().as_ptr() as usize - original.as_ptr() as usize;
                replacements.push((start..start + raw.get().len(), value.clone()));
            }
            (Some(value), None) => additions.push(format!(
                "{}: {value}",
                serde_json::to_string(key).map_err(encode)?
            )),
            (None, Some(_)) => removals.push(key.clone()),
            (None, None) => {}
        }
    }
    replacements.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    drop(fields);
    let mut result = original.to_string();
    for (range, value) in replacements {
        result.replace_range(range, &value);
    }
    // Reparse between omissions: adjacent removed members share separators.
    // Removing one at a time keeps every intermediate document valid.
    for key in removals {
        let fields: BTreeMap<String, &RawValue> = serde_json::from_str(&result).map_err(parse)?;
        let raw = fields[&key];
        let start = raw.get().as_ptr() as usize - result.as_ptr() as usize;
        let end = start + raw.get().len();
        let key_end = result[..start].rfind('"').expect("key end");
        let key_start = result[..key_end].rfind('"').expect("key start");
        let next = result[end..]
            .find(|c: char| !c.is_whitespace())
            .map(|n| end + n)
            .unwrap();
        let range = if result.as_bytes()[next] == b',' {
            key_start..next + 1
        } else if let Some(comma) = result[..key_start].rfind(',') {
            comma..end
        } else {
            key_start..end
        };
        result.replace_range(range, "");
    }
    if !additions.is_empty() {
        let end = result.rfind('}').expect("object end");
        let fields: BTreeMap<String, &RawValue> = serde_json::from_str(&result).map_err(parse)?;
        let comma = if fields.is_empty() { "" } else { "," };
        result.insert_str(end, &format!("{comma}\n  {}\n", additions.join(",\n  ")));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untouched_members_keep_their_bytes() {
        let original = "{\n  \"a\":   [1,2],\n  \"b\": {\"x\": 1},\n  \"c\": 3\n}";
        let edited = splice_top_level(
            original,
            &[
                ("b".into(), Some("{\"x\": 2}".into())),
                ("c".into(), None),
                ("d".into(), Some("true".into())),
            ],
        )
        .unwrap();
        assert!(edited.contains("\"a\":   [1,2]"));
        let value: serde_json::Value = serde_json::from_str(&edited).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"a": [1, 2], "b": {"x": 2}, "d": true})
        );
    }

    #[test]
    fn removing_every_member_leaves_an_object() {
        let edited = splice_top_level(
            "{\"a\": 1, \"b\": 2}",
            &[("a".into(), None), ("b".into(), None)],
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&edited).unwrap(),
            serde_json::json!({})
        );
    }
}
