//! The agent's Stage 4 state (TRU-150): the Stage 4 writer lock, the
//! client floor, the desktop root fence and the activated stores.
//!
//! A handoff runs on a blocking thread under the writer lock (plan §2.2):
//! fence the desktop root with its `.task-host.lock`, read and split the
//! sources, write the destination into a staging directory, save a
//! `staged` receipt, rename the directory into place, raise the floor and
//! save the receipt `active`. Once any handoff is active the agent keeps
//! the desktop lock for as long as it serves the stores, so Iced and older
//! desktops get their busy-lock error instead of writing state the agent
//! now owns.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use gitterm_core::state_lock::{self, StateLock};

use super::floor::Stage4Floor;
use super::host_settings::{ChatPick, HostSettingsStore, Receipt};
use super::import_d::{self, CatalogFolder, SOURCES_DIR, STAGING_DIR, STORE_DIR};
use super::receipt::{self, HandoffReceipt, ReceiptState};
use super::store::{GroupPatch, PatchError};
use super::writer::StoreWriter;
use super::{STORE_LOCK, WRITER_LOCK};
use crate::agentd::state_handoff::{self, HandoffError, Result};

/// The desktop root a handoff reads, as the active catalog receipt
/// recorded it (Stage 3 verified it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSource {
    pub root: PathBuf,
    pub identity: Option<(u64, u64)>,
}

pub struct Stage4Host {
    writer: StateLock,
    floor: Arc<Stage4Floor>,
    /// The desktop root's `.task-host.lock`, held while any handoff is
    /// active or one is being run.
    fence: Mutex<Option<StateLock>>,
    host_settings: RwLock<Option<(Arc<HostSettingsStore>, PathBuf)>>,
    jobs: StoreWriter,
}

/// Refused while another desktop holds the desktop root.
pub const DESKTOP_BUSY: &str =
    "An older GitTerm still holds the desktop settings; quit it and retry";

fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path)
                .map_err(|error| state_handoff::context(path, "inspect", error))?;
            if meta.is_dir() {
                Ok(())
            } else {
                Err(HandoffError::Invalid(format!(
                    "{} is not a directory",
                    path.display()
                )))
            }
        }
        Err(error) => Err(state_handoff::context(path, "create", error)),
    }
}

fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(HandoffError::Invalid(format!(
            "{} is not a directory",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(state_handoff::context(path, "inspect", error)),
    }
}

impl Stage4Host {
    /// Take the Stage 4 writer lock in the agent root. Nothing is read or
    /// activated here; call `resume` once the catalog source is known.
    pub fn open(agent_root: &Path, floor: Arc<Stage4Floor>) -> Result<Arc<Self>> {
        let writer = StateLock::acquire_named_in_existing_root(agent_root, WRITER_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        Ok(Arc::new(Self {
            writer,
            floor,
            fence: Mutex::new(None),
            host_settings: RwLock::new(None),
            jobs: StoreWriter::spawn("host-settings")
                .map_err(|error| HandoffError::Io(format!("start settings writer: {error}")))?,
        }))
    }

    pub fn root(&self) -> &Path {
        self.writer.root()
    }

    pub fn floor(&self) -> &Arc<Stage4Floor> {
        &self.floor
    }

    /// The settings writer queue; store writes run on it.
    pub fn jobs(&self) -> &StoreWriter {
        &self.jobs
    }

    /// The host settings store, while handoff D is active and served.
    pub fn host_settings(&self) -> Option<Arc<HostSettingsStore>> {
        self.host_settings
            .read()
            .expect("stage 4 host poisoned")
            .as_ref()
            .map(|(store, _)| store.clone())
    }

    /// After a restart: serve every active handoff again. The desktop root
    /// is fenced first; while another desktop holds it, nothing is served.
    pub fn resume(&self, source: &DesktopSource) -> Result<()> {
        let Some(receipt) = receipt::load(&self.writer, import_d::HANDOFF)? else {
            return Ok(());
        };
        if receipt.state != ReceiptState::Active {
            return Ok(());
        }
        if receipt.source != source.root {
            return Err(HandoffError::Invalid(format!(
                "handoff D is active for {}, not {}",
                receipt.source.display(),
                source.root.display()
            )));
        }
        self.hold_fence(source)?;
        for path in diverged(&receipt) {
            eprintln!(
                "[stage4] {} changed after the move; the agent keeps its own settings",
                path.display()
            );
        }
        self.serve_d(source)
    }

    /// Run handoff D, or return its receipt when it is already active
    /// (without reading the historical files). Blocking.
    pub fn activate_d(
        &self,
        source: &DesktopSource,
        catalog: &[CatalogFolder],
    ) -> Result<HandoffReceipt> {
        let existing = receipt::load(&self.writer, import_d::HANDOFF)?;
        if let Some(receipt) = &existing {
            if receipt.source != source.root {
                return Err(HandoffError::Invalid(format!(
                    "handoff D is recorded for {}, not {}",
                    receipt.source.display(),
                    source.root.display()
                )));
            }
            match receipt.state {
                ReceiptState::Active => {
                    self.hold_fence(source)?;
                    self.serve_d(source)?;
                    return Ok(receipt.clone());
                }
                ReceiptState::Pending => {
                    return Err(HandoffError::Invalid(
                        "handoff D has no pending state".into(),
                    ))
                }
                ReceiptState::Staged => {}
            }
        }
        self.hold_fence(source)?;
        let result = (|| {
            let staged = match existing {
                Some(receipt) => receipt,
                None => self.stage_d(source, catalog)?,
            };
            self.finish_d(staged, source)
        })();
        if result.is_err() && !self.any_active() {
            // Nothing activated: let the desktop that holds its own state
            // keep running.
            *self.fence.lock().expect("stage 4 fence poisoned") = None;
        }
        result
    }

    fn any_active(&self) -> bool {
        self.floor.active().is_ok_and(|active| !active.is_empty())
    }

    /// Hold the desktop root's `.task-host.lock` (verified against the
    /// catalog's recorded identity first).
    fn hold_fence(&self, source: &DesktopSource) -> Result<()> {
        let mut fence = self.fence.lock().expect("stage 4 fence poisoned");
        if fence.is_some() {
            return Ok(());
        }
        state_handoff::verify_source_identity(&source.root, source.identity, "the settings move")?;
        if source.identity.is_none() {
            // No desktop state ever existed here: nothing to fence or read.
            return Ok(());
        }
        match StateLock::try_acquire(&source.root, state_lock::LOCK_FILE) {
            Ok(Some(lock)) => {
                *fence = Some(lock);
                Ok(())
            }
            Ok(None) => Err(HandoffError::Invalid(DESKTOP_BUSY.into())),
            Err(error) => Err(HandoffError::Io(error.to_string())),
        }
    }

    fn stage_d(&self, source: &DesktopSource, catalog: &[CatalogFolder]) -> Result<HandoffReceipt> {
        let imported = import_d::read_sources(&source.root, catalog)?;
        self.copy_sources(&imported)?;
        let staging = self.root().join(STAGING_DIR);
        private_dir(&staging)?;
        let id = uuid::Uuid::new_v4().to_string();
        let dir = staging.join(format!("{}-{id}", import_d::HANDOFF));
        private_dir(&dir)?;
        import_d::write_store(&dir, &imported)?;
        // The sources must not have moved under the read.
        state_handoff::verify_source_identity(&source.root, source.identity, "the settings move")?;
        let receipt = HandoffReceipt {
            handoff: import_d::HANDOFF.into(),
            id,
            source: source.root.clone(),
            source_identity: source.identity,
            files: import_d::source_records(&imported),
            state: ReceiptState::Staged,
            catalog_receipt: None,
            notes: imported.notes.clone(),
            extra: Default::default(),
        };
        receipt::save(&self.writer, &receipt)?;
        Ok(receipt)
    }

    /// Exact source bytes, content-addressed, 0600 (plan §2.2, Backup).
    fn copy_sources(&self, imported: &import_d::Imported) -> Result<()> {
        let dir = self.root().join(SOURCES_DIR);
        private_dir(&dir)?;
        let lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        for (_, bytes, fingerprint) in &imported.files {
            let path = dir.join(format!("{}.json", fingerprint.sha256));
            if !path.exists() {
                state_handoff::persist_bytes(&lock, &path, bytes)?;
            }
        }
        Ok(())
    }

    fn finish_d(
        &self,
        mut receipt: HandoffReceipt,
        source: &DesktopSource,
    ) -> Result<HandoffReceipt> {
        let staging =
            self.root()
                .join(STAGING_DIR)
                .join(format!("{}-{}", import_d::HANDOFF, receipt.id));
        let store = self.root().join(STORE_DIR);
        match (exists(&staging)?, exists(&store)?) {
            (true, false) => {
                std::fs::rename(&staging, &store)
                    .map_err(|error| state_handoff::context(&store, "activate", error))?;
                state_handoff::sync_root(&self.writer)?;
            }
            // Renamed before a crash; finish the rest.
            (false, true) => {}
            (true, true) => {
                return Err(HandoffError::Invalid(format!(
                    "{} and {} both exist; restore one and retry",
                    staging.display(),
                    store.display()
                )))
            }
            (false, false) => {
                return Err(HandoffError::Invalid(format!(
                    "the staged settings move {} is missing; restore it and retry",
                    staging.display()
                )))
            }
        }
        self.floor.raise(&self.writer, import_d::HANDOFF)?;
        receipt.state = ReceiptState::Active;
        receipt::save(&self.writer, &receipt)?;
        self.serve_d(source)?;
        Ok(receipt)
    }

    fn serve_d(&self, source: &DesktopSource) -> Result<()> {
        let mut served = self.host_settings.write().expect("stage 4 host poisoned");
        if served.is_some() {
            return Ok(());
        }
        let dir = self.root().join(STORE_DIR);
        let lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        let store = HostSettingsStore::open(lock)?;
        publish(&store, &source.root);
        *served = Some((store, source.root.clone()));
        Ok(())
    }

    /// Patch host settings and republish the in-process view. Blocking.
    pub fn patch_settings(
        &self,
        request_id: &str,
        patches: &[GroupPatch],
    ) -> std::result::Result<Receipt, PatchError> {
        let (store, root) = self.served()?;
        let receipt = store.patch(request_id, patches)?;
        publish(&store, &root);
        Ok(receipt)
    }

    /// Record a host-level chat pick and republish. Blocking.
    pub fn remember_chat_pick(
        &self,
        request_id: &str,
        pick: ChatPick,
    ) -> std::result::Result<Receipt, PatchError> {
        let (store, root) = self.served()?;
        let receipt = store.remember_chat_pick(request_id, pick)?;
        publish(&store, &root);
        Ok(receipt)
    }

    fn served(&self) -> std::result::Result<(Arc<HostSettingsStore>, PathBuf), PatchError> {
        self.host_settings
            .read()
            .expect("stage 4 host poisoned")
            .clone()
            .ok_or_else(|| PatchError::Invalid("host settings are not active".into()))
    }
}

fn publish(store: &HostSettingsStore, desktop_root: &Path) {
    let snapshot = store.snapshot();
    gitterm_core::host_view::publish(
        desktop_root,
        gitterm_core::host_view::HostView {
            settings: snapshot.settings.clone(),
            guidelines: snapshot.guidelines.clone(),
        },
    );
}

/// Source files whose size or mtime changed since the receipt recorded
/// them (plan §2.3: reported once per start, never re-imported).
fn diverged(receipt: &HandoffReceipt) -> Vec<PathBuf> {
    receipt
        .files
        .iter()
        .filter(|file| match std::fs::symlink_metadata(&file.path) {
            Ok(meta) => meta.len() != file.size || meta.modified().ok() != Some(file.modified),
            Err(_) => true,
        })
        .map(|file| file.path.clone())
        .collect()
}
