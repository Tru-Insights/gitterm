//! A Stage 4 record file: one JSON object whose top-level members are
//! named groups (host settings groups, or the fields of one presentation
//! shard), plus a reserved `$stage4` member with revisions.
//!
//! A patch rewrites only the changed groups and the revision member: every
//! other member keeps its exact bytes (`json_splice`). Keys the import did
//! not classify live in `$extra` maps inside the object that held them; they
//! are kept through every patch and never projected to a client.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gitterm_core::json_splice::splice_top_level;
use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::agentd::state_handoff::{self, HandoffError};

/// The revision member.
pub const META_KEY: &str = "$stage4";
/// Unclassified keys of the object that holds this member.
pub const EXTRA_KEY: &str = "$extra";
pub const RECORD_SCHEMA: u32 = 1;
/// A record file above this size is refused, never written.
pub const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_GROUP_NAME: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Meta {
    schema: u32,
    revision: u64,
    #[serde(default)]
    revisions: BTreeMap<String, u64>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

/// One group as a client sees it: `$extra` maps removed.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    pub revision: u64,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupPatch {
    pub group: String,
    /// The group revision the client last saw; 0 for a group it has not
    /// seen (a new group).
    pub expected_revision: u64,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PatchError {
    /// A group moved on; these are the current groups the patch named.
    Conflict(Vec<Group>),
    Invalid(String),
    Store(HandoffError),
}

impl From<HandoffError> for PatchError {
    fn from(error: HandoffError) -> Self {
        Self::Store(error)
    }
}

#[derive(Debug, Clone)]
pub struct RecordFile {
    path: PathBuf,
    text: String,
    meta: Meta,
    groups: BTreeMap<String, Value>,
}

fn invalid(path: &Path, message: impl std::fmt::Display) -> HandoffError {
    HandoffError::Invalid(format!("{}: {message}", path.display()))
}

impl RecordFile {
    /// Load `name` in the lock's root. A missing file is an empty record.
    pub fn load(lock: &StateLock, name: &str) -> Result<Self, HandoffError> {
        let path = lock.root().join(name);
        match state_handoff::read_source_file(&path)? {
            Some((bytes, _)) => {
                let text = String::from_utf8(bytes).map_err(|_| invalid(&path, "not UTF-8"))?;
                Self::parse(path, text)
            }
            None => Ok(Self::empty(path)),
        }
    }

    pub fn empty(path: PathBuf) -> Self {
        Self {
            path,
            text: "{}".into(),
            meta: Meta {
                schema: RECORD_SCHEMA,
                ..Meta::default()
            },
            groups: BTreeMap::new(),
        }
    }

    /// Decode a record document (also used by imports before staging).
    pub fn parse(path: PathBuf, text: String) -> Result<Self, HandoffError> {
        let mut members: Map<String, Value> = serde_json::from_str(&text)
            .map_err(|error| state_handoff::decode_error(&path, &error))?;
        let meta = match members.remove(META_KEY) {
            Some(meta) => serde_json::from_value::<Meta>(meta)
                .map_err(|error| invalid(&path, format!("revision member: {error}")))?,
            None => Meta {
                schema: RECORD_SCHEMA,
                ..Meta::default()
            },
        };
        if meta.schema != RECORD_SCHEMA {
            return Err(invalid(
                &path,
                format!("unsupported record schema {}", meta.schema),
            ));
        }
        Ok(Self {
            path,
            text,
            meta,
            groups: members.into_iter().collect(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A fresh record holding `groups` exactly as an import classified them
    /// (`$extra` maps included), every group at revision 1. Group names are
    /// the import's own: top-level settings keys, or `$extra`.
    pub fn import(path: PathBuf, groups: &BTreeMap<String, Value>) -> Result<Self, HandoffError> {
        let meta = Meta {
            schema: RECORD_SCHEMA,
            revision: 1,
            revisions: groups.keys().map(|name| (name.clone(), 1)).collect(),
            extra: Map::new(),
        };
        let mut document = Map::new();
        document.insert(
            META_KEY.to_owned(),
            serde_json::to_value(&meta).map_err(|error| invalid(&path, error))?,
        );
        for (name, value) in groups {
            if name == META_KEY {
                return Err(invalid(&path, "an import group uses the revision key"));
            }
            document.insert(name.clone(), value.clone());
        }
        let text = serde_json::to_string_pretty(&Value::Object(document))
            .map_err(|error| invalid(&path, error))?;
        if text.len() > MAX_FILE_BYTES {
            return Err(invalid(
                &path,
                format!(
                    "{} bytes is above the {MAX_FILE_BYTES} byte limit",
                    text.len()
                ),
            ));
        }
        Self::parse(path, text)
    }

    pub fn revision(&self) -> u64 {
        self.meta.revision
    }

    /// The document bytes as they are on disk (or would be once staged).
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Every group, projected for a client.
    pub fn groups(&self) -> Vec<Group> {
        self.groups
            .keys()
            .filter(|name| !name.starts_with('$'))
            .filter_map(|name| self.group(name))
            .collect()
    }

    /// One group, projected for a client.
    pub fn group(&self, name: &str) -> Option<Group> {
        let value = self.groups.get(name)?;
        Some(Group {
            name: name.to_owned(),
            revision: self.meta.revisions.get(name).copied().unwrap_or(0),
            value: project(value),
        })
    }

    /// A group with its `$extra` maps, for agent-internal readers.
    pub fn raw_group(&self, name: &str) -> Option<&Value> {
        self.groups.get(name)
    }

    /// Apply `patches` in memory and return the new document without
    /// writing it. Every expected revision must match.
    pub fn apply(&self, patches: &[GroupPatch]) -> Result<RecordFile, PatchError> {
        let mut conflicts = Vec::new();
        for patch in patches {
            validate_name(&patch.group)?;
            if contains_reserved(&patch.value) {
                return Err(PatchError::Invalid(format!(
                    "group {} uses the reserved key {EXTRA_KEY}",
                    patch.group
                )));
            }
            let current = self.meta.revisions.get(&patch.group).copied().unwrap_or(0);
            if current != patch.expected_revision {
                conflicts.push(self.group(&patch.group).unwrap_or(Group {
                    name: patch.group.clone(),
                    revision: current,
                    value: Value::Null,
                }));
            }
        }
        if !conflicts.is_empty() {
            return Err(PatchError::Conflict(conflicts));
        }
        let mut next = self.clone();
        next.meta.revision += 1;
        let revision = next.meta.revision;
        let mut changes = Vec::new();
        for patch in patches {
            let mut value = patch.value.clone();
            if let Some(old) = self.groups.get(&patch.group) {
                restore_extra(old, &mut value);
            }
            next.meta.revisions.insert(patch.group.clone(), revision);
            let encoded = serde_json::to_string_pretty(&value)
                .map_err(|error| PatchError::Invalid(format!("encode {}: {error}", patch.group)))?;
            changes.push((patch.group.clone(), Some(encoded)));
            next.groups.insert(patch.group.clone(), value);
        }
        let meta = serde_json::to_string(&next.meta)
            .map_err(|error| PatchError::Invalid(format!("encode revisions: {error}")))?;
        changes.push((META_KEY.to_owned(), Some(meta)));
        next.text = splice_top_level(&self.text, &changes)
            .map_err(|error| PatchError::Store(invalid(&self.path, error)))?;
        if next.text.len() > MAX_FILE_BYTES {
            return Err(PatchError::Invalid(format!(
                "{} would be {} bytes, above the {MAX_FILE_BYTES} byte limit",
                self.path.display(),
                next.text.len()
            )));
        }
        // The assembled document must decode to what memory holds.
        let check = RecordFile::parse(self.path.clone(), next.text.clone())?;
        if check.groups != next.groups || check.meta != next.meta {
            return Err(PatchError::Store(invalid(
                &self.path,
                "edited document does not round-trip",
            )));
        }
        Ok(next)
    }

    /// Apply and write `patches`; memory changes only after the write.
    /// Returns the patched groups.
    pub fn patch(
        &mut self,
        lock: &StateLock,
        patches: &[GroupPatch],
    ) -> Result<Vec<Group>, PatchError> {
        let next = self.apply(patches)?;
        state_handoff::persist_bytes(lock, &self.path, next.text.as_bytes())?;
        *self = next;
        Ok(patches
            .iter()
            .filter_map(|patch| self.group(&patch.group))
            .collect())
    }
}

fn validate_name(name: &str) -> Result<(), PatchError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_GROUP_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(PatchError::Invalid(format!("invalid group name {name:?}")))
    }
}

fn contains_reserved(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key(EXTRA_KEY)
                || map.contains_key(META_KEY)
                || map.values().any(contains_reserved)
        }
        Value::Array(items) => items.iter().any(contains_reserved),
        _ => false,
    }
}

/// `value` without any `$extra` member, at any depth.
pub fn project(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != EXTRA_KEY)
                .map(|(key, value)| (key.clone(), project(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(project).collect()),
        other => other.clone(),
    }
}

/// Put back the `$extra` maps of `old` into the matching objects of `new`:
/// objects by key, arrays by position.
pub fn restore_extra(old: &Value, new: &mut Value) {
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => {
            if let Some(extra) = old.get(EXTRA_KEY) {
                new.insert(EXTRA_KEY.to_owned(), extra.clone());
            }
            for (key, value) in new.iter_mut() {
                if let Some(previous) = old.get(key) {
                    restore_extra(previous, value);
                }
            }
        }
        (Value::Array(old), Value::Array(new)) => {
            for (previous, value) in old.iter().zip(new.iter_mut()) {
                restore_extra(previous, value);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn writer(root: &Path) -> StateLock {
        StateLock::acquire_named_in_existing_root(root, ".stage4-state.lock").unwrap()
    }

    #[test]
    fn store_preserves_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let lock = writer(dir.path());
        let original = json!({
            "$stage4": {"schema": 1, "revision": 3, "revisions": {"chat": 3, "editor": 2},
                        "future_meta": true},
            "chat": {"default_model": "opus", "$extra": {"future_chat": [1, 2]},
                     "last": {"model": "sonnet", "$extra": {"nested": "kept"}}},
            "editor": {"kind": "zed"},
            "$extra": {"unknown_top_level": {"a": 1}},
        });
        std::fs::write(
            dir.path().join("host-settings.json"),
            serde_json::to_string_pretty(&original).unwrap(),
        )
        .unwrap();
        let mut record = RecordFile::load(&lock, "host-settings.json").unwrap();
        // Unknown keys are never projected.
        let chat = record.group("chat").unwrap();
        assert_eq!(chat.revision, 3);
        assert_eq!(
            chat.value,
            json!({"default_model": "opus", "last": {"model": "sonnet"}})
        );
        assert!(record
            .groups()
            .iter()
            .all(|group| !group.name.starts_with('$')));
        // A client patch without them keeps them.
        record
            .patch(
                &lock,
                &[GroupPatch {
                    group: "chat".into(),
                    expected_revision: 3,
                    value: json!({"default_model": "fable", "last": {"model": "haiku"}}),
                }],
            )
            .unwrap();
        let saved: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("host-settings.json")).unwrap())
                .unwrap();
        assert_eq!(saved["chat"]["$extra"], json!({"future_chat": [1, 2]}));
        assert_eq!(saved["chat"]["last"]["$extra"], json!({"nested": "kept"}));
        assert_eq!(saved["chat"]["default_model"], "fable");
        assert_eq!(saved["$extra"], json!({"unknown_top_level": {"a": 1}}));
        assert_eq!(saved["$stage4"]["future_meta"], true);
        assert_eq!(saved["$stage4"]["revisions"]["chat"], 4);
        assert_eq!(saved["$stage4"]["revisions"]["editor"], 2);
        // And it reloads the same.
        let reloaded = RecordFile::load(&lock, "host-settings.json").unwrap();
        assert_eq!(reloaded.groups(), record.groups());
        assert_eq!(reloaded.raw_group("chat"), record.raw_group("chat"));
    }

    #[test]
    fn shard_write_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let lock = writer(dir.path());
        let original = "{\n  \"$stage4\": {\"schema\":1,\"revision\":1,\"revisions\":{\"chat\":1,\"review\":1}},\n  \"chat\": {\"default_model\":   \"opus\"},\n  \"review\": {  \"default_reviewer\" : \"codex\" }\n}";
        std::fs::write(dir.path().join("host-settings.json"), original).unwrap();
        std::fs::write(dir.path().join("other.json"), "untouched").unwrap();
        let mut record = RecordFile::load(&lock, "host-settings.json").unwrap();
        record
            .patch(
                &lock,
                &[GroupPatch {
                    group: "chat".into(),
                    expected_revision: 1,
                    value: json!({"default_model": "fable"}),
                }],
            )
            .unwrap();
        let saved = std::fs::read_to_string(dir.path().join("host-settings.json")).unwrap();
        // The untouched group keeps its exact bytes.
        assert!(saved.contains("\"review\": {  \"default_reviewer\" : \"codex\" }"));
        assert!(!saved.contains("\"opus\""));
        // Only that file was written: no other file appears or changes.
        let mut names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![".stage4-state.lock", "host-settings.json", "other.json"]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("other.json")).unwrap(),
            "untouched"
        );
    }

    #[test]
    fn stale_revision_conflicts_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let lock = writer(dir.path());
        let mut record = RecordFile::load(&lock, "host-settings.json").unwrap();
        record
            .patch(
                &lock,
                &[GroupPatch {
                    group: "chat".into(),
                    expected_revision: 0,
                    value: json!({"a": 1}),
                }],
            )
            .unwrap();
        let before = std::fs::read(dir.path().join("host-settings.json")).unwrap();
        let error = record
            .patch(
                &lock,
                &[GroupPatch {
                    group: "chat".into(),
                    expected_revision: 0,
                    value: json!({"a": 2}),
                }],
            )
            .unwrap_err();
        match error {
            PatchError::Conflict(groups) => {
                assert_eq!(groups[0].value, json!({"a": 1}));
                assert_eq!(groups[0].revision, 1);
            }
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(dir.path().join("host-settings.json")).unwrap(),
            before
        );
    }

    #[test]
    fn reserved_keys_and_oversized_patches_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let lock = writer(dir.path());
        let mut record = RecordFile::load(&lock, "host-settings.json").unwrap();
        let patch = |value| GroupPatch {
            group: "chat".into(),
            expected_revision: 0,
            value,
        };
        assert!(matches!(
            record.patch(&lock, &[patch(json!({"x": {"$extra": 1}}))]),
            Err(PatchError::Invalid(_))
        ));
        assert!(matches!(
            record.patch(&lock, &[patch(json!("x".repeat(MAX_FILE_BYTES)))]),
            Err(PatchError::Invalid(_))
        ));
        assert!(matches!(
            record.patch(
                &lock,
                &[GroupPatch {
                    group: "$stage4".into(),
                    expected_revision: 0,
                    value: json!({})
                }]
            ),
            Err(PatchError::Invalid(_))
        ));
        assert!(!dir.path().join("host-settings.json").exists());
    }
}
