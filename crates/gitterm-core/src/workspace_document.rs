//! Cooperating writers serialize only the local read/merge/replace transaction.
//! No app/agent lifetime lease or RPC is needed. Callers retain dirty captures
//! on failure and advance their baseline only after a successful replacement.
use crate::state_lock::StateLock;
use crate::workspace_config::{WorkspaceConfig, WorkspacesFile};
use serde::{de::DeserializeOwned, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

pub const LOCK_FILE: &str = ".workspaces.lock";
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(2);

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

#[derive(Debug)]
pub enum CommitError {
    Busy(String),
    Failed(String),
}
impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for CommitError {}
impl From<String> for CommitError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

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

#[derive(Debug)]
pub struct CommitOutcome<C> {
    pub document: WorkspacesFile<C>,
    pub recovery_warning: Option<String>,
}

/// Final flush retries contention with three bounded acquisitions (six seconds
/// total), fitting both desktops' existing shutdown budgets. Other errors return
/// immediately; callers keep the capture and report failure if the lock stays busy.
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
    let raw = if let Some((original, disk)) = disk {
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
    let typed = serde_json::to_value(&merged).map_err(|e| e.to_string())?;
    let mut next = typed.clone();
    if let Some((raw, known)) = raw {
        preserve_workspace_unknown(&raw, &known, &mut next);
    }
    // Keep the DTO's existing field/env ordering when no opaque fields changed.
    let bytes = if next == typed {
        serde_json::to_vec_pretty(&merged)
    } else {
        merged = serde_json::from_value(next.clone()).map_err(|e| e.to_string())?;
        serde_json::to_vec_pretty(&next)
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

// Called with the document lock held. Preserve any older backup if a timestamp
// repeats, including if the system clock moved backwards.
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
    use std::io::{BufRead, Read, Write};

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
