//! Handoff D (plan §2): the desktop root's `settings.json`,
//! `profiles.json`, `agent-guidelines.json` and `overview-focus.json` (or,
//! with no `settings.json`, the newest instance config) become the agent's
//! host settings store and the desktop presentation part.
//!
//! The import runs on the Stage 4 writer with the desktop root fenced by
//! its `.task-host.lock`. Destination files are written into a staging
//! directory and fsynced, the receipt is saved as `staged`, then older
//! local sessions are ended, the directory is renamed into place, the
//! floor is raised and the receipt turns `active`. A crash at any point
//! resumes from the receipt.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gitterm_core::state_lock::StateLock;
use serde_json::{Map, Value};

use super::receipt::SourceRecord;
use super::settings_split::{self, GUIDELINES_GROUP, PROFILES_GROUP};
use super::store::RecordFile;
use crate::agentd::state_handoff::{self, HandoffError, Result};

pub const HANDOFF: &str = gitterm_core::stage4::HANDOFF_DESKTOP_SETTINGS;
/// The D store directory in the agent root.
pub const STORE_DIR: &str = "stage4-d";
/// The desktop presentation part, inside the store directory, read by P.
pub const PRESENTATION_PART: &str = "presentation-desktop.json";
/// Focus picks that matched no single workspace.
pub const FOCUS_RECOVERY: &str = "recovery-focus.json";
pub const STAGING_DIR: &str = "stage4-staging";
pub const SOURCES_DIR: &str = "stage4-sources";

const SETTINGS: &str = "settings.json";
const PROFILES: &str = "profiles.json";
const GUIDELINES: &str = "agent-guidelines.json";
const FOCUS: &str = "overview-focus.json";
/// Iced's carry-over markers (`src/config.rs`, `CARRY_OVER_KEYS`).
const CARRY_OVER_KEYS: [&str; 5] = ["chat", "notifications", "usage", "policy", "agent_presets"];

/// A workspace the focus picks may resolve to: its folder and UID.
#[derive(Debug, Clone)]
pub struct CatalogFolder {
    pub dir: PathBuf,
    pub workspace_uid: String,
}

/// What the import produced, before it is written.
#[derive(Debug, Clone, PartialEq)]
pub struct Imported {
    pub groups: BTreeMap<String, Value>,
    pub presentation: Map<String, Value>,
    pub focus_recovery: Map<String, Value>,
    pub notes: Vec<String>,
    pub files: Vec<(PathBuf, Vec<u8>, state_handoff::SourceFile)>,
}

/// Read and split the desktop sources. Read-only.
pub fn read_sources(source: &Path, catalog: &[CatalogFolder]) -> Result<Imported> {
    let mut files = Vec::new();
    let mut notes = Vec::new();
    let settings_path = source.join(SETTINGS);
    let settings: Map<String, Value> = match state_handoff::read_source_file(&settings_path)? {
        Some((bytes, fingerprint)) => {
            let value: Map<String, Value> = serde_json::from_slice(&bytes)
                .map_err(|error| state_handoff::decode_error(&settings_path, &error))?;
            // The typed decode is what every reader applies: refuse a file
            // it refuses, with the location.
            serde_json::from_slice::<gitterm_core::settings::DesktopSettings>(&bytes)
                .map_err(|error| state_handoff::decode_error(&settings_path, &error))?;
            files.push((settings_path, bytes, fingerprint));
            notes.push("settings: settings.json".into());
            value
        }
        None => match newest_instance_settings(source)? {
            Some((path, bytes, fingerprint, value)) => {
                notes.push(format!("settings: carried over from {}", path.display()));
                files.push((path, bytes, fingerprint));
                value
            }
            None => {
                notes.push("settings: defaults (no settings.json and no instance config)".into());
                Map::new()
            }
        },
    };
    let split = settings_split::split_settings(&settings).map_err(HandoffError::Invalid)?;
    let mut groups = split.groups;

    let guidelines_path = source.join(GUIDELINES);
    if let Some((bytes, fingerprint)) = state_handoff::read_source_file(&guidelines_path)? {
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| state_handoff::decode_error(&guidelines_path, &error))?;
        serde_json::from_value::<gitterm_core::guidelines::GuidelinesSettings>(value.clone())
            .map_err(|error| state_handoff::decode_error(&guidelines_path, &error))?;
        groups.insert(GUIDELINES_GROUP.into(), value);
        files.push((guidelines_path, bytes, fingerprint));
    }

    let profiles_path = source.join(PROFILES);
    if let Some((bytes, fingerprint)) = state_handoff::read_source_file(&profiles_path)? {
        // Names and env maps exactly as written.
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| state_handoff::decode_error(&profiles_path, &error))?;
        groups.insert(PROFILES_GROUP.into(), value);
        files.push((profiles_path, bytes, fingerprint));
    }

    let mut presentation = split.presentation;
    let mut focus_recovery = Map::new();
    let focus_path = source.join(FOCUS);
    if let Some((bytes, fingerprint)) = state_handoff::read_source_file(&focus_path)? {
        let picks: Map<String, Value> = serde_json::from_slice(&bytes)
            .map_err(|error| state_handoff::decode_error(&focus_path, &error))?;
        let mut resolved = Map::new();
        for (folder, pick) in picks {
            match unique_workspace(catalog, Path::new(&folder)) {
                Some(uid) => {
                    resolved.insert(uid.to_owned(), pick);
                }
                None => {
                    focus_recovery.insert(folder, pick);
                }
            }
        }
        if !resolved.is_empty() {
            presentation.insert("overview_focus".into(), Value::Object(resolved));
        }
        files.push((focus_path, bytes, fingerprint));
    }
    Ok(Imported {
        groups,
        presentation,
        focus_recovery,
        notes,
        files,
    })
}

/// The one workspace whose folder is `folder`, compared canonically.
fn unique_workspace<'a>(catalog: &'a [CatalogFolder], folder: &Path) -> Option<&'a str> {
    let wanted = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let mut matches = catalog.iter().filter(|candidate| {
        std::fs::canonicalize(&candidate.dir).unwrap_or_else(|_| candidate.dir.clone()) == wanted
    });
    let first = matches.next()?;
    matches
        .next()
        .is_none()
        .then_some(first.workspace_uid.as_str())
}

type InstanceSettings = (
    PathBuf,
    Vec<u8>,
    state_handoff::SourceFile,
    Map<String, Value>,
);

/// Iced's carry-over (`src/config.rs`, `newest_instance_settings`): the
/// newest `instance-*/config.json` holding any carry-over key. Unreadable
/// or unparsable candidates are skipped, as Iced skips them.
fn newest_instance_settings(source: &Path) -> Result<Option<InstanceSettings>> {
    let entries = match std::fs::read_dir(source) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(state_handoff::context(source, "list", error)),
    };
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("instance-"))
        .map(|entry| entry.path().join("config.json"))
        .filter_map(|path| {
            let modified = std::fs::symlink_metadata(&path).ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    candidates.sort_by(|a, b| b.cmp(a));
    for (_, path) in candidates {
        let Ok(Some((bytes, fingerprint))) = state_handoff::read_source_file(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Map<String, Value>>(&bytes) else {
            continue;
        };
        if !CARRY_OVER_KEYS.iter().any(|key| value.contains_key(*key)) {
            continue;
        }
        if serde_json::from_slice::<gitterm_core::settings::DesktopSettings>(&bytes).is_err() {
            continue;
        }
        // Only the settings fields carry over, as Iced's typed decode keeps.
        let typed: gitterm_core::settings::DesktopSettings =
            serde_json::from_slice(&bytes).expect("decoded above");
        let known = serde_json::to_value(typed).expect("settings encode");
        let carried: Map<String, Value> = value
            .into_iter()
            .filter(|(key, _)| known.get(key).is_some())
            .collect();
        return Ok(Some((path, bytes, fingerprint, carried)));
    }
    Ok(None)
}

/// Write the D store files into `dir` (a fresh staging directory).
pub fn write_store(dir: &Path, imported: &Imported) -> Result<()> {
    let lock = StateLock::acquire_named_in_existing_root(dir, super::STORE_LOCK)
        .map_err(|error| HandoffError::Io(error.to_string()))?;
    let record = RecordFile::import(
        dir.join(super::host_settings::HOST_SETTINGS_FILE),
        &imported.groups,
    )?;
    state_handoff::persist_bytes(&lock, record.path(), record.text().as_bytes())?;
    state_handoff::persist(
        &lock,
        &dir.join(PRESENTATION_PART),
        &Value::Object(imported.presentation.clone()),
    )?;
    if !imported.focus_recovery.is_empty() {
        state_handoff::persist(
            &lock,
            &dir.join(FOCUS_RECOVERY),
            &Value::Object(imported.focus_recovery.clone()),
        )?;
    }
    Ok(())
}

/// The receipt's record of what was read. Token files are never part of D.
pub fn source_records(imported: &Imported) -> Vec<SourceRecord> {
    imported
        .files
        .iter()
        .map(|(path, _, fingerprint)| SourceRecord {
            path: path.clone(),
            size: fingerprint.size,
            modified: fingerprint.modified,
            sha256: Some(fingerprint.sha256.clone()),
        })
        .collect()
}
