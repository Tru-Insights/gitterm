//! Local-owner folder probes. Each blocking probe owns its reservation until
//! the filesystem returns, even after the RPC has given up waiting.
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use gitterm_core::{guidelines, remote::content::MAX_FOLDER_FACT_PATHS, stage4_settings};

use super::super::{
    protocol::v6::{FolderFact, FolderFactsRequest, FolderFactsResponse, FolderGuidelines},
    stage4::host_settings::HostSnapshot,
};

/// When each running check of a path started.
static OUTSTANDING: LazyLock<Mutex<HashMap<PathBuf, Vec<Instant>>>> =
    LazyLock::new(Default::default);
const DEADLINE: Duration = Duration::from_secs(2);

struct Reservation(PathBuf, Instant);
impl Reservation {
    fn acquire(path: PathBuf) -> Option<Self> {
        Self::acquire_at(path, Instant::now())
    }

    /// Refuses a path only when an earlier check of it is stuck. Overlapping
    /// questions about a healthy folder each get their answer.
    fn acquire_at(path: PathBuf, started: Instant) -> Option<Self> {
        let mut active = OUTSTANDING.lock().unwrap();
        let stuck = active
            .get(&path)
            .is_some_and(|checks| checks.iter().any(|check| check.elapsed() >= DEADLINE));
        if stuck || active.values().map(Vec::len).sum::<usize>() >= 2 * MAX_FOLDER_FACT_PATHS {
            return None;
        }
        active.entry(path.clone()).or_default().push(started);
        Some(Self(path, started))
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut active = OUTSTANDING.lock().unwrap();
        if let Some(checks) = active.get_mut(&self.0) {
            if let Some(index) = checks.iter().position(|check| *check == self.1) {
                checks.swap_remove(index);
            }
            if checks.is_empty() {
                active.remove(&self.0);
            }
        }
    }
}

pub(super) async fn read(
    input: FolderFactsRequest,
    guidelines: Option<(PathBuf, Option<Arc<HostSnapshot>>)>,
) -> Result<FolderFactsResponse, &'static str> {
    if input.paths.len() > MAX_FOLDER_FACT_PATHS
        || input
            .paths
            .iter()
            .any(|path| !Path::new(path).is_absolute())
        || input
            .list_entries
            .as_ref()
            .is_some_and(|path| !input.paths.contains(path))
        || input
            .guidelines_path
            .as_ref()
            .is_some_and(|path| !input.paths.contains(path))
    {
        return Err("Folder facts require up to 256 absolute paths");
    }
    let rows = futures_util::future::join_all(input.paths.into_iter().map(|path| {
        let list = input.list_entries.as_ref() == Some(&path);
        let guidelines = (input.guidelines_path.as_ref() == Some(&path))
            .then(|| guidelines.clone())
            .flatten();
        async move {
            let Some(reservation) = Reservation::acquire(PathBuf::from(path)) else {
                return FolderFact::default();
            };
            let result = tokio::time::timeout(
                DEADLINE,
                tokio::task::spawn_blocking(move || {
                    let mut row = inspect(&reservation.0, list);
                    let path = row.canonical_path.as_deref().map(Path::new).or_else(|| {
                        (row.is_directory == Some(false)).then_some(reservation.0.as_path())
                    });
                    if let (Some(path), Some((root, settings))) = (path, guidelines) {
                        row.guidelines = repo_guidelines(path, &root, settings.as_deref());
                    }
                    row
                }),
            )
            .await;
            match result {
                Ok(Ok(row)) => row,
                _ => FolderFact::default(),
            }
        }
    }))
    .await;
    Ok(FolderFactsResponse { rows })
}

fn repo_guidelines(
    path: &Path,
    root: &Path,
    settings: Option<&HostSnapshot>,
) -> Option<FolderGuidelines> {
    let key = guidelines::repo_key(path);
    let legacy;
    let (settings, settings_revision) = if let Some(settings) = settings {
        let revision = settings
            .groups
            .iter()
            .find(|group| group.name == stage4_settings::GUIDELINES_GROUP)
            .map_or(0, |group| group.revision);
        (&settings.guidelines, Some(revision))
    } else {
        legacy = guidelines::load_settings(root);
        (&legacy, None)
    };
    let exclusions = settings
        .off_repos
        .iter()
        .filter(|entry| key.starts_with(guidelines::repo_key(Path::new(entry))))
        .cloned()
        .collect::<Vec<_>>();
    Some(FolderGuidelines {
        repo_path: key.to_str()?.to_owned(),
        off: !exclusions.is_empty(),
        exclusions,
        settings_revision,
    })
}

fn inspect(path: &Path, list: bool) -> FolderFact {
    let canonical = match path.canonicalize() {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return FolderFact {
                is_directory: Some(false),
                entries_known: list,
                ignores_case: path.ancestors().skip(1).find_map(case_behavior),
                ..Default::default()
            };
        }
        Err(_) => return FolderFact::default(),
    };
    let Ok(metadata) = fs::metadata(&canonical) else {
        return FolderFact::default();
    };
    let directory = metadata.is_dir();
    let mut row = FolderFact {
        is_directory: Some(directory),
        canonical_path: canonical.to_str().map(str::to_owned),
        ignores_case: case_behavior(&canonical),
        ..Default::default()
    };
    let start = if directory {
        Some(canonical.as_path())
    } else {
        canonical.parent()
    };
    if let Some(start) = start {
        row.git_root = nearest_git_root(start)
            .and_then(|dir| dir.to_str())
            .map(str::to_owned);
        row.git_directory = start.join(".git").is_dir();
    }
    if list && directory {
        let names = fs::read_dir(&canonical).and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.file_name().into_encoded_bytes()))
                .collect()
        });
        if let Ok(entries) = names {
            row.entries_known = true;
            row.entries = entries;
        }
    }
    row
}

pub(in crate::agentd) fn nearest_git_root(path: &Path) -> Option<&Path> {
    path.ancestors().find(|dir| dir.join(".git").exists())
}

#[cfg(target_os = "macos")]
fn case_behavior(path: &Path) -> Option<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: CString owns a NUL-terminated path for the duration of the call.
    match unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) } {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

#[cfg(not(target_os = "macos"))]
fn case_behavior(_: &Path) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentd::protocol::v6::git_term_agent_server::GitTermAgent as _;
    use crate::agentd::server::{GitTermAgentService, LegacyContentOwner};

    #[tokio::test]
    async fn repo_guidelines_facts_fold_linked_worktrees_and_preserve_exclusion_spelling() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let common = root.join("main/.git");
        let metadata = common.join("worktrees/linked");
        let linked = root.join("linked");
        fs::create_dir_all(&metadata).unwrap();
        fs::create_dir(&linked).unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", metadata.display()),
        )
        .unwrap();
        fs::write(metadata.join("commondir"), "../..\n").unwrap();
        let exclusion = linked.display().to_string();
        guidelines::save_settings(
            &root,
            &guidelines::GuidelinesSettings {
                enabled: true,
                off_repos: vec![exclusion.clone()],
            },
        )
        .unwrap();
        let path = linked.display().to_string();
        let mut request = tonic::Request::new(FolderFactsRequest {
            paths: vec![path.clone(), root.join("missing").display().to_string()],
            guidelines_path: Some(path),
            ..Default::default()
        });
        request.extensions_mut().insert(LegacyContentOwner);
        let service =
            GitTermAgentService::new("test".into()).with_workspace_config_root(root.clone());
        let rows = service
            .folder_facts(request)
            .await
            .unwrap()
            .into_inner()
            .rows;
        let facts = rows[0].guidelines.as_ref().unwrap();
        assert_eq!(Path::new(&facts.repo_path), root.join("main"));
        assert!(facts.off);
        assert_eq!(facts.exclusions, [exclusion]);
        assert!(rows[1].guidelines.is_none());
    }

    #[tokio::test]
    async fn missing_folder_still_reports_repo_guidelines() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("missing");
        let path = path.to_str().unwrap().to_owned();
        guidelines::save_settings(
            root.path(),
            &guidelines::GuidelinesSettings {
                enabled: true,
                off_repos: vec![path.clone()],
            },
        )
        .unwrap();
        let response = read(
            FolderFactsRequest {
                paths: vec![path.clone()],
                guidelines_path: Some(path.clone()),
                ..Default::default()
            },
            Some((root.path().to_owned(), None)),
        )
        .await
        .unwrap();
        let row = &response.rows[0];
        assert_eq!(row.is_directory, Some(false));
        assert!(row.canonical_path.is_none());
        let facts = row.guidelines.as_ref().unwrap();
        assert_eq!(facts.repo_path, path);
        assert!(facts.off);
    }

    #[tokio::test]
    async fn folder_facts_are_owner_only_and_return_unknown_for_a_stuck_path() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join("taken"), "").unwrap();
        let pending = root.join("pending");
        let _stuck = Reservation::acquire_at(pending.clone(), Instant::now() - DEADLINE).unwrap();
        // A question already running on a healthy folder does not hide its answer.
        let _overlapping = Reservation::acquire(root.clone()).unwrap();
        let service = GitTermAgentService::new("test".into());
        let request = FolderFactsRequest {
            paths: [&pending, &root, &root.join("missing")]
                .into_iter()
                .map(|path| path.to_str().unwrap().to_owned())
                .collect(),
            list_entries: Some(root.to_str().unwrap().to_owned()),
            guidelines_path: None,
        };
        let denied = service
            .folder_facts(tonic::Request::new(request.clone()))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        let mut owner = tonic::Request::new(request);
        owner.extensions_mut().insert(LegacyContentOwner);
        let rows = service.folder_facts(owner).await.unwrap().into_inner().rows;
        assert_eq!(rows[0].is_directory, None);
        assert_eq!(rows[1].git_root.as_deref(), root.to_str());
        assert!(rows[1].entries_known);
        assert!(rows[1].entries.contains(&b"taken".to_vec()));
        assert_eq!(rows[2].is_directory, Some(false));
    }
}
