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
use std::time::{Duration, Instant};

use super::work_jobs::WorkJobs;
use super::work_notes_jobs::NotesConfig;
use gitterm_core::issues::{self, IssueTitlesFile};
use gitterm_core::stage4::{HANDOFF_REVIEW_MARKS, HANDOFF_WORK};
use gitterm_core::state_lock::{LockError, StateLock, LOCK_FILE};

use super::connections::ConnectionsStore;
use super::floor::Stage4Floor;
use super::host_settings::{ChatPick, HostSettingsStore, Receipt};
use super::import_d::{self, CatalogFolder, SOURCES_DIR, STAGING_DIR, STORE_DIR};
use super::receipt::{self, HandoffReceipt, ReceiptState};
use super::review_marks::{self, ReviewMarks};
use super::store::{GroupPatch, PatchError};
use super::writer::StoreWriter;
use super::{import_n, import_p};
use super::{STORE_LOCK, WRITER_LOCK};
use crate::agentd::state_handoff::{self, HandoffError, Result};

/// Hold the old writer's lease only while reading P inputs. An absent
/// root has no inputs and is never read after observing its absence.
pub(super) fn gpui_fence(root: &Path) -> Result<Option<StateLock>> {
    match StateLock::acquire_named_in_existing_root(root, LOCK_FILE) {
        Ok(lock) => Ok(Some(lock)),
        Err(LockError::Busy { .. }) => Err(HandoffError::Invalid(
            "An older GitTerm is still running; quit it and retry".into(),
        )),
        Err(LockError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound
                && !root
                    .try_exists()
                    .map_err(|error| state_handoff::context(root, "verify GPUI root", error))? =>
        {
            Ok(None)
        }
        Err(error) => Err(HandoffError::Io(format!(
            "fence GPUI root {}: {error}",
            root.display()
        ))),
    }
}

/// The desktop root a handoff reads, as the active catalog receipt
/// recorded it (Stage 3 verified it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSource {
    pub root: PathBuf,
    pub identity: Option<(u64, u64)>,
}

impl DesktopSource {
    /// The root the catalog recorded, under its identity since this start.
    pub fn saved(activation: &crate::agentd::workspace_catalog::Activation) -> Self {
        Self {
            root: activation.source.clone(),
            identity: state_handoff::resume_identity(
                &activation.source,
                activation.source_identity,
            ),
        }
    }

    /// Whether `receipt` was written for this root, allowing for a restart
    /// that renumbered its device.
    pub(in crate::agentd) fn is_recorded_in(&self, receipt: &HandoffReceipt) -> bool {
        self.root == receipt.source
            && self.identity
                == state_handoff::resume_identity(&receipt.source, receipt.source_identity)
    }
}

/// A GPUI root offered to handoff P. It counts as supplied when it is the
/// default root, even with no P source file in it (coordinator decision,
/// 2026-12-14: a fresh install seeds from the settings' presentation keys
/// and the catalog selection, and its layouts start at defaults), or when
/// the owner confirmed it.
#[derive(Debug, Clone)]
pub struct GpuiRoot {
    pub path: PathBuf,
    pub is_default: bool,
    pub confirmed: bool,
}

impl GpuiRoot {
    pub fn supplied(&self) -> bool {
        self.confirmed || self.is_default
    }
}

/// Adds P's local catalog tabs: `(handoff id, tabs)` to the catalog
/// receipt, idempotent by the handoff ID.
pub type ApplyTabs<'a> = dyn Fn(&str, &[import_p::LocalTabs]) -> Result<import_p::AppliedTabs> + 'a;

pub struct Stage4Host {
    writer: StateLock,
    floor: Arc<Stage4Floor>,
    /// The desktop root's `.task-host.lock`, held while any handoff is
    /// active or one is being run.
    fence: Mutex<Option<state_handoff::Fence>>,
    host_settings: RwLock<Option<(Arc<HostSettingsStore>, PathBuf)>>,
    settings_activation: tokio::sync::watch::Sender<Option<Arc<HostSettingsStore>>>,
    connections: RwLock<Option<Arc<ConnectionsStore>>>,
    jobs: StoreWriter,
    work: RwLock<Option<Arc<WorkJobs>>>,
    marks: RwLock<Option<Arc<ReviewMarks>>>,
}

/// Refused while another desktop holds the desktop root.
/// The one-command recovery named whenever the Stage 4 stores cannot start.
pub const REPAIR_HINT: &str =
    "to recover, quit GitTerm, stop the agent and run `gitterm-v6-agent state-activate --repair`";
/// The last host settings file that opened, kept beside it.
pub const LAST_GOOD_FILE: &str = "host-settings.last-good.json";

pub const DESKTOP_BUSY: &str =
    "An older GitTerm still holds the desktop settings; quit it and retry";

pub(super) fn private_dir(path: &Path) -> Result<()> {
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
            settings_activation: tokio::sync::watch::channel(None).0,
            connections: RwLock::new(None),
            work: RwLock::new(None),
            marks: RwLock::new(None),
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

    pub(crate) fn stage6_writer(&self, source: &DesktopSource) -> Result<&StateLock> {
        self.hold_fence(source)?;
        Ok(&self.writer)
    }

    /// The host settings store, while handoff D is active and served.
    pub fn host_settings(&self) -> Option<Arc<HostSettingsStore>> {
        self.host_settings
            .read()
            .expect("stage 4 host poisoned")
            .as_ref()
            .map(|(store, _)| store.clone())
    }

    pub(in crate::agentd) fn subscribe_to_host_settings(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<Arc<HostSettingsStore>>> {
        self.settings_activation.subscribe()
    }

    pub fn connections(&self) -> Option<Arc<ConnectionsStore>> {
        self.connections
            .read()
            .expect("stage 4 host poisoned")
            .clone()
    }

    pub fn drain_n(
        &self,
        source: &DesktopSource,
        wait: Duration,
        old_writer: impl Fn(Duration) -> std::result::Result<bool, String>,
    ) -> Result<Option<super::floor::ConnectionDrain<'_>>> {
        if self.floor.is_active(import_n::HANDOFF) {
            return Ok(None);
        }
        let drain = self.floor.drain_connections();
        let until = Instant::now() + wait;
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            let desktop_busy = match self.hold_fence(source) {
                Ok(()) => false,
                Err(HandoffError::Invalid(message)) if message == DESKTOP_BUSY => true,
                Err(error) => return Err(error),
            };
            if !desktop_busy
                && !drain.has_old_sessions()
                && !remaining.is_zero()
                && matches!(old_writer(remaining.min(Duration::from_secs(2))), Ok(false))
            {
                break;
            }
            if Instant::now() >= until {
                if !self.any_active() {
                    *self.fence.lock().expect("stage 4 fence poisoned") = None;
                }
                return Err(HandoffError::Invalid(super::floor::QUIT_OLDER.into()));
            }
            std::thread::sleep(
                Duration::from_millis(250).min(until.saturating_duration_since(Instant::now())),
            );
        }

        Ok(Some(drain))
    }

    pub fn activate_n(
        &self,
        source: &DesktopSource,
        catalog: &serde_json::Map<String, serde_json::Value>,
        drain: Option<super::floor::ConnectionDrain<'_>>,
    ) -> Result<HandoffReceipt> {
        let Some(_drain) = drain else {
            return self.resume_n(source);
        };
        if let Some(receipt) = receipt::load(&self.writer, import_n::HANDOFF)? {
            self.check_n_source(source, &receipt)?;
        }
        // A prior attempt may have staged data before a crash at the floor.
        // Older writers could have run again while N was inactive.
        let (id, dir) = self.new_staging(import_n::HANDOFF, None)?;
        let imported = import_n::stage(&source.root, catalog, &dir)?;
        self.copy_sources(&imported.files)?;
        state_handoff::verify_source_identity(
            &source.root,
            source.identity,
            "the connections move",
        )?;
        let receipt = HandoffReceipt {
            handoff: import_n::HANDOFF.into(),
            id,
            source: source.root.clone(),
            source_identity: source.identity,
            files: imported.records,
            state: ReceiptState::Staged,
            catalog_receipt: None,
            notes: if imported.redacted_backups {
                vec!["Credential material omitted from source backup".into()]
            } else {
                Vec::new()
            },
            extra: Default::default(),
        };
        receipt::save(&self.writer, &receipt)?;
        self.floor.raise(&self.writer, import_n::HANDOFF)?;
        self.finish_n(receipt)
    }

    fn check_n_source(&self, source: &DesktopSource, receipt: &HandoffReceipt) -> Result<()> {
        if !source.is_recorded_in(receipt) {
            return Err(HandoffError::Invalid(
                "handoff N belongs to a different desktop source".into(),
            ));
        }
        Ok(())
    }

    fn resume_n(&self, source: &DesktopSource) -> Result<HandoffReceipt> {
        let receipt = receipt::load(&self.writer, import_n::HANDOFF)?
            .ok_or_else(|| HandoffError::Invalid("the connections receipt is missing".into()))?;
        self.check_n_source(source, &receipt)?;
        if self.connections().is_some() {
            return Ok(receipt);
        }
        self.hold_fence(source)?;
        self.finish_n(receipt)
    }

    fn finish_n(&self, mut receipt: HandoffReceipt) -> Result<HandoffReceipt> {
        if receipt.state == ReceiptState::Staged {
            self.commit_staging(import_n::HANDOFF, &receipt.id, super::connections::STORE)?;
            receipt.state = ReceiptState::Active;
            receipt::save(&self.writer, &receipt)?;
        } else if receipt.state != ReceiptState::Active {
            return Err(HandoffError::Invalid(
                "handoff N has no pending state".into(),
            ));
        }
        let store = ConnectionsStore::open(&self.root().join(super::connections::STORE))?;
        *self.connections.write().expect("stage 4 host poisoned") = Some(Arc::new(store));
        Ok(receipt)
    }

    #[cfg(test)]
    pub(super) fn install_test_work(&self, work: Arc<WorkJobs>) {
        *self.work.write().expect("stage 4 host poisoned") = Some(work);
    }

    pub fn work(&self) -> Option<Arc<WorkJobs>> {
        self.work.read().expect("stage 4 host poisoned").clone()
    }

    pub fn activate_k(&self, source: &DesktopSource, wait: Duration) -> Result<HandoffReceipt> {
        if self.floor.is_active(HANDOFF_WORK) {
            return self.resume_k(source);
        }
        if !self
            .floor
            .is_active(gitterm_core::stage4::HANDOFF_CONNECTIONS)
        {
            return Err(HandoffError::Invalid("move connections before Work".into()));
        }
        self.hold_fence(source)?;
        let drain = self.floor.drain(HANDOFF_WORK);
        if let Some(receipt) = receipt::load(&self.writer, HANDOFF_WORK)? {
            Self::check_k_source(source, &receipt)?;
        }
        let (id, dir) = self.new_staging(HANDOFF_WORK, None)?;
        let mut receipt = HandoffReceipt {
            handoff: HANDOFF_WORK.into(),
            id,
            source: source.root.clone(),
            source_identity: source.identity,
            files: Vec::new(),
            state: ReceiptState::Staged,
            catalog_receipt: None,
            notes: Vec::new(),
            extra: Default::default(),
        };
        receipt::save(&self.writer, &receipt)?;
        let until = Instant::now() + wait;
        while drain.has_old_sessions() {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(HandoffError::Invalid(super::floor::QUIT_OLDER_WORK.into()));
            }
            std::thread::sleep(Duration::from_millis(250).min(remaining));
        }

        let source_path = IssueTitlesFile::path_in(&source.root);
        let (bytes, record) = match state_handoff::read_source_file(&source_path)? {
            Some((bytes, fingerprint)) => {
                serde_json::from_slice::<IssueTitlesFile>(&bytes)
                    .map_err(|error| state_handoff::decode_error(&source_path, &error))?;
                self.copy_sources(&[(source_path.clone(), bytes.clone(), fingerprint.clone())])?;
                (
                    bytes,
                    Some(receipt::SourceRecord {
                        path: source_path,
                        size: fingerprint.size,
                        modified: fingerprint.modified,
                        sha256: Some(fingerprint.sha256),
                    }),
                )
            }
            None => (b"{}".to_vec(), None),
        };
        state_handoff::verify_source_identity(&source.root, source.identity, "the Work move")?;
        let staging = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        state_handoff::persist_bytes(&staging, &IssueTitlesFile::path_in(&dir), &bytes)?;
        receipt.files.extend(record);
        receipt::save(&self.writer, &receipt)?;
        self.floor.raise(&self.writer, HANDOFF_WORK)?;
        self.finish_k(receipt)
    }

    fn check_k_source(source: &DesktopSource, receipt: &HandoffReceipt) -> Result<()> {
        if !source.is_recorded_in(receipt) {
            return Err(HandoffError::Invalid(
                "handoff K belongs to a different desktop source".into(),
            ));
        }
        Ok(())
    }

    fn resume_k(&self, source: &DesktopSource) -> Result<HandoffReceipt> {
        let receipt = receipt::load(&self.writer, HANDOFF_WORK)?
            .ok_or_else(|| HandoffError::Invalid("the Work receipt is missing".into()))?;
        Self::check_k_source(source, &receipt)?;
        self.hold_fence(source)?;
        self.finish_k(receipt)
    }

    fn finish_k(&self, mut receipt: HandoffReceipt) -> Result<HandoffReceipt> {
        if self.work().is_some() {
            return Ok(receipt);
        }
        let path = IssueTitlesFile::path_in(self.root());
        if receipt.state == ReceiptState::Staged {
            let staged = self
                .root()
                .join(STAGING_DIR)
                .join(format!("{HANDOFF_WORK}-{}", receipt.id))
                .join(issues::CACHE_FILE_NAME);
            let (bytes, _) = state_handoff::read_source_file(&staged)?.ok_or_else(|| {
                HandoffError::Invalid(format!(
                    "the staged Work cache {} is missing",
                    staged.display()
                ))
            })?;
            state_handoff::persist_bytes(&self.writer, &path, &bytes)?;
            receipt.state = ReceiptState::Active;
            receipt::save(&self.writer, &receipt)?;
            let dir = staged.parent().expect("Work staging directory");
            if let Err(error) = std::fs::remove_dir_all(dir) {
                eprintln!(
                    "[stage4] remove completed Work staging {}: {error}",
                    dir.display()
                );
            }
        } else if receipt.state != ReceiptState::Active {
            return Err(HandoffError::Invalid(
                "handoff K has no pending state".into(),
            ));
        }
        let titles = state_handoff::read_optional::<IssueTitlesFile>(&path)?.ok_or_else(|| {
            HandoffError::Invalid(format!(
                "the active Work cache {} is missing",
                path.display()
            ))
        })?;
        let settings = self
            .host_settings()
            .ok_or_else(|| HandoffError::Invalid("host settings are not active".into()))?;
        let work = WorkJobs::start(
            path,
            titles,
            settings,
            NotesConfig::production(self.root()),
            || {
                if cfg!(test) {
                    None
                } else {
                    issues::find_linear(std::env::var_os("PATH").as_deref())
                }
            },
        )
        .map_err(|error| HandoffError::Io(format!("start Work issue writer: {error}")))?;
        *self.work.write().expect("stage 4 host poisoned") = Some(work);
        Ok(receipt)
    }

    pub(super) fn marks(&self) -> Option<Arc<ReviewMarks>> {
        self.marks.read().expect("stage 4 host poisoned").clone()
    }

    pub(super) fn activate_v(
        &self,
        source: &DesktopSource,
        catalog: &crate::agentd::workspace_catalog::CatalogWriter,
        wait: Duration,
        old_writer: impl Fn(Duration) -> std::result::Result<bool, String>,
    ) -> Result<HandoffReceipt> {
        if self.floor.is_active(HANDOFF_REVIEW_MARKS) {
            return self.resume_v(source);
        }
        if !self.floor.is_active(HANDOFF_WORK) {
            return Err(HandoffError::Invalid(
                "move Work before review marks".into(),
            ));
        }
        self.hold_fence(source)?;
        let drain = self.floor.drain(HANDOFF_REVIEW_MARKS);
        if let Some(existing) = receipt::load(&self.writer, HANDOFF_REVIEW_MARKS)? {
            Self::check_v_source(source, &existing)?;
        }
        let (id, dir) = self.new_staging(HANDOFF_REVIEW_MARKS, None)?;
        let mut receipt = HandoffReceipt {
            handoff: HANDOFF_REVIEW_MARKS.into(),
            id,
            source: source.root.clone(),
            source_identity: source.identity,
            files: Vec::new(),
            state: ReceiptState::Staged,
            catalog_receipt: None,
            notes: Vec::new(),
            extra: Default::default(),
        };
        receipt::save(&self.writer, &receipt)?;
        let until = Instant::now() + wait;
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(HandoffError::Invalid(super::floor::QUIT_OLDER.into()));
            }
            if !drain.has_old_sessions()
                && matches!(old_writer(remaining.min(Duration::from_secs(2))), Ok(false))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(250).min(remaining));
        }
        let snapshot = catalog
            .snapshot()
            .map_err(|_| HandoffError::Invalid("the workspace catalog is not active".into()))?;
        if DesktopSource::saved(&snapshot.activation) != *source {
            return Err(HandoffError::Invalid(
                "the desktop source changed during activation; retry".into(),
            ));
        }
        let path = source.root.join(gitterm_core::review::viewed::VIEWED_FILE);
        let marks = if let Some((bytes, fingerprint)) = state_handoff::read_source_file(&path)? {
            let marks = serde_json::from_slice(&bytes)
                .map_err(|error| state_handoff::decode_error(&path, &error))?;
            receipt.files.push(receipt::SourceRecord {
                path: path.clone(),
                size: fingerprint.size,
                modified: fingerprint.modified,
                sha256: Some(fingerprint.sha256.clone()),
            });
            self.copy_sources(&[(path, bytes, fingerprint)])?;
            marks
        } else {
            Default::default()
        };
        state_handoff::verify_source_identity(
            &source.root,
            source.identity,
            "the review marks move",
        )?;
        {
            let staging = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
                .map_err(|error| HandoffError::Io(error.to_string()))?;
            review_marks::stage(&staging, &snapshot, marks)?;
            state_handoff::sync_root(&staging)?;
        }
        receipt::save(&self.writer, &receipt)?;
        // Keep admission closed across the floor change and the store rename.
        // With the floor durable, a restart can complete the staged move.
        self.floor.raise(&self.writer, HANDOFF_REVIEW_MARKS)?;
        self.finish_v(receipt)
    }

    fn check_v_source(source: &DesktopSource, receipt: &HandoffReceipt) -> Result<()> {
        if !source.is_recorded_in(receipt) {
            return Err(HandoffError::Invalid(
                "handoff V belongs to a different desktop source".into(),
            ));
        }
        Ok(())
    }

    fn resume_v(&self, source: &DesktopSource) -> Result<HandoffReceipt> {
        let receipt = receipt::load(&self.writer, HANDOFF_REVIEW_MARKS)?
            .ok_or_else(|| HandoffError::Invalid("the review marks receipt is missing".into()))?;
        Self::check_v_source(source, &receipt)?;
        if self.marks().is_some() {
            return Ok(receipt);
        }
        self.hold_fence(source)?;
        self.finish_v(receipt)
    }

    fn finish_v(&self, mut receipt: HandoffReceipt) -> Result<HandoffReceipt> {
        if receipt.state == ReceiptState::Staged {
            self.commit_staging(HANDOFF_REVIEW_MARKS, &receipt.id, review_marks::STORE)?;
            receipt.state = ReceiptState::Active;
            receipt::save(&self.writer, &receipt)?;
        } else if receipt.state != ReceiptState::Active {
            return Err(HandoffError::Invalid(
                "handoff V has no pending state".into(),
            ));
        }
        let marks = ReviewMarks::open(&self.root().join(review_marks::STORE))?;
        *self.marks.write().expect("stage 4 host poisoned") = Some(marks);
        Ok(receipt)
    }

    /// After a restart: serve every active handoff again. The desktop root
    /// is fenced first; while another desktop holds it, nothing is served.
    pub fn resume(&self, source: &DesktopSource) -> Result<()> {
        let Some(receipt) = receipt::load(&self.writer, import_d::HANDOFF)? else {
            return Ok(());
        };
        if receipt.source != source.root {
            return Err(HandoffError::Invalid(format!(
                "handoff D is recorded for {}, not {}",
                receipt.source.display(),
                source.root.display()
            )));
        }
        match receipt.state {
            ReceiptState::Active => {}
            // A crash between raising the floor and the active receipt: the
            // floor already refuses older desktops, so finish the move now
            // rather than leave readers on the historical files.
            ReceiptState::Staged if self.floor.is_active(import_d::HANDOFF) => {
                eprintln!("[stage4] finishing handoff D, staged before the last stop");
                self.finish_d(receipt.clone(), source)?;
            }
            _ => return Ok(()),
        }
        for path in diverged(&receipt) {
            eprintln!(
                "[stage4] {} changed after the move; the agent keeps its own settings",
                path.display()
            );
        }
        // Publish first: agent readers must never fall back to the
        // historical files while D is active.
        self.serve_d(source)?;
        if let Err(error) = self.hold_fence(source) {
            eprintln!("[stage4] desktop root not fenced yet: {error}");
        }
        if self.floor.is_active(import_n::HANDOFF) {
            self.resume_n(source)?;
        }
        if self.floor.is_active(HANDOFF_WORK) && self.work().is_none() {
            let receipt = self.resume_k(source)?;
            for path in diverged(&receipt) {
                eprintln!(
                    "[stage4] {} changed after the move; the agent keeps its own issue titles",
                    path.display()
                );
            }
        }
        if self.floor.is_active(HANDOFF_REVIEW_MARKS) && self.marks().is_none() {
            let receipt = self.resume_v(source)?;
            for path in diverged(&receipt) {
                eprintln!(
                    "[stage4] {} changed after the move; the agent keeps its own review marks",
                    path.display()
                );
            }
        }
        Ok(())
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

    /// Retry the desktop fence after a start that found it held.
    pub fn refence(&self, source: &DesktopSource) -> Result<()> {
        if self.any_active() {
            self.hold_fence(source)
        } else {
            Ok(())
        }
    }

    pub fn fenced(&self) -> bool {
        self.fence.lock().expect("stage 4 fence poisoned").is_some()
    }

    fn any_active(&self) -> bool {
        self.floor.active().is_ok_and(|active| !active.is_empty())
    }

    /// Hold the desktop root's `.task-host.lock` (verified against the
    /// catalog's recorded identity first).
    fn hold_fence(&self, source: &DesktopSource) -> Result<()> {
        let mut fence = self.fence.lock().expect("stage 4 fence poisoned");
        if let Some(held) = fence.as_ref() {
            // `source` was read from the disk again; it must still be the
            // directory this process fenced.
            if held.identity() != source.identity {
                return Err(HandoffError::Invalid(format!(
                    "{} is no longer the desktop root the agent holds",
                    source.root.display()
                )));
            }
            return Ok(());
        }
        state_handoff::verify_source_identity(&source.root, source.identity, "the settings move")?;
        if source.identity.is_none() {
            // No desktop state ever existed here: nothing to fence or read.
            return Ok(());
        }
        match state_handoff::Fence::acquire(&source.root) {
            Ok(Some(held)) => {
                *fence = Some(held);
                Ok(())
            }
            Ok(None) => Err(HandoffError::Invalid(DESKTOP_BUSY.into())),
            Err(error) => Err(HandoffError::Io(error.to_string())),
        }
    }

    fn stage_d(&self, source: &DesktopSource, catalog: &[CatalogFolder]) -> Result<HandoffReceipt> {
        let imported = import_d::read_sources(&source.root, catalog)?;
        self.copy_sources(&imported.files)?;
        let (id, dir) = self.new_staging(import_d::HANDOFF, None)?;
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
    fn copy_sources(&self, files: &[(PathBuf, Vec<u8>, state_handoff::SourceFile)]) -> Result<()> {
        let dir = self.root().join(SOURCES_DIR);
        private_dir(&dir)?;
        let lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        for (_, bytes, fingerprint) in files {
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
        self.commit_staging(import_d::HANDOFF, &receipt.id, STORE_DIR)?;
        self.floor.raise(&self.writer, import_d::HANDOFF)?;
        receipt.state = ReceiptState::Active;
        receipt::save(&self.writer, &receipt)?;
        self.serve_d(source)?;
        Ok(receipt)
    }

    /// Rename a staged store into place (or find it already renamed).
    fn commit_staging(&self, handoff: &str, id: &str, store_dir: &str) -> Result<()> {
        let staging = self
            .root()
            .join(STAGING_DIR)
            .join(format!("{handoff}-{id}"));
        let store = self.root().join(store_dir);
        match (exists(&staging)?, exists(&store)?) {
            (true, false) => {
                std::fs::rename(&staging, &store)
                    .map_err(|error| state_handoff::context(&store, "activate", error))?;
                state_handoff::sync_root(&self.writer)
            }
            // Renamed before a crash; finish the rest.
            (false, true) => Ok(()),
            (true, true) => Err(HandoffError::Invalid(format!(
                "{} and {} both exist; restore one and retry",
                staging.display(),
                store.display()
            ))),
            (false, false) => Err(HandoffError::Invalid(format!(
                "the staged move {} is missing; restore it and retry",
                staging.display()
            ))),
        }
    }

    fn new_staging(&self, handoff: &str, id: Option<String>) -> Result<(String, PathBuf)> {
        let staging = self.root().join(STAGING_DIR);
        private_dir(&staging)?;
        let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        // Only called when no staged receipt names this handoff, so any of
        // its staging directories (this ID's after a partial stage, or
        // another from a crashed run) holds nothing anyone resumes from.
        let prefix = format!("{handoff}-");
        let entries = std::fs::read_dir(&staging)
            .map_err(|error| state_handoff::context(&staging, "list", error))?;
        for entry in entries {
            let entry = entry.map_err(|error| state_handoff::context(&staging, "list", error))?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let stale = entry.path();
                std::fs::remove_dir_all(&stale).map_err(|error| {
                    state_handoff::context(&stale, "remove stale staging", error)
                })?;
            }
        }
        let dir = staging.join(format!("{prefix}{id}"));
        private_dir(&dir)?;
        Ok((id, dir))
    }

    /// Run handoff P (plan §2.1, §2.3). Without a supplied GPUI root the
    /// receipt stays `pending` and nothing is read. `apply_tabs` adds the
    /// local catalog tabs through the Stage 3 writer; it must be idempotent
    /// by the handoff ID, since a resumed run calls it again. Blocking.
    pub fn activate_p(
        &self,
        source: &DesktopSource,
        gpui: Option<&GpuiRoot>,
        catalog: &serde_json::Map<String, serde_json::Value>,
        apply_tabs: &ApplyTabs<'_>,
    ) -> Result<HandoffReceipt> {
        if !self.floor.is_active(import_d::HANDOFF) {
            return Err(HandoffError::Invalid(
                "the presentation move needs the settings move first".into(),
            ));
        }
        let existing = receipt::load(&self.writer, import_p::HANDOFF)?;
        if let Some(receipt) = &existing {
            if receipt.source != source.root {
                return Err(HandoffError::Invalid(format!(
                    "handoff P is recorded for {}, not {}",
                    receipt.source.display(),
                    source.root.display()
                )));
            }
            if receipt.state == ReceiptState::Active {
                return Ok(receipt.clone());
            }
        }
        let staged = match existing {
            Some(receipt) if receipt.state == ReceiptState::Staged => receipt,
            pending => {
                let Some(gpui) = gpui.filter(|gpui| gpui.supplied()) else {
                    if let Some(receipt) = pending {
                        return Ok(receipt);
                    }
                    let receipt = HandoffReceipt {
                        handoff: import_p::HANDOFF.into(),
                        id: uuid::Uuid::new_v4().to_string(),
                        source: source.root.clone(),
                        source_identity: source.identity,
                        files: vec![],
                        state: ReceiptState::Pending,
                        catalog_receipt: None,
                        notes: vec!["waiting for a GPUI root".into()],
                        extra: Default::default(),
                    };
                    receipt::save(&self.writer, &receipt)?;
                    return Ok(receipt);
                };
                self.stage_p(source, gpui, catalog, pending.map(|receipt| receipt.id))?
            }
        };
        self.finish_p(staged, apply_tabs)
    }

    fn stage_p(
        &self,
        source: &DesktopSource,
        gpui: &GpuiRoot,
        catalog: &serde_json::Map<String, serde_json::Value>,
        id: Option<String>,
    ) -> Result<HandoffReceipt> {
        let gpui_root = state_handoff::separate(&gpui.path, self.root())?;
        let part = self
            .root()
            .join(STORE_DIR)
            .join(import_d::PRESENTATION_PART);
        let desktop_part =
            state_handoff::read_optional::<serde_json::Map<String, serde_json::Value>>(&part)?
                .unwrap_or_default();
        let (id, dir) = self.new_staging(import_p::HANDOFF, id)?;
        let imported = {
            let fence = gpui_fence(&gpui_root)?;
            import_p::read_sources(
                fence.as_ref().map(StateLock::root),
                &source.root,
                &desktop_part,
                catalog,
                &id,
            )?
        };
        self.copy_sources(&imported.files)?;
        import_p::write_store(&dir, &imported)?;
        let mut notes = imported.notes.clone();
        notes.push(format!("gpui root: {}", gpui_root.display()));
        let receipt = HandoffReceipt {
            handoff: import_p::HANDOFF.into(),
            id,
            source: source.root.clone(),
            source_identity: source.identity,
            files: import_p::source_records(&imported),
            state: ReceiptState::Staged,
            catalog_receipt: None,
            notes,
            extra: Default::default(),
        };
        receipt::save(&self.writer, &receipt)?;
        Ok(receipt)
    }

    fn finish_p(
        &self,
        mut receipt: HandoffReceipt,
        apply_tabs: &ApplyTabs<'_>,
    ) -> Result<HandoffReceipt> {
        let staging =
            self.root()
                .join(STAGING_DIR)
                .join(format!("{}-{}", import_p::HANDOFF, receipt.id));
        let store = if exists(&staging)? {
            staging
        } else {
            self.root().join(import_p::STORE_DIR)
        };
        let tabs: Vec<import_p::LocalTabs> =
            state_handoff::read_optional(&store.join(import_p::CATALOG_TABS))?.unwrap_or_default();
        if !tabs.is_empty() {
            let applied = apply_tabs(&receipt.id, &tabs)?;
            receipt.catalog_receipt = applied.catalog_receipt;
            // A workspace the catalog refuses (for example one removed since
            // staging) is kept in recovery; it never holds P in `staged`.
            import_p::write_rejected(&store.join(import_p::SEED_DIR), &applied.rejected)?;
            for (tabs, reason) in &applied.rejected {
                receipt.notes.push(format!(
                    "recovery: tabs of {} ({reason})",
                    tabs.workspace_uid
                ));
            }
        }
        self.commit_staging(import_p::HANDOFF, &receipt.id, import_p::STORE_DIR)?;
        self.floor.raise(&self.writer, import_p::HANDOFF)?;
        receipt.state = ReceiptState::Active;
        receipt::save(&self.writer, &receipt)?;
        Ok(receipt)
    }

    /// The claimable seed, while P is active.
    pub fn presentation_seed(&self) -> Result<Option<super::presentation::Seed>> {
        if !self.floor.is_active(import_p::HANDOFF) {
            return Ok(None);
        }
        super::presentation::read_seed(
            &self
                .root()
                .join(import_p::STORE_DIR)
                .join(import_p::SEED_DIR),
        )
        .map(Some)
    }

    fn serve_d(&self, source: &DesktopSource) -> Result<()> {
        let mut served = self.host_settings.write().expect("stage 4 host poisoned");
        if served.is_some() {
            return Ok(());
        }
        let store = self.open_host_settings()?;
        publish(&store, &source.root);
        *served = Some((store.clone(), source.root.clone()));
        self.settings_activation.send_replace(Some(store));
        Ok(())
    }

    /// Open the host settings store. A file that no longer opens (after an
    /// upgrade or downgrade, or damage) is set aside and the last file that
    /// opened is restored, loudly. Each successful open refreshes that copy.
    fn open_host_settings(&self) -> Result<Arc<HostSettingsStore>> {
        let dir = self.root().join(STORE_DIR);
        let hint = |error: HandoffError| HandoffError::Invalid(format!("{error}; {REPAIR_HINT}"));
        let lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
            .map_err(|error| hint(HandoffError::Io(error.to_string())))?;
        let current = dir.join(super::host_settings::HOST_SETTINGS_FILE);
        let last_good = dir.join(LAST_GOOD_FILE);
        let store = match HostSettingsStore::open(lock) {
            Ok(store) => store,
            Err(error) => {
                let Some(good) = std::fs::read(&last_good).ok() else {
                    return Err(hint(error));
                };
                let aside = dir.join(format!(
                    "host-settings.unreadable-{}.json",
                    chrono::Utc::now().format("%Y%m%dT%H%M%S")
                ));
                eprintln!(
                    "[stage4] WARNING: {error}. Restoring the last host settings that opened; the unreadable file is kept as {}",
                    aside.display()
                );
                let lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
                    .map_err(|error| hint(HandoffError::Io(error.to_string())))?;
                if current.exists() {
                    std::fs::rename(&current, &aside).map_err(|error| {
                        hint(state_handoff::context(&current, "set aside", error))
                    })?;
                }
                state_handoff::persist_bytes(&lock, &current, &good).map_err(hint)?;
                drop(lock);
                let lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
                    .map_err(|error| hint(HandoffError::Io(error.to_string())))?;
                HostSettingsStore::open(lock).map_err(hint)?
            }
        };
        store.keep_copy(LAST_GOOD_FILE)?;
        Ok(store)
    }

    /// `state-activate --repair`, with the agent stopped: make handoff D
    /// usable again. A host settings file that does not open falls back to
    /// its last good copy. A missing or unreadable D store or receipt is set
    /// aside (never deleted) and D runs again from the desktop root, which
    /// loses settings changed since the first move. Blocking.
    pub fn repair(&self, desktop_root: Option<&Path>) -> Result<String> {
        let recorded = receipt::load(&self.writer, import_d::HANDOFF);
        let source_root = match &recorded {
            Ok(Some(receipt)) if receipt.state == ReceiptState::Active => {
                if self.open_host_settings().is_ok() {
                    return Ok("Handoff D is usable; nothing else to repair.".into());
                }
                receipt.source.clone()
            }
            Ok(Some(receipt)) => receipt.source.clone(),
            Ok(None) if !self.floor.is_active(import_d::HANDOFF) => {
                return Ok("Handoff D is not active; nothing to repair.".into());
            }
            _ => desktop_root
                .map(Path::to_path_buf)
                .ok_or_else(|| {
                    HandoffError::Invalid(
                        "the settings move receipt is missing or unreadable; pass --desktop-root PATH (normally ~/.config/gitterm-v6)".into(),
                    )
                })?,
        };
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string();
        let mut set_aside = vec![];
        let store = self.root().join(STORE_DIR);
        let receipt_file = receipt::receipt_path(self.root(), import_d::HANDOFF);
        let staged =
            matches!(&recorded, Ok(Some(receipt)) if receipt.state == ReceiptState::Staged);
        if !staged {
            for path in [store, receipt_file] {
                if path.exists() {
                    let aside = PathBuf::from(format!("{}.broken-{stamp}", path.display()));
                    std::fs::rename(&path, &aside)
                        .map_err(|error| state_handoff::context(&path, "set aside", error))?;
                    set_aside.push(aside.display().to_string());
                }
            }
        }
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&source_root)
                .map_err(|error| state_handoff::context(&source_root, "inspect", error))?;
            Some((meta.dev(), meta.ino()))
        };
        let receipt = self.activate_d(
            &DesktopSource {
                root: source_root,
                identity,
            },
            &[],
        )?;
        Ok(format!(
            "Handoff D {} ({}){}",
            receipt.state.label(),
            receipt.id,
            if set_aside.is_empty() {
                String::new()
            } else {
                format!("; set aside: {}", set_aside.join(", "))
            }
        ))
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

/// The desktop source to resume Stage 4 from. Without a catalog snapshot
/// the source is unknown: harmless before any handoff, but with the floor
/// raised the agent would serve no settings while its readers fell back to
/// the historical files, so that is an error.
pub fn resume_source(
    floor: &Stage4Floor,
    snapshot: std::result::Result<Arc<crate::agentd::workspace_catalog::Snapshot>, String>,
) -> std::result::Result<Option<DesktopSource>, String> {
    match snapshot {
        Ok(snapshot) => Ok(Some(DesktopSource::saved(&snapshot.activation))),
        Err(error) => match floor.active() {
            Ok(active) if active.is_empty() => Ok(None),
            _ => Err(format!(
                "the Stage 4 stores are active but the workspace catalog cannot say which desktop root they belong to: {error}"
            )),
        },
    }
}

fn publish(store: &HostSettingsStore, desktop_root: &Path) {
    let snapshot = store.snapshot();
    gitterm_core::host_view::publish(
        desktop_root,
        gitterm_core::host_view::HostView {
            settings: snapshot.settings.clone(),
            guidelines: snapshot.guidelines.clone(),
            profiles: snapshot
                .groups
                .iter()
                .find(|group| group.name == super::settings_split::PROFILES_GROUP)
                .map(|group| group.value.clone()),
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

impl Drop for Stage4Host {
    fn drop(&mut self) {
        if let Some(work) = self.work() {
            work.stopping.cancel();
        }
    }
}
