//! Agent-owned PR watch. Polling and row reducers retain the desktop schedules and files.
mod fact_inputs;
use crate::{
    chat_facts,
    merge_plan::{self, PrRef},
    prs,
    work::{
        pr_live::{Github, Guard},
        pr_task_inputs::TaskInputs,
    },
};
pub use fact_inputs::FactInputs;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub watch: prs::WatchFile,
    pub plans: HashMap<String, merge_plan::MergePlan>,
    pub accounts: BTreeMap<String, String>,
    #[serde(with = "login_pairs")]
    pub logins: BTreeMap<Option<String>, String>,
    pub groups: HashMap<String, Vec<PullRequestGroup>>,
    pub found: HashMap<String, Vec<PrRef>>,
    pub index: Arc<Vec<crate::chats::ChatIndexEntry>>,
    pub links: Vec<chat_facts::ChildLink>,
    pub error: Option<String>,
    #[serde(skip)]
    pub fact_inputs: FactInputs,
    watch_dirty: bool,
    open_prs: HashSet<String>,
    // Iced's task-branch lookup state: scoped to this admitted root, forgotten
    // outside the 14-day attribution window; refreshed on completion or Refresh.
    #[serde(skip)]
    pub branch_reads: HashMap<crate::work::pr_discovery::TaskBranch, (String, Vec<prs::BranchPr>)>,
}
impl Snapshot {
    pub fn poll_due(&self) -> bool {
        let now = chrono::Utc::now();
        self.groups
            .values()
            .flatten()
            .flat_map(|group| &group.prs)
            .any(|pr| {
                let interval = if self.open_prs.contains(&pr.key.id()) {
                    prs::OPEN_INTERVAL
                } else {
                    prs::PARKED_INTERVAL
                };
                pr.due(pr.interval_for(interval), now)
            })
    }
    fn reload_watch(&mut self, path: &std::path::Path) -> Result<(), String> {
        if self.watch_dirty {
            self.save_watch(path)?;
        } else {
            self.watch = prs::WatchFile::load(path);
        }
        Ok(())
    }
    fn save_watch(&mut self, path: &std::path::Path) -> Result<(), String> {
        let result = self.watch.save(path);
        self.watch_dirty = result.is_err();
        result
    }
}
#[derive(Clone)]
pub struct LivePrs {
    revision: Arc<std::sync::atomic::AtomicU64>,
    catalog_source: Option<CatalogSource>,
    read_cache: Arc<crate::file_read_cache::ReadCache>,
    pub root: PathBuf,
    task_store_path: PathBuf,
    task_inputs: Arc<Mutex<Option<TaskInputs>>>,
    #[cfg(feature = "agent-host")]
    repo_task_inputs: tokio::sync::watch::Sender<u64>,
    worker_wake: Arc<tokio::sync::Notify>,
    services: Arc<crate::preview::service::ServiceContext>,
    snapshot: Arc<Mutex<Snapshot>>,
    find: Arc<crate::find::publication::Publication>,
    // Refreshes serialize only with each other, never with ingress.
    refresh_serial: Arc<Mutex<()>>,
    ingress: Arc<RwLock<()>>,
    pub(crate) serial: Arc<Mutex<()>>,
    action_serial: Arc<Mutex<()>>,
    #[cfg(any(feature = "agent-host", test))]
    backfill_serial: Arc<Mutex<()>>,
    discovery: Arc<Mutex<Option<crate::work::pr_discovery::Discovery>>>,
    discovery_dirty: Arc<AtomicBool>,
    catalog_dirty: Arc<AtomicBool>,
    discovery_inputs: Arc<Mutex<Option<DiscoveryInputs>>>,
    stopped: Arc<AtomicBool>,
    client: ClientFactory,
    wake: Arc<tokio::sync::Notify>,
    refresh_requested: Arc<AtomicBool>,
    branches_started: Arc<AtomicBool>,
    branches_pending: Arc<Mutex<VecDeque<crate::work::pr_discovery::TaskBranch>>>,
    focused: Arc<Mutex<FocusRefreshes>>,
    worker_scans: Arc<Mutex<crate::worker_prs::Scans>>,
    worker_requested: Arc<AtomicBool>,
    worker_serial: Arc<Mutex<()>>,
    #[cfg(test)]
    snapshot_copies: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    poll_saves: Arc<std::sync::atomic::AtomicU64>,
    home: Option<PathBuf>,
    background_owner: Arc<Mutex<Option<Arc<crate::find::SharedLocalIndex>>>>,
    input_gates: Arc<Mutex<InputGates>>,
}
type CatalogSource =
    Arc<dyn Fn() -> Result<Arc<crate::workspace_config::WorkspacesFile>, String> + Send + Sync>;

#[derive(Default)]
struct InputGates {
    discovery: crate::find::watch::Gate,
    watch: crate::find::watch::Gate,
    directories: Option<crate::find::watch::Token>,
    workers: crate::find::watch::Gate,
    worker_input: Option<Option<crate::file_read_cache::Stamp>>,
    worker_safety: bool,
    prune_at: Option<chrono::DateTime<chrono::Utc>>,
    expiry: Option<chrono::DateTime<chrono::Utc>>,
    error: Option<String>,
    source_failed: bool,
    #[cfg(test)]
    validation_reads: usize,
    #[cfg(test)]
    directory_listings: usize,
    #[cfg(test)]
    worker_reads: usize,
    #[cfg(test)]
    watch_reads: usize,
}
struct WorkerAdmission {
    token: crate::find::watch::Token,
    input: Option<crate::file_read_cache::Stamp>,
}
#[derive(PartialEq, Eq)]
struct DiscoveryInputs {
    generation: u64,
    files: Arc<BTreeMap<PathBuf, Option<crate::file_read_cache::Stamp>>>,
    task_revision: Option<u64>,
    directory_fallback: bool,
    // Exactly the Claude chats catch_up_workspace_prs reads, including their
    // direct subagent files. Reuse ownership until the catalog/index changes.
    transcripts: BTreeMap<PathBuf, chat_facts::runtime::TranscriptInputs>,
    fallback: bool,
}
impl DiscoveryInputs {
    #[cfg(test)]
    fn read(
        root: &std::path::Path,
        task_store_path: &std::path::Path,
        generation: u64,
        transcripts: &[PathBuf],
    ) -> Result<Self, String> {
        Self::read_current(
            root,
            Some(task_store_path),
            None,
            generation,
            transcripts,
            None,
            true,
            false,
        )
        .map(|(inputs, _)| inputs)
    }

    #[allow(clippy::too_many_arguments)]
    fn read_current(
        root: &std::path::Path,
        task_store_path: Option<&std::path::Path>,
        task_revision: Option<u64>,
        generation: u64,
        transcripts: &[PathBuf],
        previous: Option<&Self>,
        mut relist: bool,
        safety: bool,
    ) -> Result<(Self, bool), String> {
        let dirs = [chat_facts::facts_dir(root), merge_plan::plans_dir(root)];
        let stamp = |path: &std::path::Path| {
            crate::file_read_cache::stamp(path)
                .map_err(|error| format!("Stat PR input {}: {error}", path.display()))
        };
        if safety && !relist {
            for dir in &dirs {
                let current = stamp(dir)?;
                relist |= previous.and_then(|previous| previous.files.get(dir)) != Some(&current);
            }
        }
        let mut files = previous
            .map(|previous| previous.files.clone())
            .unwrap_or_default();
        let mut directory_fallback = previous.is_some_and(|previous| previous.directory_fallback);
        if relist {
            files = Arc::default();
            directory_fallback = false;
            let files = Arc::make_mut(&mut files);
            for dir in &dirs {
                files.insert(dir.clone(), stamp(dir)?);
                let leaf = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
                let entries = match std::fs::read_dir(dir) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(format!("Read PR directory {}: {error}", dir.display()))
                    }
                };
                for entry in entries {
                    let path = entry
                        .map_err(|error| format!("Read PR input: {error}"))?
                        .path();
                    if path
                        .extension()
                        .is_some_and(|extension| extension == "json")
                    {
                        directory_fallback |= std::fs::symlink_metadata(&path)
                            .is_ok_and(|meta| meta.is_symlink())
                            && std::fs::canonicalize(&path)
                                .is_ok_and(|target| !target.starts_with(&leaf));
                        files.insert(path.clone(), stamp(&path)?);
                    }
                }
            }
        } else if safety {
            // Keep the missed-event fallback for in-place edits. Directory
            // membership is unchanged, so there is no directory walk.
            let mut edits = Vec::new();
            for (path, before) in files
                .iter()
                .filter(|(path, _)| dirs.iter().any(|dir| path.parent() == Some(dir)))
            {
                let current = stamp(path)?;
                if *before != current {
                    edits.push((path.clone(), current));
                }
            }
            if !edits.is_empty() {
                Arc::make_mut(&mut files).extend(edits);
            }
        }
        for path in task_store_path
            .map(std::path::Path::to_path_buf)
            .into_iter()
            .chain([root.join("github-accounts.json")])
        {
            let current = stamp(&path)?;
            if files.get(&path) != Some(&current) {
                Arc::make_mut(&mut files).insert(path, current);
            }
        }
        let transcripts: BTreeMap<_, _> = transcripts
            .iter()
            .map(|path| {
                chat_facts::runtime::transcript_inputs(path).map(|inputs| (path.clone(), inputs))
            })
            .collect::<Result<_, _>>()?;
        let fallback = directory_fallback || transcripts.values().any(|inputs| inputs.1);
        Ok((
            Self {
                generation,
                files,
                task_revision,
                directory_fallback,
                fallback,
                transcripts,
            },
            relist,
        ))
    }
}
impl DiscoveryInputs {
    fn verify_changed(&mut self, root: &std::path::Path, previous: Option<&Self>) {
        if previous.is_some_and(|previous| Arc::ptr_eq(&previous.files, &self.files)) {
            return;
        }
        for (path, stamp) in Arc::make_mut(&mut self.files) {
            if previous.and_then(|p| p.files.get(path)) == Some(stamp) || stamp.is_none() {
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let result = if path.parent() == Some(chat_facts::facts_dir(root).as_path()) {
                chat_facts::load_facts(path).map(|_| ())
            } else if path.parent() == Some(merge_plan::plans_dir(root).as_path()) {
                merge_plan::read_plan(path).and_then(|plan| {
                    if plan.root_chat_id.is_empty() {
                        Err("merge plan names no root chat".into())
                    } else {
                        Ok(())
                    }
                })
            } else {
                Ok(())
            };
            if let Err(error) = result {
                eprintln!(
                    "[pr-watch] Verify {}: {error}; skipping input",
                    path.display()
                );
                // Keep this file unacknowledged without blocking unrelated chats.
                *stamp = None;
            }
        }
    }
}
fn discovery_expiry(
    discovery: &crate::work::pr_discovery::Discovery,
    index: &[crate::chats::ChatIndexEntry],
) -> Option<chrono::DateTime<chrono::Utc>> {
    discovery
        .branches
        .iter()
        .map(|(origin, _)| origin.started_at + chrono::Duration::days(14))
        .chain(index.iter().map(|entry| {
            chrono::DateTime::<chrono::Utc>::from(entry.mtime + crate::work::summary::RECENT_WINDOW)
        }))
        .filter(|expiry| *expiry >= discovery.derived_at)
        .min()
}
fn discovery_expired(
    discovery: &crate::work::pr_discovery::Discovery,
    index: &[crate::chats::ChatIndexEntry],
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    now < discovery.derived_at
        || discovery_expiry(discovery, index).is_some_and(|expiry| expiry < now)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ActionReceipt {
    request: serde_json::Value,
    result: Option<Result<String, String>>,
}
pub type ClientFactory =
    Arc<dyn Fn() -> Result<Box<dyn Github<Credential = String> + Send>, String> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestGroup {
    pub root: String,
    pub title: String,
    pub prs: Vec<prs::WatchedPr>,
}
#[cfg(all(feature = "agent-host", target_os = "macos"))]
pub struct BackgroundIndexHold(Option<Arc<crate::find::SharedLocalIndex>>);

#[cfg(all(feature = "agent-host", target_os = "macos"))]
impl BackgroundIndexHold {
    pub fn release(mut self) -> Result<(), String> {
        self.0.take().unwrap().release_background()
    }
}

#[cfg(all(feature = "agent-host", target_os = "macos"))]
impl Drop for BackgroundIndexHold {
    fn drop(&mut self) {
        if let Some(owner) = self.0.take() {
            if let Err(error) = owner.release_background() {
                eprintln!("[local index] release transfer hold: {error}");
            }
        }
    }
}

impl LivePrs {
    #[cfg(any(feature = "agent-host", test))]
    pub fn new(
        work_root: PathBuf,
        task_store_path: PathBuf,
        services: Arc<crate::preview::service::ServiceContext>,
        home: Option<PathBuf>,
        client: ClientFactory,
    ) -> Self {
        Self {
            revision: Default::default(),
            root: work_root,
            catalog_source: None,
            task_store_path,
            task_inputs: Default::default(),
            #[cfg(feature = "agent-host")]
            repo_task_inputs: tokio::sync::watch::channel(0).0,
            worker_wake: Default::default(),
            services,
            home,
            client,
            read_cache: Default::default(),
            snapshot: Default::default(),
            find: Default::default(),
            serial: Default::default(),
            refresh_serial: Default::default(),
            ingress: Default::default(),
            action_serial: Default::default(),
            backfill_serial: Default::default(),
            discovery: Default::default(),
            discovery_dirty: Default::default(),
            catalog_dirty: Default::default(),
            discovery_inputs: Default::default(),
            stopped: Default::default(),
            wake: Default::default(),
            refresh_requested: Default::default(),
            branches_started: Default::default(),
            branches_pending: Default::default(),
            focused: Default::default(),
            worker_scans: Default::default(),
            worker_requested: Default::default(),
            worker_serial: Default::default(),
            #[cfg(test)]
            snapshot_copies: Default::default(),
            #[cfg(test)]
            poll_saves: Default::default(),
            background_owner: Default::default(),
            input_gates: Default::default(),
        }
    }
    pub fn with_catalog_source(
        mut self,
        source: impl Fn() -> Result<Arc<crate::workspace_config::WorkspacesFile>, String>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.catalog_source = Some(Arc::new(source));
        self
    }

    pub fn use_committed_tasks(&self, store: &mut crate::tasks::TaskStore) {
        *self.task_inputs.lock().unwrap() = Some(TaskInputs::new(store));
        let inputs = Arc::downgrade(&self.task_inputs);
        let background = Arc::downgrade(&self.background_owner);
        let dirty = self.discovery_dirty.clone();
        let wake = self.wake.clone();
        let workers = self.worker_wake.clone();
        #[cfg(feature = "agent-host")]
        let repo_tasks = self.repo_task_inputs.clone();
        store.observe_commits(move |store, tasks, delegations| {
            let Some(state) = inputs.upgrade() else {
                return;
            };
            let (discover, scan) = {
                let mut state = state.lock().unwrap();
                let Some(inputs) = state.as_mut() else {
                    return;
                };
                #[cfg(feature = "agent-host")]
                let repos_changed = inputs.repo_join_changed(store, tasks, delegations);
                let discover = inputs.apply(store, tasks, delegations);
                #[cfg(feature = "agent-host")]
                if repos_changed {
                    repo_tasks.send_modify(|version| *version += 1);
                }
                (discover, !inputs.pending_workers.is_empty())
            };
            if discover {
                let owner = background
                    .upgrade()
                    .and_then(|background| background.lock().unwrap().clone());
                if let Some(owner) = owner {
                    owner.inputs.task_committed();
                } else {
                    dirty.store(true, Ordering::SeqCst);
                }
                wake.notify_one();
            }
            if scan {
                workers.notify_one();
            }
        });
    }

    #[cfg(all(feature = "agent-host", target_os = "macos"))]
    pub fn moved_to(&self, root: PathBuf) -> Self {
        let mut next = Self::new(
            root,
            self.task_store_path.clone(),
            self.services.clone(),
            self.home.clone(),
            self.client.clone(),
        );
        next.catalog_source = self.catalog_source.clone();
        // The retired poller has joined and released its own registration.
        // Keep the committed-task observer and its event sources across the
        // root switch so the executor does not reindex every task in the hold.
        next.task_inputs = self.task_inputs.clone();
        next.repo_task_inputs = self.repo_task_inputs.clone();
        next.background_owner = self.background_owner.clone();
        next.discovery_dirty = self.discovery_dirty.clone();
        next.wake = self.wake.clone();
        next.worker_wake = self.worker_wake.clone();
        next
    }

    /// Keep the chat index alive while replacing the PR poller. This counts
    /// as a consumer without adding another set of watch inputs.
    #[cfg(all(feature = "agent-host", target_os = "macos"))]
    pub fn hold_background_index(&self) -> Result<Option<BackgroundIndexHold>, String> {
        self.home
            .as_ref()
            .map(|home| {
                let owner = crate::find::shared_local_index(home);
                owner.retain_background()?;
                Ok(BackgroundIndexHold(Some(owner)))
            })
            .transpose()
    }

    fn committed_tasks(&self) -> Option<(u64, Arc<crate::tasks::TaskStore>)> {
        self.task_inputs
            .lock()
            .unwrap()
            .as_ref()
            .map(|inputs| (inputs.revision, inputs.store.clone()))
    }

    #[cfg(feature = "agent-host")]
    pub fn subscribe_repo_task_inputs(&self) -> tokio::sync::watch::Receiver<u64> {
        self.repo_task_inputs.subscribe()
    }

    /// Repo discovery uses the same task view as PR discovery and runs on a
    /// blocking worker so the legacy task-file fallback can read there.
    #[cfg(feature = "agent-host")]
    pub fn tasks_for_repo_join(&self) -> Result<Arc<crate::tasks::TaskStore>, String> {
        self.read_task_inputs()
    }

    fn read_task_inputs(&self) -> Result<Arc<crate::tasks::TaskStore>, String> {
        self.committed_tasks()
            .map(|(_, store)| Ok(store))
            .unwrap_or_else(|| {
                crate::tasks::TaskStore::load_shared(&self.task_store_path)
                    .map_err(|error| error.to_string())
            })
    }

    pub async fn worker_notified(&self) {
        self.worker_wake.notified().await;
    }

    pub fn catalog_changed(&self) {
        self.catalog_dirty.store(true, Ordering::SeqCst);
        if let Some(input) = self.task_inputs.lock().unwrap().as_mut() {
            input.scan_all = true;
        } else {
            self.worker_requested.store(true, Ordering::SeqCst);
        }
        self.worker_wake.notify_one();
        if let Some(owner) = self.background_owner.lock().unwrap().as_ref() {
            owner.inputs.catalog_changed();
        }
        self.wake.notify_one();
    }

    fn read_catalog(&self) -> Result<Catalog, String> {
        let source = self
            .catalog_source
            .as_ref()
            .ok_or("workspace catalog unavailable")?;
        let file = source()?;
        let (workspaces, closed) = file.workspaces.iter().cloned().partition(|w| w.active);
        Ok(Catalog { workspaces, closed })
    }

    pub fn task_finished(&self, store: &crate::tasks::TaskStore, id: &str) {
        if self.task_inputs.lock().unwrap().is_none() {
            self.worker_requested.store(true, Ordering::SeqCst);
        }
        let Some(delegation) = store.delegation(id) else {
            return;
        };
        let uid_to_chat = self
            .read_catalog()
            .map(|catalog| {
                catalog
                    .workspaces
                    .into_iter()
                    .chain(catalog.closed)
                    .flat_map(|w| w.tabs)
                    .filter_map(|t| Some((t.session_uid?, t.chat_session_id?)))
                    .collect()
            })
            .unwrap_or_else(|error| {
                self.publish_error(format!(
                    "Read PR attribution workspaces {}: {error}",
                    self.root.display()
                ));
                // Keep completion discovery pending until the catalog is readable.
                self.request_refresh();
                HashMap::new()
            });
        if let Some((_, branch)) = crate::work::pr_discovery::task_branch(
            store,
            delegation,
            chrono::Utc::now(),
            &uid_to_chat,
        ) {
            self.request_task_branch(&branch);
        }
        self.wake();
    }
    pub async fn notified(&self) {
        self.wake.notified().await;
    }
    pub fn notify_publication(&self) {
        self.wake.notify_one();
    }
    pub fn delay(&self) -> Duration {
        if lock(&self.branches_pending, "Read pending PR branches").is_ok_and(|p| !p.is_empty())
            || self.read(Snapshot::poll_due)
        {
            Duration::from_millis(200)
        } else {
            lock(&self.focused, "Read focused PR schedule")
                .map(|f| f.delay(Instant::now()))
                .unwrap_or(Duration::from_secs(5))
        }
    }
    pub fn publish_error(&self, error: String) {
        if let Ok(mut s) = self.snapshot.lock() {
            if s.error.as_ref() != Some(&error) {
                s.error = Some(error);
                self.revision.fetch_add(1, Ordering::Release);
            }
        }
    }
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub fn read<R>(&self, read: impl FnOnce(&Snapshot) -> R) -> R {
        match lock(&self.snapshot, "Read PR snapshot") {
            Ok(snapshot) => read(&snapshot),
            Err(error) => read(&Snapshot {
                error: Some(error),
                ..Default::default()
            }),
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        self.try_snapshot().unwrap_or_else(|error| Snapshot {
            error: Some(error),
            ..Default::default()
        })
    }
    fn try_snapshot(&self) -> Result<Snapshot, String> {
        #[cfg(test)]
        {
            self.snapshot_copies.fetch_add(1, Ordering::SeqCst);
        }
        Ok(lock(&self.snapshot, "Read PR snapshot")?.clone())
    }
    /// Called once by the agent service before starting its background loops.
    pub fn register_background(&self) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch owner stopped".into());
        }
        let mut registration = lock(&self.background_owner, "Register PR input owner")?;
        if registration.is_some() {
            return Ok(());
        }
        if let Some(home) = &self.home {
            let owner = crate::find::shared_local_index(home);
            let task_file = self
                .task_inputs
                .lock()
                .unwrap()
                .is_none()
                .then_some(self.task_store_path.as_path());
            owner.register_task_store(&self.root, task_file, false)?;
            if self.stopped.load(Ordering::SeqCst) {
                owner.release_background()?;
                return Err("PR watch owner stopped".into());
            }
            *registration = Some(owner);
        }
        Ok(())
    }
    pub fn refresh(&self) -> Result<(), String> {
        self.read_cache
            .scope(|| self.refresh_cached(chrono::Utc::now()))
    }
    pub fn find_publication(&self) -> Arc<crate::find::publication::Publication> {
        self.find.clone()
    }
    pub fn refresh_background(&self) -> Result<(), String> {
        self.refresh()
    }
    fn refresh_cached(&self, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
        let _refresh = lock(&self.refresh_serial, "Refresh PR watch")?;
        let result = self.refresh_inputs_cached(now);
        if lock(&self.background_owner, "Read PR input owner")?.is_some() {
            let mut gates = self.input_gates.lock().unwrap();
            gates.error = result.as_ref().err().cloned();
            if result.is_err() && !gates.source_failed {
                gates.discovery.retry_publication();
                gates.watch.retry_publication();
            }
        }
        result
    }
    fn refresh_inputs_cached(&self, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch owner stopped".into());
        }
        let owner = lock(&self.background_owner, "Read PR input owner")?.clone();
        if let Some(owner) = &owner {
            owner.inputs.probe(Instant::now())?;
        }
        let task_revision = self.committed_tasks().map(|(revision, _)| revision);
        let wall = std::time::SystemTime::from(now);
        let at = Instant::now();
        // A source safety deadline cannot drift when unrelated config writes
        // advance discovery's own validation clock.
        let source_safety = owner
            .as_ref()
            .is_some_and(|owner| owner.safety_due(at, wall));
        let mut safety_index = None;
        if source_safety {
            let token = owner
                .as_ref()
                .unwrap()
                .inputs
                .token(crate::find::watch::Domain::Discovery);
            {
                let mut gates = self.input_gates.lock().unwrap();
                gates.discovery.begin(token, at, wall);
                gates.source_failed = true;
                gates.worker_safety = true;
            }
            safety_index = Some(owner.as_ref().unwrap().refresh_background()?);
            self.poll_worker_jobs_cached()?;
        }
        if let Some(owner) = &owner {
            let gates = self.input_gates.lock().unwrap();
            let discovery = lock(&self.discovery, "Read discovery deadlines")?;
            let time_due = discovery.as_ref().is_none_or(|d| now < d.derived_at)
                || gates.expiry.is_some_and(|expiry| expiry < now)
                || gates.prune_at.is_some_and(|expiry| expiry <= now);
            let local_due = source_safety
                || time_due
                || self.refresh_requested.load(Ordering::SeqCst)
                || self.discovery_dirty.load(Ordering::SeqCst)
                || self.catalog_dirty.load(Ordering::SeqCst)
                || gates.discovery.due(
                    owner.inputs.token(crate::find::watch::Domain::Discovery),
                    at,
                    wall,
                    false,
                )
                || gates.watch.due(
                    owner.inputs.token(crate::find::watch::Domain::WatchFile),
                    at,
                    wall,
                    false,
                );
            let focused = lock(&self.focused, "Read focused PR deadline")?;
            let focus_due = !focused.due.is_empty()
                || focused.deferred.values().any(|deadline| *deadline <= at);
            let pending = !lock(&self.branches_pending, "Read pending PR branches")?.is_empty();
            let snapshot = lock(&self.snapshot, "Read PR work admission")?;
            if !local_due && !focus_due && !pending && !snapshot.watch_dirty && !snapshot.poll_due()
            {
                return gates.error.clone().map_or(Ok(()), Err);
            }
        }
        let mut snapshot = self.try_snapshot()?;
        // Dirty state is authoritative until its next successful save. Otherwise
        // an atomic file read needs no command gate.
        let explicit_refresh = self.refresh_requested.swap(false, Ordering::SeqCst);
        let dirty = self.discovery_dirty.swap(false, Ordering::SeqCst);
        let catalog_dirty = self.catalog_dirty.swap(false, Ordering::SeqCst);
        let rediscover = explicit_refresh || dirty || catalog_dirty;
        let watch_token = owner
            .as_ref()
            .map(|o| o.inputs.token(crate::find::watch::Domain::WatchFile));
        let retry_inputs = owner.as_ref().is_some_and(|o| {
            let gates = self.input_gates.lock().unwrap();
            gates.error.is_some()
                && gates.discovery.due(
                    o.inputs.token(crate::find::watch::Domain::Discovery),
                    at,
                    wall,
                    rediscover,
                )
        });
        let reload_watch = source_safety
            || retry_inputs
            || watch_token.is_none_or(|token| {
                self.input_gates
                    .lock()
                    .unwrap()
                    .watch
                    .due(token, at, wall, explicit_refresh)
            });
        if !snapshot.watch_dirty && reload_watch {
            #[cfg(test)]
            {
                self.input_gates.lock().unwrap().watch_reads += 1;
            }
            if let Some(token) = watch_token {
                self.input_gates
                    .lock()
                    .unwrap()
                    .watch
                    .begin(token, at, wall);
            }
            // An unreadable watch file starts empty, as before, and the next
            // save replaces it. Failing here would stop live PR status for good.
            snapshot.watch = prs::WatchFile::load(&prs::WatchFile::path_in(&self.root));
        }
        if !reload_watch && self.input_gates.lock().unwrap().error.is_some() {
            let gates = self.input_gates.lock().unwrap();
            if watch_token.is_some_and(|token| !gates.watch.clean(token, at, wall)) {
                return Err(gates.error.clone().unwrap());
            }
        }
        let before = snapshot.watch.clone();
        let before_found = snapshot.found.clone();
        let before_plans = snapshot.plans.clone();
        if explicit_refresh {
            for pr in snapshot.watch.prs.values_mut() {
                if !pr.done() {
                    pr.checked_at = None;
                }
            }
            for (stamp, _) in snapshot.branch_reads.values_mut() {
                stamp.clear();
            }
        }
        let mut discovery_cache = lock(&self.discovery, "Access PR discovery")?;
        let mut input_token = owner
            .as_ref()
            .map(|o| o.inputs.token(crate::find::watch::Domain::Discovery));
        let expired = discovery_cache.as_ref().is_some_and(|d| {
            now < d.derived_at
                || self
                    .input_gates
                    .lock()
                    .unwrap()
                    .expiry
                    .is_some_and(|expiry| expiry < now)
        });
        let check_inputs = source_safety
            || if let Some(token) = input_token {
                self.input_gates.lock().unwrap().discovery.due(
                    token,
                    at,
                    wall,
                    rediscover || expired,
                )
            } else {
                rediscover
                    || discovery_cache
                        .as_ref()
                        .is_none_or(|d| d.at.elapsed() >= Duration::from_secs(5))
            };
        if check_inputs {
            if let Some(token) = input_token {
                self.input_gates
                    .lock()
                    .unwrap()
                    .discovery
                    .begin(token, at, wall);
            }
        }
        if !check_inputs {
            if let Some(error) = &self.input_gates.lock().unwrap().error {
                return Err(error.clone());
            }
        }
        let mut next_inputs = None;
        let mut directory_token = None;
        let discovered = if check_inputs {
            self.input_gates.lock().unwrap().source_failed = true;
            #[cfg(test)]
            {
                self.input_gates.lock().unwrap().validation_reads += 1;
            }
            // Each pass still walks metadata until stage 2's watcher. Derivation,
            // facts catch-up, and task parsing are skipped when inputs agree.
            let index = if let Some(index) = safety_index.take() {
                index
            } else if let Some(home) = self.home.as_deref() {
                let index_owner = crate::find::shared_local_index(home);
                if explicit_refresh {
                    index_owner.clear_repo_roots();
                }
                if owner.is_some() && !explicit_refresh && !dirty {
                    index_owner.refresh_background()?
                } else {
                    index_owner.refresh()?
                }
            } else {
                Default::default()
            };
            // The index may publish a changed generation during the source
            // pass. Its dependent token is captured before input validation.
            if let Some(owner) = &owner {
                input_token = Some(owner.inputs.token(crate::find::watch::Domain::Discovery));
            }
            let previous = lock(&self.discovery_inputs, "Read PR transcript inputs")?;
            let transcripts: Vec<_> = previous
                .iter()
                .flat_map(|inputs| inputs.transcripts.keys().cloned())
                .collect();
            directory_token = owner.as_ref().map(|owner| {
                owner
                    .inputs
                    .token(crate::find::watch::Domain::PrDirectories)
            });
            let relist = explicit_refresh
                || previous.is_none()
                || directory_token.is_none()
                || self.input_gates.lock().unwrap().directories != directory_token;
            let (mut inputs, listed) = DiscoveryInputs::read_current(
                &self.root,
                task_revision
                    .is_none()
                    .then_some(self.task_store_path.as_path()),
                task_revision,
                index.generation,
                &transcripts,
                previous.as_ref(),
                relist,
                source_safety,
            )
            .inspect_err(|_| {
                if owner.is_none() {
                    self.discovery_dirty.store(true, Ordering::SeqCst);
                }
                if explicit_refresh && owner.is_none() {
                    self.refresh_requested.store(true, Ordering::SeqCst);
                }
            })?;
            if let Some(owner) = &owner {
                owner
                    .inputs
                    .fallback(crate::find::watch::Domain::Discovery, inputs.fallback);
            }
            #[cfg(test)]
            if listed {
                self.input_gates.lock().unwrap().directory_listings += 1;
            }
            #[cfg(not(test))]
            let _ = listed;
            if owner.is_some() {
                inputs.verify_changed(&self.root, previous.as_ref());
            }
            let unchanged = previous.as_ref() == Some(&inputs);
            drop(previous);
            let expired = expired
                || discovery_cache
                    .as_ref()
                    .is_some_and(|d| discovery_expired(d, &snapshot.index, now));
            if !rediscover && !expired && unchanged && discovery_cache.is_some() {
                self.input_gates.lock().unwrap().directories = directory_token;
                discovery_cache.as_mut().unwrap().at = Instant::now();
                None
            } else {
                match self.discover(&mut snapshot, &index, &mut inputs, now) {
                    Ok(discovered) => {
                        next_inputs = Some(inputs);
                        Some(discovered)
                    }
                    Err(error) => {
                        if owner.is_none() {
                            self.discovery_dirty.store(true, Ordering::SeqCst);
                        }
                        if explicit_refresh && owner.is_none() {
                            self.refresh_requested.store(true, Ordering::SeqCst);
                        }
                        return Err(error);
                    }
                }
            }
        } else {
            None
        };
        if let Some(inputs) = &next_inputs {
            let facts = FactInputs::new(chat_facts::facts_dir(&self.root), inputs.files.clone());
            if !snapshot.fact_inputs.same_walk(&facts) {
                // Sidecar invalidation survives a failed GitHub read.
                lock(&self.snapshot, "Publish chat fact inputs")?.fact_inputs = facts.clone();
                snapshot.fact_inputs = facts;
                self.revision.fetch_add(1, Ordering::Release);
            }
        }
        self.input_gates.lock().unwrap().source_failed = false;
        let discovery = discovered
            .as_ref()
            .or(discovery_cache.as_ref())
            .expect("discovery initialized");
        let branches = &discovery.branches;
        let branch_set: HashSet<_> = branches.iter().map(|(_, b)| b).collect();
        if discovered.is_some() {
            snapshot.branch_reads.retain(|b, _| branch_set.contains(b));
        }
        for id in lock(&self.focused, "Read focused PR schedule")?.take_due(Instant::now()) {
            if let Some(pr) = snapshot.watch.prs.get_mut(&id).filter(|pr| !pr.done()) {
                pr.checked_at = None;
            }
        }
        snapshot.open_prs.clear();
        snapshot.groups.clear();
        snapshot.found.clear();
        let mut client = (self.client)()?;
        let next_branch = {
            // Keep requests outside the published snapshot: a completion while
            // gh is running must survive publication of that older snapshot.
            let mut pending = lock(&self.branches_pending, "Access pending PR branches")?;
            if discovered.is_some() {
                pending.retain(|branch| branch_set.contains(branch));
            }
            if !self.branches_started.swap(true, Ordering::SeqCst) || explicit_refresh {
                for (_, branch) in branches {
                    if !pending.contains(branch) {
                        pending.push_back(branch.clone());
                    }
                }
            }
            pending.pop_front()
        };
        // As in Iced, read one startup/Refresh/completion request per batch.
        // A periodic poll never discovers newly created task branches.
        if let Some(branch) = next_branch {
            let previous = snapshot
                .branch_reads
                .remove(&branch)
                .map(|(_, prs)| prs)
                .unwrap_or_default();
            let found = client.branch_prs(
                &branch.repo,
                &branch.branch,
                prs::account_for(
                    merge_plan::PrKey::new(&branch.repo, 1).owner(),
                    &snapshot.accounts,
                ),
            );
            let found = match found {
                Ok(found) => found,
                Err(error) => {
                    eprintln!("[pr-watch] task PRs: {error}");
                    previous
                }
            };
            snapshot.branch_reads.insert(branch, ("read".into(), found));
        }
        let mut wanted = Vec::new();
        for workspace in &discovery.workspaces {
            let interval = if workspace.active {
                prs::OPEN_INTERVAL
            } else {
                prs::PARKED_INTERVAL
            };
            let mut groups = Vec::new();
            for root in &workspace.roots {
                let mut found = root.found.clone();
                let mut seen: HashSet<_> = found
                    .iter()
                    .map(|pr| (pr.repo.to_ascii_lowercase(), pr.number))
                    .collect();
                for &i in &root.branches {
                    let (origin, branch) = &branches[i];
                    for pr in snapshot
                        .branch_reads
                        .get(branch)
                        .into_iter()
                        .flat_map(|(_, prs)| prs)
                        .filter(|pr| {
                            pr.created_at >= origin.started_at
                                && origin.before.is_none_or(|before| pr.created_at < before)
                        })
                        .map(|found| &found.pr)
                    {
                        if seen.insert((pr.repo.to_ascii_lowercase(), pr.number)) {
                            found.push(pr.clone());
                        }
                    }
                }
                let mut keys: Vec<_> = snapshot
                    .plans
                    .get(&root.id)
                    .into_iter()
                    .flat_map(|p| &p.entries)
                    .map(|e| e.key())
                    .collect();
                let mut key_ids: HashSet<_> = keys
                    .iter()
                    .map(|key| (key.repo.to_ascii_lowercase(), key.number))
                    .collect();
                for pr in &found {
                    if key_ids.insert((pr.repo.to_ascii_lowercase(), pr.number)) {
                        keys.push(pr.key());
                    }
                }
                snapshot.found.insert(root.id.clone(), found);
                if workspace.active {
                    snapshot.open_prs.extend(keys.iter().map(|k| k.id()));
                }
                wanted.extend(keys.iter().cloned().map(|key| (key, interval)));
                let prs = keys
                    .into_iter()
                    .map(|key| {
                        snapshot
                            .watch
                            .prs
                            .get(&key.id())
                            .cloned()
                            .unwrap_or_else(|| prs::WatchedPr::new(key))
                    })
                    .collect();
                groups.push(PullRequestGroup {
                    root: root.id.clone(),
                    title: root.title.clone(),
                    prs,
                });
            }
            snapshot.groups.insert(workspace.key.clone(), groups);
        }
        let wanted_ids: HashSet<_> = wanted.iter().map(|(key, _)| key.id()).collect();
        prune_unlisted(&mut snapshot.watch, &wanted_ids, chrono::Utc::now());
        let result = crate::work::pr_live::poll_reads(
            &mut snapshot.watch,
            wanted,
            &snapshot.accounts,
            &mut *client,
        );
        if let Ok((logins, _)) = &result {
            snapshot.logins.extend(logins.clone());
        }
        snapshot.error = result.as_ref().err().cloned();
        // Prepare persistence outside the command gate. A local acknowledgement
        // arriving during IO rebases the prepared result, never gets overwritten.
        let polled = snapshot.watch.clone();
        let plans = snapshot.plans.clone();
        let saved = loop {
            let current = self.try_snapshot()?;
            snapshot.watch = polled.clone();
            merge_local_watch(&before, &current.watch, &mut snapshot.watch);
            snapshot.plans = if current.plans != before_plans {
                current.plans.clone()
            } else {
                plans.clone()
            };
            let prepared = if result.as_ref().is_ok_and(|(_, changed)| *changed)
                || snapshot.watch_dirty
                || current.watch_dirty
            {
                let path = prs::WatchFile::path_in(&self.root);
                Some(
                    serde_json::to_vec_pretty(&snapshot.watch)
                        .map_err(|e| format!("Encode PR watch: {e}"))
                        .and_then(|bytes| crate::atomic_file::PreparedWrite::new(&path, &bytes)),
                )
            } else {
                None
            };
            let _swap = lock(&self.serial, "Publish PR watch")?;
            let mut published = lock(&self.snapshot, "Access PR snapshot")?;
            if published.watch != current.watch || published.plans != current.plans {
                // Drop locks before discarding/preparing sibling files again.
                drop(published);
                drop(_swap);
                continue;
            }
            let saved = match prepared {
                Some(write) => write.and_then(|p| {
                    p.commit()?;
                    #[cfg(test)]
                    {
                        self.poll_saves.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(())
                }),
                None => Ok(()),
            };
            snapshot.watch_dirty = saved.is_err();
            for pr in snapshot
                .groups
                .values_mut()
                .flatten()
                .flat_map(|g| &mut g.prs)
            {
                if let Some(latest) = snapshot.watch.prs.get(&pr.key.id()) {
                    *pr = latest.clone();
                }
            }
            for (root, found) in &published.found {
                let next = snapshot.found.entry(root.clone()).or_default();
                for pr in found {
                    if before_found
                        .get(root)
                        .is_some_and(|old| old.iter().any(|p| p.key() == pr.key()))
                    {
                        continue;
                    }
                    if !next.iter().any(|p| p.key() == pr.key()) {
                        next.push(pr.clone());
                    }
                }
            }
            *published = snapshot;
            self.revision.fetch_add(1, Ordering::Release);
            break saved;
        };
        if let Some(discovered) = discovered {
            let expiry = discovery_expiry(&discovered, &self.try_snapshot()?.index);
            let mut gates = self.input_gates.lock().unwrap();
            gates.expiry = expiry;
            gates.directories = directory_token;
            drop(gates);
            *discovery_cache = Some(discovered);
            *lock(&self.discovery_inputs, "Publish PR discovery inputs")? = next_inputs;
        }
        // Discovery is reusable even if GitHub or watch persistence failed.
        // The gates below are completed only after successful publication.
        result?;
        saved?;
        self.input_gates.lock().unwrap().prune_at = self.read(|snapshot| {
            snapshot
                .watch
                .prs
                .iter()
                .filter(|(id, _)| !wanted_ids.contains(*id))
                .filter_map(|(_, pr)| {
                    pr.checked_at
                        .as_deref()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                })
                .map(|at| at.with_timezone(&chrono::Utc) + chrono::Duration::days(30))
                .min()
        });
        if check_inputs {
            if let Some(token) = input_token {
                self.input_gates.lock().unwrap().discovery.complete(token);
            }
        }
        if reload_watch {
            if let Some(token) = watch_token {
                self.input_gates.lock().unwrap().watch.complete(token);
            }
        }
        if owner.as_ref().is_some_and(|owner| owner.pending()) {
            self.input_gates
                .lock()
                .unwrap()
                .discovery
                .retry_publication();
        }
        Ok(())
    }
    fn discover(
        &self,
        snapshot: &mut Snapshot,
        index: &crate::find::IndexSnapshot,
        inputs: &mut DiscoveryInputs,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::work::pr_discovery::Discovery, String> {
        let workers = lock(&self.worker_serial, "Serialize worker PR inputs")?;
        let (admit_workers, worker_token) = if inputs.task_revision.is_some() {
            (false, None)
        } else {
            self.admit_workers()?
        };
        let _workers = if admit_workers {
            Some(workers)
        } else {
            drop(workers);
            None
        };
        let catalog = self
            .read_catalog()
            .map_err(|e| format!("PR workspaces: {e:#}"))?;
        let store = self.read_task_inputs()?;
        let workspaces: Vec<_> = catalog
            .workspaces
            .into_iter()
            .chain(catalog.closed)
            .collect();
        let links = chat_links(&workspaces, &store);
        let owned = owned_chats(&workspaces);
        // Capture before catch-up so a concurrent subagent write stays pending
        // for the next pass, rather than being acknowledged without a scan.
        let mut captured = std::mem::take(&mut inputs.transcripts);
        inputs.transcripts = index
            .entries
            .iter()
            .filter(|entry| {
                entry.backend == crate::chats::ChatBackend::Claude && owned.contains(&entry.id)
            })
            .map(|entry| {
                let key = captured
                    .remove(&entry.path)
                    .map(Ok)
                    .unwrap_or_else(|| chat_facts::runtime::transcript_inputs(&entry.path));
                key.map(|inputs| (entry.path.clone(), inputs))
            })
            .collect::<Result<_, _>>()?;
        inputs.fallback |= inputs.transcripts.values().any(|inputs| inputs.1);
        if let Some(owner) = lock(&self.background_owner, "Record PR input coverage")?.as_ref() {
            owner
                .inputs
                .fallback(crate::find::watch::Domain::Discovery, inputs.fallback);
        }
        if admit_workers {
            if let Some(home) = &self.home {
                self.scan_workers(&store, &workspaces, home, now);
            }
            self.complete_workers(worker_token);
        }
        snapshot.index = Arc::new(read_pr_index(
            &self.root,
            &workspaces,
            &links,
            self.home.as_deref(),
            &index.entries,
            &inputs.transcripts,
        )?);
        if let Some(home) = &self.home {
            self.find.publish(
                snapshot.index.clone(),
                index,
                home,
                &workspaces,
                &links,
                store.tasks(),
            );
        }
        snapshot.links = links;
        snapshot.plans = merge_plan::load_plans(&merge_plan::plans_dir(&self.root));
        snapshot.accounts = read_accounts(&self.root)?;
        let uid_to_chat = workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .filter_map(|t| Some((t.session_uid.clone()?, t.chat_session_id.clone()?)))
            .collect();
        let branches = crate::work::pr_discovery::task_branches(&store, now, &uid_to_chat);
        Ok(crate::work::pr_discovery::discover_roots(
            &workspaces,
            &snapshot.index,
            &snapshot.links,
            &chat_facts::facts_dir(&self.root),
            branches,
            layout_key,
            now,
        ))
    }
    fn publish_watch(&self, snapshot: Snapshot) -> Result<(), String> {
        let mut current = lock(&self.snapshot, "Publish PR watch command")?;
        current.watch = snapshot.watch;
        current.watch_dirty = snapshot.watch_dirty;
        current.plans = snapshot.plans;
        let watch = current.watch.clone();
        for pr in current
            .groups
            .values_mut()
            .flatten()
            .flat_map(|g| &mut g.prs)
        {
            if let Some(saved) = watch.prs.get(&pr.key.id()) {
                *pr = saved.clone();
            }
        }
        self.revision.fetch_add(1, Ordering::Release);
        Ok(())
    }
    fn save_publish_watch(&self, mut snapshot: Snapshot) -> Result<(), String> {
        let saved = snapshot.save_watch(&prs::WatchFile::path_in(&self.root));
        // Retain the dirty local edit for retry even when persistence failed.
        self.publish_watch(snapshot)?;
        saved
    }
    pub fn confirm(
        &self,
        guard: &Guard,
        confirm: &mut crate::work::pr_actions::PrActionConfirm,
    ) -> Result<String, String> {
        self.execute(guard, confirm, &mut *(self.client)()?)
    }
    pub fn execute(
        &self,
        guard: &Guard,
        confirm: &mut crate::work::pr_actions::PrActionConfirm,
        github: &mut (impl Github + ?Sized),
    ) -> Result<String, String> {
        let reservation = lock(&self.action_serial, "Reserve PR action")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        if uuid::Uuid::parse_str(&confirm.action_id).is_err() {
            return Err("PR confirmation needs a stable action id; reopen the confirmation".into());
        }
        let path = self.root.join("pr-actions.json");
        let mut receipts: BTreeMap<String, ActionReceipt> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("Read PR action receipts: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("Read PR action receipts: {e}")),
        };
        let request = serde_json::json!((
            guard,
            &confirm.key,
            confirm.kind,
            confirm.method,
            &confirm.account
        ));
        if let Some(receipt) = receipts.get(&confirm.action_id) {
            if receipt.request != request {
                return Err("PR action id was already used for a different confirmation".into());
            }
            return receipt.result.clone().unwrap_or_else(|| {
                Err(
                    "PR action outcome is unknown; inspect GitHub before starting another action"
                        .into(),
                )
            });
        }
        let run = crate::work::pr_actions::RunPrAction {
            action: confirm.action(),
            key: confirm.key.clone(),
            account: confirm.account.clone(),
        };
        self.services
            .pr_action(&run)
            .map_err(|e| e.notice().to_string())?;
        if prs::account_for(confirm.key.owner(), &read_accounts(&self.root)?) != confirm.account {
            return Err("Account mapping changed; refresh and reopen".into());
        }
        // A crash after GitHub accepts must never replay the write. An interrupted
        // reservation is uncertain and requires inspection, rather than resubmission.
        receipts.insert(
            confirm.action_id.clone(),
            ActionReceipt {
                request: request.clone(),
                result: None,
            },
        );
        merge_plan::write_atomically(
            &path,
            &serde_json::to_vec_pretty(&receipts)
                .map_err(|e| format!("Encode PR action receipts: {e}"))?,
        )?;
        drop(reservation);
        let result = guard.execute(confirm, github);
        let completion = lock(&self.action_serial, "Record PR action")?;
        // Other confirmations may have reserved/completed during the network call.
        let mut receipts: BTreeMap<String, ActionReceipt> = serde_json::from_slice(
            &std::fs::read(&path).map_err(|e| format!("Read PR action receipts: {e}"))?,
        )
        .map_err(|e| format!("Read PR action receipts: {e}"))?;
        let receipt = receipts
            .get_mut(&confirm.action_id)
            .ok_or("PR action reservation disappeared; inspect GitHub before retrying")?;
        if receipt.request != request {
            return Err("PR action reservation changed; inspect GitHub before retrying".into());
        }
        receipt.result = Some(result.clone());
        merge_plan::write_atomically(
            &path,
            &serde_json::to_vec_pretty(&receipts)
                .map_err(|e| format!("Encode PR action receipts: {e}"))?,
        )?;
        drop(completion);
        // An action success or failure requests the next read, like Iced.
        // Read the whole saved document even if startup's first poll failed.
        let _write = lock(&self.serial, "Save action PR watch")?;
        let mut snapshot = self.try_snapshot()?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
        if let Some(pr) = snapshot.watch.prs.get_mut(&confirm.key.id()) {
            pr.checked_at = None;
        }
        self.save_publish_watch(snapshot)?;
        // This request survives even when checked_at was already None in the
        // refresh's starting snapshot, so an older poll cannot consume it.
        lock(&self.focused, "Refresh action PR")?
            .due
            .insert(confirm.key.id());
        self.wake.notify_one();
        result
    }
    pub fn local_control(
        &self,
        control: crate::work::pr_actions::LocalControl,
    ) -> Result<(), String> {
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let mut snapshot = self.try_snapshot()?;
        let path = prs::WatchFile::path_in(&self.root);
        if snapshot.watch_dirty {
            snapshot.save_watch(&path)?;
        }
        control.save(&self.root, &chat_facts::runtime::now_stamp())?;
        snapshot.reload_watch(&path)?;
        snapshot.plans = merge_plan::load_plans(&merge_plan::plans_dir(&self.root));
        self.publish_watch(snapshot)?;
        self.wake();
        Ok(())
    }
    /// A finished worker requests its own branch again, as Iced does.
    pub fn request_task_branch(&self, branch: &crate::work::pr_discovery::TaskBranch) {
        let Ok(mut snapshot) = lock(&self.snapshot, "Access PR snapshot") else {
            return;
        };
        if let Some((stamp, _)) = snapshot.branch_reads.get_mut(branch) {
            stamp.clear();
        }
        drop(snapshot);
        let Ok(mut pending) = lock(&self.branches_pending, "Access pending PR branches") else {
            return;
        };
        pending.retain(|queued| queued != branch);
        pending.push_front(branch.clone());
        self.wake();
    }
    pub fn wake(&self) {
        self.discovery_dirty.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }
    pub fn row_opened(&self, id: String, now: Instant) {
        let Ok(mut focused) = lock(&self.focused, "Request focused PR refresh") else {
            return;
        };
        focused.request([id].into(), now);
        self.wake();
    }
    pub fn window_focused(&self, now: Instant) {
        let Ok(mut focused) = lock(&self.focused, "Request focused PR refresh") else {
            return;
        };
        focused.request(self.read(|s| s.open_prs.clone()), now);
        self.wake();
    }
    pub fn poll_worker_jobs(&self) -> Result<(), String> {
        self.read_cache.scope(|| self.poll_worker_jobs_cached())
    }
    fn poll_worker_jobs_cached(&self) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR worker owner stopped".into());
        }
        if self.task_inputs.lock().unwrap().is_some() {
            return self.scan_committed_workers();
        }
        let owner = lock(&self.background_owner, "Read worker input owner")?.clone();
        if let Some(owner) = &owner {
            owner.inputs.probe(Instant::now())?;
        }
        let _workers = lock(&self.worker_serial, "Serialize worker PR inputs")?;
        let (admit, token) = self.admit_workers()?;
        if !admit {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.input_gates.lock().unwrap().worker_reads += 1;
        }
        let catalog = self.read_catalog().map_err(|e| e.to_string())?;
        let store = crate::tasks::TaskStore::load_shared(&self.task_store_path)
            .map_err(|e| e.to_string())?;
        let all: Vec<_> = catalog
            .workspaces
            .into_iter()
            .chain(catalog.closed)
            .collect();
        if self
            .home
            .as_ref()
            .is_some_and(|home| self.scan_workers(&store, &all, home, chrono::Utc::now()))
        {
            self.wake();
        }
        self.complete_workers(token);
        Ok(())
    }
    fn scan_committed_workers(&self) -> Result<(), String> {
        let Some(home) = self.home.as_deref() else {
            return Ok(());
        };
        let _workers = lock(&self.worker_serial, "Serialize worker PR inputs")?;
        let dirty = self
            .task_inputs
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|inputs| inputs.scan_all || !inputs.pending_workers.is_empty());
        if !dirty {
            return Ok(());
        }
        let catalog = self.read_catalog()?;
        let uid_to_chat: HashMap<_, _> = catalog
            .workspaces
            .iter()
            .chain(&catalog.closed)
            .flat_map(|workspace| &workspace.tabs)
            .filter_map(|tab| Some((tab.session_uid.clone()?, tab.chat_session_id.clone()?)))
            .collect();
        if self.run_worker_scans(home, |scans| {
            let mut state = self.task_inputs.lock().unwrap();
            let inputs = state.as_mut().expect("agent task inputs");
            let all = std::mem::take(&mut inputs.scan_all);
            let pending = std::mem::take(&mut inputs.pending_workers);
            let rows = inputs.store.delegations();
            let affected = if all { None } else { Some(pending) };
            let now = chrono::Utc::now();
            let parent = |uid: &str| uid_to_chat.get(uid).cloned().or_else(|| inputs.parent(uid));
            match affected {
                Some(rows_to_check) => scans.take_due_from(
                    rows_to_check.iter().map(|index| &rows[*index]),
                    |id| inputs.task(id),
                    parent,
                    now,
                ),
                None => scans.take_due_from(rows.iter(), |id| inputs.task(id), parent, now),
            }
        }) {
            self.wake();
        }
        Ok(())
    }

    fn admit_workers(&self) -> Result<(bool, Option<WorkerAdmission>), String> {
        let owner = lock(&self.background_owner, "Read worker input owner")?.clone();
        let Some(owner) = owner else {
            return Ok((true, None));
        };
        let token = owner.inputs.token(crate::find::watch::Domain::Workers);
        let mut gates = lock(&self.input_gates, "Admit worker inputs")?;
        let at = Instant::now();
        let wall = std::time::SystemTime::now();
        let explicit = self.worker_requested.swap(false, Ordering::SeqCst);
        let safety = std::mem::take(&mut gates.worker_safety);
        if !gates.workers.due(token, at, wall, explicit || safety) {
            return Ok((false, None));
        }
        gates.workers.begin(token, at, wall);
        drop(gates);
        let input = crate::file_read_cache::stamp(&self.task_store_path).map_err(|e| {
            format!(
                "Stat worker PR input {}: {e}",
                self.task_store_path.display()
            )
        })?;
        let mut gates = lock(&self.input_gates, "Validate worker inputs")?;
        if !explicit && gates.worker_input.as_ref() == Some(&input) {
            gates.workers.complete(token);
            return Ok((false, None));
        }
        Ok((true, Some(WorkerAdmission { token, input })))
    }
    fn complete_workers(&self, admission: Option<WorkerAdmission>) {
        if let Some(admission) = admission {
            let mut gates = self.input_gates.lock().unwrap();
            gates.workers.complete(admission.token);
            gates.worker_input = Some(admission.input);
        }
    }
    fn scan_workers(
        &self,
        store: &crate::tasks::TaskStore,
        workspaces: &[crate::workspace_config::WorkspaceConfig],
        home: &std::path::Path,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let mut uid_to_chat: HashMap<_, _> = workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .filter_map(|t| Some((t.session_uid.clone()?, t.chat_session_id.clone()?)))
            .collect();
        for d in store.delegations() {
            if let Some(chat) = &d.parent.chat_session_id {
                uid_to_chat
                    .entry(d.parent.session_uid.clone())
                    .or_insert_with(|| chat.clone());
            }
        }
        self.run_worker_scans(home, |scans| {
            scans.take_due(store.delegations(), store.tasks(), &uid_to_chat, now)
        })
    }

    fn run_worker_scans(
        &self,
        home: &std::path::Path,
        select: impl FnOnce(&mut crate::worker_prs::Scans) -> Vec<crate::worker_prs::Scan>,
    ) -> bool {
        let mut scans = match self.worker_scans.try_lock() {
            Ok(scans) => scans,
            Err(std::sync::TryLockError::WouldBlock) => return false,
            Err(std::sync::TryLockError::Poisoned(_)) => {
                self.publish_error("Scan worker PRs: lock poisoned".into());
                return false;
            }
        };
        if self.stopped.load(Ordering::SeqCst) {
            return false;
        }
        let due = select(&mut scans);
        let due = due
            .into_iter()
            .filter(|scan| {
                let Some(parent) = scan.parent_chat() else {
                    return true;
                };
                let result = (|| -> Result<(), String> {
                    let dir = chat_facts::facts_dir(&self.root);
                    if chat_facts::record_worker_prs(&dir, parent, &[])?.is_some() {
                        return Ok(());
                    }
                    // Hosted coordinators may not have flushed observations yet.
                    // Use the live writer's lock and never replace existing facts.
                    let path =
                        chat_facts::facts_path(&dir, crate::chats::ChatBackend::Claude, parent)?;
                    let facts_lock = chat_facts::runtime::facts_write_lock(&path);
                    let _held = facts_lock
                        .lock()
                        .map_err(|_| "parent facts lock poisoned")?;
                    if chat_facts::load_facts(&path)?.is_none() {
                        chat_facts::write_facts(&path, &chat_facts::ChatFacts::default())?;
                        // PR-only facts have not scanned the transcript. Its
                        // catch-up compares mtimes, just like workspace PR catch-up.
                        std::fs::File::options()
                            .write(true)
                            .open(&path)
                            .and_then(|file| file.set_modified(std::time::SystemTime::UNIX_EPOCH))
                            .map_err(|error| {
                                format!(
                                    "cannot backdate {} modification time: {error}",
                                    path.display()
                                )
                            })?;
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    eprintln!("[worker-prs] establish parent {parent}: {error}");
                    return false;
                }
                true
            })
            .collect();
        let recorded = crate::worker_prs::run(due, &self.root, home);
        scans.running = false;
        // The next index/facts read incorporates newly recorded parent PRs.
        !recorded.is_empty()
    }
    pub fn mark_told(&self, items: &[(String, String)]) -> Result<(), String> {
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut snapshot = {
            let current = lock(&self.snapshot, "Read PR deliveries")?;
            Snapshot {
                watch: current.watch.clone(),
                plans: current.plans.clone(),
                watch_dirty: current.watch_dirty,
                ..Default::default()
            }
        };
        if !snapshot.watch_dirty {
            snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
        }
        for (pr, news) in items {
            if let Some(item) = snapshot
                .watch
                .prs
                .get_mut(pr)
                .and_then(|pr| pr.news.iter_mut().find(|n| n.key == *news))
            {
                item.told = true;
            }
        }
        self.save_publish_watch(snapshot)?;
        Ok(())
    }
    pub fn request_refresh(&self) {
        self.refresh_requested.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }
    pub fn note_live_prs(&self, chat: &str, prs: &[PrRef]) -> Result<(), String> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let dir = chat_facts::facts_dir(&self.root);
        let path = chat_facts::facts_path(&dir, crate::chats::ChatBackend::Claude, chat)?;
        let facts_lock = chat_facts::runtime::facts_write_lock(&path);
        let _facts = facts_lock.lock().map_err(|_| "PR facts lock poisoned")?;
        let mut facts = chat_facts::load_facts(&path)?.unwrap_or_default();
        for pr in prs {
            facts.add_pr(pr.clone());
            if !facts.live_created_prs.contains(&pr.key().id()) {
                facts.live_created_prs.push(pr.key().id());
            }
        }
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Save PR facts {}: {e}", dir.display()))?;
        let bytes =
            serde_json::to_vec_pretty(&facts).map_err(|e| format!("Encode PR facts: {e}"))?;
        merge_plan::write_atomically(&path, &bytes)?;
        let mut snapshot = lock(&self.snapshot, "Access PR snapshot")?;
        let root = chat_facts::root_chat_of(&snapshot.index, chat, || snapshot.links.clone());
        let found = snapshot.found.entry(root).or_default();
        for pr in prs {
            if !found.iter().any(|p| p.key().id() == pr.key().id()) {
                found.push(pr.clone());
            }
        }
        self.wake();
        Ok(())
    }
    pub fn review(&self, key: &merge_plan::PrKey) -> Result<(), String> {
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let mut snapshot = self.try_snapshot()?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
        if crate::work::pr_actions::take_unseen_comments(&mut snapshot.watch, key) {
            self.save_publish_watch(snapshot)
        } else {
            self.publish_watch(snapshot)
        }
    }
    fn current_tree(&self, links: &[chat_facts::ChildLink]) -> Vec<crate::chats::ChatIndexEntry> {
        let mut index =
            chat_facts::saved_facts_index(&chat_facts::facts_dir(&self.root), links, |m| {
                eprintln!("{m}")
            });
        chat_facts::resolve_tree(&mut index, links);
        index
    }
    pub fn root_chat(&self, conversation: &str, links: &[chat_facts::ChildLink]) -> String {
        chat_facts::root_chat_of(&self.current_tree(links), conversation, || links.to_vec())
    }
    /// The runtime joins both polling loops before releasing task ownership.
    pub fn finish(&self) -> Result<(), String> {
        self.stop_requests();
        let owner = lock(&self.background_owner, "Stop PR input owner")?.take();
        let stopped = owner.map_or(Ok(()), |owner| owner.release_background());
        let _ingress = self
            .ingress
            .write()
            .map_err(|_| "PR ingress lock poisoned")?;
        let _refresh = lock(&self.refresh_serial, "Finish PR refresh")?;
        let _workers = lock(&self.worker_serial, "Finish worker PR inputs")?;
        let _action = lock(&self.action_serial, "Finish PR actions")?;
        let _serial = lock(&self.serial, "Finish PR watch")?;
        stopped
    }

    pub fn stop_requests(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
        self.worker_wake.notify_waiters();
    }
    pub fn merge_plan(
        &self,
        conversation: &str,
        links: &[chat_facts::ChildLink],
    ) -> serde_json::Value {
        let mut snapshot = self.snapshot();
        snapshot.links = links.to_vec();
        snapshot.index = Arc::new(self.current_tree(links));
        let root =
            chat_facts::root_chat_of(&snapshot.index, conversation, || snapshot.links.clone());
        let saved = chat_facts::load_root_prs(
            &chat_facts::facts_dir(&self.root),
            &snapshot.index,
            &snapshot.links,
            &root,
            |m| eprintln!("{m}"),
        );
        let found = chat_facts::root_prs(
            &snapshot.index,
            &root,
            saved
                .iter()
                .chain(snapshot.found.get(&root).into_iter().flatten()),
        );
        let plans = merge_plan::load_plans(&merge_plan::plans_dir(&self.root));
        if !snapshot.watch_dirty {
            snapshot.watch = prs::WatchFile::load(&prs::WatchFile::path_in(&self.root));
        }
        prs::merge_plan_value(&root, plans.get(&root), &snapshot.watch, found)
    }
}
// Refresh owns remote observations; commands own local acknowledgement fields.
// Rebase just the fields changed since the read, preserving new remote news.
fn merge_local_watch(before: &prs::WatchFile, current: &prs::WatchFile, next: &mut prs::WatchFile) {
    for (id, local) in &current.prs {
        let Some(base) = before.prs.get(id) else {
            next.prs.entry(id.clone()).or_insert_with(|| local.clone());
            continue;
        };
        if local == base {
            continue;
        }
        let Some(fresh) = next.prs.get_mut(id) else {
            continue;
        };
        if local.checked_at != base.checked_at {
            fresh.checked_at = local.checked_at.clone();
        }
        if local.unseen_comments != base.unseen_comments {
            fresh.unseen_comments = fresh
                .unseen_comments
                .saturating_sub(base.unseen_comments)
                .saturating_add(local.unseen_comments);
        }
        for item in &mut fresh.news {
            if let Some(changed) = local.news.iter().find(|n| n.key == item.key) {
                let old = base.news.iter().find(|n| n.key == item.key);
                if old.is_none_or(|n| n.told != changed.told) {
                    item.told = changed.told;
                }
                if old.is_none_or(|n| n.dismissed != changed.dismissed) {
                    item.dismissed = changed.dismissed;
                }
            }
        }
    }
}

pub fn read_accounts(root: &std::path::Path) -> Result<BTreeMap<String, String>, String> {
    let path = root.join("github-accounts.json");
    crate::file_read_cache::read(&path, || match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("Read {}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(format!("Read {}: {e}", path.display())),
    })
}

#[derive(Default)]
struct FocusRefreshes {
    last: HashMap<String, Instant>,
    deferred: HashMap<String, Instant>,
    due: HashSet<String>,
}
impl FocusRefreshes {
    fn delay(&self, now: Instant) -> Duration {
        self.deferred
            .values()
            .map(|at| at.saturating_duration_since(now))
            .min()
            .unwrap_or(Duration::from_secs(5))
            .min(Duration::from_secs(5))
    }
    fn request(&mut self, ids: HashSet<String>, now: Instant) {
        for id in ids {
            if let Some(at) = self
                .last
                .get(&id)
                .copied()
                .filter(|at| now < *at + Duration::from_secs(10))
            {
                self.deferred
                    .entry(id)
                    .or_insert(at + Duration::from_secs(10));
                continue;
            }
            self.last.insert(id.clone(), now);
            self.due.insert(id);
        }
    }
    fn take_due(&mut self, now: Instant) -> HashSet<String> {
        let due: Vec<_> = self
            .deferred
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            self.deferred.remove(&id);
            self.last.insert(id.clone(), now);
            self.due.insert(id);
        }
        std::mem::take(&mut self.due)
    }
}

#[cfg(any(feature = "agent-host", test))]
pub struct Tell {
    pub root: String,
    pub prompt: String,
    pub items: Vec<(String, String)>,
}
#[cfg(any(feature = "agent-host", test))]
pub(super) fn auto_tells(
    snapshot: &Snapshot,
    eligible: &HashSet<String>,
    reserved: &HashSet<(&str, &str)>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Tell> {
    let mut seen = HashSet::new();
    let mut due: HashMap<String, Vec<(String, String, String, String)>> = HashMap::new();
    for group in snapshot.groups.values().flatten() {
        for watched in &group.prs {
            let Some(watched) = snapshot.watch.prs.get(&watched.key.id()) else {
                continue;
            };
            let id = watched.key.id();
            for item in &watched.news {
                if reserved.contains(&(id.as_str(), item.key.as_str()))
                    || !prs::auto_tell_due(watched, item, now)
                    || !seen.insert((id.clone(), item.key.clone()))
                {
                    continue;
                }
                let (title, url) = watched
                    .snapshot
                    .core
                    .as_ref()
                    .map(|c| (c.title.as_str(), c.url.as_str()))
                    .unwrap_or_default();
                let title = if title.is_empty() {
                    String::new()
                } else {
                    format!(" \"{}\"", crate::work::summary::shorten(title, 80))
                };
                let url = if url.is_empty() {
                    watched.key.url()
                } else {
                    url.to_string()
                };
                due.entry(group.root.clone()).or_default().push((
                    item.at.clone(),
                    id.clone(),
                    item.key.clone(),
                    format!(
                        "GitTerm PR watch: {}{title}: {}. {url}",
                        watched.key.label(),
                        item.text
                    ),
                ));
            }
        }
    }
    due.into_iter()
        .filter(|(root, _)| eligible.contains(root))
        .flat_map(|(root, mut items)| {
            items.sort_by(|a, b| a.0.cmp(&b.0));
            items.into_iter().map(move |(_, pr, key, line)| Tell {
                root: root.clone(),
                prompt: crate::delegations::from_gitterm(&line),
                items: vec![(pr, key)],
            })
        })
        .collect()
}

fn prune_unlisted(
    watch: &mut prs::WatchFile,
    listed: &HashSet<String>,
    now: chrono::DateTime<chrono::Utc>,
) {
    watch.prs.retain(|id, watched| {
        listed.contains(id)
            || watched
                .checked_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .and_then(|at| now.signed_duration_since(at).to_std().ok())
                .is_none_or(|age| age < Duration::from_secs(30 * 24 * 3600))
    });
}

fn lock<'a, T>(
    mutex: &'a Mutex<T>,
    operation: &str,
) -> Result<std::sync::MutexGuard<'a, T>, String> {
    mutex
        .lock()
        .map_err(|_| format!("{operation}: lock poisoned"))
}
struct Catalog {
    workspaces: Vec<crate::workspace_config::WorkspaceConfig>,
    closed: Vec<crate::workspace_config::WorkspaceConfig>,
}
pub fn layout_key(w: &crate::workspace_config::WorkspaceConfig) -> String {
    let identity = serde_json::to_string(&(&w.name, &w.dir, &w.location)).expect("string identity");
    let mut hash = 0xcbf29ce484222325u64;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("workspace-{hash:016x}")
}
fn chat_links(
    workspaces: &[crate::workspace_config::WorkspaceConfig],
    store: &crate::tasks::TaskStore,
) -> Vec<crate::chat_facts::ChildLink> {
    let mut uid_to_chat: std::collections::HashMap<String, String> = workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .filter_map(|t| Some((t.session_uid.clone()?, t.chat_session_id.clone()?)))
        .collect();
    for delegation in store.delegations() {
        if let Some(chat) = &delegation.parent.chat_session_id {
            uid_to_chat
                .entry(delegation.parent.session_uid.clone())
                .or_insert_with(|| chat.clone());
        }
    }
    crate::chat_facts::runtime::store_links(store.delegations(), store.tasks(), &uid_to_chat)
}

fn owned_chats(workspaces: &[crate::workspace_config::WorkspaceConfig]) -> HashSet<String> {
    workspaces
        .iter()
        .filter(|w| {
            !w.is_legacy_remote()
                && !matches!(
                    w.location,
                    Some(crate::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
                )
        })
        .flat_map(|w| w.chats.iter().cloned())
        .collect()
}

fn read_pr_index(
    config: &std::path::Path,
    workspaces: &[crate::workspace_config::WorkspaceConfig],
    links: &[chat_facts::ChildLink],
    home: Option<&std::path::Path>,
    index: &[crate::chats::ChatIndexEntry],
    inputs: &BTreeMap<PathBuf, chat_facts::runtime::TranscriptInputs>,
) -> Result<Vec<crate::chats::ChatIndexEntry>, String> {
    let mut entries = index.to_vec();
    let owned = owned_chats(workspaces);
    // The agent owns catch-up too, including app pane transcripts. Live fact
    // writes and catch-up use the same per-chat lock in chat_facts::runtime.
    chat_facts::runtime::catch_up_workspace_prs_with_inputs(
        &entries,
        &owned,
        &HashSet::new(),
        &chat_facts::facts_dir(config),
        home,
        inputs,
    )?;
    chat_facts::attach_facts(&mut entries, &chat_facts::facts_dir(config));
    let mut ids: HashSet<_> = entries.iter().map(|e| e.id.clone()).collect();
    for saved in
        chat_facts::saved_facts_index(&chat_facts::facts_dir(config), links, |m| eprintln!("{m}"))
    {
        if ids.insert(saved.id.clone()) {
            entries.push(saved);
        }
    }
    chat_facts::resolve_tree(&mut entries, links);
    Ok(entries)
}

// JSON object keys cannot represent the active-account None key.
mod login_pairs {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        value: &BTreeMap<Option<String>, String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&value.iter().collect::<Vec<_>>(), serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<Option<String>, String>, D::Error> {
        let pairs: Vec<(Option<String>, String)> = serde::Deserialize::deserialize(deserializer)?;
        Ok(pairs.into_iter().collect())
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
pub enum Command {
    Refresh,
    Wake,
    WorkerScan,
    RowOpened(String),
    WindowFocused,
    TaskBranch(crate::work::pr_discovery::TaskBranch),
    Control(crate::work::pr_actions::LocalControl),
    Note {
        chat: String,
        prs: Vec<PrRef>,
    },
    Review(merge_plan::PrKey),
    Confirm {
        guard: Box<Guard>,
        confirm: crate::work::pr_actions::PrActionConfirm,
    },
    FlushFacts {
        chat: String,
        pending: Box<chat_facts::runtime::RawFacts>,
        children: Vec<chat_facts::ChatChild>,
        transcript: Option<PathBuf>,
        home: Option<PathBuf>,
        repos: Vec<PathBuf>,
    },
}
impl LivePrs {
    /// Run only on a blocking worker. Finish waits on ingress before the
    /// task host can release the facts writer's lease.
    #[cfg(any(feature = "agent-host", test))]
    pub fn index_older_chats(
        &self,
        mut hosted: HashSet<String>,
    ) -> Result<chat_facts::runtime::BackfillReport, String> {
        use crate::{
            chat::types::AgentBackend, chat_facts::runtime as facts, chats::ChatBackend,
            remote::config::WorkspaceLocationConfig,
        };
        let _ingress = self
            .ingress
            .read()
            .map_err(|_| "PR ingress lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let _backfill = self
            .backfill_serial
            .try_lock()
            .map_err(|error| match error {
                std::sync::TryLockError::WouldBlock => "Older chats are already being indexed",
                std::sync::TryLockError::Poisoned(_) => "Chat backfill lock poisoned",
            })?;
        let home = self
            .home
            .as_deref()
            .ok_or("Cannot locate local transcript source")?;
        let source = self
            .catalog_source
            .as_ref()
            .ok_or("workspace catalog unavailable")?;
        let mut file = source()?;
        Arc::make_mut(&mut file).normalize_repos();
        let local = |location: Option<&WorkspaceLocationConfig>| {
            location.is_none_or(|loc| matches!(loc, WorkspaceLocationConfig::Local { .. }))
        };
        hosted.extend(
            file.workspaces
                .iter()
                .filter(|w| w.active && !w.is_legacy_remote() && local(w.location.as_ref()))
                .flat_map(|w| &w.tabs)
                .filter(|t| {
                    t.tab_kind.as_deref() == Some("agent")
                        && t.agent_config
                            .as_ref()
                            .is_some_and(|c| c.backend() == AgentBackend::Claude)
                })
                .filter_map(|t| t.chat_session_id.clone()),
        );
        let store = self.read_task_inputs()?;
        let links = chat_links(&file.workspaces, &store);
        let repos: Vec<_> = file
            .repos
            .iter()
            .filter(|r| local(r.location.as_ref()))
            .map(|r| PathBuf::from(&r.dir))
            .collect();
        let index = crate::find::shared_local_index(home).refresh()?;
        let targets = index
            .entries
            .iter()
            .filter(|e| e.backend == ChatBackend::Claude)
            .map(|e| facts::BackfillTarget {
                id: e.id.clone(),
                path: e.path.clone(),
                mtime: e.mtime,
            })
            .collect();
        let report = facts::backfill_claude(
            targets,
            &facts::facts_dir(&self.root),
            &hosted,
            &links,
            facts::BACKFILL_BATCH,
            facts::FactPaths {
                home: Some(home),
                repos: &repos,
            },
        );
        if report.scanned > 0 {
            self.find.reset_after_backfill();
            self.wake();
        }
        Ok(report)
    }

    pub fn command(&self, command: Command) -> Result<serde_json::Value, String> {
        let _ingress = self
            .ingress
            .read()
            .map_err(|_| "PR ingress lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }

        match command {
            Command::Refresh => self.request_refresh(),
            Command::Wake => self.wake(),
            Command::WorkerScan => self.poll_worker_jobs()?,
            Command::RowOpened(id) => self.row_opened(id, Instant::now()),
            Command::WindowFocused => self.window_focused(Instant::now()),
            Command::TaskBranch(branch) => self.request_task_branch(&branch),
            Command::Control(control) => self.local_control(control)?,
            Command::Note { chat, prs } => self.note_live_prs(&chat, &prs)?,
            Command::Review(key) => self.review(&key)?,
            Command::Confirm { guard, mut confirm } => {
                return self
                    .confirm(&guard, &mut confirm)
                    .map(serde_json::Value::String)
            }
            Command::FlushFacts {
                chat,
                pending,
                children,
                transcript,
                home,
                repos,
            } => {
                if self.stopped.load(Ordering::SeqCst) {
                    return Err("PR watch is shutting down".into());
                }
                chat_facts::runtime::flush_live(
                    &chat_facts::facts_dir(&self.root),
                    crate::chats::ChatBackend::Claude,
                    &chat,
                    *pending,
                    children,
                    transcript.as_deref(),
                    chat_facts::runtime::FactPaths {
                        home: home.as_deref(),
                        repos: &repos,
                    },
                )?;
                self.wake();
            }
        }
        Ok(serde_json::json!({"ok": true}))
    }
}

#[cfg(test)]
#[path = "pr_watch_tests.rs"]
pub(crate) mod tests;
