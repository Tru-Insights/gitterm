//! Local-owner folder probes. Each blocking probe owns its reservation until
//! the filesystem returns, even after the RPC has given up waiting.
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use gitterm_core::remote::content::MAX_FOLDER_FACT_PATHS;

use super::super::protocol::v6::{FolderFact, FolderFactsRequest, FolderFactsResponse};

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

pub(super) async fn read(input: FolderFactsRequest) -> Result<FolderFactsResponse, &'static str> {
    if input.paths.len() > MAX_FOLDER_FACT_PATHS
        || input
            .paths
            .iter()
            .any(|path| !Path::new(path).is_absolute())
        || input
            .list_entries
            .as_ref()
            .is_some_and(|path| !input.paths.contains(path))
    {
        return Err("Folder facts require up to 256 absolute paths");
    }
    let rows = futures_util::future::join_all(input.paths.into_iter().map(|path| {
        let list = input.list_entries.as_ref() == Some(&path);
        async move {
            let Some(reservation) = Reservation::acquire(PathBuf::from(path)) else {
                return FolderFact::default();
            };
            let result = tokio::time::timeout(
                DEADLINE,
                tokio::task::spawn_blocking(move || inspect(&reservation.0, list)),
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
