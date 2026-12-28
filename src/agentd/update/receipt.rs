//! Durable receipts use a replaceable document and a separate, permanent flock.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use gitterm_core::state_lock::{LockError, StateLock};
use serde::{Deserialize, Serialize};

use super::files::write_synced;
use crate::agentd::state_handoff;

const RECEIPT_FILE: &str = ".agent-update.json";
const LOCK_FILE: &str = ".agent-update.lock";
const FAILED_FILE: &str = ".agent-update-failed.json";
const RETAINED_FILE: &str = ".agent-update-retained.json";
const MAX_FAILURES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateKind {
    Update,
    Transition,
    Rollback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePolicy {
    WhenIdle,
    Now,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Staged,
    UpdatePending,
    Draining,
    Activating,
    Starting,
    Restoring,
    Done,
    RolledBack,
    Failed,
    Cancelled,
}

impl UpdateState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::UpdatePending => "update_pending",
            Self::Draining => "draining",
            Self::Activating => "activating",
            Self::Starting => "starting",
            Self::Restoring => "restoring",
            Self::Done => "done",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn can_cancel(self) -> bool {
        matches!(self, Self::Staged | Self::UpdatePending | Self::Draining)
    }

    fn permits(self, next: Self) -> bool {
        match (self, next) {
            (Self::Staged, Self::UpdatePending | Self::Activating)
            | (Self::UpdatePending, Self::Draining)
            | (Self::Draining, Self::Activating)
            | (Self::Activating, Self::Starting | Self::Restoring)
            | (Self::Starting, Self::Done | Self::Restoring)
            | (Self::Restoring, Self::RolledBack | Self::Failed) => true,
            (_, Self::Failed | Self::Cancelled) => self.can_cancel(),
            _ => false,
        }
    }

    pub fn is_end(self) -> bool {
        matches!(
            self,
            Self::Done | Self::RolledBack | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFailure {
    pub code: String,
    pub detail: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct RetainedBackup {
    pub(super) sha256: String,
    pub(super) plist_sha256: String,
}

impl RetainedBackup {
    pub(super) fn read(root: &Path) -> Result<Option<Self>> {
        read_json(&root.join(RETAINED_FILE))
    }

    pub(super) fn write(&self, lock: &UpdateLock) -> Result<()> {
        lock.write_json(RETAINED_FILE, self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub request_id: String,
    pub kind: UpdateKind,
    pub from: String,
    pub to: String,
    pub package: std::path::PathBuf,
    pub sha256: String,
    pub staged_identity: FileIdentity,
    pub prev_sha256: Option<String>,
    pub prev_plist_sha256: Option<String>,
    pub candidate_plist_sha256: Option<String>,
    #[serde(default)]
    pub candidate_generation: Option<String>,
    #[serde(default)]
    pub(super) use_retained_backup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) repair_only_sha256: Option<String>,
    pub policy: UpdatePolicy,
    pub state: UpdateState,
    pub deadline_secs: u64,
    pub last_error: Option<UpdateFailure>,
    pub restore_origin: Option<UpdateState>,
    pub arm_nonce: Option<String>,
    pub finalized: bool,
}

impl Receipt {
    pub fn read(root: &Path) -> Result<Option<Self>> {
        read_json(&root.join(RECEIPT_FILE))
    }

    pub(super) fn repair_only_hash(&self) -> Option<&str> {
        self.repair_only_sha256.as_deref().or_else(|| {
            (self.state == UpdateState::Failed
                && self.prev_sha256.as_deref() != Some(&self.sha256)
                && self
                    .last_error
                    .as_ref()
                    .is_some_and(|error| error.code == "restore_failed"))
            .then_some(self.sha256.as_str())
        })
    }

    pub fn transition(&mut self, state: UpdateState) -> Result<()> {
        if self.finalized || !self.state.permits(state) {
            bail!(
                "update receipt {} cannot move from {:?} to {:?}",
                self.request_id,
                self.state,
                state
            );
        }
        if state == UpdateState::Restoring {
            self.restore_origin = Some(self.state);
        }
        if state == UpdateState::Done {
            self.repair_only_sha256 = None;
        }
        self.finalized = self.state.can_cancel()
            && matches!(state, UpdateState::Failed | UpdateState::Cancelled);
        self.state = state;
        Ok(())
    }
}

#[derive(Debug)]
pub struct UpdateLock(StateLock);

impl UpdateLock {
    pub fn try_acquire(root: &Path) -> Result<Option<Self>> {
        match StateLock::acquire_named_in_existing_root(root, LOCK_FILE) {
            Ok(lock) => Ok(Some(Self(lock))),
            Err(LockError::Busy { .. }) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn acquire(root: &Path, timeout: Duration) -> Result<Self> {
        let begin = std::time::Instant::now();
        loop {
            if let Some(lock) = Self::try_acquire(root)? {
                return Ok(lock);
            }
            let remaining = timeout.saturating_sub(begin.elapsed());
            if remaining.is_zero() {
                bail!("update lock busy at {}", root.display());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    pub fn root(&self) -> &Path {
        self.0.root()
    }

    pub fn read(&self) -> Result<Option<Receipt>> {
        Receipt::read(self.root())
    }

    pub fn write(&self, receipt: &Receipt) -> Result<()> {
        self.write_json(RECEIPT_FILE, receipt)
    }

    pub(super) fn reset_for_first_install(&self) -> Result<()> {
        if self.read()?.is_some_and(|receipt| {
            matches!(
                receipt.state,
                UpdateState::Activating | UpdateState::Starting | UpdateState::Restoring
            )
        }) {
            bail!("another agent update is unfinished");
        }
        // Remove the receipt last so a crash during cleanup can safely retry it.
        super::arm::clear_first_install(self)?;
        super::guard::clear_first_install(self)?;
        self.remove(RECEIPT_FILE)
    }

    pub(super) fn remove(&self, name: &str) -> Result<()> {
        let path = self.root().join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => sync_directory(self.root()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
        }
    }

    pub fn write_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        state_handoff::verify_source_identity(
            self.root(),
            Some(self.0.identity()),
            "writing agent update state",
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        write_synced(&self.root().join(name), 0o600, |file| {
            serde_json::to_writer(&mut *file, value)?;
            file.write_all(b"\n")?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn record_failure(&self, receipt: &Receipt, error: &UpdateFailure) -> Result<()> {
        let mut failures = failures(self.root())?;
        if !failures
            .iter()
            .any(|entry| entry.request_id == receipt.request_id)
        {
            failures.push(FailedPackage {
                request_id: receipt.request_id.clone(),
                sha256: receipt.sha256.clone(),
                from: receipt.from.clone(),
                to: receipt.to.clone(),
                error: error.clone(),
                at: chrono::Utc::now().to_rfc3339(),
            });
            failures.drain(..failures.len().saturating_sub(MAX_FAILURES));
            self.write_json(FAILED_FILE, &failures)?;
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct FailedPackage {
    request_id: String,
    sha256: String,
    from: String,
    to: String,
    error: UpdateFailure,
    at: String,
}

fn failures(root: &Path) -> Result<Vec<FailedPackage>> {
    Ok(read_json(&root.join(FAILED_FILE))?.unwrap_or_default())
}

pub fn previous_failure(root: &Path, sha256: &str) -> Result<Option<UpdateFailure>> {
    Ok(failures(root)?
        .into_iter()
        .rev()
        .find(|entry| entry.sha256 == sha256)
        .map(|entry| entry.error))
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    decode_snapshot(file, path).map(Some)
}

fn decode_snapshot<T: serde::de::DeserializeOwned>(file: File, path: &Path) -> Result<T> {
    let metadata = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?;
    // A synced rename can unlink this inode just after open. Read the
    // complete snapshot from the descriptor. State changes re-read under flock.
    // SAFETY: getuid has no preconditions.
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() > 1
    {
        bail!("unverified update file {}", path.display());
    }
    serde_json::from_reader(io::BufReader::new(file))
        .map_err(|error| anyhow::anyhow!("{}", state_handoff::decode_error(path, &error)))
}

pub(super) fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("sync directory {}", path.display()))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn receipt_reads_complete_snapshots_during_atomic_replacement() {
        let root = tempfile::tempdir().unwrap();
        let lock = UpdateLock::try_acquire(root.path()).unwrap().unwrap();
        let path = lock.root().join(RECEIPT_FILE);
        let mut receipt = sample();
        lock.write(&receipt).unwrap();
        let before_rename = File::open(&path).unwrap();
        receipt.transition(UpdateState::UpdatePending).unwrap();
        lock.write(&receipt).unwrap();
        assert_eq!(before_rename.metadata().unwrap().nlink(), 0);
        let snapshot: Receipt = decode_snapshot(before_rename, &path).unwrap();
        assert_eq!(snapshot.state, UpdateState::Staged);
        assert_eq!(
            lock.read().unwrap().unwrap().state,
            UpdateState::UpdatePending
        );
    }

    #[test]
    fn receipt_refuses_symlinks_and_hard_links() {
        let root = tempfile::tempdir().unwrap();
        let lock = UpdateLock::try_acquire(root.path()).unwrap().unwrap();
        let path = lock.root().join(RECEIPT_FILE);
        lock.write(&sample()).unwrap();
        let alias = lock.root().join("alias.json");
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(lock.read().is_err());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&alias, &path).unwrap();
        assert!(lock.read().is_err());
    }

    pub(in crate::agentd::update) fn sample() -> Receipt {
        Receipt {
            request_id: "fixture".into(),
            kind: UpdateKind::Update,
            from: "6.0.0".into(),
            to: "6.0.1".into(),
            package: "/fixture.app".into(),
            sha256: "fixture-digest".into(),
            staged_identity: FileIdentity {
                device: 1,
                inode: 2,
            },
            prev_sha256: None,
            prev_plist_sha256: None,
            candidate_plist_sha256: None,
            candidate_generation: None,
            use_retained_backup: false,
            repair_only_sha256: None,
            policy: UpdatePolicy::WhenIdle,
            state: UpdateState::Staged,
            deadline_secs: 90,
            last_error: None,
            restore_origin: None,
            arm_nonce: None,
            finalized: false,
        }
    }

    #[test]
    fn receipt_writes_keep_the_lock_and_failure_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let lock = UpdateLock::try_acquire(root).unwrap().unwrap();
        let inode = || root.join(LOCK_FILE).metadata().unwrap().ino();
        let initial_inode = inode();
        let mut receipt = sample();
        for state in [
            UpdateState::UpdatePending,
            UpdateState::Draining,
            UpdateState::Failed,
        ] {
            receipt.transition(state).unwrap();
            lock.write(&receipt).unwrap();
            assert_eq!(lock.read().unwrap().unwrap().state, state);
            assert!(UpdateLock::try_acquire(root).unwrap().is_none());
            assert_eq!(inode(), initial_inode);
        }
        let error = UpdateFailure {
            code: "fixture".into(),
            detail: "verification failed".into(),
        };
        lock.record_failure(&receipt, &error).unwrap();
        lock.record_failure(&receipt, &error).unwrap();
        assert_eq!(failures(root).unwrap().len(), 1);
        assert_eq!(
            previous_failure(root, &receipt.sha256).unwrap(),
            Some(error)
        );
        assert!(receipt.finalized);
        assert!(receipt.transition(UpdateState::Activating).is_err());
    }

    #[test]
    fn first_install_after_rollback_clears_startup_fences_but_preserves_failed_hash() {
        let root = tempfile::tempdir().unwrap();
        let lock = UpdateLock::try_acquire(root.path()).unwrap().unwrap();
        let mut receipt = sample();
        receipt.finalized = true;
        receipt.repair_only_sha256 = Some(receipt.sha256.clone());
        let error = UpdateFailure {
            code: "fixture".into(),
            detail: "rolled back".into(),
        };
        lock.record_failure(&receipt, &error).unwrap();
        for state in [
            UpdateState::Activating,
            UpdateState::Starting,
            UpdateState::Restoring,
        ] {
            receipt.state = state;
            lock.write(&receipt).unwrap();
            assert!(lock.reset_for_first_install().is_err());
            assert_eq!(lock.read().unwrap().unwrap().state, state);
        }
        receipt.state = UpdateState::RolledBack;
        lock.write(&receipt).unwrap();
        let guard_files = [
            ".agent-update-arm.json",
            ".agent-update-arm-ack.json",
            ".agent-update-guard-attempts.json",
        ];
        for name in guard_files {
            lock.write_json(name, &()).unwrap();
        }
        lock.reset_for_first_install().unwrap();
        assert!(lock.read().unwrap().is_none());
        assert!(guard_files
            .iter()
            .all(|name| !lock.root().join(name).exists()));
        assert_eq!(
            previous_failure(lock.root(), &receipt.sha256).unwrap(),
            Some(error)
        );
    }
}
