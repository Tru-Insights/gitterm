//! Serialized persistence authority for the two shared desktop documents.
//!
//! Construction and receipt waits perform blocking IO: use a background executor.
//! Clones submit to the same owner thread. Stop producers before awaiting `drain`
//! at shutdown; it acknowledges all earlier commands and retries dirty saves.
use crate::settings::DesktopSettings;
use crate::state_lock::StateLock;
use crate::workspace_config::WorkspacesFile;
use serde::{de::DeserializeOwned, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// A settings or guidelines edit reached the desktop store after handoff D.
pub const SETTINGS_HELD_BY_AGENT: &str =
    "This Mac's settings are held by its agent; the desktop settings file is historical";

#[derive(Debug, Clone)]
pub enum LoadState<T> {
    Missing,
    Valid(T),
    Refused(String),
}

#[derive(Debug, Clone)]
pub struct FileState<T> {
    pub loaded: LoadState<T>,
    pub dirty: bool,
    pub error: Option<String>,
    // Opaque settings fields newer desktops understand. They are part of the
    // persisted document, including across a failed save and retry.
    #[cfg(any(feature = "agent-host", test))]
    unknown: serde_json::Map<String, serde_json::Value>,
    baseline: Option<T>,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub workspaces: FileState<WorkspacesFile>,
    pub settings: FileState<DesktopSettings>,
}

mod catalog_owner;
mod device_views;

use crate::remote::{
    catalog::Mutation,
    client::RemoteAgentBackend,
    protocol::v6::{
        catalog_watch_event::Event as CatalogEvent, CatalogDocument, CatalogMutationReceipt,
        CatalogRepoKey, CatalogRepoKeys, CatalogWatchEvent,
    },
};
use catalog_owner::{owner_edit, CatalogOwner};
use device_views::{host_only, DeviceViews};

enum WorkClaims<T> {
    None,
    Park(String),
    NewChats(fn(&T) -> usize),
    OpenFolder(fn(&T) -> usize),
}

struct StoreState {
    snapshot: Snapshot,
    /// Stage 4 (handoff D active): the agent holds the settings and the
    /// guidelines switches. This store neither loads nor saves them.
    settings_held_by_agent: bool,
    catalog: Option<CatalogOwner>,
    catalog_revision: u64,
    catalog_events: mpsc::Receiver<Result<CatalogWatchEvent, String>>,
    device_views: Option<DeviceViews>,
    catalog_updates: Option<CatalogUpdates>,
    published_workspaces: Option<PublishedWorkspaces>,
    repo_keys: Option<Arc<RepoKeys>>,
}

type CatalogUpdates = tokio::sync::watch::Sender<CatalogUpdate>;
pub type CatalogUpdate = Result<Option<(u64, Arc<WorkspacesFile>)>, Arc<str>>;
type PublishedWorkspaces = Arc<std::sync::RwLock<Result<Arc<WorkspacesFile>, String>>>;

pub struct RepoKeys {
    state: Mutex<RepoKeysState>,
    changes: tokio::sync::broadcast::Sender<Arc<CatalogRepoKeys>>,
}

#[derive(Default)]
struct RepoKeysState {
    seeded: bool,
    received_frame: bool,
    values: std::collections::HashMap<String, Vec<u8>>,
    revision: u64,
    error: Option<String>,
}

const REPO_SETTINGS_UPDATE: &str = "Repo settings need an updated agent";

impl RepoKeys {
    fn new() -> Self {
        Self {
            state: Mutex::default(),
            changes: tokio::sync::broadcast::channel(32).0,
        }
    }

    fn catalog_snapshot(&self, revision: u64, repo_keys_follow: bool) {
        let mut state = self.state.lock().unwrap();
        if repo_keys_follow || state.received_frame {
            return;
        }
        let error = REPO_SETTINGS_UPDATE;
        if state.error.as_deref() != Some(error) {
            let update = CatalogRepoKeys {
                revision,
                error: Some(error.into()),
                ..Default::default()
            };
            state.error.clone_from(&update.error);
            let _ = self.changes.send(Arc::new(update));
        }
    }

    fn disconnected(&self, error: String) {
        let update = CatalogRepoKeys {
            error: Some(error),
            ..Default::default()
        };
        let mut state = self.state.lock().unwrap();
        state.received_frame = false;
        state.error.clone_from(&update.error);
        let _ = self.changes.send(Arc::new(update));
    }

    fn accept(&self, update: CatalogRepoKeys) {
        let mut state = self.state.lock().unwrap();
        state.received_frame = true;
        if update.replace {
            state.values.clear();
            state.seeded = true;
        }
        if update.error.is_none() {
            state.revision = update.revision;
            for row in &update.rows {
                if let Some(canonical) = &row.canonical_path {
                    state
                        .values
                        .insert(row.configured_path.clone(), canonical.clone());
                } else {
                    state.values.remove(&row.configured_path);
                }
            }
        }
        state.error.clone_from(&update.error);
        let _ = self.changes.send(Arc::new(update));
    }

    fn settings_error(&self, error: String) -> String {
        if error == crate::workspace_settings::REPO_SETTINGS_PENDING
            && self.state.lock().unwrap().error.as_deref() == Some(REPO_SETTINGS_UPDATE)
        {
            return REPO_SETTINGS_UPDATE.into();
        }
        error
    }

    pub fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    pub fn canonical_path(&self, configured: &str) -> Option<std::path::PathBuf> {
        let state = self.state.lock().unwrap();
        let bytes = state.values.get(configured)?.clone();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            Some(std::ffi::OsString::from_vec(bytes).into())
        }
        #[cfg(not(unix))]
        {
            String::from_utf8(bytes).ok().map(Into::into)
        }
    }

    /// An unanswered configured root leaves a negative checkout check pending.
    /// Compare all roots under one frame of evidence.
    pub fn contains_checkout<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
        cwd: &Path,
    ) -> Option<bool> {
        let state = self.state.lock().unwrap();
        if !state.seeded || state.error.is_some() {
            return None;
        }
        let mut complete = true;
        for root in roots {
            let Some(bytes) = state.values.get(root) else {
                complete = false;
                continue;
            };
            #[cfg(unix)]
            let path = {
                use std::os::unix::ffi::OsStrExt;
                Path::new(std::ffi::OsStr::from_bytes(bytes))
            };
            #[cfg(not(unix))]
            let path = Path::new(std::str::from_utf8(bytes).ok()?);
            if cwd.starts_with(path) {
                return Some(true);
            }
        }
        complete.then_some(false)
    }

    pub fn subscribe(
        &self,
    ) -> (
        CatalogRepoKeys,
        tokio::sync::broadcast::Receiver<Arc<CatalogRepoKeys>>,
    ) {
        let state = self.state.lock().unwrap();
        let snapshot = CatalogRepoKeys {
            revision: state.revision,
            replace: state.seeded,
            rows: state
                .values
                .iter()
                .map(|(path, canonical)| CatalogRepoKey {
                    configured_path: path.clone(),
                    canonical_path: Some(canonical.clone()),
                })
                .collect(),
            error: state.error.clone(),
        };
        (snapshot, self.changes.subscribe())
    }
}

#[cfg(test)]
mod repo_keys_tests {
    use super::*;
    use prost::Message as _;

    #[cfg(unix)]
    #[test]
    fn published_repo_keys_normalize_aliases_and_leave_unanswered_folders_intact() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};

        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let main = root_path.join("Main");
        let alias = root_path.join("alias");
        let changed_case = root_path.join("main");
        let old_name = root_path.join("before-rename");
        let renamed = root_path.join("renamed");
        let missing = root_path.join("missing");
        std::fs::create_dir(&main).unwrap();
        symlink(&main, &alias).unwrap();
        std::fs::create_dir(&old_name).unwrap();
        std::fs::rename(old_name, &renamed).unwrap();
        let file: WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace": 0,
            "workspaces": [
                {"name": "Alias", "abbrev": "A", "color": "blue", "dir": alias, "tabs": []},
                {"name": "Case", "abbrev": "C", "color": "blue", "dir": changed_case, "tabs": []},
                {"name": "Renamed", "abbrev": "R", "color": "blue", "dir": renamed, "tabs": []},
                {"name": "Missing", "abbrev": "M", "color": "blue", "dir": missing, "tabs": []}
            ],
            "repos": [{"dir": main, "env": {"KEY": "owner"}}]
        }))
        .unwrap();
        let mut legacy = file.clone();
        legacy.normalize_repos();
        let keys = RepoKeys::new();
        let row = |path: &Path| CatalogRepoKey {
            configured_path: path.display().to_string(),
            canonical_path: Some(
                path.canonicalize()
                    .unwrap_or_else(|_| path.to_owned())
                    .as_os_str()
                    .as_bytes()
                    .to_vec(),
            ),
        };
        keys.accept(CatalogRepoKeys {
            rows: [&main, &alias, &changed_case, &renamed]
                .into_iter()
                .map(|path| row(path))
                .collect(),
            ..Default::default()
        });
        let pending = publishable(&file, &keys);
        assert!(!pending
            .repos
            .iter()
            .any(|repo| Path::new(&repo.dir) == missing));
        assert_eq!(Path::new(pending.workspaces[3].home_dir()), missing);
        keys.accept(CatalogRepoKeys {
            rows: vec![row(&missing)],
            ..Default::default()
        });
        assert_eq!(
            serde_json::to_value(&*publishable(&file, &keys)).unwrap(),
            serde_json::to_value(&legacy).unwrap(),
        );
    }

    #[test]
    fn repo_keys_start_unseeded_without_an_update_notice() {
        let keys = RepoKeys::new();
        let (unseeded, mut changes) = keys.subscribe();
        assert!(!unseeded.replace);
        assert_eq!(unseeded.error, None);
        let configured = ["/alias"];
        let cwd = Path::new("/canonical/checkout");
        assert_eq!(keys.contains_checkout(configured, cwd), None);
        keys.catalog_snapshot(1, true);
        assert!(changes.try_recv().is_err());
        keys.accept(CatalogRepoKeys {
            replace: true,
            revision: 1,
            rows: vec![CatalogRepoKey {
                configured_path: "/alias".into(),
                canonical_path: Some(b"/canonical".to_vec()),
            }],
            ..Default::default()
        });
        assert!(changes.try_recv().unwrap().replace);
        assert!(keys.subscribe().0.replace);
        assert_eq!(keys.contains_checkout(configured, cwd), Some(true));
        let outside = Path::new("/outside");
        assert_eq!(keys.contains_checkout(configured, outside), Some(false));
        assert_eq!(keys.contains_checkout(["/new-alias"], outside), None);
        keys.disconnected("connection stopped".into());
        assert_eq!(keys.contains_checkout(configured, cwd), None);
    }

    #[test]
    fn older_catalog_wire_snapshot_enables_the_repo_settings_notice() {
        // A catalog snapshot produced with the previous schema has no
        // field 5, even when the client opted in to repo keys.
        let snapshot =
            crate::remote::protocol::v6::CatalogDocument::decode(&b"\x0a\x07fixture\x10\x01"[..])
                .unwrap();
        let keys = RepoKeys::new();
        let pending = crate::workspace_settings::REPO_SETTINGS_PENDING;
        assert_eq!(keys.settings_error(pending.into()), pending);
        let (_, mut changes) = keys.subscribe();
        keys.catalog_snapshot(snapshot.revision, snapshot.repo_keys_follow);
        assert_eq!(
            changes.try_recv().unwrap().error.as_deref(),
            Some("Repo settings need an updated agent")
        );
        assert_eq!(keys.settings_error(pending.into()), REPO_SETTINGS_UPDATE);
        keys.accept(CatalogRepoKeys {
            replace: true,
            revision: 1,
            ..Default::default()
        });
        assert_eq!(changes.try_recv().unwrap().error, None);
        assert_eq!(keys.settings_error(pending.into()), pending);
    }
}

impl std::ops::Deref for StoreState {
    type Target = Snapshot;

    fn deref(&self) -> &Snapshot {
        &self.snapshot
    }
}

impl std::ops::DerefMut for StoreState {
    fn deref_mut(&mut self) -> &mut Snapshot {
        &mut self.snapshot
    }
}

impl StoreState {
    fn project_catalog(&mut self, host: WorkspacesFile, order: Option<&WorkspacesFile>) {
        let file = match &self.device_views {
            Some(views) => views.project(host, order),
            None => host,
        };
        self.snapshot.workspaces = acknowledged(file);
        self.publish_catalog(true);
    }

    fn publish_catalog(&self, recover: bool) {
        if let (Some(published), Some(keys), LoadState::Valid(file)) = (
            &self.published_workspaces,
            &self.repo_keys,
            &self.snapshot.workspaces.loaded,
        ) {
            if recover || published.read().unwrap().is_ok() {
                let file = publishable(file, keys);
                *published.write().unwrap() = Ok(file);
            }
        }
    }

    fn catalog_event(&mut self, event: Result<CatalogWatchEvent, String>) {
        let Some(catalog) = &mut self.catalog else {
            return;
        };
        let changed = match event.and_then(|event| catalog.accept_watch(event)) {
            Ok(changed) => changed,
            Err(error) => {
                catalog.stale = Some(error.clone());
                if let Some(published) = &self.published_workspaces {
                    *published.write().unwrap() = Err(error.clone());
                }
                if let Some(updates) = &self.catalog_updates {
                    let _ = updates.send_replace(Err(error.into()));
                }
                return;
            }
        };
        if changed
            || self
                .published_workspaces
                .as_ref()
                .is_some_and(|value| value.read().unwrap().is_err())
        {
            self.catalog_revision = catalog.revision;
            let host = catalog.projection.document.clone();
            self.project_catalog(host, None);
        }
        if let (Some(updates), LoadState::Valid(file)) =
            (&self.catalog_updates, &self.snapshot.workspaces.loaded)
        {
            if changed || updates.borrow().is_err() {
                let _ = updates.send_replace(Ok(Some((ack_order(), Arc::new(file.clone())))));
            }
        }
    }

    fn drain_catalog_events(&mut self) {
        while let Ok(event) = self.catalog_events.try_recv() {
            self.catalog_event(event);
        }
    }

    fn accept_catalog_receipt(&mut self, receipt: &CatalogMutationReceipt) -> Result<(), String> {
        self.drain_catalog_events();
        let catalog = self
            .catalog
            .as_mut()
            .expect("catalog receipt requires owner");
        catalog.accept_receipt(receipt)?;
        if catalog.revision != self.catalog_revision {
            self.catalog_revision = catalog.revision;
            let host = catalog.projection.document.clone();
            self.project_catalog(host, None);
        }
        Ok(())
    }

    fn refresh_catalog(&mut self) -> Result<(), String> {
        if let Some(catalog) = &mut self.catalog {
            if let Some(receipt) = catalog.settle()? {
                self.accept_catalog_receipt(&receipt)?;
            }
        }
        Ok(())
    }

    fn commit_workspaces<T>(
        &mut self,
        _root: &Path,
        _notices: Option<&UnboundedSender<String>>,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<Option<T>, String>,
        host_tabs: bool,
        claims: WorkClaims<T>,
    ) -> Result<Option<T>, String> {
        #[cfg(any(feature = "agent-host", test))]
        if self.catalog.is_none() {
            return commit_workspace_edit(
                &mut self.snapshot.workspaces,
                &_root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE),
                _notices,
                edit,
            );
        }
        self.refresh_catalog()?;
        let (mut candidate, edited) = edit_workspace_candidate(&self.snapshot.workspaces, edit)?;
        let Some(result) = edited else {
            return Ok(None);
        };
        for row in &mut candidate.workspaces {
            if !matches!(
                row.location,
                Some(crate::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
            ) {
                row.workspace_uid
                    .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
            }
        }
        let views = self
            .device_views
            .as_ref()
            .expect("catalog presentation views");
        if host_tabs {
            views.commit_host_edits(&mut candidate)?;
        }
        let device_edit = views.prepare(&candidate)?;
        if host_tabs {
            let previous = &self
                .catalog
                .as_ref()
                .expect("catalog owner")
                .projection
                .document;
            let mut host = host_only(&candidate, previous.active_workspace);
            if views.owns_selection() {
                keep_catalog_selection(previous, &mut host)?;
            }
            if let Some(mut operation) = owner_edit(previous, &mut host)? {
                if let Mutation::CommitOwnerEdit(edit) = &mut operation {
                    match claims {
                        WorkClaims::None => {}
                        WorkClaims::Park(uid) => edit.work_park_claim = Some(uid),
                        WorkClaims::NewChats(row) => {
                            edit.claims_new_chats = candidate.workspaces[row(&result)]
                                .workspace_uid
                                .clone()
                                .filter(|uid| {
                                    edit.workspaces.iter().any(|row| &row.workspace_uid == uid)
                                });
                        }
                        WorkClaims::OpenFolder(row) => {
                            edit.opened_folder =
                                candidate.workspaces[row(&result)].workspace_uid.clone();
                        }
                    }
                }
                self.catalog_mutation(operation)?;
            }
        }
        self.device_views
            .as_mut()
            .expect("catalog presentation views")
            .commit(device_edit)?;
        let host = self
            .catalog
            .as_ref()
            .expect("catalog owner")
            .projection
            .document
            .clone();
        self.project_catalog(host, Some(&candidate));
        Ok(Some(result))
    }

    /// Stage 4: an action of this device's own that selected in the catalog
    /// selects for this device too (decision I4–I6 (a)).
    fn adopt_catalog_action(&mut self, before: Option<WorkspacesFile>) -> Result<(), String> {
        let (Some(before), Some(catalog), Some(views)) =
            (before, &self.catalog, &mut self.device_views)
        else {
            return Ok(());
        };
        if !views.owns_selection() {
            return Ok(());
        }
        let host = catalog.projection.document.clone();
        views.adopt_catalog_action(&before, &host);
        self.project_catalog(host, None);
        Ok(())
    }

    fn catalog_mutation(&mut self, mutation: Mutation) -> Result<CatalogMutationReceipt, String> {
        self.refresh_catalog()?;
        let catalog = self
            .catalog
            .as_mut()
            .ok_or("Workspace catalog owner is unavailable")?;
        let receipt = catalog.mutate(mutation)?;
        self.accept_catalog_receipt(&receipt)?;
        Ok(receipt)
    }
}

/// Stage 4 (decision I4–I6 (a)): the device's selection, active tabs and
/// folds are not catalog edits. Keep the catalog's own values in a host
/// edit, so an edit that changes only them sends nothing to the catalog
/// (`settled_selection_skips_catalog`). An edit that also changes the
/// workspaces (create, open, move, close) still selects in the catalog, as
/// before.
fn keep_catalog_selection(
    previous: &WorkspacesFile,
    host: &mut WorkspacesFile,
) -> Result<(), String> {
    let selected = host.active_workspace;
    host.active_workspace = previous.active_workspace;
    host.collapsed_repo_groups
        .clone_from(&previous.collapsed_repo_groups);
    for row in &mut host.workspaces {
        let Some(before) = previous.workspaces.iter().find(|before| {
            before.workspace_uid.is_some() && before.workspace_uid == row.workspace_uid
        }) else {
            continue;
        };
        row.active_tab = before.active_tab;
        row.collapsed_issue_groups
            .clone_from(&before.collapsed_issue_groups);
    }
    if owner_edit(previous, &mut host.clone())?.is_some() {
        host.active_workspace = selected;
    }
    Ok(())
}

fn acknowledged(file: WorkspacesFile) -> FileState<WorkspacesFile> {
    FileState {
        baseline: Some(file.clone()),
        loaded: LoadState::Valid(file),
        dirty: false,
        error: None,
        #[cfg(any(feature = "agent-host", test))]
        unknown: Default::default(),
    }
}

fn publishable(file: &WorkspacesFile, keys: &RepoKeys) -> Arc<WorkspacesFile> {
    let mut decoded = file.clone();
    decoded.normalize_repos_with(|dir, location| {
        crate::workspace_config::RepoKey::from_catalog(dir, location, |path| {
            keys.canonical_path(path)
        })
    });
    Arc::new(decoded)
}

fn ack_order() -> u64 {
    static NEXT_ACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT_ACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A queued command's acknowledgement. Dropping it does not cancel the command.
pub struct Receipt<T>(mpsc::Receiver<Result<(u64, T), String>>);
impl<T> Receipt<T> {
    pub fn wait(self) -> Result<T, String> {
        self.wait_ordered().map(|(_, value)| value)
    }

    /// The serialized owner's completion order, for clients that publish
    /// acknowledged snapshots from several independent async waiters.
    pub fn wait_ordered(self) -> Result<(u64, T), String> {
        self.0
            .recv()
            .map_err(|_| "desktop persistence owner stopped before acknowledgement".to_string())?
    }
}

type Operation = Box<dyn FnOnce(&mut StoreState, &Path, Option<&UnboundedSender<String>>) + Send>;
enum Command {
    Run(Operation),
    WatchWorkspaceRecovery(UnboundedSender<String>),
    CatalogEvent,
    RepoKeys,
    Stop,
}
struct Inner {
    root: PathBuf,
    catalog: bool,
    catalog_updates: Option<tokio::sync::watch::Receiver<CatalogUpdate>>,
    repo_keys: Option<Arc<RepoKeys>>,
    published_workspaces: Option<PublishedWorkspaces>,
    _stop_catalog_watch: Option<tokio::sync::watch::Sender<bool>>,
    sender: mpsc::Sender<Command>,
    worker: Mutex<Option<JoinHandle<()>>>,
}
impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.sender.send(Command::Stop);
        if let Some(worker) = self.worker.get_mut().unwrap().take() {
            // All commands ahead of Stop finish before releasing the root lease.
            if worker.thread().id() != std::thread::current().id() && worker.join().is_err() {
                eprintln!(
                    "desktop persistence owner panicked: {}",
                    self.root.display()
                );
            }
        }
    }
}

/// The full documents are private to one thread, never rebuilt from a UI catalog.
#[derive(Clone)]
pub struct DesktopStore(Arc<Inner>);
impl DesktopStore {
    #[cfg(any(feature = "agent-host", test))]
    pub fn open_desktop() -> Result<Self, String> {
        Self::open(crate::config_paths::desktop_config_dir().map_err(|e| e.to_string())?)
    }

    #[cfg(any(feature = "agent-host", test))]
    pub fn open(root: &Path) -> Result<Self, String> {
        Self::with_lock(Arc::new(
            StateLock::acquire(root).map_err(|e| e.to_string())?,
        ))
    }

    /// Share the app lifetime's existing root lock. A second store using the
    /// same lease is refused too; consumers must clone the existing store.
    #[cfg(any(feature = "agent-host", test))]
    pub fn with_lock(lock: Arc<StateLock>) -> Result<Self, String> {
        let root = lock.root().to_path_buf();
        let snapshot = Snapshot {
            workspaces: load(&root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE)),
            settings: load(&root.join("settings.json")),
        };
        Self::start(root.clone(), Some(lock), root, snapshot, None, false)
    }

    /// With `stage4` (handoffs D and P active) the desktop `settings.json`
    /// and `agent-guidelines.json` are historical: they are not read, and
    /// settings and guidelines edits are refused with
    /// `SETTINGS_HELD_BY_AGENT` (the app sends them to the agent). The
    /// device's workspace selection, active tabs, collapsed groups and
    /// remote views live in its `global` shard (decision I4–I6 (a)), not in
    /// the catalog or `remote-workspace-views.json`.
    pub fn with_workspace_catalog(
        presentation: &Path,
        source: &Path,
        backend: RemoteAgentBackend,
        initial: CatalogDocument,
        stage4: Option<Arc<dyn crate::stage4_settings::DeviceShard>>,
    ) -> Result<Self, String> {
        let root = crate::state_lock::resolve_root(source).map_err(|error| error.to_string())?;
        let host =
            crate::remote::catalog::decode_document(&initial).map_err(|error| error.to_string())?;
        let presentation =
            crate::state_lock::resolve_root(presentation).map_err(|error| error.to_string())?;
        let settings_held_by_agent = stage4.is_some();
        #[cfg(any(feature = "agent-host", test))]
        let lock = (!settings_held_by_agent)
            .then(|| StateLock::acquire(&presentation).map(Arc::new))
            .transpose()
            .map_err(|error| error.to_string())?;
        #[cfg(not(any(feature = "agent-host", test)))]
        let lock = None;
        let views = match stage4 {
            Some(shard) => DeviceViews::open_shard(shard, &host)?,
            #[cfg(any(feature = "agent-host", test))]
            None => DeviceViews::open(&presentation)?,
            #[cfg(not(any(feature = "agent-host", test)))]
            None => return Err("Workspace catalog requires a device presentation shard".into()),
        };
        let workspaces = acknowledged(views.project(host, None));
        let settings = FileState {
            loaded: LoadState::Missing,
            dirty: false,
            error: None,
            #[cfg(any(feature = "agent-host", test))]
            unknown: serde_json::Map::new(),
            baseline: None,
        };
        #[cfg(any(feature = "agent-host", test))]
        let settings = if settings_held_by_agent {
            settings
        } else {
            load(&root.join("settings.json"))
        };
        let catalog = CatalogOwner::new(backend.clone(), initial)?;
        Self::start(
            presentation,
            lock,
            root,
            Snapshot {
                workspaces,
                settings,
            },
            Some((catalog, views, backend)),
            settings_held_by_agent,
        )
    }

    fn start(
        owner_root: PathBuf,
        lock: Option<Arc<StateLock>>,
        root: PathBuf,
        snapshot: Snapshot,
        catalog_state: Option<(CatalogOwner, DeviceViews, RemoteAgentBackend)>,
        settings_held_by_agent: bool,
    ) -> Result<Self, String> {
        let claim = Claim::new(owner_root)?;
        let catalog = catalog_state.is_some();
        let repo_keys = catalog.then(|| Arc::new(RepoKeys::new()));
        let published_workspaces = match (&snapshot.workspaces.loaded, &repo_keys) {
            (LoadState::Valid(file), Some(keys)) => Some(Arc::new(std::sync::RwLock::new(Ok(
                publishable(file, keys),
            )))),
            _ => None,
        };
        let published_on_worker = published_workspaces.clone();
        let (sender, receiver) = mpsc::channel();
        let (catalog_sender, catalog_events) = mpsc::channel();
        let (mut owner, mut views, mut catalog_updates, mut update_receiver, mut stop_watch) =
            (None, None, None, None, None);
        if let Some((initial, device_views, backend)) = catalog_state {
            let (updates, updates_rx) = tokio::sync::watch::channel(Ok(None));
            let (stop, stopped) = tokio::sync::watch::channel(false);
            let events = sender.clone();
            let keys = repo_keys.as_ref().unwrap().clone();
            catalog_owner::watch(backend, stopped, move |event| {
                let event = match event {
                    Ok(event) => {
                        match event.event {
                            Some(CatalogEvent::RepoKeys(update)) => {
                                let changed = update.error.is_none()
                                    && (update.replace || !update.rows.is_empty());
                                keys.accept(update);
                                return !changed || events.send(Command::RepoKeys).is_ok();
                            }
                            Some(CatalogEvent::Snapshot(ref snapshot)) => {
                                keys.catalog_snapshot(snapshot.revision, snapshot.repo_keys_follow);
                            }
                            _ => {}
                        }
                        Ok(event)
                    }
                    Err(error) => {
                        keys.disconnected(error.clone());
                        Err(error)
                    }
                };
                catalog_sender.send(event).is_ok() && events.send(Command::CatalogEvent).is_ok()
            })?;
            owner = Some(initial);
            views = Some(device_views);
            catalog_updates = Some(updates);
            update_receiver = Some(updates_rx);
            stop_watch = Some(stop);
        }
        let catalog_revision = owner.as_ref().map_or(0, |owner| owner.revision);
        let keys_on_worker = repo_keys.clone();
        let worker_root = root.clone();
        let worker = std::thread::Builder::new()
            .name("desktop-store".into())
            .spawn(move || {
                let (_lock, _claim) = (lock, claim);
                let mut state = StoreState {
                    snapshot,
                    settings_held_by_agent,
                    catalog: owner,
                    catalog_revision,
                    catalog_events,
                    device_views: views,
                    catalog_updates,
                    published_workspaces: published_on_worker,
                    repo_keys: keys_on_worker,
                };
                let mut workspace_recovery = None;
                while let Ok(command) = receiver.recv() {
                    match command {
                        Command::Run(operation) => {
                            operation(&mut state, &worker_root, workspace_recovery.as_ref())
                        }
                        Command::WatchWorkspaceRecovery(sender) => {
                            workspace_recovery = Some(sender)
                        }
                        Command::CatalogEvent => state.drain_catalog_events(),
                        Command::RepoKeys => state.publish_catalog(false),
                        Command::Stop => break,
                    }
                }
            })
            .map_err(|e| format!("start desktop persistence owner: {e}"))?;
        Ok(Self(Arc::new(Inner {
            root,
            catalog,
            catalog_updates: update_receiver,
            repo_keys,
            published_workspaces,
            _stop_catalog_watch: stop_watch,
            sender,
            worker: Mutex::new(Some(worker)),
        })))
    }

    pub fn root(&self) -> &Path {
        &self.0.root
    }

    pub fn uses_agent_catalog(&self) -> bool {
        self.0.catalog
    }

    /// A coalesced stream of external catalog changes. Disconnection leaves
    /// the last acknowledged projection visible with an explicit error.
    pub fn watch_catalog(&self) -> Option<tokio::sync::watch::Receiver<CatalogUpdate>> {
        self.0.catalog_updates.clone()
    }

    pub fn repo_keys(&self) -> Option<Arc<RepoKeys>> {
        self.0.repo_keys.clone()
    }

    /// The current projection read without waiting for the workspace writer.
    pub fn latest_catalog(&self) -> Result<Arc<WorkspacesFile>, String> {
        self.0
            .published_workspaces
            .as_ref()
            .ok_or("The owning agent's workspace catalog is unavailable")?
            .read()
            .unwrap()
            .clone()
    }

    pub fn catalog_action(
        &self,
        mutation: Mutation,
    ) -> Receipt<(CatalogMutationReceipt, WorkspacesFile)> {
        self.submit(move |state, _, _, _| {
            let before = state
                .catalog
                .as_ref()
                .map(|catalog| catalog.projection.document.clone());
            let receipt = state.catalog_mutation(mutation)?;
            state.adopt_catalog_action(before)?;
            let LoadState::Valid(file) = &state.workspaces.loaded else {
                return Err("Workspace catalog is unavailable".into());
            };
            Ok((receipt, file.clone()))
        })
    }

    fn submit<T: Send + 'static>(
        &self,
        operation: impl FnOnce(
                &mut StoreState,
                &Path,
                Option<&UnboundedSender<String>>,
                u64,
            ) -> Result<T, String>
            + Send
            + 'static,
    ) -> Receipt<T> {
        let (sender, receiver) = mpsc::channel();
        // On send failure, dropping the boxed operation disconnects its reply.
        let _ = self
            .0
            .sender
            .send(Command::Run(Box::new(move |state, root, notices| {
                let order = ack_order();
                let result = operation(state, root, notices, order).map(|value| (order, value));
                let _ = sender.send(result);
            })));
        Receipt(receiver)
    }

    /// Shared routing owner writes through the same serialized V6 store.
    #[cfg(any(feature = "agent-host", test))]
    pub fn save_plan_limits(&self, file: crate::plan_limits::PlanLimitsFile) -> Receipt<()> {
        self.submit(move |_, root, _, _| {
            let path = crate::plan_limits::PlanLimitsFile::path_in(root);
            write_plan_limits(&path, &file)
        })
    }

    pub fn snapshot(&self) -> Receipt<Snapshot> {
        self.submit(|state, root, _, _| {
            let mut snapshot = state.snapshot.clone();
            // Agent-held settings: the agent's view as published in this
            // process (`host_view`), never the historical file.
            if state.settings_held_by_agent {
                snapshot.settings.loaded = match crate::host_view::current(root) {
                    Some(view) => LoadState::Valid((*view.settings).clone()),
                    None => LoadState::Missing,
                };
            }
            Ok(snapshot)
        })
    }

    /// Install the recovery notice listener before submitting workspace edits.
    pub fn watch_workspace_recovery(&self) -> UnboundedReceiver<String> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let _ = self.0.sender.send(Command::WatchWorkspaceRecovery(sender));
        receiver
    }

    /// Seed startup UIDs on the writer. A failed save leaves the unseeded
    /// catalog available to the caller and dirty for the next save.
    #[cfg(any(feature = "agent-host", test))]
    pub fn seed_workspaces(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) + Send + 'static,
    ) -> Receipt<(WorkspacesFile, Option<String>)> {
        self.submit(move |state, root, notices, _| {
            if state.catalog.is_some() {
                return Err("Initial workspaces must be opened by the owning agent".into());
            }
            let path = root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE);
            mutate(&mut state.workspaces, edit)?;
            let result = save_workspace_document(&mut state.workspaces, &path, notices);
            let LoadState::Valid(file) = &state.workspaces.loaded else {
                unreachable!("the startup edit loaded the workspace catalog")
            };
            let warning = match result {
                Ok(()) => crate::workspace_document::startup_workspace_uid_warning(&path, file),
                Err(error) => Some(format!(
                    "Could not seed workspace UIDs in {}: {error}",
                    path.display()
                )),
            };
            Ok((file.clone(), warning))
        })
    }

    /// Read the last committed catalog in the same order as workspace edits.
    pub fn committed_workspaces(&self) -> Receipt<WorkspacesFile> {
        self.submit(|state, root, _, _| {
            state.refresh_catalog()?;
            state.workspaces.baseline.clone().ok_or_else(|| {
                state
                    .workspaces
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("No saved workspace catalog at {}", root.display()))
            })
        })
    }

    /// Local Work controls share the desktop writer queue. The PR owner holds
    /// its poll lock until this receipt completes, then reloads its projection.
    #[cfg(any(feature = "agent-host", test))]
    pub fn pr_control(
        &self,
        control: crate::work::pr_actions::LocalControl,
        at: String,
    ) -> Receipt<()> {
        self.submit(move |_, root, _, _| control.save(root, &at))
    }

    /// Missing or damaged workspace files gain defaults through an explicit
    /// mutation. A file that could not be read remains refused.
    #[cfg(any(feature = "agent-host", test))]
    pub fn edit_workspaces(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) + Send + 'static,
    ) -> Receipt<()> {
        self.submit(move |state, root, notices, _| {
            if state.catalog.is_some() {
                return state
                    .commit_workspaces(
                        root,
                        notices,
                        |file| {
                            edit(file);
                            Ok(Some(()))
                        },
                        true,
                        WorkClaims::None,
                    )
                    .map(|_| ());
            }
            mutate(&mut state.workspaces, edit)?;
            save_workspace_document(
                &mut state.workspaces,
                &root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE),
                notices,
            )
        })
    }

    /// Repo actions publish only after the atomic replacement is acknowledged.
    pub fn try_edit_workspaces(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<(), String> + Send + 'static,
    ) -> Receipt<WorkspacesFile> {
        self.transact_workspaces_with(edit, |file, ()| file.clone())
    }

    /// Discard a rejected edit or failed commit. In particular, an edit that
    /// returns Busy can be safely resubmitted without applying it twice.
    pub fn transact_workspaces<T: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<T, String> + Send + 'static,
    ) -> Receipt<T> {
        self.transact_workspaces_with(edit, |_, result| result)
    }

    /// Project the acknowledged document on the owner thread, before another
    /// queued edit can run. Merge only appends unseen rows, so indices from
    /// the edit still refer to the same rows in the committed document.
    pub fn transact_workspaces_with<T: 'static, U: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<T, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T) -> U + Send + 'static,
    ) -> Receipt<U> {
        self.transact_workspaces_with_order(edit, move |file, result, _| publish(file, result))
    }

    /// Reconcile a connection's acknowledged host rows and tabs into the
    /// local presentation. Changes discovered by a watch never write back.
    pub fn project_device_views_with<T: 'static, U: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<T, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T) -> U + Send + 'static,
    ) -> Receipt<U> {
        self.transact_workspaces_inner(
            edit,
            move |file, result, _| publish(file, result),
            false,
            WorkClaims::None,
        )
    }

    /// An event can lose its local target while a device edit is queued.
    /// A missing target leaves both the host and device documents untouched.
    pub fn project_device_views_if<T, U: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<Option<T>, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T) -> U + Send + 'static,
    ) -> Receipt<Option<U>> {
        self.edit_workspaces_if(edit, publish, false)
    }

    /// Make the committed row and its queue order available before any later
    /// transaction can publish an acknowledgement.
    pub fn transact_workspaces_with_order<T: 'static, U: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<T, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T, u64) -> U + Send + 'static,
    ) -> Receipt<U> {
        self.transact_workspaces_inner(edit, publish, true, WorkClaims::None)
    }

    /// Carry the claim for the workspace created from a conversation on its
    /// owner edit. The row index is relative to the edited document.
    pub fn transact_chat_workspace<U: Send + 'static>(
        &self,
        claims_new_chats: bool,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<usize, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, usize) -> U + Send + 'static,
    ) -> Receipt<U> {
        self.transact_workspaces_inner(
            edit,
            move |file, index, _| publish(file, index),
            true,
            if claims_new_chats {
                WorkClaims::NewChats(|index| *index)
            } else {
                WorkClaims::None
            },
        )
    }

    /// Carry the desktop's transient Work claim with the durable park edit.
    pub fn transact_workspaces_parking<T: 'static, U: Send + 'static>(
        &self,
        work_park_claim: Option<String>,
        opened_folder: Option<fn(&T) -> usize>,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<T, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T) -> U + Send + 'static,
    ) -> Receipt<U> {
        self.transact_workspaces_inner(
            edit,
            move |file, result, _| publish(file, result),
            true,
            work_park_claim.map_or_else(
                || opened_folder.map_or(WorkClaims::None, WorkClaims::OpenFolder),
                WorkClaims::Park,
            ),
        )
    }

    fn transact_workspaces_inner<T: 'static, U: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<T, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T, u64) -> U + Send + 'static,
        host_tabs: bool,
        claims: WorkClaims<T>,
    ) -> Receipt<U> {
        self.submit(move |state, root, notices, order| {
            let result = state
                .commit_workspaces(
                    root,
                    notices,
                    |file| edit(file).map(Some),
                    host_tabs,
                    claims,
                )?
                .expect("unconditional workspace edit");
            let LoadState::Valid(file) = &state.workspaces.loaded else {
                unreachable!()
            };
            Ok(publish(file, result, order))
        })
    }

    /// A missing edit target can be a successful no-op even if the document
    /// is missing or has unsaved changes from an earlier action.
    pub fn transact_workspaces_if<T, U: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<Option<T>, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T) -> U + Send + 'static,
    ) -> Receipt<Option<U>> {
        self.edit_workspaces_if(edit, publish, true)
    }

    fn edit_workspaces_if<T, U: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<Option<T>, String> + Send + 'static,
        publish: impl FnOnce(&WorkspacesFile, T) -> U + Send + 'static,
        host_tabs: bool,
    ) -> Receipt<Option<U>> {
        self.submit(move |state, root, notices, _| {
            let result =
                state.commit_workspaces(root, notices, edit, host_tabs, WorkClaims::None)?;
            Ok(result.map(|result| {
                let LoadState::Valid(file) = &state.workspaces.loaded else {
                    unreachable!()
                };
                publish(file, result)
            }))
        })
    }

    /// Runtime inventory already exists in the UI. Keep a validated edit dirty
    /// on IO failure, like Iced, so drain or the next save retries all of it.
    pub fn edit_runtime_workspaces(
        &self,
        edit: impl FnOnce(&mut WorkspacesFile) -> Result<(), String> + Send + 'static,
    ) -> Receipt<WorkspacesFile> {
        self.submit(move |state, root, notices, _| {
            #[cfg(any(feature = "agent-host", test))]
            if state.catalog.is_none() {
                let (candidate, ()) = edit_workspace_candidate(&state.workspaces, edit)?;
                state.workspaces.loaded = LoadState::Valid(candidate);
                state.workspaces.dirty = true;
                save_workspace_document(
                    &mut state.workspaces,
                    &root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE),
                    notices,
                )?;
                let LoadState::Valid(committed) = &state.workspaces.loaded else {
                    unreachable!()
                };
                return Ok(committed.clone());
            }
            state.commit_workspaces(
                root,
                notices,
                |file| edit(file).map(Some),
                true,
                WorkClaims::None,
            )?;
            let LoadState::Valid(committed) = &state.workspaces.loaded else {
                return Err("Workspace catalog is unavailable".into());
            };
            Ok(committed.clone())
        })
    }

    /// Sheet writes share the serialized V6 owner, including guidelines' sidecar.
    pub fn edit_workspace_settings(
        &self,
        target: crate::workspace_config::WorkspaceTarget,
        edit: crate::workspace_settings::Edit,
    ) -> Receipt<WorkspacesFile> {
        use crate::workspace_settings::Edit;
        if matches!(
            edit,
            Edit::GuidelinesEnabled(_) | Edit::GuidelinesRepo { .. }
        ) {
            #[cfg(not(any(feature = "agent-host", test)))]
            return self.submit(|_, _, _, _| Err(SETTINGS_HELD_BY_AGENT.into()));
            #[cfg(any(feature = "agent-host", test))]
            return self.submit(move |state, root, _, _| {
                if state.settings_held_by_agent {
                    return Err(SETTINGS_HELD_BY_AGENT.into());
                }
                edit_local_guidelines(&state.workspaces, root, target, edit)
            });
        }
        let root = self.root().to_path_buf();
        let keys = self.repo_keys();
        self.try_edit_workspaces(move |file| {
            use crate::workspace_config::RepoKey;
            let key_for =
                |dir: &str, location: Option<&crate::remote::config::WorkspaceLocationConfig>| {
                    let keys = keys.as_ref()?;
                    RepoKey::from_catalog(dir, location, |path| keys.canonical_path(path))
                };
            let edit_env = |file: &mut WorkspacesFile, edit| {
                file.edit_workspace_env_with(&target, edit, key_for)
                    .map_err(|error| match &keys {
                        Some(keys) => keys.settings_error(error),
                        None => error,
                    })
            };
            let index = target.index(file)?;
            match edit {
                Edit::Env(edit) => edit_env(file, edit)?,
                Edit::Profile(name) => {
                    // Like Iced, a profile that vanished between render and click is a no-op.
                    if let Some(profile) = crate::workspace_settings::load_profiles(&root)
                        .and_then(|mut profiles| profiles.remove(&name))
                    {
                        edit_env(file, crate::workspace_settings::EnvEdit::Profile(profile))?;
                    }
                }
                Edit::GuidelinesWorkspace(on) => file.workspaces[index].guidelines_off = !on,
                Edit::Chrome(on) => file.workspaces[index].claude_in_chrome = on,
                Edit::Decisions(dir) => file.workspaces[index].decisions_repo = dir,
                Edit::Color(color) => file.workspaces[index].color = color,
                _ => unreachable!(),
            }
            Ok(())
        })
    }

    #[cfg(any(feature = "agent-host", test))]
    pub fn edit_settings(
        &self,
        edit: impl FnOnce(&mut DesktopSettings) + Send + 'static,
    ) -> Receipt<()> {
        self.submit(move |state, root, _, _| {
            if state.settings_held_by_agent {
                return Err(SETTINGS_HELD_BY_AGENT.into());
            }
            mutate(&mut state.settings, edit)?;
            // Iced omits the current root's default, even when explicitly set.
            if let LoadState::Valid(settings) = &mut state.settings.loaded {
                if settings.task_worktree_root.0.as_ref() == Some(&root.join("worktrees")) {
                    settings.task_worktree_root.0 = None;
                }
            }
            save_settings(&mut state.settings, &root.join("settings.json"))
        })
    }

    #[cfg(any(feature = "agent-host", test))]
    pub fn save_workspaces(&self) -> Receipt<()> {
        self.submit(|state, root, notices, _| {
            if state.catalog.is_some() {
                return state.refresh_catalog();
            }
            save_workspace_document(
                &mut state.workspaces,
                &root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE),
                notices,
            )
        })
    }

    #[cfg(any(feature = "agent-host", test))]
    pub fn save_settings(&self) -> Receipt<()> {
        self.submit(|state, root, _, _| {
            if state.settings_held_by_agent {
                return Err(SETTINGS_HELD_BY_AGENT.into());
            }
            save_settings(&mut state.settings, &root.join("settings.json"))
        })
    }

    pub fn drain(&self) -> Receipt<()> {
        #[cfg(not(any(feature = "agent-host", test)))]
        {
            self.submit(|state, _, _, _| state.refresh_catalog())
        }
        #[cfg(any(feature = "agent-host", test))]
        self.submit(|state, root, notices, _| {
            // Try both files even if one writer is blocked.
            let workspaces = if state.catalog.is_some() {
                state.refresh_catalog()
            } else {
                save_workspace_document_with(
                    &mut state.workspaces,
                    &root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE),
                    true,
                    notices,
                )
                .map_err(|error| error.to_string())
            };
            let settings = if state.settings_held_by_agent {
                Ok(())
            } else {
                save_settings(&mut state.settings, &root.join("settings.json"))
            };
            let errors: Vec<_> = [workspaces, settings]
                .into_iter()
                .filter_map(Result::err)
                .collect();
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        })
    }
}

#[cfg(any(feature = "agent-host", test))]
fn edit_local_guidelines(
    workspaces: &FileState<WorkspacesFile>,
    root: &Path,
    target: crate::workspace_config::WorkspaceTarget,
    edit: crate::workspace_settings::Edit,
) -> Result<WorkspacesFile, String> {
    use crate::workspace_settings::Edit;
    let file = match &workspaces.loaded {
        LoadState::Valid(file) => file,
        LoadState::Refused(error) => return Err(error.clone()),
        LoadState::Missing => return Err("Workspace is no longer open".into()),
    };
    target.index(file)?;
    let path = root.join(crate::guidelines::SETTINGS_FILE);
    let previous = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(&path) {
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => None,
                _ => return Err(format!("cannot read {}: {error}", path.display())),
            }
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mut wire: serde_json::Value = match &previous {
        Some(bytes) => serde_json::from_slice(bytes)
            .map_err(|error| format!("cannot parse {}: {error}", path.display()))?,
        None => serde_json::json!({}),
    };
    if !wire.is_object() {
        return Err(format!(
            "cannot parse {}: expected an object",
            path.display()
        ));
    }
    let mut settings: crate::guidelines::GuidelinesSettings = serde_json::from_value(wire.clone())
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))?;
    match edit {
        Edit::GuidelinesEnabled(on) => settings.enabled = on,
        Edit::GuidelinesRepo { repo, enabled } => settings.set_repo_off(&repo, !enabled),
        _ => unreachable!(),
    }
    // Iced's two fields, keeping fields belonging to newer desktops.
    wire["enabled"] = settings.enabled.into();
    wire["off_repos"] = serde_json::to_value(settings.off_repos).map_err(|e| e.to_string())?;
    if previous.as_ref().is_none_or(|bytes| {
        serde_json::from_slice::<serde_json::Value>(bytes)
            .ok()
            .as_ref()
            != Some(&wire)
    }) {
        let bytes = serde_json::to_vec_pretty(&wire).map_err(|e| e.to_string())?;
        crate::atomic_file::write_atomically(&path, &bytes)?;
    }
    Ok(file.clone())
}

fn edit_workspace_candidate<T>(
    state: &FileState<WorkspacesFile>,
    edit: impl FnOnce(&mut WorkspacesFile) -> Result<T, String>,
) -> Result<(WorkspacesFile, T), String> {
    let mut candidate = match &state.loaded {
        LoadState::Refused(error) => return Err(error.clone()),
        LoadState::Valid(file) => file.clone(),
        LoadState::Missing => WorkspacesFile::default(),
    };
    let result = edit(&mut candidate).map_err(|error| match (&state.loaded, &state.error) {
        // An edit that needs a saved row can fail against the empty recovery
        // candidate. Include why those rows could not be loaded.
        (LoadState::Missing, Some(load_error)) => format!("{load_error}. {error}"),
        _ => error,
    })?;
    Ok((candidate, result))
}

#[cfg(any(feature = "agent-host", test))]
fn commit_workspace_edit<T>(
    state: &mut FileState<WorkspacesFile>,
    path: &Path,
    notices: Option<&UnboundedSender<String>>,
    edit: impl FnOnce(&mut WorkspacesFile) -> Result<Option<T>, String>,
) -> Result<Option<T>, String> {
    let (candidate, result) = edit_workspace_candidate(state, edit)?;
    let Some(result) = result else {
        return Ok(None);
    };
    let unchanged = match &state.loaded {
        LoadState::Valid(previous) => serde_json::to_value(previous)
            .and_then(|previous| serde_json::to_value(&candidate).map(|next| previous == next))
            .map_err(|error| format!("compare workspace edit: {error}"))?,
        _ => false,
    };
    // No-op controls must preserve the original serialized bytes too.
    if unchanged && !state.dirty {
        return Ok(Some(result));
    }
    let mut pending = FileState {
        loaded: LoadState::Valid(candidate),
        dirty: true,
        error: None,
        #[cfg(any(feature = "agent-host", test))]
        unknown: Default::default(),
        baseline: state.baseline.clone(),
    };
    save_workspace_document(&mut pending, path, notices)?;
    *state = pending;
    Ok(Some(result))
}

/// Retain newer fields while using Iced's exact known-field serialization.
#[cfg(any(feature = "agent-host", test))]
fn write_plan_limits(path: &Path, file: &crate::plan_limits::PlanLimitsFile) -> Result<(), String> {
    let mut original: serde_json::Value = match std::fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    // Validate before mutating; never turn a malformed file into defaults.
    let previous: crate::plan_limits::PlanLimitsFile = serde_json::from_value(original.clone())
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    let known = serde_json::to_value(previous).map_err(|e| e.to_string())?;
    let next = serde_json::to_value(file).map_err(|e| e.to_string())?;
    let object = original
        .as_object_mut()
        .ok_or("plan-limits must be an object")?;
    for key in [
        "claude",
        "codex",
        "pin",
        "policy",
        "history",
        "usage_badge",
        "pending_notices",
    ] {
        let old = object.remove(key);
        if let Some(value) = next.get(key) {
            let mut value = value.clone();
            if let (Some(old), Some(known)) = (old.as_ref(), known.get(key)) {
                keep_unknown_fields(old, known, &mut value);
            }
            object.insert(key.into(), value);
        }
    }
    let bytes = serde_json::to_vec_pretty(&original).map_err(|e| e.to_string())?;
    crate::atomic_file::write_atomically(path, &bytes)
}

#[cfg(any(feature = "agent-host", test))]
fn keep_unknown_fields(
    raw: &serde_json::Value,
    known: &serde_json::Value,
    next: &mut serde_json::Value,
) {
    use serde_json::Value;
    match (raw, known, next) {
        (Value::Object(raw), Value::Object(known), Value::Object(next)) => {
            for (key, value) in raw {
                if let Some(previous) = known.get(key) {
                    if let Some(next) = next.get_mut(key) {
                        keep_unknown_fields(value, previous, next);
                    }
                } else {
                    next.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        (Value::Array(raw), Value::Array(known), Value::Array(next)) => {
            for next in next {
                let previous = known.iter().position(|previous| {
                    previous == next
                        || (["provider", "label", "observed_at"]
                            .iter()
                            .any(|key| previous.get(key).is_some())
                            && ["provider", "label", "resets_at", "observed_at"]
                                .iter()
                                .all(|key| previous.get(key) == next.get(key)))
                });
                if let Some(index) = previous {
                    if let Some(raw) = raw.get(index) {
                        keep_unknown_fields(raw, &known[index], next);
                    }
                }
            }
        }
        _ => {}
    }
}

// The agent admits one GPUI per root. Within a process, consumers also share
// a single store for the resolved presentation path.
fn claims() -> &'static Mutex<HashSet<PathBuf>> {
    static CLAIMS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    CLAIMS.get_or_init(Mutex::default)
}
struct Claim(PathBuf);
impl Claim {
    fn new(root: PathBuf) -> Result<Self, String> {
        if !claims().lock().unwrap().insert(root.clone()) {
            return Err("desktop persistence owner already exists for this state root".into());
        }
        Ok(Self(root))
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        claims().lock().unwrap().remove(&self.0);
    }
}

pub fn read_settings(root: &Path) -> LoadState<DesktopSettings> {
    // Once the agent holds this root's settings, its file is historical.
    if let Some(view) = crate::host_view::current(root) {
        return LoadState::Valid((*view.settings).clone());
    }
    load(&root.join("settings.json")).loaded
}

fn load<T: DeserializeOwned + Serialize + Clone>(path: &Path) -> FileState<T> {
    #[cfg(any(feature = "agent-host", test))]
    let mut unknown = serde_json::Map::new();
    let mut damage = None;
    let loaded = match std::fs::read(path) {
        Ok(bytes) => {
            #[cfg(any(feature = "agent-host", test))]
            let decoded = decode_document::<T>(
                &bytes,
                path.file_name().is_some_and(|name| name == "settings.json"),
            )
            .map(|(document, fields)| {
                unknown = fields;
                document
            });
            #[cfg(not(any(feature = "agent-host", test)))]
            let decoded = serde_json::from_slice::<T>(&bytes);
            match decoded {
                Ok(document) => LoadState::Valid(document),
                Err(error)
                    if path.file_name().is_some_and(|name| {
                        name == crate::workspace_document::LEGACY_WORKSPACES_FILE
                    }) =>
                {
                    // Defer repair until an explicit edit has a replacement and holds
                    // the document lock. Live activation can back up the original first.
                    damage = Some(format!("parse {}: {error}", path.display()));
                    LoadState::Missing
                }
                Err(error) => LoadState::Refused(format!("parse {}: {error}", path.display())),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {
                    LoadState::Missing
                }
                _ => LoadState::Refused(format!("read {}: {error}", path.display())),
            }
        }
        Err(error) => LoadState::Refused(format!("read {}: {error}", path.display())),
    };
    let error = match &loaded {
        LoadState::Refused(error) => Some(error.clone()),
        _ => damage,
    };
    let baseline = match &loaded {
        LoadState::Valid(file) => Some(file.clone()),
        _ => None,
    };
    FileState {
        baseline,
        loaded,
        dirty: false,
        error,
        #[cfg(any(feature = "agent-host", test))]
        unknown,
    }
}

// Preserve unknown settings without changing Iced's typed serialization for
// documents that contain only the known schema.
#[cfg(any(feature = "agent-host", test))]
fn decode_document<T: DeserializeOwned + Serialize>(
    bytes: &[u8],
    preserve_unknown: bool,
) -> Result<(T, serde_json::Map<String, serde_json::Value>), serde_json::Error> {
    let document: T = serde_json::from_slice(bytes)?;
    let unknown = if preserve_unknown {
        unknown_fields(
            &serde_json::from_slice(bytes)?,
            &serde_json::to_value(&document)?,
        )
    } else {
        serde_json::Map::new()
    };
    Ok((document, unknown))
}
#[cfg(any(feature = "agent-host", test))]
fn unknown_fields(
    raw: &serde_json::Value,
    known: &serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    if let (Some(raw), Some(known)) = (raw.as_object(), known.as_object()) {
        for (key, value) in raw {
            match known.get(key) {
                None => {
                    fields.insert(key.clone(), value.clone());
                }
                Some(known) => {
                    let nested = unknown_fields(value, known);
                    if !nested.is_empty() {
                        fields.insert(key.clone(), serde_json::Value::Object(nested));
                    }
                }
            }
        }
    }
    fields
}
#[cfg(any(feature = "agent-host", test))]
fn merge_unknown(
    value: &mut serde_json::Value,
    unknown: &serde_json::Map<String, serde_json::Value>,
) {
    if let Some(object) = value.as_object_mut() {
        for (key, extra) in unknown {
            if let Some(current) = object.get_mut(key) {
                if let Some(extra) = extra.as_object() {
                    merge_unknown(current, extra);
                }
            } else {
                object.insert(key.clone(), extra.clone());
            }
        }
    }
}

#[cfg(any(feature = "agent-host", test))]
fn mutate<T: Default>(state: &mut FileState<T>, edit: impl FnOnce(&mut T)) -> Result<(), String> {
    if let LoadState::Refused(error) = &state.loaded {
        return Err(error.clone());
    }
    if matches!(state.loaded, LoadState::Missing) {
        state.loaded = LoadState::Valid(T::default());
    }
    if let LoadState::Valid(document) = &mut state.loaded {
        // Mark before invoking user code so unwinding can never claim it saved.
        state.dirty = true;
        edit(document);
    }
    Ok(())
}

#[cfg(any(feature = "agent-host", test))]
fn save_workspace_document(
    state: &mut FileState<WorkspacesFile>,
    path: &Path,
    notices: Option<&UnboundedSender<String>>,
) -> Result<(), String> {
    save_workspace_document_with(state, path, false, notices).map_err(|error| error.to_string())
}

#[cfg(any(feature = "agent-host", test))]
fn save_workspace_document_with(
    state: &mut FileState<WorkspacesFile>,
    path: &Path,
    shutdown: bool,
    notices: Option<&UnboundedSender<String>>,
) -> Result<(), crate::workspace_document::CommitError> {
    if let LoadState::Refused(error) = &state.loaded {
        return Err(error.clone().into());
    }
    if !state.dirty {
        return Ok(());
    }
    let result = (|| {
        let candidate = match &state.loaded {
            LoadState::Valid(candidate) => candidate,
            _ => return Err(format!("no document loaded for {}", path.display()).into()),
        };
        let commit = if shutdown {
            crate::workspace_document::commit_for_shutdown
        } else {
            crate::workspace_document::commit
        };
        commit(path, state.baseline.as_ref(), candidate)
    })();
    match result {
        Ok(committed) => {
            state.baseline = Some(committed.document.clone());
            state.loaded = LoadState::Valid(committed.document);
            state.dirty = false;
            if let Some(warning) = &committed.recovery_warning {
                eprintln!("{warning}");
                if let Some(notices) = notices {
                    let _ = notices.send(warning.clone());
                }
            }
            state.error = committed.recovery_warning;
            Ok(())
        }
        Err(error) => {
            state.error = Some(error.to_string());
            Err(error)
        }
    }
}

#[cfg(any(feature = "agent-host", test))]
fn save_settings(state: &mut FileState<DesktopSettings>, path: &Path) -> Result<(), String> {
    // Iced's writer keeps untouched keys' bytes; nested unknown fields under a
    // rewritten key are merged back so a newer build's settings survive.
    let unknown = state.unknown.clone();
    save_with(state, path, |path, document| {
        crate::settings::save_desktop_to_keeping(path, document, &|key, value| {
            if let Some(extra) = unknown.get(key).and_then(|extra| extra.as_object()) {
                merge_unknown(value, extra);
            }
        })
    })
}

#[cfg(test)]
fn save<T: Serialize>(state: &mut FileState<T>, path: &Path) -> Result<(), String> {
    save_with(state, path, |path, document| {
        let bytes = serde_json::to_vec_pretty(document)
            .map_err(|e| format!("encode {}: {e}", path.display()))?;
        crate::atomic_file::write_atomically(path, &bytes)
    })
}

#[cfg(any(feature = "agent-host", test))]
fn save_with<T>(
    state: &mut FileState<T>,
    path: &Path,
    write: impl FnOnce(&Path, &T) -> Result<(), String>,
) -> Result<(), String> {
    if let LoadState::Refused(error) = &state.loaded {
        return Err(error.clone());
    }
    // Iced uses randomized HashMaps. Avoid rewriting an unchanged document,
    // preserving its exact bytes rather than reordering environment keys.
    if !state.dirty {
        return Ok(());
    }
    let result = (|| {
        let LoadState::Valid(document) = &state.loaded else {
            return Err(format!("no document loaded for {}", path.display()));
        };
        write(path, document)
    })();
    match result {
        Ok(()) => {
            state.dirty = false;
            state.error = None;
            Ok(())
        }
        Err(error) => {
            state.error = Some(error.clone());
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn valid<T: std::fmt::Debug>(state: FileState<T>) -> T {
        match state.loaded {
            LoadState::Valid(document) => document,
            other => panic!("expected valid document: {other:?}"),
        }
    }

    #[test]
    fn stage_a_retains_unobserved_rows_but_deletes_baseline_rows_and_writer_wins() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("workspaces.json");
        let row = |name: &str| serde_json::json!({"name":name,"abbrev":"F","dir":format!("/fixture/{name}"),"color":"blue","tabs":[]});
        let mut disk =
            serde_json::json!({"active_workspace":0,"workspaces":[row("known"),row("deleted")]});
        std::fs::write(&path, disk.to_string()).unwrap();
        let store = DesktopStore::open(temp.path()).unwrap();
        disk["workspaces"][0]["abbrev"] = "disk-edit".into();
        disk["future_document"] = serde_json::json!({"keep":true});
        disk["workspaces"]
            .as_array_mut()
            .unwrap()
            .push(row("inserted"));
        disk["repos"] = serde_json::json!([{"dir":"/fixture/inserted","env":{"FIXTURE":"retained"},"future_repo":true}]);
        std::fs::write(&path, disk.to_string()).unwrap();
        let saved = store
            .try_edit_workspaces(|file| {
                file.workspaces.remove(1);
                file.workspaces[0].abbrev = "writer-edit".into();
                Ok(())
            })
            .wait()
            .unwrap();
        let disk: WorkspacesFile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            disk.workspaces
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            ["known", "inserted"]
        );
        assert_eq!(disk.workspaces[0].abbrev, "writer-edit");
        assert_eq!(disk.repos[0].extra["future_repo"], true);
        assert_eq!(disk.extra["future_document"]["keep"], true);
        assert_eq!(disk.repos[0].env["FIXTURE"], "retained");
        assert_eq!(saved.workspaces.len(), 2, "acknowledge merged rows");
        store
            .edit_workspaces(|file| file.workspaces[0].abbrev = "next".into())
            .wait()
            .unwrap();
        let disk: WorkspacesFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(disk.workspaces.len(), 2, "retention survives the next save");
    }

    #[test]
    fn stage_a_timeout_keeps_dirty_intent_for_next_save_and_shutdown_drain() {
        use crate::workspace_document::LOCK_FILE;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        std::fs::write(&path, r#"{"workspaces":[],"active_workspace":0}"#).unwrap();
        let store = DesktopStore::open(root.path()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let lock = StateLock::acquire_named(root.path(), LOCK_FILE).unwrap();
        let start = std::time::Instant::now();
        assert!(store
            .edit_workspaces(|file| file.active_workspace = 5)
            .wait()
            .unwrap_err()
            .contains("busy"));
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(store.snapshot().wait().unwrap().workspaces.dirty);
        drop(lock);
        store.save_workspaces().wait().unwrap();
        let saved = valid(store.snapshot().wait().unwrap().workspaces);
        assert_eq!(saved.active_workspace, 5);
        let lock = StateLock::acquire_named(root.path(), LOCK_FILE).unwrap();
        assert!(store
            .edit_runtime_workspaces(|file| {
                file.active_workspace = 6;
                Ok(())
            })
            .wait()
            .is_err());
        let pending = store.snapshot().wait().unwrap().workspaces;
        assert!(pending.dirty);
        assert_eq!(
            valid(pending).active_workspace,
            6,
            "runtime inventory stays dirty"
        );
        let (sent, received) = mpsc::channel();
        let join = std::thread::spawn(move || sent.send(store.drain().wait()).unwrap());
        assert!(received.recv_timeout(Duration::from_millis(2200)).is_err());
        drop(lock);
        received
            .recv_timeout(Duration::from_secs(4))
            .unwrap()
            .unwrap();
        join.join().unwrap();
        let disk: WorkspacesFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(disk.active_workspace, 6);
    }

    /// Stage 4 (handoff D active): the desktop store never reads or writes
    /// the settings or guidelines files; edits are refused, drain skips them.
    #[test]
    fn settings_held_by_the_agent_are_never_read_or_written() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let settings = br#"{"theme":"light"}"#;
        let guidelines = br#"{"enabled":true,"off_repos":[]}"#;
        std::fs::write(root.join("settings.json"), settings).unwrap();
        std::fs::write(root.join(crate::guidelines::SETTINGS_FILE), guidelines).unwrap();
        let file = r#"{"active_workspace":0,"workspaces":[{"name":"W","abbrev":"W","dir":"/w","color":"blue","tabs":[]}]}"#;
        let workspaces: WorkspacesFile = serde_json::from_str(file).unwrap();
        let target = crate::workspace_config::WorkspaceTarget::of(&workspaces.workspaces[0]);
        let lock = Arc::new(StateLock::acquire(&root).unwrap());
        let store = DesktopStore::start(
            root.clone(),
            Some(lock),
            root.clone(),
            Snapshot {
                workspaces: FileState {
                    loaded: LoadState::Valid(workspaces.clone()),
                    dirty: false,
                    error: None,
                    unknown: serde_json::Map::new(),
                    baseline: Some(workspaces),
                },
                settings: FileState {
                    loaded: LoadState::Missing,
                    dirty: false,
                    error: None,
                    unknown: serde_json::Map::new(),
                    baseline: None,
                },
            },
            None,
            true,
        )
        .unwrap();
        let refused = store
            .edit_settings(|settings| settings.theme = "dark".into())
            .wait()
            .unwrap_err();
        assert_eq!(refused, SETTINGS_HELD_BY_AGENT);
        assert!(store.save_settings().wait().is_err());
        let refused = store
            .edit_workspace_settings(
                target,
                crate::workspace_settings::Edit::GuidelinesEnabled(false),
            )
            .wait()
            .unwrap_err();
        assert_eq!(refused, SETTINGS_HELD_BY_AGENT);
        // Reads see the agent's view once published, never the file.
        assert!(matches!(
            store.snapshot().wait().unwrap().settings.loaded,
            LoadState::Missing
        ));
        let agent = DesktopSettings {
            theme: "agent".into(),
            ..Default::default()
        };
        crate::host_view::publish(
            &root,
            crate::host_view::HostView {
                settings: Arc::new(agent),
                guidelines: Default::default(),
                profiles: None,
            },
        );
        match store.snapshot().wait().unwrap().settings.loaded {
            LoadState::Valid(settings) => assert_eq!(settings.theme, "agent"),
            other => panic!("expected the agent's settings, got {other:?}"),
        }
        store.drain().wait().unwrap();
        assert_eq!(std::fs::read(root.join("settings.json")).unwrap(), settings);
        assert_eq!(
            std::fs::read(root.join(crate::guidelines::SETTINGS_FILE)).unwrap(),
            guidelines
        );
    }

    #[test]
    fn missing_requires_an_edit_and_only_one_owner_can_use_a_root() {
        let temp = tempfile::tempdir().unwrap();
        let lease = Arc::new(StateLock::acquire(temp.path()).unwrap());
        let owner = DesktopStore::with_lock(lease.clone()).unwrap();
        assert!(DesktopStore::with_lock(lease.clone()).is_err());
        assert!(DesktopStore::open(temp.path()).is_err());
        assert!(matches!(
            owner.snapshot().wait().unwrap().settings.loaded,
            LoadState::Missing
        ));
        owner.drain().wait().unwrap();
        assert!(!temp.path().join("settings.json").exists());
        owner
            .edit_settings(|s| s.theme = "light".into())
            .wait()
            .unwrap();
        let snapshot = owner.snapshot().wait().unwrap();
        assert_eq!(valid(snapshot.settings).theme, "light");
        assert!(matches!(snapshot.workspaces.loaded, LoadState::Missing));
        drop(owner);
        DesktopStore::with_lock(lease).unwrap();
        assert!(!temp.path().join("profiles.json").exists());
        assert!(!temp.path().join("remote-agents.json").exists());
    }

    #[test]
    fn damaged_workspace_recovers_on_edit_even_if_unparseable_at_startup() {
        for damaged_at_startup in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("workspaces.json");
            let bytes = b"{ malformed fixture";
            if damaged_at_startup {
                std::fs::write(&path, bytes).unwrap();
            }
            let owner = DesktopStore::open(temp.path()).unwrap();
            owner.drain().wait().unwrap();
            if damaged_at_startup {
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            } else {
                std::fs::write(&path, bytes).unwrap();
            }
            let saved = owner
                .try_edit_workspaces(|file| {
                    file.active_workspace = 7;
                    Ok(())
                })
                .wait()
                .unwrap();
            assert_eq!(saved.active_workspace, 7);
            let state = owner.snapshot().wait().unwrap().workspaces;
            let backup = std::fs::read_dir(temp.path())
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("workspaces.json.corrupt-")
                })
                .unwrap();
            assert_eq!(std::fs::read(backup.path()).unwrap(), bytes);
            assert!(state
                .error
                .unwrap()
                .contains(&backup.path().display().to_string()));
            let disk: WorkspacesFile =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(disk.active_workspace, 7);
        }
    }

    #[test]
    fn refused_settings_never_gain_write_authority_but_workspaces_can_save() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let bytes = b"{ malformed fixture";
        std::fs::write(&path, bytes).unwrap();
        let owner = DesktopStore::open(temp.path()).unwrap();
        let snapshot = owner.snapshot().wait().unwrap();
        assert!(matches!(snapshot.settings.loaded, LoadState::Refused(_)));
        assert!(owner
            .edit_settings(|_| panic!("must not edit"))
            .wait()
            .is_err());
        assert!(owner.save_settings().wait().is_err());
        owner
            .edit_workspaces(|s| s.active_workspace = 7)
            .wait()
            .unwrap();
        assert!(owner.drain().wait().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        // Repairing externally cannot silently re-authorize a refused owner.
        std::fs::write(&path, b"{}").unwrap();
        assert!(owner.drain().wait().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
    }

    #[test]
    fn unreadable_document_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("settings.json")).unwrap();
        let owner = DesktopStore::open(temp.path()).unwrap();
        assert!(matches!(
            owner.snapshot().wait().unwrap().settings.loaded,
            LoadState::Refused(_)
        ));
        assert!(owner
            .edit_settings(|_| panic!("must not edit"))
            .wait()
            .is_err());
        assert!(temp.path().join("settings.json").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_refused_instead_of_becoming_missing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        std::os::unix::fs::symlink(temp.path().join("absent"), &path).unwrap();
        let owner = DesktopStore::open(temp.path()).unwrap();
        assert!(matches!(
            owner.snapshot().wait().unwrap().settings.loaded,
            LoadState::Refused(_)
        ));
        assert!(owner
            .edit_settings(|_| panic!("must not edit"))
            .wait()
            .is_err());
        assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[test]
    fn failed_saves_keep_dirty_document_and_error_until_retry_succeeds() {
        for file in ["workspaces.json", "settings.json"] {
            let temp = tempfile::tempdir().unwrap();
            let owner = DesktopStore::open(temp.path()).unwrap();
            let path = temp.path().join(file);
            // Block atomic replacement after load; works even as a privileged user.
            std::fs::create_dir(&path).unwrap();
            let error = if file == "workspaces.json" {
                owner
                    .edit_workspaces(|s| s.active_workspace = 9)
                    .wait()
                    .unwrap_err()
            } else {
                owner
                    .edit_settings(|s| s.theme = "light".into())
                    .wait()
                    .unwrap_err()
            };
            assert!(error.contains(file), "{error}");
            let snapshot = owner.snapshot().wait().unwrap();
            if file == "workspaces.json" {
                assert!(snapshot.workspaces.dirty);
                assert_eq!(snapshot.workspaces.error, Some(error));
                assert_eq!(valid(snapshot.workspaces).active_workspace, 9);
            } else {
                assert!(snapshot.settings.dirty);
                assert_eq!(snapshot.settings.error, Some(error));
                assert_eq!(valid(snapshot.settings).theme, "light");
            }
            assert!(owner.drain().wait().is_err());
            std::fs::remove_dir(&path).unwrap();
            owner.drain().wait().unwrap();
            let snapshot = owner.snapshot().wait().unwrap();
            assert!(!snapshot.settings.dirty && snapshot.settings.error.is_none());
            assert!(!snapshot.workspaces.dirty && snapshot.workspaces.error.is_none());
            assert!(path.is_file());
        }
    }

    #[test]
    fn concurrent_mutations_are_serialized_without_lost_updates() {
        let temp = tempfile::tempdir().unwrap();
        let owner = DesktopStore::open(temp.path()).unwrap();
        let workers: Vec<_> = (0..12)
            .map(|_| {
                let owner = owner.clone();
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        owner
                            .edit_workspaces(|file| file.active_workspace += 1)
                            .wait()
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        owner.drain().wait().unwrap();
        assert_eq!(
            valid(owner.snapshot().wait().unwrap().workspaces).active_workspace,
            120
        );
        let saved: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(temp.path().join("workspaces.json")).unwrap())
                .unwrap();
        assert_eq!(saved.active_workspace, 120);
    }

    #[test]
    fn last_handle_can_be_dropped_inside_a_queued_edit() {
        let temp = tempfile::tempdir().unwrap();
        let owner = DesktopStore::open(temp.path()).unwrap();
        let captured = owner.clone();
        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let saved = owner.edit_workspaces(move |file| {
            entered.send(()).unwrap();
            gate.recv().unwrap();
            drop(captured);
            file.active_workspace = 3;
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(owner);
        release.send(()).unwrap();
        saved.wait().unwrap();
        let file: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(temp.path().join("workspaces.json")).unwrap())
                .unwrap();
        assert_eq!(file.active_workspace, 3);
    }

    // Serialization is part of an in-flight save. Gate it without relying on
    // disk speed, sleep-based scheduling, or adding a production writer hook.
    struct GatedDocument {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl Serialize for GatedDocument {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.entered.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            serializer.serialize_str("saved")
        }
    }

    #[test]
    fn drain_waits_for_in_flight_save_and_acknowledges_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let owner = DesktopStore::open(temp.path()).unwrap();
        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let save = owner.submit(move |_, root, _, _| {
            let mut file = FileState {
                baseline: None,
                loaded: LoadState::Valid(GatedDocument {
                    entered,
                    release: Mutex::new(gate),
                }),
                dirty: true,
                error: None,
                unknown: Default::default(),
            };
            super::save(&mut file, &root.join("workspaces.json"))
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let drain = owner.drain();
        let pending = matches!(drain.0.try_recv(), Err(mpsc::TryRecvError::Empty));
        let absent = !temp.path().join("workspaces.json").exists();
        release.send(()).unwrap();
        save.wait().unwrap();
        assert!(
            pending,
            "drain acknowledged before the in-flight save finished"
        );
        assert!(absent);
        drain.wait().unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("workspaces.json")).unwrap(),
            b"\"saved\""
        );
    }
}

#[cfg(test)]
mod transaction_tests {
    use super::*;

    #[test]
    fn busy_transaction_is_discarded_and_a_user_retry_applies_once() {
        use crate::workspace_document::LOCK_FILE;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        std::fs::write(&path, br#"{"workspaces":[],"active_workspace":0}"#).unwrap();
        let store = DesktopStore::open(root.path()).unwrap();
        let increment = |file: &mut WorkspacesFile| {
            file.active_workspace += 1;
            Ok(())
        };
        let lock = StateLock::acquire_named(root.path(), LOCK_FILE).unwrap();
        assert!(store
            .transact_workspaces(increment)
            .wait()
            .unwrap_err()
            .contains("busy"));
        drop(lock);
        store.drain().wait().unwrap();
        store.transact_workspaces(increment).wait().unwrap();
        let saved: WorkspacesFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved.active_workspace, 1);
    }

    #[test]
    fn refused_candidate_leaves_file_and_snapshot_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let bytes = br#"{"workspaces":[],"active_workspace":7}"#;
        std::fs::write(root.path().join("workspaces.json"), bytes).unwrap();
        let store = DesktopStore::open(root.path()).unwrap();
        let result = store
            .transact_workspaces(|file| {
                file.active_workspace = 99;
                Err::<(), _>("cancelled candidate".into())
            })
            .wait();
        assert_eq!(result.unwrap_err(), "cancelled candidate");
        let snapshot = store.snapshot().wait().unwrap();
        assert!(!snapshot.workspaces.dirty);
        let LoadState::Valid(file) = snapshot.workspaces.loaded else {
            panic!("valid file")
        };
        assert_eq!(file.active_workspace, 7);
        store.drain().wait().unwrap();
        assert_eq!(
            std::fs::read(root.path().join("workspaces.json")).unwrap(),
            bytes
        );
    }
}

#[cfg(test)]
mod remaining_unknown_fields_tests {
    use super::*;
    use crate::workspace_config::{ChatWorkspaceEdit, WorkspaceTarget};
    use serde_json::json;
    #[test]
    fn remaining_workspace_move_keeps_unknown_nested_provider_repo_and_location_fields() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let raw = json!({"active_workspace":0,"workspaces":[
            {"name":"Source","abbrev":"S","dir":"/fixture/source","color":"blue","chats":["root"],"tabs":[{"dir":"/fixture/source","chat_session_id":"root","session_uid":"root-tab","tab_kind":"agent","agent_config":{"backend":"claude","model":"default","future_provider":{"version":2}}}]},
            {"name":"Target","abbrev":"T","dir":"/fixture/target","color":"green","location":{"kind":"local","root":"/fixture/target","future_location":true},"tabs":[]}
        ],"repos":[{"dir":"/fixture/source","future_repo":"keep"}]});
        std::fs::write(&path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
        let initial: WorkspacesFile = serde_json::from_value(raw).unwrap();
        let target = WorkspaceTarget::of(&initial.workspaces[1]);
        let store = DesktopStore::open(root.path()).unwrap();
        let saved = store
            .try_edit_workspaces(move |file| {
                file.chat_workspace(ChatWorkspaceEdit::Add {
                    root: "root".into(),
                    chat: "root".into(),
                    target,
                })
                .map(|_| ())
            })
            .wait()
            .unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            raw["workspaces"][1]["tabs"][0]["agent_config"]["future_provider"]["version"],
            2
        );
        assert_eq!(raw["workspaces"][1]["location"]["future_location"], true);
        assert_eq!(raw["repos"][0]["future_repo"], "keep");
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<WorkspacesFile>(raw).unwrap()).unwrap(),
            serde_json::to_value(&saved).unwrap()
        );
        let before = std::fs::read(&path).unwrap();
        let target = WorkspaceTarget::of(&saved.workspaces[1]);
        store
            .try_edit_workspaces(move |file| {
                file.chat_workspace(ChatWorkspaceEdit::Add {
                    root: "root".into(),
                    chat: "root".into(),
                    target,
                })
                .map(|_| ())
            })
            .wait()
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
}

#[cfg(test)]
mod workspace_settings_tests {
    use super::*;
    use crate::{workspace_config::WorkspaceTarget, workspace_settings::Edit};

    #[test]
    fn workspace_settings_guidelines_preserve_unknown_fields_and_refuse_malformed_bytes() {
        let root = tempfile::tempdir().unwrap();
        let file: WorkspacesFile = serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Work","abbrev":"W","dir":"/tmp/repo","color":"blue","tabs":[]}]})).unwrap();
        std::fs::write(
            root.path().join("workspaces.json"),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
        let target = WorkspaceTarget::of(&file.workspaces[0]);
        let store = DesktopStore::open(root.path()).unwrap();
        let path = root.path().join(crate::guidelines::SETTINGS_FILE);
        std::fs::write(
            &path,
            br#"{"enabled":true,"off_repos":[],"future":{"keep":true}}"#,
        )
        .unwrap();
        store
            .edit_workspace_settings(target.clone(), Edit::GuidelinesEnabled(false))
            .wait()
            .unwrap();
        let wire: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"enabled":false,"off_repos":[],"future":{"keep":true}})
        );
        let bytes = std::fs::read(&path).unwrap();
        store
            .edit_workspace_settings(target.clone(), Edit::GuidelinesEnabled(false))
            .wait()
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::write(&path, b"{malformed").unwrap();
        assert!(store
            .edit_workspace_settings(target, Edit::GuidelinesEnabled(true))
            .wait()
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{malformed");
    }
}

#[cfg(test)]
mod routing_parity_tests {
    use super::*;
    use crate::{
        limits::{PlanLimitsEvent, PlanLimitsState},
        plan_limits::{PlanLimitsFile, Provider, RoutingPin},
    };

    #[test]
    fn parity_routing_save_preserves_unknown_history_by_window_identity() {
        let root = tempfile::tempdir().unwrap();
        let store = DesktopStore::open(root.path()).unwrap();
        let path = PlanLimitsFile::path_in(store.root());
        let original = serde_json::json!({"history":[
            {"provider":"codex","label":"old","resets_at":100,"samples":[],"future":"old"},
            {"provider":"codex","label":"kept","resets_at":200,"samples":[],"future":"kept"}
        ]});
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let next: PlanLimitsFile = serde_json::from_value(serde_json::json!({"history":[
            {"provider":"codex","label":"kept","resets_at":200,"samples":[]},
            {"provider":"codex","label":"new","resets_at":300,"samples":[]}
        ]}))
        .unwrap();
        store.save_plan_limits(next).wait().unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["history"][0]["future"], "kept");
        assert!(saved["history"][1].get("future").is_none());
    }

    #[test]
    fn parity_live_usage_pin_and_clear_save_iced_policy_json() {
        let root = tempfile::tempdir().unwrap();
        let path = PlanLimitsFile::path_in(root.path());
        let mut original = serde_json::to_value(PlanLimitsFile::default()).unwrap();
        original["future"] = serde_json::json!({"keep":17});
        original["usage_badge"]["future_nested"] = serde_json::json!([17]);
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let store = DesktopStore::open(root.path()).unwrap();
        let mut iced = PlanLimitsState::default();
        for pin in [
            Some(RoutingPin {
                provider: Provider::Codex,
                until: 2000,
            }),
            None,
        ] {
            let now = 1000;
            iced.complete_event(PlanLimitsEvent::PinChanged(pin.clone()), &path, now);
            let mut live = PlanLimitsState::load(store.root());
            live.complete_event(PlanLimitsEvent::PinChanged(pin), &path, now);
            live.begin_save(path.clone())
                .unwrap()
                .submit_to(&store)
                .unwrap()
                .wait()
                .unwrap();
            assert_eq!(live.file(), iced.file());
            let mut expected = serde_json::to_value(iced.file()).unwrap();
            expected["future"] = original["future"].clone();
            expected["usage_badge"]["future_nested"] =
                original["usage_badge"]["future_nested"].clone();
            let disk: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(disk, expected);
        }
        std::fs::write(&path, b"broken").unwrap();
        assert!(store
            .save_plan_limits(PlanLimitsFile::default())
            .wait()
            .is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"broken");
    }
}

#[cfg(test)]
mod chat_settings_tests {
    use super::*;
    #[test]
    fn chat_settings_keep_unknown_fields_and_known_iced_bytes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.json");
        std::fs::write(
            &path,
            br#"{"future":{"keep":42},"chat":{"default_model":"sonnet","future_chat":true}}"#,
        )
        .unwrap();
        let owner = DesktopStore::open(root.path()).unwrap();
        owner
            .edit_settings(|s| {
                s.chat.remember_model("opus");
                s.chat.remember_effort(Some("max"));
            })
            .wait()
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["future"]["keep"], 42);
        assert_eq!(saved["chat"]["future_chat"], true);
        assert_eq!(
            saved["chat"]["last"],
            serde_json::json!({"model":"opus","effort":"max"})
        );
        owner.drain().wait().unwrap();
        assert_eq!(
            saved,
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap()
        );
        let other = tempfile::tempdir().unwrap();
        let owner = DesktopStore::open(other.path()).unwrap();
        owner
            .edit_settings(|s| s.chat.remember_model("opus"))
            .wait()
            .unwrap();
        let mut iced = DesktopSettings::default();
        iced.chat.remember_model("opus");
        assert_eq!(
            std::fs::read(other.path().join("settings.json")).unwrap(),
            serde_json::to_vec_pretty(&iced).unwrap()
        );
    }
}
