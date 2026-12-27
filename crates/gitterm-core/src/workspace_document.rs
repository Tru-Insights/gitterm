//! Cooperating writers serialize only the local read/merge/replace transaction.
//! No app/agent lifetime lease or RPC is needed. Callers retain dirty captures
//! on failure and advance their baseline only after a successful replacement.
#[cfg(any(feature = "agent-host", test))]
use crate::state_lock::StateLock;
use crate::workspace_config::WorkspaceConfig;
#[cfg(any(feature = "agent-host", test))]
use crate::workspace_config::WorkspacesFile;
#[cfg(any(feature = "agent-host", test))]
use serde::{de::DeserializeOwned, Serialize};
#[cfg(any(feature = "agent-host", test))]
use std::collections::{HashMap, HashSet};
#[cfg(any(feature = "runtime", test))]
use std::path::Path;
use std::time::Duration;
#[cfg(any(feature = "agent-host", test))]
use std::time::Instant;

pub const LEGACY_WORKSPACES_FILE: &str = "workspaces.json";
pub const LOCK_FILE: &str = ".workspaces.lock";
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(feature = "runtime")]
/// Read the same local workspace document used by ListWorkspaces. File order
/// preserves sidebar order within this Mac; remote machines own their catalogs.
pub fn read_legacy_local_workspaces(root: &Path) -> Result<Vec<WorkspaceConfig<String>>, String> {
    use crate::remote::config::WorkspaceLocationConfig;
    let path = root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let file: crate::workspace_config::WorkspacesFile<String> =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(file
        .workspaces
        .into_iter()
        .filter(|workspace| {
            workspace.remote_session.is_none()
                && matches!(
                    workspace.location,
                    None | Some(WorkspaceLocationConfig::Local { .. })
                )
        })
        .collect())
}

/// Saved identity, without canonicalizing remote or local paths. Settings and
/// tab edits do not change it; distinct machine/name/session rows stay distinct.
pub fn row_identity<C>(row: &WorkspaceConfig<C>) -> String {
    serde_json::to_string(&(
        &row.name,
        &row.dir,
        &row.location,
        row.remote_session.as_ref().map(|s| &s.session_name),
    ))
    .expect("workspace identity contains only strings and location fields")
}

/// Repo identity stays on its saved machine/path, without filesystem IO.
pub fn repo_identity(repo: &crate::workspace_config::RepoConfig) -> String {
    let remote = match &repo.location {
        Some(crate::remote::config::WorkspaceLocationConfig::RemoteAgent { remote_id, .. }) => {
            Some(remote_id)
        }
        _ => None,
    };
    // Like RepoKey, local None/Local spellings and remote workspace labels do
    // not create different repos. Keep the saved dir; never canonicalize here.
    serde_json::to_string(&(&repo.dir, remote)).expect("repo identity contains only strings")
}

#[cfg(any(feature = "agent-host", test))]
#[derive(Debug)]
pub enum CommitError {
    Busy(String),
    Failed(String),
}
#[cfg(any(feature = "agent-host", test))]
impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}
#[cfg(any(feature = "agent-host", test))]
impl std::error::Error for CommitError {}
#[cfg(any(feature = "agent-host", test))]
impl From<String> for CommitError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

#[cfg(any(feature = "agent-host", test))]
fn acquire(path: &Path) -> Result<StateLock, CommitError> {
    let root = path
        .parent()
        .ok_or_else(|| format!("{} has no parent", path.display()))?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match StateLock::try_acquire(root, LOCK_FILE)
            .map_err(|error| format!("save {}: {error}", path.display()))?
        {
            Some(lock) => return Ok(lock),
            None => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(CommitError::Busy(format!(
                        "save {}: workspace document lock busy after 2 seconds; retry save",
                        path.display()
                    )));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
            }
        }
    }
}

#[cfg(any(feature = "agent-host", test))]
#[derive(Debug)]
pub struct CommitOutcome<C> {
    pub document: WorkspacesFile<C>,
    pub recovery_warning: Option<String>,
}

/// Final flush retries contention with three bounded acquisitions (six seconds
/// total), fitting both desktops' existing shutdown budgets. Other errors return
/// immediately; callers keep the capture and report failure if the lock stays busy.
#[cfg(any(feature = "agent-host", test))]
pub fn commit_for_shutdown<C: Clone + Serialize + DeserializeOwned>(
    path: &Path,
    baseline: Option<&WorkspacesFile<C>>,
    candidate: &WorkspacesFile<C>,
) -> Result<CommitOutcome<C>, CommitError> {
    for attempt in 0..3 {
        match commit(path, baseline, candidate) {
            Err(CommitError::Busy(_)) if attempt < 2 => continue,
            result => return result,
        }
    }
    unreachable!()
}

/// Known rows are writer-wins, including deletion. Only disk rows absent from
/// the baseline and capture are appended, in disk order. Writers that only
/// own part of the document must keep their baseline scoped to that part.
#[cfg(any(feature = "agent-host", test))]
pub fn commit<C: Clone + Serialize + DeserializeOwned>(
    path: &Path,
    baseline: Option<&WorkspacesFile<C>>,
    candidate: &WorkspacesFile<C>,
) -> Result<CommitOutcome<C>, CommitError> {
    let _lock = acquire(path)?;
    let mut merged = candidate.clone();
    let (disk, damage) = match std::fs::read(path) {
        Ok(bytes) => {
            let decoded = serde_json::from_slice::<serde_json::Value>(&bytes).and_then(|raw| {
                let disk = serde_json::from_value::<WorkspacesFile<C>>(raw.clone())?;
                Ok((raw, disk))
            });
            match decoded {
                Ok(disk) => (Some(disk), None),
                Err(error) => (None, Some(error)),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A dangling document link is not a missing document.
            match std::fs::symlink_metadata(path) {
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => (None, None),
                _ => return Err(format!("read {}: {error}", path.display()).into()),
            }
        }
        Err(error) => return Err(format!("read {}: {error}", path.display()).into()),
    };
    let raw = if let Some((original, disk)) = &disk {
        let known_rows: HashSet<_> = baseline
            .into_iter()
            .flat_map(|b| &b.workspaces)
            .map(row_identity)
            .collect();
        let captured: HashSet<_> = candidate.workspaces.iter().map(row_identity).collect();
        for row in &disk.workspaces {
            let identity = row_identity(row);
            if !known_rows.contains(&identity) && !captured.contains(&identity) {
                merged.workspaces.push(row.clone());
            }
        }
        for (key, value) in &disk.extra {
            merged
                .extra
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        // A retained workspace can reference repos this capture never saw.
        // Preserve those settings with the same baseline deletion semantics.
        let known_repos: HashSet<_> = baseline
            .into_iter()
            .flat_map(|b| &b.repos)
            .map(repo_identity)
            .collect();
        let captured_repos: HashSet<_> = candidate.repos.iter().map(repo_identity).collect();
        merged.repos.extend(
            disk.repos
                .iter()
                .filter(|repo| {
                    let key = repo_identity(repo);
                    !known_repos.contains(&key) && !captured_repos.contains(&key)
                })
                .cloned(),
        );
        Some((
            original,
            serde_json::to_value(disk).map_err(|e| e.to_string())?,
        ))
    } else {
        None
    };
    assign_workspace_uids(&mut merged, disk.as_ref().map(|(_, document)| document));

    let typed = serde_json::to_value(&merged).map_err(|e| e.to_string())?;
    let mut next = typed.clone();
    if let Some((raw, known)) = &raw {
        preserve_workspace_unknown(raw, known, &mut next);
    }
    let kept_unknown = next != typed;
    if kept_unknown {
        merged = serde_json::from_value(next.clone()).map_err(|e| e.to_string())?;
    }
    if raw.is_some_and(|(previous, _)| *previous == next) {
        return Ok(CommitOutcome {
            document: merged,
            recovery_warning: None,
        });
    }
    // Keep the DTO's existing field/env ordering when no opaque fields changed.
    let bytes = if kept_unknown {
        serde_json::to_vec_pretty(&next)
    } else {
        serde_json::to_vec_pretty(&merged)
    }
    .map_err(|e| format!("encode {}: {e}", path.display()))?;
    let write = crate::atomic_file::PreparedWrite::new(path, &bytes)?;
    let recovery_warning = if let Some(error) = damage {
        let backup = quarantine(path)?;
        Some(format!(
            "Could not parse {} ({error}). The damaged file was moved to {}.",
            path.display(),
            backup.display()
        ))
    } else {
        None
    };
    if let Err(error) = write.commit() {
        return Err(match recovery_warning {
            Some(warning) => format!("{warning} {error}"),
            None => error,
        }
        .into());
    }
    Ok(CommitOutcome {
        document: merged,
        recovery_warning,
    })
}

#[cfg(any(feature = "agent-host", test))]
fn assign_workspace_uids<C>(merged: &mut WorkspacesFile<C>, disk: Option<&WorkspacesFile<C>>) {
    if merged
        .workspaces
        .iter()
        .all(|row| row.workspace_uid.is_some())
    {
        return;
    }
    if let Some(disk) = disk {
        // A match must be unique on both sides so one legacy row cannot
        // give its UID to multiple captures with the same identity.
        let previous = unique_positions(disk.workspaces.iter().map(row_identity));
        let captured = unique_positions(merged.workspaces.iter().map(row_identity));
        let mut taken: HashSet<_> = merged
            .workspaces
            .iter()
            .filter_map(|row| row.workspace_uid.clone())
            .collect();
        for row in merged
            .workspaces
            .iter_mut()
            .filter(|row| row.workspace_uid.is_none())
        {
            let identity = row_identity(row);
            let (Some(Some(_)), Some(Some(previous))) =
                (captured.get(&identity), previous.get(&identity))
            else {
                continue;
            };
            // A renamed row in the capture can still own this disk UID.
            if let Some(uid) = disk.workspaces[*previous]
                .workspace_uid
                .as_ref()
                .filter(|uid| taken.insert((*uid).clone()))
            {
                row.workspace_uid = Some(uid.clone());
            }
        }
    }
    for row in &mut merged.workspaces {
        row.workspace_uid
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
    }
}

/// Report existing duplicate values once during startup. Regular saves only
/// report recovery of a damaged file.
#[cfg(any(feature = "agent-host", test))]
pub fn startup_workspace_uid_warning<C>(path: &Path, file: &WorkspacesFile<C>) -> Option<String> {
    let mut seen = HashSet::new();
    let duplicates = file
        .workspaces
        .iter()
        .filter_map(|row| row.workspace_uid.as_deref())
        .filter(|uid| !seen.insert(*uid))
        .count();
    (duplicates > 0).then(|| {
        format!(
            "{} contains {duplicates} duplicate workspace_uid occurrence(s). All values were preserved.",
            path.display()
        )
    })
}

// Called with the document lock held. Preserve any older backup if a timestamp
// repeats, including if the system clock moved backwards.
#[cfg(any(feature = "agent-host", test))]
fn quarantine(path: &Path) -> Result<std::path::PathBuf, CommitError> {
    let timestamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
    let mut name = path.file_name().unwrap().to_os_string();
    name.push(format!(".corrupt-{timestamp}"));
    let mut backup = path.with_file_name(name.clone());
    for suffix in 1.. {
        match std::fs::symlink_metadata(&backup) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(format!("inspect {}: {error}", backup.display()).into()),
            Ok(_) => {
                let mut name = name.clone();
                name.push(format!("-{suffix}"));
                backup.set_file_name(name);
            }
        }
    }
    std::fs::rename(path, &backup).map_err(|error| {
        format!(
            "move damaged {} to {}: {error}",
            path.display(),
            backup.display()
        )
    })?;
    Ok(backup)
}

// Reinsert fields this version cannot deserialize, including a moved tab's
// nested provider config. Known fields always come from the candidate.
#[cfg(any(feature = "agent-host", test))]
fn preserve_unknown(
    raw: &serde_json::Value,
    known: &serde_json::Value,
    next: &mut serde_json::Value,
) {
    match (raw, known, next) {
        (
            serde_json::Value::Object(raw),
            serde_json::Value::Object(known),
            serde_json::Value::Object(next),
        ) => {
            for (key, value) in raw {
                if let Some(before) = known.get(key) {
                    if let Some(after) = next.get_mut(key) {
                        preserve_unknown(value, before, after);
                    }
                } else {
                    next.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        (
            serde_json::Value::Array(raw),
            serde_json::Value::Array(known),
            serde_json::Value::Array(next),
        ) => {
            let positions = unique_positions(known.iter().map(|value| value.to_string()));
            for after in next {
                if let Some(Some(index)) = positions.get(&after.to_string()) {
                    if let Some(original) = raw.get(*index) {
                        preserve_unknown(original, &known[*index], after);
                    }
                }
            }
        }
        _ => {}
    }
}
#[cfg(any(feature = "agent-host", test))]
fn unique_positions(keys: impl Iterator<Item = String>) -> HashMap<String, Option<usize>> {
    let mut positions = HashMap::new();
    for (index, key) in keys.enumerate() {
        positions
            .entry(key)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(index));
    }
    positions
}

#[cfg(any(feature = "agent-host", test))]
fn preserve_workspace_unknown(
    raw: &serde_json::Value,
    known: &serde_json::Value,
    next: &mut serde_json::Value,
) {
    // Handle large document arrays separately rather than recursively scanning
    // all rows/tabs for every entry. Provider arrays retain exact-value matching.
    if let (Some(raw), Some(known), Some(next)) =
        (raw.as_object(), known.as_object(), next.as_object_mut())
    {
        for (key, value) in raw {
            if ["workspaces", "repos"].contains(&key.as_str()) {
                continue;
            }
            if let Some(before) = known.get(key) {
                if let Some(after) = next.get_mut(key) {
                    preserve_unknown(value, before, after);
                }
            } else {
                next.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    for section in ["workspaces", "repos"] {
        let Some(before) = known[section].as_array() else {
            continue;
        };
        let Some(after) = next[section].as_array_mut() else {
            continue;
        };
        let key = |entry: &serde_json::Value| {
            serde_json::json!([
                entry["dir"],
                entry["location"],
                if section == "workspaces" {
                    &entry["name"]
                } else {
                    &serde_json::Value::Null
                }
            ])
            .to_string()
        };
        let positions = unique_positions(before.iter().map(key));
        for entry in after {
            if let Some(Some(index)) = positions.get(&key(entry)) {
                // Tabs are matched globally below, including cross-workspace moves.
                let mut previous = before[*index].clone();
                let mut original = raw[section][*index].clone();
                if section == "workspaces" {
                    previous.as_object_mut().unwrap().remove("tabs");
                    original.as_object_mut().unwrap().remove("tabs");
                }
                preserve_unknown(&original, &previous, entry);
            }
        }
    }
    let before: Vec<_> = known["workspaces"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .flat_map(|(w, workspace)| {
            workspace["tabs"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(move |(t, tab)| (w, t, tab))
        })
        .collect();
    for identity in ["session_uid", "chat_session_id"] {
        let positions =
            unique_positions(before.iter().map(|(_, _, tab)| tab[identity].to_string()));
        for workspace in next["workspaces"].as_array_mut().into_iter().flatten() {
            for tab in workspace["tabs"].as_array_mut().into_iter().flatten() {
                if !tab[identity].is_string()
                    || (identity == "chat_session_id" && tab["session_uid"].is_string())
                {
                    continue;
                }
                if let Some(Some(index)) = positions.get(&tab[identity].to_string()) {
                    let (w, t, previous) = before[*index];
                    preserve_unknown(&raw["workspaces"][w]["tabs"][t], previous, tab);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::io::{BufRead, Read, Write};

    fn uid_row(name: &str) -> Value {
        json!({"name":name,"abbrev":"F","dir":"/fixture/shared","color":"blue","tabs":[]})
    }

    fn uid_document(rows: Vec<Value>) -> WorkspacesFile<String> {
        serde_json::from_value(json!({"active_workspace":0,"workspaces":rows})).unwrap()
    }

    fn read_uid_disk(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn saved_uid(row: &Value) -> &str {
        row["workspace_uid"]
            .as_str()
            .expect("persisted workspace UID")
    }

    #[test]
    fn workspace_uid_seeds_every_saved_row_state() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let mut parked = uid_row("Parked");
        parked["active"] = json!(false);
        parked["parked"] = json!({"parked_at":"2026-01-01T00:00:00Z"});
        let mut closed = uid_row("Closed");
        closed["active"] = json!(false);
        closed["done_at"] = json!("2026-01-01T00:00:00Z");
        let mut mirror = uid_row("Mirror");
        mirror["location"] = json!({
            "kind":"remote_agent","remote_id":"fixture","workspace_id":"/repo","root":"/repo"
        });
        let file = uid_document(vec![uid_row("Live"), parked, closed, mirror]);
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let outcome = commit(&path, Some(&file), &file).unwrap();
        let disk = read_uid_disk(&path);
        assert_eq!(serde_json::to_value(outcome.document).unwrap(), disk);
        assert!(outcome.recovery_warning.is_none());
        for row in disk["workspaces"].as_array().unwrap() {
            let uid = uuid::Uuid::parse_str(saved_uid(row)).unwrap();
            assert_eq!(uid.get_version(), Some(uuid::Version::Random));
        }
    }

    #[test]
    fn workspace_uid_survives_rename_dir_and_session_edits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let mut row = uid_row("Live");
        row["remote_session"] = json!({
            "label":"Fixture","host_name":"fixture","ssh_target":"fixture",
            "identity_file":"","session_name":"first","remote_dir":"/repo"
        });
        let mut file = commit(&path, None, &uid_document(vec![row]))
            .unwrap()
            .document;
        let seeded = read_uid_disk(&path);
        let uid = saved_uid(&seeded["workspaces"][0]);
        for (name, dir, session) in [
            ("Renamed", "/fixture/shared", "first"),
            ("Renamed", "/fixture/moved", "first"),
            ("Renamed", "/fixture/moved", "second"),
        ] {
            let baseline = file.clone();
            let row = &mut file.workspaces[0];
            row.name = name.into();
            row.dir = dir.into();
            row.remote_session.as_mut().unwrap().session_name = session.into();
            file = commit(&path, Some(&baseline), &file).unwrap().document;
            let disk = read_uid_disk(&path);
            assert_eq!(disk["workspaces"].as_array().unwrap().len(), 1);
            assert_eq!(saved_uid(&disk["workspaces"][0]), uid);
        }

        let baseline = file.clone();
        file.workspaces[0].name = "Renamed without a UID".into();
        file.workspaces[0].workspace_uid = None;
        commit(&path, Some(&baseline), &file).unwrap();
        let disk = read_uid_disk(&path);
        assert_eq!(disk["workspaces"].as_array().unwrap().len(), 1);
        assert_ne!(saved_uid(&disk["workspaces"][0]), uid);
    }

    #[test]
    fn workspace_uid_renamed_row_keeps_its_uid_when_original_name_reopens() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let legacy = uid_document(vec![uid_row("A")]);
        let baseline = commit(&path, None, &legacy).unwrap().document;
        let uid = baseline.workspaces[0].workspace_uid.as_deref().unwrap();
        let mut capture = baseline.clone();
        capture.workspaces[0].name = "B".into();
        capture.workspaces.push(legacy.workspaces[0].clone());

        commit(&path, Some(&baseline), &capture).unwrap();
        let disk = read_uid_disk(&path);
        let rows = disk["workspaces"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "B");
        assert_eq!(rows[1]["name"], "A");
        assert_eq!(saved_uid(&rows[0]), uid);
        assert_ne!(saved_uid(&rows[1]), uid);
    }

    #[test]
    fn workspace_uid_distinguishes_rows_on_one_checkout() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let file = uid_document(vec![uid_row("First"), uid_row("Second")]);
        commit(&path, None, &file).unwrap();
        commit(&path, Some(&file), &file).unwrap();
        let disk = read_uid_disk(&path);
        assert_ne!(
            saved_uid(&disk["workspaces"][0]),
            saved_uid(&disk["workspaces"][1])
        );
    }

    #[test]
    fn workspace_uid_copies_the_unique_disk_uid_for_a_pre_seed_writer() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let baseline = uid_document(vec![uid_row("Live")]);
        commit(&path, None, &baseline).unwrap();
        let seeded = read_uid_disk(&path);
        let mut stale = baseline.clone();
        stale.workspaces[0].abbrev = "N".into();
        commit(&path, Some(&baseline), &stale).unwrap();
        let disk = read_uid_disk(&path);
        assert_eq!(disk["workspaces"][0]["abbrev"], "N");
        assert_eq!(
            saved_uid(&disk["workspaces"][0]),
            saved_uid(&seeded["workspaces"][0])
        );
    }

    #[test]
    fn workspace_uid_mints_for_ambiguous_legacy_matches() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let row = uid_row("Live");
        let single = uid_document(vec![row.clone()]);
        let duplicate = uid_document(vec![row.clone(), row]);
        commit(&path, None, &single).unwrap();
        let one = read_uid_disk(&path);
        let original = saved_uid(&one["workspaces"][0]);
        commit(&path, Some(&single), &duplicate).unwrap();
        let two = read_uid_disk(&path);
        let first = saved_uid(&two["workspaces"][0]);
        let second = saved_uid(&two["workspaces"][1]);
        assert_ne!(first, second);
        assert_ne!(first, original);
        assert_ne!(second, original);
        commit(&path, Some(&duplicate), &single).unwrap();
        let final_disk = read_uid_disk(&path);
        let final_uid = saved_uid(&final_disk["workspaces"][0]);
        assert_ne!(final_uid, first);
        assert_ne!(final_uid, second);
    }

    #[test]
    fn workspace_uid_round_trips_through_a_legacy_dto() {
        #[derive(serde::Deserialize, Serialize)]
        struct LegacyRow {
            name: String,
            #[serde(flatten)]
            extra: serde_json::Map<String, Value>,
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let legacy: LegacyRow = serde_json::from_value(uid_row("Live")).unwrap();
        let candidate = uid_document(vec![serde_json::to_value(legacy).unwrap()]);
        commit(&path, None, &candidate).unwrap();
        let seeded = read_uid_disk(&path);
        let mut old: LegacyRow = serde_json::from_value(seeded["workspaces"][0].clone()).unwrap();
        let uid = saved_uid(&seeded["workspaces"][0]);
        assert_eq!(old.extra["workspace_uid"], uid);
        old.name = "Renamed by legacy writer".into();
        let mut new = uid_document(vec![serde_json::to_value(old).unwrap()]);
        assert!(!new.workspaces[0].extra.contains_key("workspace_uid"));
        new.workspaces[0].dir = "/fixture/moved".into();
        let round_trip: LegacyRow =
            serde_json::from_value(serde_json::to_value(&new.workspaces[0]).unwrap()).unwrap();
        assert_eq!(round_trip.name, "Renamed by legacy writer");
        assert_eq!(round_trip.extra["workspace_uid"], uid);
        assert_eq!(round_trip.extra["dir"], "/fixture/moved");
    }

    #[test]
    fn workspace_uid_concurrent_writers_share_the_committed_seed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let baseline = uid_document(vec![uid_row("Shared")]);
        std::fs::write(&path, serde_json::to_vec(&baseline).unwrap()).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let outcomes = std::thread::scope(|scope| {
            ["First writer", "Second writer"]
                .map(|name| {
                    let (path, baseline, barrier) = (&path, &baseline, &barrier);
                    scope.spawn(move || {
                        let mut candidate = baseline.clone();
                        candidate
                            .workspaces
                            .extend(uid_document(vec![uid_row(name)]).workspaces);
                        barrier.wait();
                        let outcome = commit(path, Some(baseline), &candidate).unwrap();
                        assert!(outcome.recovery_warning.is_none());
                        serde_json::to_value(outcome.document).unwrap()
                    })
                })
                .map(|worker| worker.join().unwrap())
        });
        let disk = read_uid_disk(&path);
        let rows = disk["workspaces"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.iter().map(saved_uid).collect::<HashSet<_>>().len(), 3);
        for outcome in outcomes {
            assert_eq!(saved_uid(&outcome["workspaces"][0]), saved_uid(&rows[0]));
            let own = &outcome["workspaces"][1];
            assert!(rows.contains(own));
        }
    }

    #[test]
    fn workspace_uid_second_seed_leaves_the_document_untouched() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let baseline = uid_document(vec![uid_row("Live")]);
        let first = commit(&path, None, &baseline).unwrap();
        let before = std::fs::read(&path).unwrap();
        #[cfg(unix)]
        let before_metadata = std::fs::metadata(&path).unwrap();
        let second = commit(&path, Some(&first.document), &first.document).unwrap();
        let disk = read_uid_disk(&path);
        saved_uid(&disk["workspaces"][0]);
        assert_eq!(serde_json::to_value(second.document).unwrap(), disk);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(second.recovery_warning.is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().ino(),
                before_metadata.ino()
            );
        }
    }

    #[test]
    fn workspace_uid_duplicate_warns_at_startup_only_and_keeps_both_values() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let mut first = uid_row("First");
        let mut second = uid_row("Second");
        first["workspace_uid"] = json!("fixture-opaque-uid");
        second["workspace_uid"] = first["workspace_uid"].clone();
        let baseline = uid_document(vec![first, second]);
        std::fs::write(&path, serde_json::to_vec_pretty(&baseline).unwrap()).unwrap();
        let seeded = commit(&path, Some(&baseline), &baseline).unwrap().document;
        assert!(startup_workspace_uid_warning(&path, &seeded)
            .unwrap()
            .contains("duplicate workspace_uid"));
        let unchanged = commit(&path, Some(&seeded), &seeded).unwrap();
        assert_eq!(unchanged.recovery_warning, None);
        let mut changed = seeded.clone();
        changed.workspaces[0].abbrev = "Changed".into();
        let saved = commit(&path, Some(&seeded), &changed).unwrap();
        assert_eq!(saved.recovery_warning, None);
        let disk = read_uid_disk(&path);
        let rows = disk["workspaces"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|row| saved_uid(row) == "fixture-opaque-uid"));
    }

    #[test]
    fn fixture_child_holds_lock_until_stdin_closes() {
        let Some(root) = std::env::var_os("GITTERM_DOCUMENT_LOCK_CHILD") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let _guard = StateLock::acquire_named(&root, LOCK_FILE).unwrap();
        println!("LOCKED");
        std::io::stdout().flush().unwrap();
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).unwrap();
        // Exit without dropping the guard, as with an abruptly stopped writer.
        // Never signal/kill a running app or agent to test kernel lock recovery.
        std::process::exit(0);
    }

    #[test]
    fn child_exclusion_and_exit_release_the_permanent_sibling_lock() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workspace_document::tests::fixture_child_holds_lock_until_stdin_closes",
                "--nocapture",
            ])
            .env("GITTERM_DOCUMENT_LOCK_CHILD", root.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert!(
                stdout.read_line(&mut line).unwrap() > 0,
                "child stopped before locking"
            );
            if line.trim() == "LOCKED" {
                break;
            }
        }
        assert!(StateLock::try_acquire(root.path(), LOCK_FILE)
            .unwrap()
            .is_none());
        let lock_bytes = std::fs::read(root.path().join(LOCK_FILE)).unwrap();
        let candidate = WorkspacesFile::<String>::default();
        let (sent, received) = std::sync::mpsc::channel();
        let path_copy = path.clone();
        let join =
            std::thread::spawn(move || sent.send(commit(&path_copy, None, &candidate)).unwrap());
        assert!(received.recv_timeout(Duration::from_millis(150)).is_err());
        assert!(!path.exists());
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        received
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        join.join().unwrap();
        assert!(path.exists());
        assert_eq!(
            std::fs::read(root.path().join(LOCK_FILE)).unwrap(),
            lock_bytes
        );
        StateLock::acquire_named(root.path(), LOCK_FILE).unwrap();
    }

    #[test]
    fn seventy_shared_directory_rows_keep_selection_and_unobserved_rows() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let row = |i: usize| serde_json::json!({"name":format!("Fixture {i}"),"abbrev":"F","dir":"/fixture/shared","color":"blue","tabs":[{"dir":"/fixture/shared","session_uid":format!("tab-{i}")} ]});
        let raw = serde_json::json!({"active_workspace":40,"workspaces":(0..70).map(row).collect::<Vec<_>>()});
        let baseline: WorkspacesFile<String> = serde_json::from_value(raw.clone()).unwrap();
        let mut candidate = baseline.clone();
        candidate.workspaces.remove(20);
        let selected = candidate.workspaces[candidate.active_workspace]
            .name
            .clone();
        let mut disk = raw;
        disk["workspaces"].as_array_mut().unwrap().push(row(70));
        std::fs::write(&path, disk.to_string()).unwrap();
        let committed = commit(&path, Some(&baseline), &candidate).unwrap().document;
        assert_eq!(committed.workspaces.len(), 70);
        assert_eq!(
            committed.workspaces[committed.active_workspace].name,
            selected
        );
        assert_eq!(committed.workspaces.last().unwrap().name, "Fixture 70");
        assert!(!committed
            .workspaces
            .iter()
            .any(|row| row.name == "Fixture 20"));
    }

    #[test]
    fn malformed_documents_are_quarantined_but_lock_links_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let candidate = WorkspacesFile::<String>::default();
        std::fs::write(&path, b"malformed").unwrap();
        let outcome = commit(&path, None, &candidate).unwrap();
        let backup = std::fs::read_dir(root.path())
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("workspaces.json.corrupt-")
            })
            .unwrap();
        assert_eq!(std::fs::read(backup.path()).unwrap(), b"malformed");
        assert!(outcome
            .recovery_warning
            .unwrap()
            .contains(&backup.path().display().to_string()));
        let _: WorkspacesFile<String> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        #[cfg(unix)]
        {
            let lock = root.path().join(LOCK_FILE);
            let saved = std::fs::read(&path).unwrap();
            std::fs::remove_file(&lock).unwrap();
            std::os::unix::fs::symlink(&path, &lock).unwrap();
            assert!(commit(&path, None, &candidate)
                .unwrap_err()
                .to_string()
                .contains("lock"));
            std::fs::remove_file(&lock).unwrap();
            std::fs::hard_link(&path, &lock).unwrap();
            assert!(commit(&path, None, &candidate).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), saved);
        }
    }
}
