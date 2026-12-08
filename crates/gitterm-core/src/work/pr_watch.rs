//! Agent-owned PR watch. Polling and row reducers retain the desktop schedules and files.
use crate::{
    chat_facts,
    merge_plan::{self, PrRef},
    prs,
    work::pr_live::{Github, Guard},
};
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
    pub index: Vec<crate::chats::ChatIndexEntry>,
    pub links: Vec<chat_facts::ChildLink>,
    pub error: Option<String>,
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
    read_cache: Arc<crate::file_read_cache::ReadCache>,
    pub root: PathBuf,
    pub services: Arc<crate::preview::service::ServiceContext>,
    snapshot: Arc<Mutex<Snapshot>>,
    // Refreshes serialize only with each other, never with ingress.
    refresh_serial: Arc<Mutex<()>>,
    ingress: Arc<RwLock<()>>,
    pub(crate) serial: Arc<Mutex<()>>,
    action_serial: Arc<Mutex<()>>,
    discovery: Arc<Mutex<Option<crate::work::pr_discovery::Discovery>>>,
    discovery_dirty: Arc<AtomicBool>,
    discovery_inputs: Arc<Mutex<Option<DiscoveryInputs>>>,
    stopped: Arc<AtomicBool>,
    client: ClientFactory,
    wake: Arc<tokio::sync::Notify>,
    refresh_requested: Arc<AtomicBool>,
    branches_started: Arc<AtomicBool>,
    branches_pending: Arc<Mutex<VecDeque<crate::work::pr_discovery::TaskBranch>>>,
    focused: Arc<Mutex<FocusRefreshes>>,
    worker_scans: Arc<Mutex<crate::worker_prs::Scans>>,
    home: Option<PathBuf>,
}
#[derive(PartialEq, Eq)]
struct DiscoveryInputs {
    generation: u64,
    files: BTreeMap<PathBuf, Option<crate::file_read_cache::Stamp>>,
    // Exactly the Claude chats catch_up_workspace_prs reads, including their
    // direct subagent files. Reuse ownership until the catalog/index changes.
    transcripts: BTreeMap<PathBuf, Option<std::time::SystemTime>>,
}
impl DiscoveryInputs {
    fn read(
        root: &std::path::Path,
        generation: u64,
        transcripts: &[PathBuf],
    ) -> Result<Self, String> {
        let mut files = BTreeMap::new();
        for path in [
            root.join("tasks.json"),
            root.join("workspaces.json"),
            root.join("github-accounts.json"),
        ] {
            let stamp = crate::file_read_cache::stamp(&path)
                .map_err(|e| format!("Stat PR discovery input {}: {e}", path.display()))?;
            files.insert(path, stamp);
        }
        for dir in [chat_facts::facts_dir(root), merge_plan::plans_dir(root)] {
            files.insert(
                dir.clone(),
                crate::file_read_cache::stamp(&dir)
                    .map_err(|e| format!("Stat PR directory {}: {e}", dir.display()))?,
            );
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("Read PR directory {}: {e}", dir.display())),
            };
            for entry in entries {
                let path = entry.map_err(|e| format!("Read PR input: {e}"))?.path();
                if path.extension().is_some_and(|e| e == "json") {
                    let stamp = crate::file_read_cache::stamp(&path)
                        .map_err(|e| format!("Stat PR input {}: {e}", path.display()))?;
                    files.insert(path, stamp);
                }
            }
        }
        Ok(Self {
            generation,
            files,
            transcripts: transcripts
                .iter()
                .map(|path| {
                    (
                        path.clone(),
                        chat_facts::runtime::transcript_inputs_modified(path),
                    )
                })
                .collect(),
        })
    }
}
fn discovery_expired(
    discovery: &crate::work::pr_discovery::Discovery,
    index: &[crate::chats::ChatIndexEntry],
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let before = discovery.derived_at;
    // Instant schedules polling, but stops during macOS sleep. Age-based
    // projections must use the wall time actually passed to their derivation.
    if now < before {
        return true;
    }
    discovery.branches.iter().any(|(origin, _)| {
        let expiry = origin.started_at + chrono::Duration::days(14);
        expiry >= before && expiry < now
    }) || index.iter().any(|entry| {
        let expiry: chrono::DateTime<chrono::Utc> =
            (entry.mtime + crate::work::summary::RECENT_WINDOW).into();
        expiry >= before && expiry < now
    })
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
impl LivePrs {
    pub fn new(
        services: Arc<crate::preview::service::ServiceContext>,
        home: Option<PathBuf>,
        client: ClientFactory,
    ) -> Self {
        Self {
            root: services.state_root().into(),
            services,
            home,
            client,
            read_cache: Default::default(),
            snapshot: Default::default(),
            serial: Default::default(),
            refresh_serial: Default::default(),
            ingress: Default::default(),
            action_serial: Default::default(),
            discovery: Default::default(),
            discovery_dirty: Default::default(),
            discovery_inputs: Default::default(),
            stopped: Default::default(),
            wake: Default::default(),
            refresh_requested: Default::default(),
            branches_started: Default::default(),
            branches_pending: Default::default(),
            focused: Default::default(),
            worker_scans: Default::default(),
        }
    }
    pub fn task_finished(&self, store: &crate::tasks::TaskStore, id: &str) {
        let Some(delegation) = store.delegation(id) else {
            return;
        };
        let uid_to_chat = Catalog::read(&self.root)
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
            s.error = Some(error);
        }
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
        Ok(lock(&self.snapshot, "Read PR snapshot")?.clone())
    }
    pub fn refresh(&self) -> Result<(), String> {
        self.read_cache
            .scope(|| self.refresh_cached(chrono::Utc::now()))
    }
    fn refresh_cached(&self, now: chrono::DateTime<chrono::Utc>) -> Result<(), String> {
        let _refresh = lock(&self.refresh_serial, "Refresh PR watch")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut snapshot = self.try_snapshot()?;
        // Dirty state is authoritative until its next successful save. Otherwise
        // an atomic file read needs no command gate.
        if !snapshot.watch_dirty {
            snapshot.watch = prs::WatchFile::load(&prs::WatchFile::path_in(&self.root));
        }
        let before = snapshot.watch.clone();
        let before_found = snapshot.found.clone();
        let before_plans = snapshot.plans.clone();
        let explicit_refresh = self.refresh_requested.swap(false, Ordering::SeqCst);
        let dirty = self.discovery_dirty.swap(false, Ordering::SeqCst);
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
        let check_inputs = explicit_refresh
            || dirty
            || discovery_cache
                .as_ref()
                .is_none_or(|d| d.at.elapsed() >= Duration::from_secs(5));
        let mut next_inputs = None;
        let discovered = if check_inputs {
            // Each pass still walks metadata until stage 2's watcher. Derivation,
            // facts catch-up, and task parsing are skipped when inputs agree.
            let index = self
                .home
                .as_deref()
                .map(|home| {
                    let owner = crate::find::shared_local_index(home);
                    if explicit_refresh {
                        owner.clear_repo_roots();
                    }
                    owner.refresh()
                })
                .unwrap_or_default();
            let transcripts: Vec<_> = lock(&self.discovery_inputs, "Read PR transcript inputs")?
                .iter()
                .flat_map(|inputs| inputs.transcripts.keys().cloned())
                .collect();
            let mut inputs = DiscoveryInputs::read(&self.root, index.generation, &transcripts)
                .inspect_err(|_| {
                    self.discovery_dirty.store(true, Ordering::SeqCst);
                    if explicit_refresh {
                        self.refresh_requested.store(true, Ordering::SeqCst);
                    }
                })?;
            let unchanged =
                lock(&self.discovery_inputs, "Read PR discovery inputs")?.as_ref() == Some(&inputs);
            let expired = discovery_cache
                .as_ref()
                .is_some_and(|d| discovery_expired(d, &snapshot.index, now));
            if !explicit_refresh && !dirty && !expired && unchanged && discovery_cache.is_some() {
                discovery_cache.as_mut().unwrap().at = Instant::now();
                None
            } else {
                match self.discover(&mut snapshot, &index.entries, &mut inputs, now) {
                    Ok(discovered) => {
                        next_inputs = Some(inputs);
                        Some(discovered)
                    }
                    Err(error) => {
                        self.discovery_dirty.store(true, Ordering::SeqCst);
                        if explicit_refresh {
                            self.refresh_requested.store(true, Ordering::SeqCst);
                        }
                        return Err(error);
                    }
                }
            }
        } else {
            None
        };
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
        prune_unlisted(
            &mut snapshot.watch,
            &wanted.iter().map(|(key, _)| key.id()).collect(),
            chrono::Utc::now(),
        );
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
                Some(write) => write.and_then(|p| p.commit()),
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
            break saved;
        };
        if let Some(discovered) = discovered {
            *discovery_cache = Some(discovered);
            *lock(&self.discovery_inputs, "Publish PR discovery inputs")? = next_inputs;
        }
        result?;
        saved
    }
    fn discover(
        &self,
        snapshot: &mut Snapshot,
        index: &[crate::chats::ChatIndexEntry],
        inputs: &mut DiscoveryInputs,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::work::pr_discovery::Discovery, String> {
        let catalog = Catalog::read(&self.root).map_err(|e| format!("PR workspaces: {e:#}"))?;
        let store = crate::tasks::TaskStore::load_shared(self.root.join("tasks.json"))
            .map_err(|e| e.to_string())?;
        let workspaces: Vec<_> = catalog
            .workspaces
            .into_iter()
            .chain(catalog.closed)
            .collect();
        let links = chat_links(&workspaces, &store);
        let owned = owned_chats(&workspaces);
        // Capture before catch-up so a concurrent subagent write stays pending
        // for the next pass, rather than being acknowledged without a scan.
        inputs.transcripts = index
            .iter()
            .filter(|entry| {
                entry.backend == crate::chats::ChatBackend::Claude && owned.contains(&entry.id)
            })
            .map(|entry| {
                (
                    entry.path.clone(),
                    chat_facts::runtime::transcript_inputs_modified(&entry.path),
                )
            })
            .collect();
        if let Some(home) = &self.home {
            self.scan_workers(&store, &workspaces, home, now);
        }
        snapshot.index =
            read_pr_index(&self.root, &workspaces, &links, self.home.as_deref(), index);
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
            return Ok(());
        }
        let catalog = Catalog::read(&self.root).map_err(|e| e.to_string())?;
        let store = crate::tasks::TaskStore::load_shared(self.root.join("tasks.json"))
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
        Ok(())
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
        let due = scans.take_due(store.delegations(), store.tasks(), &uid_to_chat, now);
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
        let mut snapshot = self.try_snapshot()?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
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
        self.stopped.store(true, Ordering::SeqCst);
        let _ingress = self
            .ingress
            .write()
            .map_err(|_| "PR ingress lock poisoned")?;
        let _refresh = lock(&self.refresh_serial, "Finish PR refresh")?;
        let _action = lock(&self.action_serial, "Finish PR actions")?;
        let _serial = lock(&self.serial, "Finish PR watch")?;
        Ok(())
    }
    pub fn merge_plan(
        &self,
        conversation: &str,
        links: &[chat_facts::ChildLink],
    ) -> serde_json::Value {
        let mut snapshot = self.snapshot();
        snapshot.links = links.to_vec();
        snapshot.index = self.current_tree(links);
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

pub struct Tell {
    pub root: String,
    pub prompt: String,
    pub items: Vec<(String, String)>,
}
pub fn auto_tells(
    snapshot: &Snapshot,
    eligible: &HashSet<String>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Tell> {
    let mut seen = HashSet::new();
    let mut due: HashMap<String, Vec<(String, String, String, String)>> = HashMap::new();
    for group in snapshot.groups.values().flatten() {
        for watched in &group.prs {
            let Some(watched) = snapshot.watch.prs.get(&watched.key.id()) else {
                continue;
            };
            for item in &watched.news {
                if !prs::auto_tell_due(watched, item, now)
                    || !seen.insert((watched.key.id(), item.key.clone()))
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
                    watched.key.id(),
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
impl Catalog {
    fn read(root: &std::path::Path) -> Result<Self, String> {
        let path = root.join("workspaces.json");
        let bytes = std::fs::read(&path).map_err(|e| format!("Read workspaces: {e}"))?;
        let mut file: crate::workspace_config::WorkspacesFile =
            serde_json::from_slice(&bytes).map_err(|e| format!("Read workspaces: {e}"))?;
        file.normalize_repos();
        let (workspaces, closed) = file.workspaces.into_iter().partition(|w| w.active);
        Ok(Self { workspaces, closed })
    }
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
) -> Vec<crate::chats::ChatIndexEntry> {
    let mut entries = index.to_vec();
    let owned = owned_chats(workspaces);
    // The agent owns catch-up too, including app pane transcripts. Live fact
    // writes and catch-up use the same per-chat lock in chat_facts::runtime.
    chat_facts::runtime::catch_up_workspace_prs(
        &entries,
        &owned,
        &HashSet::new(),
        &chat_facts::facts_dir(config),
        home,
    );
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
    entries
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
