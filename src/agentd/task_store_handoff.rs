use std::{fs, io, path::Path};

use gitterm_core::{
    state_lock::{self, LockError, StateLock, LOCK_FILE, TASK_CUTOVER_FILE, TASK_LOCK_FILE},
    tasks::{TaskStore, TaskStoreDocument},
};
use serde::{Deserialize, Serialize};

use super::task_host::TaskHostStartError;

const VERSION: u32 = 1;
const RECEIPT: &str = ".task-store-handoff.json";
const ARCHIVE: &str = "tasks.pre-agent.json";
const BACKUP_PREFIX: &str = "tasks-agent-handoff-";
const BACKUPS_TO_KEEP: usize = 5;

// Keep both leases until the executor has stopped its last writer.
#[derive(Debug)]
pub(super) struct TaskLeases {
    destination: StateLock,
    source: StateLock,
    pub(super) recovery_notice: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    version: u32,
    source: (u64, u64),
    archive: Option<String>,
    import_digest: [u8; 32],
    active: bool,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct SourceFence {
    version: u32,
    destination: (u64, u64),
}

#[cfg(target_os = "macos")]
pub(super) fn check_update_receipt(root: &Path) -> anyhow::Result<bool> {
    let path = root.join(RECEIPT);
    let saved: Option<Receipt> =
        super::state_handoff::read_optional(&path).map_err(|error| anyhow::anyhow!("{error}"))?;
    let Some(saved) = saved else { return Ok(false) };
    if saved.version != VERSION || saved.archive.as_deref().is_some_and(|path| path != ARCHIVE) {
        anyhow::bail!("unsupported task handoff receipt {}", path.display());
    }
    Ok(saved.active)
}

impl TaskLeases {
    pub(super) fn destination(&self) -> &StateLock {
        &self.destination
    }

    pub(super) fn backup_worker_migration(&self) -> Result<(), String> {
        let root = self.destination.root();
        let path = TaskStore::path_for_config_root(root);
        let bytes = read(&path)?.ok_or_else(|| format!("Missing task store {}", path.display()))?;
        let digest: String = digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let original = root.join(format!(
            ".task-store-before-worker-recovery-v1-{digest}.json.bak"
        ));
        if exists(&original)? {
            return Ok(());
        }
        write(&original, &bytes)
    }

    pub(super) fn backup(&self) -> Result<(), String> {
        let root = self.destination.root();
        let path = TaskStore::path_for_config_root(root);
        let bytes = read(&path)?.ok_or_else(|| format!("Missing task store {}", path.display()))?;
        let backup = root.join(format!(
            "{BACKUP_PREFIX}{}-{}.json.bak",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
            uuid::Uuid::new_v4(),
        ));
        write(&backup, &bytes)?;
        if let Err(error) = prune_backups(root, &backup) {
            eprintln!("[agent] prune task store backups: {error}");
        }
        Ok(())
    }

    pub(super) fn open<T>(
        desktop: &Path,
        agent: &Path,
        prepare: impl FnOnce() -> Result<T, TaskHostStartError>,
        validate: impl FnOnce(&TaskStore, bool) -> Result<(), String>,
    ) -> Result<(Self, TaskStore, T), TaskHostStartError> {
        let agent = state_lock::separate_agent_root(agent, desktop).map_err(|e| e.to_string())?;
        let destination = acquire(&agent, TASK_LOCK_FILE, false)?;
        let source = acquire(desktop, TASK_LOCK_FILE, true)?;
        state_lock::separate_agent_root(destination.root(), source.root())
            .map_err(|e| e.to_string())?;
        let desktop = source.root().to_path_buf();
        let agent = destination.root();
        let receipt_path = agent.join(RECEIPT);
        let task_path = TaskStore::path_for_config_root(agent);
        let source_path = TaskStore::path_for_config_root(&desktop);
        let archive_path = desktop.join(ARCHIVE);
        let fence_path = desktop.join(TASK_CUTOVER_FILE);
        let fence = SourceFence {
            version: VERSION,
            destination: destination.identity(),
        };
        let receipt: Option<Receipt> = read_json(&receipt_path)?;
        let installed_fence: Option<SourceFence> = read_json(&fence_path)?;
        let source_identity = source.identity();
        // The two roots record each other. After a restart changed the device
        // number, both records must still agree; one alone proves too little.
        let same_source =
            |receipt: &Receipt| state_lock::same_saved_directory(receipt.source, source_identity);
        let same_destination = |installed: &SourceFence| {
            installed.version == VERSION
                && state_lock::same_saved_directory(installed.destination, fence.destination)
        };
        let paired = match (&receipt, &installed_fence) {
            (Some(receipt), Some(installed)) => same_source(receipt) && same_destination(installed),
            // Before the fence exists, the import digest checked below is the
            // second proof that this is the root the receipt was written for.
            (Some(receipt), None) => !receipt.active && same_source(receipt),
            _ => false,
        };
        if let Some(receipt) = &receipt {
            if receipt.version != VERSION || (receipt.source != source_identity && !paired) {
                return Err(format!("Task handoff receipt {} requires a compatible agent and the original desktop root", receipt_path.display()).into());
            }
            if receipt
                .archive
                .as_deref()
                .is_some_and(|path| path != ARCHIVE)
            {
                return Err(format!("Unknown task archive in {}", receipt_path.display()).into());
            }
        }
        if installed_fence
            .as_ref()
            .is_some_and(|installed| installed != &fence && !paired)
            || (installed_fence.is_some() && receipt.is_none())
        {
            return Err(format!(
                "Restore the original agent root recorded by {} before starting tasks",
                fence_path.display()
            )
            .into());
        }
        if receipt.as_ref().is_some_and(|receipt| receipt.active) {
            if installed_fence.is_none() {
                return Err(format!("Missing task cutover fence {}", fence_path.display()).into());
            }
            let prepared = prepare()?;
            // An active cutover can retain a worker's guarded checkout.
            // Only first import must prove that the legacy writer drained.
            let store = load_existing(&task_path)?;
            let recovery_notice = archive_reappeared_tasks(&source_path)?;
            return Ok((
                Self {
                    destination,
                    source,
                    recovery_notice,
                },
                store,
                prepared,
            ));
        }

        // Probe before reading task data so retries behind a running desktop
        // stay cheap. Release both desktop locks for decoding and PID probes.
        drop(acquire(&desktop, LOCK_FILE, true)?);
        drop(source);
        let shutdown = desktop.join(".gpui-shutdown-pending");
        if exists(&shutdown)? {
            return Err(format!("Previous GPUI shutdown is unresolved at {}; recover and quit GPUI before migrating tasks", shutdown.display()).into());
        }
        let prepared = prepare()?;
        let legacy = read(&source_path)?;
        let archived = read(&archive_path)?;
        let staged = read(&task_path)?;
        let expected_archive =
            (legacy.is_some() || archived.is_some()).then(|| ARCHIVE.to_string());
        let empty;
        let import = match (&legacy, &archived) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "Conflicting legacy task files {} and {}",
                    source_path.display(),
                    archive_path.display()
                )
                .into());
            }
            (Some(bytes), None) => bytes,
            (None, Some(bytes)) if receipt.is_some() => bytes,
            (None, Some(_)) => {
                return Err(format!(
                    "Task archive {} has no handoff receipt",
                    archive_path.display()
                )
                .into());
            }
            (None, None) => match &staged {
                Some(bytes) => bytes,
                None => {
                    empty = serde_json::to_vec(&TaskStoreDocument::default())
                        .map_err(|e| e.to_string())?;
                    &empty
                }
            },
        };
        let import_digest = digest(import);
        let (mut receipt, new_receipt) = match receipt {
            Some(receipt)
                if receipt.import_digest == import_digest
                    && receipt.archive == expected_archive =>
            {
                (receipt, false)
            }
            Some(_) => {
                return Err(format!(
                    "Legacy tasks differ from the pending handoff {}",
                    receipt_path.display()
                )
                .into());
            }
            None => {
                if staged.is_some() && expected_archive.is_some() {
                    return Err(format!("Both {} and the legacy root contain tasks; resolve the conflicting task stores before migration", task_path.display()).into());
                }
                (
                    Receipt {
                        version: VERSION,
                        source: source_identity,
                        archive: expected_archive,
                        import_digest,
                        active: false,
                    },
                    true,
                )
            }
        };
        if staged.as_ref().is_some_and(|bytes| bytes != import) {
            return Err(format!(
                "Pending agent task file {} does not match the import",
                task_path.display()
            )
            .into());
        }
        let import_path = if legacy.is_some() {
            &source_path
        } else if archived.is_some() {
            &archive_path
        } else {
            &task_path
        };
        let store = TaskStore::from_handoff_bytes(import_path, &task_path, import)
            .map_err(|e| e.to_string())?;
        validate(&store, receipt.archive.is_none())?;

        let source = acquire(&desktop, TASK_LOCK_FILE, true)?;
        let _desktop_lifetime = acquire(source.root(), LOCK_FILE, true)?;
        if exists(&shutdown)? {
            return Err(format!("Previous GPUI shutdown is unresolved at {}; recover and quit GPUI before migrating tasks", shutdown.display()).into());
        }
        // A legacy writer can win the race between the probe and commit.
        // Compare the exact snapshot while its locks now exclude writers.
        if source.identity() != source_identity
            || _desktop_lifetime.identity() != source_identity
            || read_json::<SourceFence>(&fence_path)? != installed_fence
            || read(&source_path)? != legacy
            || read(&archive_path)? != archived
        {
            return Err("Desktop tasks changed during handoff validation; retrying"
                .to_string()
                .into());
        }
        if new_receipt {
            write_json(&receipt_path, &receipt)?;
        }
        if staged.is_some() {
            sync_dir(agent)?;
        } else {
            write(&task_path, import)?;
        }
        // Fence old supported launches before removing their lookup path.
        if installed_fence.is_none() {
            write_json(&fence_path, &fence)?;
        }
        if legacy.is_some() {
            fs::rename(&source_path, &archive_path).map_err(|e| {
                format!(
                    "Archive legacy tasks {} to {}: {e}",
                    source_path.display(),
                    archive_path.display()
                )
            })?;
        }
        sync_dir(&desktop)?;
        receipt.active = true;
        write_json(&receipt_path, &receipt)?;
        Ok((
            Self {
                destination,
                source,
                recovery_notice: None,
            },
            store,
            prepared,
        ))
    }
}

/// Rebind a previously active handoff after an explicitly selected root copy.
pub fn recover_task_store(desktop: &Path, agent: &Path) -> Result<(), String> {
    let agent = state_lock::separate_agent_root(agent, desktop).map_err(|e| e.to_string())?;
    let destination = acquire(&agent, TASK_LOCK_FILE, false).map_err(|e| e.to_string())?;
    let store = load_existing(&TaskStore::path_for_config_root(destination.root()))?;
    super::task_host::refuse_live_launches(&store, false)?;
    let source = acquire(desktop, TASK_LOCK_FILE, true).map_err(|e| e.to_string())?;
    state_lock::separate_agent_root(destination.root(), source.root())
        .map_err(|e| e.to_string())?;
    let leases = TaskLeases {
        destination,
        source,
        recovery_notice: None,
    };
    let desktop = leases.source.root();
    let agent = leases.destination.root();
    let _desktop_lifetime = acquire(desktop, LOCK_FILE, true).map_err(|e| e.to_string())?;
    for name in ["tasks.json", ".gpui-shutdown-pending"] {
        let path = desktop.join(name);
        if exists(&path)? {
            return Err(format!(
                "Resolve {} before recovering the task handoff",
                path.display()
            ));
        }
    }
    let receipt_path = agent.join(RECEIPT);
    let fence_path = desktop.join(TASK_CUTOVER_FILE);
    let mut receipt: Receipt = read_json(&receipt_path)?
        .ok_or_else(|| format!("Missing active receipt {}", receipt_path.display()))?;
    let mut fence: SourceFence = read_json(&fence_path)?
        .ok_or_else(|| format!("Missing cutover fence {}", fence_path.display()))?;
    if !receipt.active || receipt.version != VERSION || fence.version != VERSION {
        return Err("Recovery requires a supported, previously active task handoff".into());
    }
    let archive = desktop.join(ARCHIVE);
    match (receipt.archive.as_deref(), read(&archive)?) {
        (Some(ARCHIVE), Some(bytes)) if digest(&bytes) == receipt.import_digest => {}
        (None, None)
            if receipt.source == leases.source.identity()
                || fence.destination == leases.destination.identity() => {}
        _ => {
            return Err(format!(
                "Task archive {} does not match the receipt",
                archive.display()
            ))
        }
    }
    leases.backup()?;
    // An interrupted rebind stays fenced and can be retried with the same roots.
    fence.destination = leases.destination.identity();
    receipt.source = leases.source.identity();
    write_json(&fence_path, &fence)?;
    write_json(&receipt_path, &receipt)?;
    Ok(())
}

/// The desktop task lease excludes legacy writers during this move. Keep
/// the original bytes in the desktop filesystem even if decoding fails.
fn archive_reappeared_tasks(source: &Path) -> Result<Option<String>, String> {
    let Some(bytes) = read(source)? else {
        return Ok(None);
    };
    let root = source.parent().expect("legacy task store has a root");
    let backup_dir = root.join(format!("tasks-agent-legacy-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&backup_dir).map_err(|error| {
        format!(
            "Create recovery directory {}: {error}",
            backup_dir.display()
        )
    })?;
    sync_dir(root)?;
    let backup = backup_dir.join(gitterm_core::tasks::TASKS_FILE_NAME);
    fs::rename(source, &backup).map_err(|error| {
        format!(
            "Move legacy tasks {} to {}: {error}",
            source.display(),
            backup.display()
        )
    })?;
    sync_dir(&backup_dir)?;
    sync_dir(root)?;

    let tasks = match serde_json::from_slice::<TaskStoreDocument>(&bytes) {
        Ok(document) if document.tasks.is_empty() => "The file held no tasks.".into(),
        Ok(document) => {
            let names = document
                .tasks
                .iter()
                .map(|task| format!("{:?} ({})", task.title, task.task_id))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Saved legacy tasks include {names}.")
        }
        Err(error) => format!("Task names could not be read from the preserved file ({error})."),
    };
    let notice = format!(
        "An older GitTerm wrote a legacy task file. The agent's tasks are active. The legacy file was preserved at {}. {tasks}",
        backup.display()
    );
    eprintln!("[agent] {notice}");
    Ok(Some(notice))
}

fn prune_backups(root: &Path, just_saved: &Path) -> Result<(), String> {
    let mut backups = Vec::new();
    for entry in fs::read_dir(root).map_err(|error| format!("Read {}: {error}", root.display()))? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let Some(stamp_and_id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(BACKUP_PREFIX))
            .and_then(|name| name.strip_suffix(".json.bak"))
        else {
            continue;
        };
        let Some((stamp, id)) = stamp_and_id.split_once('-') else {
            continue;
        };
        if chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S%.fZ").is_ok()
            && uuid::Uuid::parse_str(id).is_ok()
            && entry
                .file_type()
                .map_err(|error| error.to_string())?
                .is_file()
            && entry.path() != just_saved
        {
            backups.push(entry.path());
        }
    }
    backups.sort_unstable_by(|left, right| right.cmp(left));
    for path in backups.into_iter().skip(BACKUPS_TO_KEEP - 1) {
        fs::remove_file(&path).map_err(|error| format!("Remove {}: {error}", path.display()))?;
    }
    sync_dir(root)
}

fn acquire(root: &Path, name: &str, desktop: bool) -> Result<StateLock, TaskHostStartError> {
    StateLock::acquire_named(root, name).map_err(|error| match error {
        LockError::Busy { .. } => TaskHostStartError::LockBusy {
            message: format!(
                "{} is busy; waiting for the other task owner to quit",
                root.join(name).display()
            ),
            desktop,
        },
        other => other.to_string().into(),
    })
}

fn exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("Inspect {}: {error}", path.display())),
    }
}

fn open_existing(path: &Path) -> Result<Option<fs::File>, String> {
    match state_lock::checked_state_file(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "Open task handoff file {}: {error}",
            path.display()
        )),
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let Some(mut file) = open_existing(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("Read {}: {e}", path.display()))?;
    Ok(Some(bytes))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    read(path)?
        .map(|bytes| {
            serde_json::from_slice(&bytes).map_err(|e| format!("Decode {}: {e}", path.display()))
        })
        .transpose()
}

fn load_existing(path: &Path) -> Result<TaskStore, String> {
    if open_existing(path)?.is_none() {
        return Err(format!(
            "Missing task store {}; restore it before starting tasks",
            path.display()
        ));
    }
    TaskStore::load(path).map_err(|e| e.to_string())
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .try_into()
        .expect("SHA-256 digest")
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    write(
        path,
        &serde_json::to_vec(value).map_err(|e| format!("Encode {}: {e}", path.display()))?,
    )
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    super::local_host::atomic_write(path, bytes)?;
    sync_dir(path.parent().expect("task handoff file has a root"))
}

fn sync_dir(root: &Path) -> Result<(), String> {
    #[cfg(unix)]
    fs::File::open(root)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("Sync task handoff directory {}: {e}", root.display()))?;
    let _ = root;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_store(
        desktop: &Path,
        agent: &Path,
        validate: impl Fn(&TaskStore) -> Result<(), String>,
    ) -> Result<(TaskLeases, TaskStore), TaskHostStartError> {
        TaskLeases::open(
            desktop,
            agent,
            || Ok(()),
            |store, permit_recovery| {
                if !permit_recovery {
                    validate(store)?;
                }
                Ok(())
            },
        )
        .map(|(leases, store, ())| (leases, store))
    }

    #[test]
    fn validates_before_locking_and_rejects_a_concurrent_desktop_save() {
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let path = desktop.path().join("tasks.json");
        fs::write(&path, br#"{"schema_version":1,"tasks":[]}"#).unwrap();
        let latest = br#"{"schema_version":1,"tasks":[],"opaque":"last save"}"#;
        let error = open_store(desktop.path(), agent.path(), |_| {
            let _lifetime = StateLock::acquire(desktop.path()).unwrap();
            let _tasks = StateLock::acquire_named(desktop.path(), TASK_LOCK_FILE).unwrap();
            fs::write(&path, latest).unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("changed during handoff validation"));
        assert_eq!(fs::read(&path).unwrap(), latest);
        assert!(!agent.path().join(RECEIPT).exists());
        assert!(!desktop.path().join(TASK_CUTOVER_FILE).exists());
        open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
        assert_eq!(fs::read(agent.path().join("tasks.json")).unwrap(), latest);
    }

    #[test]
    fn active_handoff_preserves_reappeared_tasks_and_names_them_without_importing() {
        use gitterm_core::tasks::*;
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let source = TaskStore::path_for_config_root(desktop.path());
        let target = TaskStore::path_for_config_root(agent.path());
        let initial = br#"{"schema_version":1,"tasks":[],"origin":"first handoff"}"#;
        fs::write(&source, initial).unwrap();
        open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
        let authoritative = fs::read(&target).unwrap();

        let task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: TaskRecord::fresh_id(),
                title: "Saved by legacy GPUI".into(),
                objective: "Keep this in the legacy backup".into(),
                workspace: WorkspaceIdentity {
                    name: "fixture".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: desktop.path().into(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: desktop.path().join(".git"),
                    remote_url: None,
                },
                issue: None,
                base: GitBase {
                    reference: "main".into(),
                    commit: "a".repeat(40),
                },
                branch: "task/reappeared".into(),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::PlanOnly,
            },
            "2026-12-13T00:00:00Z",
        );
        TaskStore::load(&source)
            .unwrap()
            .insert(task.clone())
            .unwrap();
        let reappeared = fs::read(&source).unwrap();
        let (leases, store, ()) = TaskLeases::open(
            desktop.path(),
            agent.path(),
            || Ok(()),
            |_, _| panic!("an active store is reconciled after opening it"),
        )
        .unwrap();
        let backup = fs::read_dir(desktop.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("tasks-agent-legacy-")
            })
            .unwrap()
            .join(TASKS_FILE_NAME);
        let notice = leases.recovery_notice.as_deref().unwrap();
        assert!(notice.contains(&task.title));
        assert!(notice.contains(&task.task_id));
        assert!(notice.contains(backup.to_str().unwrap()));
        assert!(!source.exists());
        assert!(store.tasks().is_empty());
        assert_eq!(fs::read(&target).unwrap(), authoritative);
        assert_eq!(fs::read(&backup).unwrap(), reappeared);
        assert_eq!(fs::read(desktop.path().join(ARCHIVE)).unwrap(), initial);
        drop(leases);

        let (leases, _) = open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
        assert!(leases.recovery_notice.is_none());
        assert_eq!(fs::read(backup).unwrap(), reappeared);
    }

    // Also accept a private, read-only fixture copied from a real desktop.
    #[cfg(target_os = "macos")]
    #[test]
    fn handoff_accepts_recorded_foreign_pids() {
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let source = desktop.path().join("tasks.json");
        if let Some(fixture) = std::env::var_os("GITTERM_HANDOFF_TEST_LEGACY_COPY") {
            fs::copy(fixture, &source).unwrap();
        } else {
            use gitterm_core::tasks::*;
            let mut task = TaskRecord::new_draft(
                NewTaskRecord {
                    task_id: TaskRecord::fresh_id(),
                    title: "Migration fixture".into(),
                    objective: "Ignore a recycled process owned by another user".into(),
                    workspace: WorkspaceIdentity {
                        name: "fixture".into(),
                        location: WorkspaceLocationIdentity::Local {
                            directory: desktop.path().into(),
                        },
                    },
                    repository: RepositoryIdentity {
                        common_dir: desktop.path().join(".git"),
                        remote_url: None,
                    },
                    issue: None,
                    base: GitBase {
                        reference: "main".into(),
                        commit: "a".repeat(40),
                    },
                    branch: "task/migration".into(),
                    executor: ExecutorTarget::Local,
                    harness: None,
                    stopping_boundary: StoppingBoundary::PlanOnly,
                },
                "2026-12-13T00:00:00Z",
            );
            task.sessions.push(gitterm_core::tasks::TaskSessionRecord {
                task_session_id: uuid::Uuid::new_v4().to_string(),
                label: "recorded process".into(),
                harness: None,
                conversation: None,
                objective_delivery: Default::default(),
                worker: None,
                extra: Default::default(),
                launch_identity: Some(gitterm_core::tasks::LaunchIdentity {
                    pid: 1,
                    birth: "1".into(),
                }),
                created_at: "2026-12-13T00:00:00Z".into(),
                updated_at: "2026-12-13T00:00:00Z".into(),
            });
            TaskStore::load(&source).unwrap().insert(task).unwrap();
        }
        let expected = fs::read(&source).unwrap();
        let (_, store) = open_store(desktop.path(), agent.path(), |store| {
            super::super::task_host::refuse_live_launches(store, false)
        })
        .unwrap();
        super::super::task_host::refuse_live_launches(&store, true).unwrap();
        assert!(!source.exists());
        assert!(
            read_json::<Receipt>(&agent.path().join(RECEIPT))
                .unwrap()
                .unwrap()
                .active
        );
        assert_eq!(fs::read(desktop.path().join(ARCHIVE)).unwrap(), expected);
        assert_eq!(fs::read(agent.path().join("tasks.json")).unwrap(), expected);
        eprintln!(
            "Verified {} legacy bytes across {} tasks",
            expected.len(),
            store.tasks().len()
        );
    }

    #[test]
    fn imports_an_uninspectable_session_and_allows_owner_release() {
        use gitterm_core::tasks::*;
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let old = "2026-12-13T00:00:00Z";
        let new = "2026-12-14T00:00:00Z";
        let mut source = TaskStore::load(TaskStore::path_for_config_root(desktop.path())).unwrap();
        for (id, birth) in [("uninspectable", "invalid"), ("healthy", "1")] {
            let mut task = TaskRecord::new_draft(
                NewTaskRecord {
                    task_id: id.into(),
                    title: id.into(),
                    objective: "Reopen a saved checkout".into(),
                    workspace: WorkspaceIdentity {
                        name: "fixture".into(),
                        location: WorkspaceLocationIdentity::Local {
                            directory: desktop.path().into(),
                        },
                    },
                    repository: RepositoryIdentity {
                        common_dir: desktop.path().join(".git"),
                        remote_url: None,
                    },
                    issue: None,
                    base: GitBase {
                        reference: "main".into(),
                        commit: "a".repeat(40),
                    },
                    branch: format!("task/{id}"),
                    executor: ExecutorTarget::Local,
                    harness: None,
                    stopping_boundary: StoppingBoundary::PlanOnly,
                },
                old,
            );
            task.worktree = TaskWorktree {
                state: TaskWorktreeState::Ready,
                path: Some(desktop.path().join(id)),
            };
            task.sessions.push(TaskSessionRecord {
                task_session_id: id.into(),
                label: id.into(),
                harness: None,
                conversation: None,
                objective_delivery: Default::default(),
                worker: None,
                extra: Default::default(),
                launch_identity: Some(LaunchIdentity {
                    pid: 1,
                    birth: birth.into(),
                }),
                created_at: old.into(),
                updated_at: old.into(),
            });
            source.insert(task).unwrap();
        }
        let (leases, mut store) = open_store(desktop.path(), agent.path(), |store| {
            super::super::task_host::refuse_live_launches(store, false)
        })
        .unwrap();
        let targets = store
            .worker_recovery_targets()
            .into_iter()
            .map(|target| super::super::worker_recovery::RecoveryCheck::new(target, true))
            .collect();
        let pending = super::super::worker_recovery::reconcile(
            &mut store,
            targets,
            agent.path(),
            &leases,
            true,
        )
        .unwrap();
        assert_eq!(pending.len(), 1);
        assert!(store
            .get("healthy")
            .unwrap()
            .worker_recovery_fences
            .is_empty());
        let row = store.get("uninspectable").unwrap();
        let [fence] = row.worker_recovery_fences.as_slice() else {
            panic!("expected one checkout fence");
        };
        assert_eq!(fence.reason, WorkerRecoveryReason::InspectionUnavailable);
        assert!(store
            .attest_worker_folder(
                "uninspectable",
                &desktop.path().join("uninspectable"),
                &row.updated_at.clone(),
                &fence.clone(),
                "local-owner",
                new,
            )
            .unwrap());
        assert!(store
            .get("uninspectable")
            .unwrap()
            .worker_recovery_fences
            .is_empty());
        assert!(!store
            .worker_recovery_targets()
            .iter()
            .any(|target| target.task_id == "uninspectable"));
    }

    #[test]
    fn restores_a_copied_handoff_and_rotates_agent_start_backups() {
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let copied_agent = tempfile::tempdir().unwrap();
        let legacy = br#"{"schema_version":1,"tasks":[],"unknown":"legacy bytes"}"#;
        fs::write(desktop.path().join("tasks.json"), legacy).unwrap();
        let old_backups: Vec<_> = (0..13)
            .map(|_| {
                let path = agent.path().join(format!(
                    "tasks-20261208T120000.000000000Z-{}.json.bak",
                    uuid::Uuid::new_v4()
                ));
                fs::write(&path, b"historical backup").unwrap();
                path
            })
            .collect();
        let old_folder = agent.path().join("backup-agent-owns-20261208");
        fs::create_dir(&old_folder).unwrap();
        let old_folder_file = old_folder.join("tasks.json");
        fs::write(&old_folder_file, b"older task store").unwrap();
        {
            let (leases, _) = open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
            for _ in 0..8 {
                leases.backup().unwrap();
            }
        }
        let backups: Vec<_> = fs::read_dir(agent.path())
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(BACKUP_PREFIX)
                    .then_some(path)
            })
            .collect();
        assert_eq!(backups.len(), BACKUPS_TO_KEEP);
        assert!(backups.iter().all(|path| fs::read(path).unwrap() == legacy));

        assert!(old_backups
            .iter()
            .all(|path| fs::read(path).unwrap() == b"historical backup"));
        assert_eq!(fs::read(old_folder_file).unwrap(), b"older task store");

        let later = br#"{"schema_version":1,"tasks":[],"unknown":"current agent bytes"}"#;
        fs::write(copied_agent.path().join("tasks.json"), later).unwrap();
        fs::copy(
            agent.path().join(RECEIPT),
            copied_agent.path().join(RECEIPT),
        )
        .unwrap();
        assert!(open_store(desktop.path(), copied_agent.path(), |_| Ok(()))
            .unwrap_err()
            .to_string()
            .contains("original agent root"));
        fs::write(desktop.path().join(ARCHIVE), b"wrong archive").unwrap();
        assert!(recover_task_store(desktop.path(), copied_agent.path()).is_err());
        fs::write(desktop.path().join(ARCHIVE), legacy).unwrap();
        recover_task_store(desktop.path(), copied_agent.path()).unwrap();
        recover_task_store(desktop.path(), copied_agent.path()).unwrap();
        assert!(open_store(desktop.path(), copied_agent.path(), |_| panic!(
            "must not re-import the archived source"
        ))
        .is_ok());
        assert_eq!(
            fs::read(copied_agent.path().join("tasks.json")).unwrap(),
            later
        );
        assert_eq!(fs::read(desktop.path().join(ARCHIVE)).unwrap(), legacy);
    }

    #[test]
    fn resumes_archived_source_only_while_the_receipt_is_pending() {
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let desktop_id = acquire(desktop.path(), TASK_LOCK_FILE, true)
            .unwrap()
            .identity();
        let agent_id = acquire(agent.path(), TASK_LOCK_FILE, false)
            .unwrap()
            .identity();
        let open = |validator: fn(&TaskStore) -> Result<(), String>| {
            open_store(desktop.path(), agent.path(), validator)
        };
        let source = desktop.path().join(ARCHIVE);
        let destination = TaskStore::path_for_config_root(agent.path());
        let migration = agent.path().join(RECEIPT);
        let bytes = br#"{"schema_version":1,"tasks":[],"opaque":{"future":true}}"#;
        fs::write(&source, bytes).unwrap();
        fs::write(&destination, b"conflicting staged file").unwrap();
        write_json(
            &desktop.path().join(TASK_CUTOVER_FILE),
            &SourceFence {
                version: VERSION,
                destination: agent_id,
            },
        )
        .unwrap();
        write_json(
            &migration,
            &Receipt {
                version: VERSION,
                source: desktop_id,
                archive: Some(ARCHIVE.into()),
                import_digest: digest(bytes),
                active: false,
            },
        )
        .unwrap();

        assert!(open(|_| Ok(()))
            .unwrap_err()
            .to_string()
            .contains("does not match"));
        assert_eq!(fs::read(&destination).unwrap(), b"conflicting staged file");
        assert!(!read_json::<Receipt>(&migration).unwrap().unwrap().active);
        fs::remove_file(&destination).unwrap();
        open(|_| Ok(())).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), bytes);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert!(!TaskStore::path_for_config_root(desktop.path()).exists());

        fs::write(&destination, br#"{"schema_version":1,"tasks":[]}"#).unwrap();
        let desktop_client = StateLock::acquire(desktop.path()).unwrap();
        open(|_| panic!("active store must never reimport its archive")).unwrap();
        assert_ne!(fs::read(&destination).unwrap(), bytes);
        drop(desktop_client);
        fs::remove_file(&destination).unwrap();
        assert!(open(|_| Ok(()))
            .unwrap_err()
            .to_string()
            .contains("Missing task store"));
        assert!(!destination.exists());
    }

    /// What a restart does to a saved record: same inode, other device number.
    #[cfg(target_os = "macos")]
    fn other_device((device, inode): (u64, u64)) -> (u64, u64) {
        (device + 2, inode)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn active_handoff_opens_after_a_restart_changed_the_device_number() {
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        fs::write(
            desktop.path().join("tasks.json"),
            br#"{"schema_version":1,"tasks":[]}"#,
        )
        .unwrap();
        open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
        let tasks = agent.path().join("tasks.json");
        let current = br#"{"schema_version":1,"tasks":[],"opaque":"agent's own"}"#;
        fs::write(&tasks, current).unwrap();
        let (receipt_path, fence_path) = (
            agent.path().join(RECEIPT),
            desktop.path().join(TASK_CUTOVER_FILE),
        );
        let receipt: Receipt = read_json(&receipt_path).unwrap().unwrap();
        let fence: SourceFence = read_json(&fence_path).unwrap().unwrap();
        let save = |source, destination| {
            let mut receipt: Receipt = read_json(&receipt_path).unwrap().unwrap();
            receipt.source = source;
            write_json(&receipt_path, &receipt).unwrap();
            write_json(
                &fence_path,
                &SourceFence {
                    version: VERSION,
                    destination,
                },
            )
            .unwrap();
            open_store(desktop.path(), agent.path(), |_| {
                panic!("an active handoff must not import again")
            })
        };
        let (source, destination) = (receipt.source, fence.destination);
        let replaced = |(device, inode): (u64, u64)| (device + 2, inode + 1);
        for (saved_source, saved_destination) in [
            (other_device(source), destination),
            (source, other_device(destination)),
            (other_device(source), other_device(destination)),
        ] {
            save(saved_source, saved_destination).unwrap();
        }
        // One record that still fits does not vouch for the other.
        for (saved_source, saved_destination) in [
            (replaced(source), other_device(destination)),
            (other_device(source), replaced(destination)),
            (source, replaced(destination)),
            (replaced(source), destination),
        ] {
            assert!(save(saved_source, saved_destination).is_err());
        }
        assert_eq!(fs::read(&tasks).unwrap(), current);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pending_handoff_finishes_after_a_restart_changed_the_device_number() {
        for fenced in [false, true] {
            let desktop = tempfile::tempdir().unwrap();
            let agent = tempfile::tempdir().unwrap();
            let identity = |root: &Path| acquire(root, TASK_LOCK_FILE, true).unwrap().identity();
            let bytes = br#"{"schema_version":1,"tasks":[],"opaque":1}"#;
            fs::write(desktop.path().join("tasks.json"), bytes).unwrap();
            let fence_path = desktop.path().join(TASK_CUTOVER_FILE);
            let fence = |destination| {
                write_json(
                    &fence_path,
                    &SourceFence {
                        version: VERSION,
                        destination,
                    },
                )
                .unwrap()
            };
            write_json(
                &agent.path().join(RECEIPT),
                &Receipt {
                    version: VERSION,
                    source: other_device(identity(desktop.path())),
                    archive: Some(ARCHIVE.into()),
                    import_digest: digest(bytes),
                    active: false,
                },
            )
            .unwrap();
            if fenced {
                fence(other_device(identity(agent.path())));
                // A fence that changes while the tasks are checked is still
                // another owner at work, even if only the device differs.
                let live = identity(agent.path());
                assert!(open_store(desktop.path(), agent.path(), |_| {
                    fence(live);
                    Ok(())
                })
                .unwrap_err()
                .to_string()
                .contains("changed during handoff validation"));
                fence(other_device(live));
            }
            open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
            assert_eq!(fs::read(agent.path().join("tasks.json")).unwrap(), bytes);
            assert_eq!(fs::read(desktop.path().join(ARCHIVE)).unwrap(), bytes);
            open_store(desktop.path(), agent.path(), |_| {
                panic!("a finished handoff must not import again")
            })
            .unwrap();
        }
    }

    #[test]
    fn migration_backups_follow_source_contents() {
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let (leases, store) = open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
        let before = fs::read(store.path()).unwrap();
        leases.backup_worker_migration().unwrap();
        leases.backup_worker_migration().unwrap();
        let mut after = before.clone();
        after.push(b'\n');
        fs::write(store.path(), &after).unwrap();
        leases.backup_worker_migration().unwrap();

        let mut backups = fs::read_dir(agent.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".task-store-before-worker-recovery-v1-")
            })
            .map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>();
        backups.sort();
        assert_eq!(backups, [before, after]);
    }

    #[test]
    #[ignore = "uses the isolated December rehearsal copy"]
    fn measure_worker_recovery_on_copied_store() {
        use std::path::PathBuf;
        use std::time::{Duration, Instant};
        let source = PathBuf::from(
            std::env::var_os("GITTERM_STAGE5_REHEARSAL_COPY")
                .expect("set GITTERM_STAGE5_REHEARSAL_COPY to a scratch copy"),
        );
        let source = source.canonicalize().unwrap();
        assert!(
            source.starts_with("/private/tmp/stage5/fixtures")
                || source.starts_with("/tmp/stage5/fixtures")
        );
        std::thread::spawn(move || {
            let desktop = tempfile::tempdir().unwrap();
            let agent = tempfile::tempdir().unwrap();
            fs::copy(&source, desktop.path().join("tasks.json")).unwrap();
            let opened = Instant::now();
            let (leases, mut store) = open_store(desktop.path(), agent.path(), |_| Ok(())).unwrap();
            let open_elapsed = opened.elapsed();
            let scanned = Instant::now();
            let targets = store.worker_recovery_targets();
            let scan_elapsed = scanned.elapsed();
            let sampled = Instant::now();
            let observations = targets.into_iter().map(|target| {
                let evidence = super::super::worker_recovery::inspect(agent.path(), &target, true, true);
                (target, evidence)
            }).collect::<Vec<_>>();
            let probe_elapsed = sampled.elapsed();
            let started = Instant::now();
            let mut backup_elapsed = Duration::ZERO;
            let timestamp = "2026-12-14T04:30:00Z";
            let affected = store.reconcile_worker_recovery(&observations, timestamp, true, None, || {
                let backup_started = Instant::now();
                leases.backup_worker_migration()?;
                backup_elapsed = backup_started.elapsed();
                Ok(())
            }).unwrap();
            let december = [1156, 12785, 17107, 19140, 68605];
            for pid in december {
                let (target, evidence) = observations.iter().find(|(target, _)| {
                    target.identity.as_ref().is_some_and(|identity| identity.pid == pid)
                }).unwrap_or_else(|| panic!("December PID {pid} missing from real observations"));
                let row = store.get(&target.task_id).unwrap();
                eprintln!("December PID {pid}: {evidence:?}; task {:?}", row.lifecycle);
                assert_eq!(*evidence, gitterm_core::tasks::WorkerRecoveryEvidence::Drained(
                    gitterm_core::tasks::WorkerExitDisposition::Interrupted,
                ));
                assert!(row.worker_recovery_fences.iter().all(|fence| fence.session_id != target.session_id));
            }
            let committed = started.elapsed() - backup_elapsed;
            let migrated = fs::read(store.path()).unwrap();
            let prior_revision = store.revision();
            assert_eq!(store.reconcile_worker_recovery(&observations, timestamp, true, None, || {
                panic!("migration repeated its backup");
            }).unwrap(), 0);
            assert_eq!(store.revision(), prior_revision);
            assert_eq!(fs::read(store.path()).unwrap(), migrated);
            let bytes = fs::metadata(&source).unwrap().len();
            eprintln!(
                "stage 5 migration: {bytes} input bytes, {} committed bytes, {} observations, {affected} changed,                  open={open_elapsed:?} scan={scan_elapsed:?} probe={probe_elapsed:?} backup={backup_elapsed:?}                  recovery_candidate_and_commit={committed:?}",
                migrated.len(), observations.len()
            );
        }).join().unwrap();
    }
}
