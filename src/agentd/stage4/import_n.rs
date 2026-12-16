//! Import the connection roster and credentials only after the writer drain.
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use gitterm_core::remote::config::REMOTE_AGENTS_FILE;
use gitterm_core::state_lock::{resolve_root, StateLock};
use serde_json::{Map, Value};

use super::connection_credentials::{self as credentials, Credential};
use super::connections::{self, Data, Row};
use super::receipt::SourceRecord;
use crate::agentd::state_handoff::{self, HandoffError, Result, SourceFile};

pub const HANDOFF: &str = gitterm_core::stage4::HANDOFF_CONNECTIONS;
const REMOTES: &str = "remotes.json";

pub struct Imported {
    pub files: Vec<(PathBuf, Vec<u8>, SourceFile)>,
    pub records: Vec<SourceRecord>,
    pub redacted_backups: bool,
}

pub fn stage(source: &Path, catalog: &Map<String, Value>, staging: &Path) -> Result<Imported> {
    let lock = StateLock::acquire_named_in_existing_root(staging, super::STORE_LOCK)
        .map_err(|err| HandoffError::Io(format!("lock connections staging: {err}")))?;
    let credentials = credentials::lock_dir(staging)?;
    let mut output = Imported {
        files: Vec::new(),
        records: Vec::new(),
        redacted_backups: false,
    };
    let mut desktop_rows = read(&source.join(REMOTE_AGENTS_FILE), &mut output)?;
    let mut sidecar = read(&source.join(REMOTES), &mut output)?;
    let mut data = Data::import();
    let mut copied = Vec::new();
    let mut token_paths = BTreeSet::new();
    let external_rows = desktop_rows.remove("remote_agents");
    for rows in [external_rows.as_ref(), catalog.get("remote_agents")]
        .into_iter()
        .flatten()
    {
        let rows = rows
            .as_array()
            .ok_or_else(|| HandoffError::Invalid("remote_agents must be an array".into()))?;
        for row in rows {
            let (id, mut row) = Row::imported(row.as_object().cloned().ok_or_else(|| {
                HandoffError::Invalid("connection row must be an object".into())
            })?)?;
            if data.rows.contains_key(&id) {
                continue;
            }
            if let Credential::File(file) = &row.credential {
                if let Some(file) = managed_source(source, file)? {
                    if let Some(mut token) = open_token(&file)? {
                        let meta = token.metadata().map_err(|err| {
                            state_handoff::context(&file, "inspect credential", err)
                        })?;
                        let mut bytes = Vec::new();
                        token
                            .read_to_end(&mut bytes)
                            .map_err(|err| state_handoff::context(&file, "copy credential", err))?;
                        if token_paths.insert(file.clone()) {
                            output.records.push(record(
                                file,
                                meta.len(),
                                meta.modified().map_err(|_| {
                                    HandoffError::Io(
                                        "could not determine token modification time".into(),
                                    )
                                })?,
                                None,
                            ));
                        }
                        let name = managed_name(&id);
                        row.credential = credentials::write(&credentials, &name, &bytes)?;
                        if let Ok(token) = std::str::from_utf8(&bytes) {
                            let token = token.trim();
                            if !token.is_empty() {
                                copied.push(token.to_owned());
                            }
                        }
                    } else {
                        row.credential = Credential::None;
                    }
                }
            }
            data.order.push(id.clone());
            data.rows.insert(id, row);
        }
    }

    let mut sessions = Vec::new();
    let mut seen = BTreeSet::new();
    let sidecar_sessions = sidecar.remove("remote_sessions");
    for list in [sidecar_sessions.as_ref(), catalog.get("remote_sessions")]
        .into_iter()
        .flatten()
    {
        for row in list
            .as_array()
            .ok_or_else(|| HandoffError::Invalid("remote_sessions must be an array".into()))?
        {
            let key = row.get("session_name").and_then(Value::as_str);
            if seen.insert(key) {
                sessions.push(row.clone());
            }
        }
    }
    data.legacy
        .insert("remote_sessions".into(), Value::Array(sessions));
    if let Some(workspaces) = catalog.get("workspaces").and_then(Value::as_array) {
        let sessions = workspaces
            .iter()
            .filter_map(|workspace| {
                Some((
                    workspace.get("workspace_uid")?.as_str()?.to_owned(),
                    workspace.get("remote_session")?.clone(),
                ))
            })
            .collect();
        data.legacy
            .insert("workspace_sessions".into(), Value::Object(sessions));
    }
    data.extra
        .insert("remote_agents".into(), Value::Object(desktop_rows));
    data.extra.insert("remotes".into(), Value::Object(sidecar));
    scrub_map(&mut data.extra, &copied);
    scrub_map(&mut data.legacy, &copied);
    for row in data.rows.values_mut() {
        row.scrub_extras(&copied);
    }
    for (path, bytes, fingerprint) in &mut output.files {
        let mut json: Value = serde_json::from_slice(bytes).expect("source object already decoded");
        if scrub(&mut json, &copied) {
            *bytes = serde_json::to_vec(&json).expect("JSON value serializes");
            fingerprint.sha256 = state_handoff::sha256_hex(bytes);
            if let Some(record) = output
                .records
                .iter_mut()
                .find(|record| record.path == *path)
            {
                record.sha256 = Some(fingerprint.sha256.clone());
            }
            output.redacted_backups = true;
        }
    }
    state_handoff::persist(&lock, &staging.join(connections::FILE), &data)?;
    Ok(output)
}

fn scrub(value: &mut Value, copied: &[String]) -> bool {
    match value {
        Value::Object(map) => scrub_map(map, copied),
        Value::Array(values) => {
            let mut changed = false;
            for value in values {
                changed |= scrub(value, copied);
            }
            changed
        }
        Value::String(value) if copied.iter().any(|token| token == value.trim()) => {
            value.clear();
            true
        }
        _ => false,
    }
}

fn scrub_map(map: &mut Map<String, Value>, copied: &[String]) -> bool {
    let size = map.len();
    map.retain(|key, _| !copied.iter().any(|token| token == key));
    let removed = map.len() != size;
    map.iter_mut().fold(removed, |changed, (key, value)| {
        if matches!(key.as_str(), "token" | "authorization")
            || (key == "token_ref"
                && value
                    .as_str()
                    .is_some_and(|value| Credential::reference(value) == Credential::None))
        {
            *value = Value::Null;
            true
        } else {
            scrub(value, copied) || changed
        }
    })
}

fn managed_name(id: &str) -> String {
    if !id.is_empty()
        && id.len() <= 100
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        id.to_owned()
    } else {
        format!("-{}", state_handoff::sha256_hex(id.as_bytes()))
    }
}

fn managed_source(source: &Path, file: &Path) -> Result<Option<PathBuf>> {
    if !file.is_absolute() {
        return Ok(None);
    }
    let directory = source.join("tokens");
    let Some(parent) = file.parent() else {
        return Ok(None);
    };
    if parent == directory {
        match std::fs::symlink_metadata(&directory) {
            Ok(meta) if !meta.is_dir() => {
                return Err(HandoffError::Invalid(
                    "historical tokens directory is not a regular directory".into(),
                ));
            }
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                return Err(state_handoff::context(
                    &directory,
                    "inspect credentials",
                    err,
                ));
            }
            _ => {}
        }
    } else if resolve_root(parent).ok().as_ref() != Some(&directory) {
        return Ok(None);
    }
    Ok(file.file_name().map(|name| directory.join(name)))
}

fn open_token(file: &Path) -> Result<Option<std::fs::File>> {
    match state_handoff::open_regular(file) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(state_handoff::context(file, "open credential", err)),
    }
}

fn read(path: &Path, out: &mut Imported) -> Result<Map<String, Value>> {
    let Some((bytes, fingerprint)) = state_handoff::read_source_file(path)? else {
        return Ok(Map::new());
    };
    let json = serde_json::from_slice(&bytes)
        .map_err(|error| state_handoff::decode_error(path, &error))?;
    out.records.push(record(
        path.to_path_buf(),
        fingerprint.size,
        fingerprint.modified,
        Some(fingerprint.sha256.clone()),
    ));
    out.files.push((path.to_path_buf(), bytes, fingerprint));
    Ok(json)
}

fn record(
    path: PathBuf,
    size: u64,
    modified: std::time::SystemTime,
    sha256: Option<String>,
) -> SourceRecord {
    SourceRecord {
        path,
        size,
        modified,
        sha256,
    }
}

impl Row {
    fn scrub_extras(&mut self, copied: &[String]) {
        scrub_map(&mut self.fields, copied);
        scrub_map(&mut self.extra, copied);
    }
}
