use std::{fs, io, path::Path};

use gitterm_core::{
    state_lock::{self, StateLock, LOCK_FILE, TASK_CUTOVER_FILE, TASK_LOCK_FILE},
    tasks::{TaskStore, TaskStoreDocument},
};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
const RECEIPT: &str = ".task-store-handoff.json";
const ARCHIVE: &str = "tasks.pre-agent.json";
const BACKUPS_TO_KEEP: usize = 5;

// Keep both leases until the executor has stopped its last writer.
pub(super) struct TaskLeases {
    destination: StateLock,
    source: StateLock,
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

impl TaskLeases {
    pub(super) fn destination(&self) -> &StateLock {
        &self.destination
    }

    pub(super) fn acquire(desktop: &Path, agent: &Path) -> Result<Self, String> {
        let agent = state_lock::separate_agent_root(agent, desktop).map_err(|e| e.to_string())?;
        let destination = acquire(&agent, TASK_LOCK_FILE)?;
        let source = acquire(desktop, TASK_LOCK_FILE)?;
        state_lock::separate_agent_root(destination.root(), source.root())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            destination,
            source,
        })
    }

    pub(super) fn backup(&self) -> Result<(), String> {
        let root = self.destination.root();
        let path = TaskStore::path_for_config_root(root);
        let bytes = read(&path)?.ok_or_else(|| format!("Missing task store {}", path.display()))?;
        let backup = root.join(format!(
            "tasks-{}-{}.json.bak",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
            uuid::Uuid::new_v4(),
        ));
        write(&backup, &bytes)?;
        if let Err(error) = prune_backups(root, &backup) {
            eprintln!("[agent] prune task store backups: {error}");
        }
        Ok(())
    }

    pub(super) fn open(
        &self,
        validate_legacy: impl Fn(&TaskStore) -> Result<(), String>,
    ) -> Result<TaskStore, String> {
        let desktop = self.source.root();
        let agent = self.destination.root();
        let receipt_path = agent.join(RECEIPT);
        let task_path = TaskStore::path_for_config_root(agent);
        let source_path = TaskStore::path_for_config_root(desktop);
        let archive_path = desktop.join(ARCHIVE);
        let fence_path = desktop.join(TASK_CUTOVER_FILE);
        let fence = SourceFence {
            version: VERSION,
            destination: self.destination.identity(),
        };
        let receipt: Option<Receipt> = read_json(&receipt_path)?;
        let installed_fence: Option<SourceFence> = read_json(&fence_path)?;
        if let Some(receipt) = &receipt {
            if receipt.version != VERSION || receipt.source != self.source.identity() {
                return Err(format!("Task handoff receipt {} requires a compatible agent and the original desktop root", receipt_path.display()));
            }
            if receipt
                .archive
                .as_deref()
                .is_some_and(|path| path != ARCHIVE)
            {
                return Err(format!(
                    "Unknown task archive in {}",
                    receipt_path.display()
                ));
            }
        }
        if installed_fence
            .as_ref()
            .is_some_and(|installed| installed != &fence)
            || (installed_fence.is_some() && receipt.is_none())
        {
            return Err(format!(
                "Restore the original agent root recorded by {} before starting tasks",
                fence_path.display()
            ));
        }

        if receipt.as_ref().is_some_and(|receipt| receipt.active) {
            if installed_fence.is_none() {
                return Err(format!(
                    "Missing task cutover fence {}",
                    fence_path.display()
                ));
            }
            if exists(&source_path)? {
                return Err(format!("Legacy tasks reappeared at {}; close the legacy writer and recover that file before restarting tasks", source_path.display()));
            }
            load_existing(&task_path)
        } else {
            let _desktop_lifetime = acquire(desktop, LOCK_FILE)?;
            let shutdown = desktop.join(".gpui-shutdown-pending");
            if exists(&shutdown)? {
                return Err(format!("Previous GPUI shutdown is unresolved at {}; recover and quit GPUI before migrating tasks", shutdown.display()));
            }
            let legacy = read(&source_path)?;
            let archived = read(&archive_path)?;
            let staged = read(&task_path)?;
            let import = match (&legacy, &archived) {
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "Conflicting legacy task files {} and {}",
                        source_path.display(),
                        archive_path.display()
                    ))
                }
                (Some(bytes), None) => {
                    validate_legacy(&load_existing(&source_path)?)?;
                    bytes.clone()
                }
                (None, Some(bytes)) if receipt.is_some() => {
                    validate_legacy(&load_existing(&archive_path)?)?;
                    bytes.clone()
                }
                (None, Some(_)) => {
                    return Err(format!(
                        "Task archive {} has no handoff receipt",
                        archive_path.display()
                    ))
                }
                (None, None) => match &staged {
                    Some(bytes) => {
                        load_existing(&task_path)?;
                        bytes.clone()
                    }
                    None => serde_json::to_vec(&TaskStoreDocument::default())
                        .map_err(|e| e.to_string())?,
                },
            };
            let expected_archive =
                (legacy.is_some() || archived.is_some()).then(|| ARCHIVE.to_string());
            let import_digest = digest(&import);
            let mut receipt = match receipt {
                Some(receipt)
                    if receipt.import_digest == import_digest
                        && receipt.archive == expected_archive =>
                {
                    receipt
                }
                Some(_) => {
                    return Err(format!(
                        "Legacy tasks differ from the pending handoff {}",
                        receipt_path.display()
                    ))
                }
                None => {
                    if staged.is_some() && expected_archive.is_some() {
                        return Err(format!("Both {} and the legacy root contain tasks; resolve the conflicting task stores before migration", task_path.display()));
                    }
                    let receipt = Receipt {
                        version: VERSION,
                        source: self.source.identity(),
                        archive: expected_archive,
                        import_digest,
                        active: false,
                    };
                    write_json(&receipt_path, &receipt)?;
                    receipt
                }
            };

            match staged {
                Some(staged) if digest(&staged) != import_digest => {
                    return Err(format!(
                        "Pending agent task file {} does not match the import",
                        task_path.display()
                    ));
                }
                Some(_) => sync_dir(agent)?,
                None => write(&task_path, &import)?,
            }
            let store = load_existing(&task_path)?;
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
            sync_dir(desktop)?;
            receipt.active = true;
            write_json(&receipt_path, &receipt)?;
            Ok(store)
        }
    }
}

/// Rebind a previously active handoff after an explicitly selected root copy.
pub fn recover_task_store(desktop: &Path, agent: &Path) -> Result<(), String> {
    let leases = TaskLeases::acquire(desktop, agent)?;
    let desktop = leases.source.root();
    let agent = leases.destination.root();
    let _desktop_lifetime = acquire(desktop, LOCK_FILE)?;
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
    let store = load_existing(&TaskStore::path_for_config_root(agent))?;
    super::task_host::refuse_live_launches(&store, false)?;
    leases.backup()?;
    // An interrupted rebind stays fenced and can be retried with the same roots.
    fence.destination = leases.destination.identity();
    receipt.source = leases.source.identity();
    write_json(&fence_path, &fence)?;
    write_json(&receipt_path, &receipt)?;
    Ok(())
}

fn prune_backups(root: &Path, just_saved: &Path) -> Result<(), String> {
    let mut backups = Vec::new();
    for entry in fs::read_dir(root).map_err(|error| format!("Read {}: {error}", root.display()))? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let Some(stamp_and_id) = name
            .to_str()
            .and_then(|name| name.strip_prefix("tasks-"))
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

fn acquire(root: &Path, name: &str) -> Result<StateLock, String> {
    StateLock::try_acquire(root, name)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "{} is busy; waiting for the other task owner to quit",
                root.join(name).display()
            )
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

    #[test]
    fn restores_a_copied_handoff_and_rotates_agent_start_backups() {
        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let copied_agent = tempfile::tempdir().unwrap();
        let legacy = br#"{"schema_version":1,"tasks":[],"unknown":"legacy bytes"}"#;
        fs::write(desktop.path().join("tasks.json"), legacy).unwrap();
        {
            let leases = TaskLeases::acquire(desktop.path(), agent.path()).unwrap();
            leases.open(|_| Ok(())).unwrap();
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
                    .ends_with(".json.bak")
                    .then_some(path)
            })
            .collect();
        assert_eq!(backups.len(), BACKUPS_TO_KEEP);
        assert!(backups.iter().all(|path| fs::read(path).unwrap() == legacy));

        let later = br#"{"schema_version":1,"tasks":[],"unknown":"current agent bytes"}"#;
        fs::write(copied_agent.path().join("tasks.json"), later).unwrap();
        fs::copy(
            agent.path().join(RECEIPT),
            copied_agent.path().join(RECEIPT),
        )
        .unwrap();
        {
            let leases = TaskLeases::acquire(desktop.path(), copied_agent.path()).unwrap();
            assert!(leases
                .open(|_| Ok(()))
                .unwrap_err()
                .contains("original agent root"));
        }
        fs::write(desktop.path().join(ARCHIVE), b"wrong archive").unwrap();
        assert!(recover_task_store(desktop.path(), copied_agent.path()).is_err());
        fs::write(desktop.path().join(ARCHIVE), legacy).unwrap();
        recover_task_store(desktop.path(), copied_agent.path()).unwrap();
        recover_task_store(desktop.path(), copied_agent.path()).unwrap();
        let leases = TaskLeases::acquire(desktop.path(), copied_agent.path()).unwrap();
        assert!(leases
            .open(|_| panic!("must not re-import the archived source"))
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
        let leased = TaskLeases::acquire(desktop.path(), agent.path()).unwrap();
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
                destination: leased.destination.identity(),
            },
        )
        .unwrap();
        write_json(
            &migration,
            &Receipt {
                version: VERSION,
                source: leased.source.identity(),
                archive: Some(ARCHIVE.into()),
                import_digest: digest(bytes),
                active: false,
            },
        )
        .unwrap();

        assert!(leased
            .open(|_| Ok(()))
            .unwrap_err()
            .contains("does not match"));
        assert_eq!(fs::read(&destination).unwrap(), b"conflicting staged file");
        assert!(!read_json::<Receipt>(&migration).unwrap().unwrap().active);
        fs::remove_file(&destination).unwrap();
        leased.open(|_| Ok(())).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), bytes);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert!(!TaskStore::path_for_config_root(desktop.path()).exists());

        fs::write(&destination, br#"{"schema_version":1,"tasks":[]}"#).unwrap();
        let desktop_client = StateLock::acquire(desktop.path()).unwrap();
        leased
            .open(|_| panic!("active store must never reimport its archive"))
            .unwrap();
        assert_ne!(fs::read(&destination).unwrap(), bytes);
        drop(desktop_client);
        fs::remove_file(&destination).unwrap();
        assert!(leased
            .open(|_| Ok(()))
            .unwrap_err()
            .contains("Missing task store"));
        assert!(!destination.exists());
    }
}
