use std::{
    fs::{self, File},
    io,
    path::Path,
    time::{Duration, Instant},
};

use gitterm_core::{
    state_lock::{LockError, StateLock},
    workspace_document::{LOCK_FILE, LOCK_TIMEOUT},
};

use crate::agentd::state_handoff;

use super::{Catalog, CatalogError, Result, SCHEMA};

const FILE_NAME: &str = "workspace-catalog.json";

#[cfg(all(test, target_os = "macos"))]
pub(in crate::agentd) fn fixture_disk_stamp(root: &Path) -> (u64, std::time::SystemTime) {
    use std::os::unix::fs::MetadataExt as _;
    // An atomic rewrite changes inode even when the document is identical.
    let stat = fs::metadata(root.join(FILE_NAME)).unwrap();
    (stat.ino(), stat.modified().unwrap())
}

pub(super) fn lock_error(error: LockError) -> CatalogError {
    match error {
        LockError::Busy { .. } => CatalogError::Busy,
        LockError::Io { .. } => CatalogError::Io(error.to_string()),
    }
}

pub(super) fn with_document_lock<T>(
    owner: &StateLock,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match StateLock::acquire_named_in_existing_root(owner.root(), LOCK_FILE) {
            Ok(lock) => {
                if lock.root() != owner.root() || lock.identity() != owner.identity() {
                    return Err(CatalogError::Invalid(
                        "workspace catalog root changed".into(),
                    ));
                }
                return work();
            }
            Err(LockError::Busy { .. }) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(CatalogError::Busy);
                }
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
            }
            Err(error) => return Err(lock_error(error)),
        }
    }
}

pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    crate::agentd::state_handoff::open_regular(path)
}

fn io_at(path: &Path, error: io::Error) -> CatalogError {
    CatalogError::Io(format!("{}: {error}", path.display()))
}

pub(super) fn load(lock: &StateLock) -> Result<Catalog> {
    load_file(&lock.root().join(FILE_NAME))
}

#[cfg(target_os = "macos")]
pub(in crate::agentd) fn check_update_catalog(root: &Path) -> anyhow::Result<bool> {
    match load_file(&root.join(FILE_NAME)) {
        Ok(_) => Ok(true),
        Err(CatalogError::Inactive) => Ok(false),
        Err(error) => anyhow::bail!("open workspace catalog: {error:?}"),
    }
}

fn load_file(path: &Path) -> Result<Catalog> {
    let file = match open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Err(CatalogError::Inactive)
                }
                _ => Err(io_at(path, error)),
            };
        }
        Err(error) => return Err(io_at(path, error)),
    };
    let catalog: Catalog = serde_json::from_reader(io::BufReader::new(file)).map_err(|error| {
        CatalogError::Invalid(format!(
            "decode {} at line {}, column {}",
            path.display(),
            error.line(),
            error.column()
        ))
    })?;
    if catalog.schema != SCHEMA {
        return Err(CatalogError::Invalid(format!(
            "unsupported workspace catalog schema {}",
            catalog.schema
        )));
    }
    Ok(catalog)
}

pub(super) fn save(lock: &StateLock, catalog: &Catalog) -> Result<()> {
    persist(lock, &lock.root().join(FILE_NAME), catalog)
}

pub(super) fn persist(
    lock: &StateLock,
    destination: &Path,
    payload: &impl serde::Serialize,
) -> Result<()> {
    Ok(state_handoff::persist(lock, destination, payload)?)
}

#[cfg(target_os = "macos")]
pub(super) fn persist_bytes(lock: &StateLock, destination: &Path, bytes: &[u8]) -> Result<()> {
    Ok(state_handoff::persist_bytes(lock, destination, bytes)?)
}

pub(super) fn sync_root(lock: &StateLock) -> Result<()> {
    Ok(state_handoff::sync_root(lock)?)
}
