//! File helpers shared by the agent's store handoffs (TRU-150): the Stage 3
//! workspace catalog import and the Stage 4 settings, presentation,
//! connection, Work and review mark handoffs.
//!
//! Every write goes through a writer `StateLock` on the destination root:
//! a 0600 temporary file in the same directory, fsynced, renamed over the
//! destination, then the directory synced. The root's identity is checked
//! before and after so a replaced or moved root is never written.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use gitterm_core::{
    atomic_file::replace_file_atomically,
    state_lock::{self, StateLock},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffError {
    /// The input or a root is not what the handoff expects.
    Invalid(String),
    Io(String),
    /// The write may or may not have reached disk; retry the same intent.
    Uncertain(String),
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Io(message) | Self::Uncertain(message) => {
                f.write_str(message)
            }
        }
    }
}

pub type Result<T> = std::result::Result<T, HandoffError>;

/// A source file as it was read: size, modification time and SHA-256.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SourceFile {
    pub size: u64,
    pub modified: std::time::SystemTime,
    pub sha256: String,
}

pub fn context(path: &Path, action: &str, error: io::Error) -> HandoffError {
    HandoffError::Io(format!("{action} {}: {error}", path.display()))
}

fn io_at(path: &Path, error: io::Error) -> HandoffError {
    HandoffError::Io(format!("{}: {error}", path.display()))
}

fn unsafe_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unverified state file {}", path.display()),
    )
}

/// Open a regular, singly linked file without following a symlink.
pub fn open_regular(path: &Path) -> io::Result<File> {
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

/// Read a source file whole with its fingerprint. `None` when it is absent.
pub fn read_source_file(path: &Path) -> Result<Option<(Vec<u8>, SourceFile)>> {
    let mut file = match open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(context(path, "open", error)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| context(path, "read", error))?;
    let modified = file
        .metadata()
        .and_then(|meta| meta.modified())
        .map_err(|error| context(path, "stat", error))?;
    let fingerprint = SourceFile {
        size: bytes.len() as u64,
        modified,
        sha256: sha256_hex(&bytes),
    };
    Ok(Some((bytes, fingerprint)))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Read and decode an optional JSON file.
pub fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file: File = match open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(context(path, "read import input", error)),
    };
    serde_json::from_reader(io::BufReader::new(file))
        .map(Some)
        .map_err(|error| decode_error(path, &error))
}

pub fn decode_error(path: &Path, error: &serde_json::Error) -> HandoffError {
    HandoffError::Invalid(format!(
        "decode {} at line {}, column {}",
        path.display(),
        error.line(),
        error.column()
    ))
}

/// `path` resolved, and refused when it shares `root` or nests with it.
pub fn separate(path: &Path, root: &Path) -> Result<PathBuf> {
    state_lock::separate_agent_root(path, root)
        .map_err(|error| context(path, "verify root separation", error))
}

/// The directory identity of a source root, `None` when it is absent.
#[cfg(unix)]
pub fn source_identity(path: &Path) -> Result<Option<(u64, u64)>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            use std::os::unix::fs::MetadataExt;
            Ok(Some((meta.dev(), meta.ino())))
        }
        Ok(_) => Err(HandoffError::Invalid(format!(
            "unverified legacy root {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(context(path, "verify legacy root", error)),
    }
}

/// The live identity of `path` when a saved record still names it, so later
/// checks can stay exact. Otherwise the saved value, which those checks refuse
/// with the reason.
#[cfg(unix)]
pub fn resume_identity(path: &Path, saved: Option<(u64, u64)>) -> Option<(u64, u64)> {
    match (saved, source_identity(path)) {
        (Some(saved), Ok(Some(live))) if state_lock::same_saved_directory(saved, live) => {
            Some(live)
        }
        _ => saved,
    }
}

/// Refuse a source root whose identity changed since it was recorded.
#[cfg(unix)]
pub fn verify_source_identity(
    path: &Path,
    recorded: Option<(u64, u64)>,
    during: &str,
) -> Result<()> {
    if source_identity(path)? != recorded {
        return Err(HandoffError::Invalid(format!(
            "legacy root {} changed during {during}",
            path.display()
        )));
    }
    Ok(())
}

struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Atomically replace `destination` (a file directly in the lock's root)
/// with `payload` as compact JSON.
pub fn persist(lock: &StateLock, destination: &Path, payload: &impl Serialize) -> Result<()> {
    persist_with(lock, destination, |writer| {
        serde_json::to_writer(writer, payload).map_err(io::Error::other)
    })
}

/// Atomically replace `destination` with `bytes`.
pub fn persist_bytes(lock: &StateLock, destination: &Path, bytes: &[u8]) -> Result<()> {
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
        .ok_or_else(|| HandoffError::Invalid("state path escaped its root".into()))?;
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
    sync_root(lock)?;
    #[cfg(all(test, target_os = "macos"))]
    super::stage6::test_write::published(destination)?;
    Ok(())
}

fn verify_root(lock: &StateLock) -> Result<()> {
    let root = lock.root();
    let metadata = fs::symlink_metadata(root).map_err(|error| io_at(root, error))?;
    if !metadata.is_dir() {
        return Err(HandoffError::Invalid("state root changed".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (metadata.dev(), metadata.ino()) != lock.identity() {
            return Err(HandoffError::Invalid("state root changed".into()));
        }
    }
    Ok(())
}

/// Sync the lock's root directory after a rename into it.
pub fn sync_root(lock: &StateLock) -> Result<()> {
    #[cfg(unix)]
    File::open(lock.root())
        .and_then(|directory| {
            use std::os::unix::fs::MetadataExt;
            let metadata = directory.metadata()?;
            if lock.identity() != (metadata.dev(), metadata.ino()) {
                return Err(io::Error::other("state root changed"));
            }
            directory.sync_all()
        })
        .map_err(|error| {
            HandoffError::Uncertain(format!(
                "sync {}: {error}; retry the same intent",
                lock.root().display()
            ))
        })?;
    #[cfg(not(unix))]
    let _ = lock;
    Ok(())
}

/// Desktop roots this agent process fences with their `.task-host.lock`
/// (Stage 4, from handoff D). The catalog's legacy-writer scan skips the
/// agent's own PID only for these roots.
fn fenced_roots() -> &'static std::sync::Mutex<std::collections::BTreeMap<PathBuf, usize>> {
    static ROOTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<PathBuf, usize>>,
    > = std::sync::OnceLock::new();
    ROOTS.get_or_init(Default::default)
}

fn register(root: &Path) {
    *fenced_roots()
        .lock()
        .unwrap()
        .entry(root.to_path_buf())
        .or_default() += 1;
}

fn unregister(root: &Path) {
    let mut roots = fenced_roots().lock().unwrap();
    if let Some(count) = roots.get_mut(root) {
        *count -= 1;
        if *count == 0 {
            roots.remove(root);
        }
    }
}

/// The desktop lock held as the agent's fence. The root is registered
/// before the lock is taken and unregistered after it is released, so the
/// agent's own probes never see its lock without the registration
/// (review finding 10).
pub struct Fence {
    lock: Option<StateLock>,
    root: PathBuf,
}

impl Fence {
    pub fn identity(&self) -> Option<(u64, u64)> {
        self.lock.as_ref().map(StateLock::identity)
    }

    /// Take `root`'s desktop `.task-host.lock` as the fence. `Ok(None)` when
    /// another process holds it.
    pub fn acquire(root: &Path) -> std::result::Result<Option<Self>, state_lock::LockError> {
        Self::acquire_with(root, |root| {
            StateLock::try_acquire(root, state_lock::LOCK_FILE)
        })
    }

    fn acquire_with(
        root: &Path,
        take: impl FnOnce(&Path) -> std::result::Result<Option<StateLock>, state_lock::LockError>,
    ) -> std::result::Result<Option<Self>, state_lock::LockError> {
        let key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        register(&key);
        match take(root) {
            Ok(Some(lock)) => Ok(Some(Self {
                lock: Some(lock),
                root: key,
            })),
            other => {
                unregister(&key);
                other.map(|_| None)
            }
        }
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        drop(self.lock.take());
        unregister(&self.root);
    }
}

/// Whether this process holds `root`'s desktop lock as its Stage 4 fence.
pub fn agent_fences(root: &Path) -> bool {
    let roots = fenced_roots().lock().unwrap();
    roots.contains_key(root)
        || root
            .canonicalize()
            .is_ok_and(|canonical| roots.contains_key(&canonical))
}

#[cfg(test)]
mod fence_tests {
    use super::*;

    #[test]
    fn fence_registers_before_locking_and_cleans_up_when_busy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let fence = Fence::acquire_with(&path, |root| {
            // The agent's own probes must already see the fence.
            assert!(agent_fences(root));
            StateLock::try_acquire(root, state_lock::LOCK_FILE)
        })
        .unwrap()
        .unwrap();
        assert!(agent_fences(&path));
        // Busy: a second fence fails and leaves the first registered.
        assert!(Fence::acquire(&path).unwrap().is_none());
        assert!(agent_fences(&path));
        drop(fence);
        assert!(!agent_fences(&path));
        // A busy acquire by itself leaves nothing registered.
        let held = StateLock::acquire(&path).unwrap();
        assert!(Fence::acquire(&path).unwrap().is_none());
        assert!(!agent_fences(&path));
        drop(held);
        assert!(Fence::acquire(&path).unwrap().is_some());
    }
}
