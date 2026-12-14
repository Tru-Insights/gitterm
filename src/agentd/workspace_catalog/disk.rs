use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gitterm_core::{
    atomic_file::replace_file_atomically,
    state_lock::{LockError, StateLock},
    workspace_document::{LOCK_FILE, LOCK_TIMEOUT},
};

use super::{Catalog, CatalogError, Result, SCHEMA};

const FILE_NAME: &str = "workspace-catalog.json";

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

fn unsafe_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unverified catalog file {}", path.display()),
    )
}

pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(unsafe_file(path));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(unsafe_file(path));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.nlink() != 1 || (metadata.dev(), metadata.ino()) != (opened.dev(), opened.ino()) {
            return Err(unsafe_file(path));
        }
    }
    Ok(file)
}

fn io_at(path: &Path, error: io::Error) -> CatalogError {
    CatalogError::Io(format!("{}: {error}", path.display()))
}

pub(super) fn load(lock: &StateLock) -> Result<Catalog> {
    let path = lock.root().join(FILE_NAME);
    let file = match open_regular(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Err(CatalogError::Inactive)
                }
                _ => Err(io_at(&path, error)),
            };
        }
        Err(error) => return Err(io_at(&path, error)),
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

struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn save(lock: &StateLock, catalog: &Catalog) -> Result<()> {
    persist(lock, &lock.root().join(FILE_NAME), catalog)
}

pub(super) fn persist(
    lock: &StateLock,
    destination: &Path,
    payload: &impl serde::Serialize,
) -> Result<()> {
    persist_with(lock, destination, |writer| {
        serde_json::to_writer(writer, payload).map_err(io::Error::other)
    })
}

#[cfg(target_os = "macos")]
pub(super) fn persist_bytes(lock: &StateLock, destination: &Path, bytes: &[u8]) -> Result<()> {
    persist_with(lock, destination, |writer| writer.write_all(bytes))
}

fn persist_with(
    lock: &StateLock,
    destination: &Path,
    write: impl FnOnce(&mut io::BufWriter<File>) -> io::Result<()>,
) -> Result<()> {
    let root = lock.root();
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|_| destination.parent() == Some(root))
        .ok_or_else(|| CatalogError::Invalid("workspace catalog path escaped its root".into()))?;
    verify_root(lock)?;
    let path = root.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).map_err(|error| io_at(&path, error))?;
    let temporary = Temporary(path);
    let mut writer = io::BufWriter::new(file);
    write(&mut writer)
        .and_then(|()| writer.flush())
        .and_then(|()| writer.get_ref().sync_all())
        .map_err(|error| io_at(&temporary.0, error))?;
    drop(writer);
    verify_root(lock)?;
    replace_file_atomically(&temporary.0, destination)
        .map_err(|error| io_at(destination, error))?;
    sync_root(lock)
}

fn verify_root(lock: &StateLock) -> Result<()> {
    let root = lock.root();
    let metadata = fs::symlink_metadata(root).map_err(|error| io_at(root, error))?;
    if !metadata.is_dir() {
        return Err(CatalogError::Invalid(
            "workspace catalog root changed".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (metadata.dev(), metadata.ino()) != lock.identity() {
            return Err(CatalogError::Invalid(
                "workspace catalog root changed".into(),
            ));
        }
    }
    Ok(())
}

pub(super) fn sync_root(lock: &StateLock) -> Result<()> {
    #[cfg(unix)]
    File::open(lock.root())
        .and_then(|directory| {
            use std::os::unix::fs::MetadataExt;
            let metadata = directory.metadata()?;
            if lock.identity() != (metadata.dev(), metadata.ino()) {
                return Err(io::Error::other("workspace catalog root changed"));
            }
            directory.sync_all()
        })
        .map_err(|error| {
            CatalogError::Uncertain(format!(
                "sync {}: {error}; retry the same intent",
                lock.root().display()
            ))
        })?;
    #[cfg(not(unix))]
    let _ = lock;
    Ok(())
}
