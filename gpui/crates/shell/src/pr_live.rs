//! One Live PR watch shared by every workspace, with Iced's files and services.
use gitterm_core::{
    chat_facts,
    merge_plan::{self, PrRef},
    prs,
    work::pr_live::{Github, Guard},
};
use gpui::{App, Global};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub watch: prs::WatchFile,
    pub plans: HashMap<String, merge_plan::MergePlan>,
    pub accounts: BTreeMap<String, String>,
    pub logins: BTreeMap<Option<String>, String>,
    pub groups: HashMap<String, Vec<crate::work_sidebar::PullRequestGroup>>,
    pub found: HashMap<String, Vec<PrRef>>,
    pub index: Arc<Vec<gitterm_core::chats::ChatIndexEntry>>,
    pub links: Arc<Vec<chat_facts::ChildLink>>,
    pub error: Option<String>,
    watch_dirty: bool,
    open_prs: HashSet<String>,
    // Iced's task-branch lookup state: scoped to this admitted root, forgotten
    // outside the 14-day attribution window; refreshed on completion or Refresh.
    pub(crate) branch_reads:
        HashMap<gitterm_core::work::pr_discovery::TaskBranch, (String, Vec<prs::BranchPr>)>,
}
impl Snapshot {
    // Every rendered PR field. The transcript index and links feed these
    // projections, but their stamps and other discovery bookkeeping do not render.
    fn rendered_eq(&self, other: &Self) -> bool {
        self.groups.len() == other.groups.len()
            && self.groups.iter().all(|(workspace, groups)| {
                other.groups.get(workspace).is_some_and(|other| {
                    groups.len() == other.len()
                        && groups.iter().zip(other).all(|(group, other)| {
                            group.root == other.root
                                && group.title == other.title
                                && group.prs.len() == other.prs.len()
                                && group
                                    .prs
                                    .iter()
                                    .zip(&other.prs)
                                    .all(|(pr, other)| pr_rendered_eq(pr, other))
                        })
                })
            })
            && self.watch.prs.len() == other.watch.prs.len()
            && self.watch.prs.iter().all(|(id, pr)| {
                other
                    .watch
                    .prs
                    .get(id)
                    .is_some_and(|other| pr_rendered_eq(pr, other))
            })
            && self.plans == other.plans
            && self.found == other.found
            && self.accounts == other.accounts
            && self.logins == other.logins
            && self.error == other.error
    }

    #[cfg(test)]
    fn poll_due(&self) -> bool {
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
fn pr_rendered_eq(pr: &prs::WatchedPr, other: &prs::WatchedPr) -> bool {
    let prs::WatchedPr {
        key,
        snapshot,
        etags,
        reported,
        news,
        unseen_comments,
        checked_at: _,
        error,
    } = pr;
    *key == other.key
        && *snapshot == other.snapshot
        && *etags == other.etags
        && *reported == other.reported
        && *news == other.news
        && *unseen_comments == other.unseen_comments
        && *error == other.error
}

pub(crate) struct PreparedSnapshot {
    pub json: String,
    snapshot: Snapshot,
    pub rendered_changed: bool,
    pub timestamp_changed: bool,
}

// Only this worker owns discovery. Fast follow-ups reuse it; wakeups mark it
// dirty independently so a request arriving during a read survives publication.
#[cfg(test)]
use gitterm_core::work::pr_discovery::Discovery;
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DiscoveryCounts {
    index_refreshes: usize,
    facts_dir_listings: usize,
    parents_map_builds: usize,
}
#[cfg(test)]
thread_local! {
    static DISCOVERY_COUNTS: std::cell::Cell<DiscoveryCounts> = Default::default();
}

#[derive(Clone)]
pub(crate) struct LivePrs {
    mirror: Option<Result<Arc<dyn crate::local_agent::LocalAgentLink>, String>>,
    mirror_commands:
        Option<tokio::sync::mpsc::UnboundedSender<gitterm_core::work::pr_watch::Command>>,
    read_cache: Arc<gitterm_core::file_read_cache::ReadCache>,
    workspace_catalog: Option<gitterm_core::desktop_store::DesktopStore>,
    pub root: PathBuf,
    #[cfg(test)]
    home: Option<PathBuf>,
    pub services: Arc<gitterm_core::preview::service::ServiceContext>,
    snapshot: Arc<Mutex<Snapshot>>,
    serial: Arc<Mutex<()>>,
    /// Held by user-started PR writes (actions, told, reviews). Quit waits
    /// for these, never for the periodic polls, as Iced's periodic_task.
    user_ops: Arc<Mutex<()>>,
    stopped: Arc<AtomicBool>,
    client: ClientFactory,
    wake: Arc<tokio::sync::Notify>,
    refresh_requested: Arc<AtomicBool>,
    discovery_dirty: Arc<AtomicBool>,
    #[cfg(test)]
    discovery: Arc<Mutex<Option<Discovery>>>,
    #[cfg(test)]
    branches_started: Arc<AtomicBool>,
    branches_pending: Arc<Mutex<VecDeque<gitterm_core::work::pr_discovery::TaskBranch>>>,
    focused: Arc<Mutex<FocusRefreshes>>,
    worker_scans: Arc<Mutex<gitterm_core::worker_prs::Scans>>,
    pub auto_tell: bool,
    pending_told: Arc<Mutex<HashSet<(String, String)>>>,
}
pub(crate) type ClientFactory =
    Arc<dyn Fn() -> Result<Box<dyn Github<Credential = String> + Send>, String> + Send + Sync>;

#[cfg(test)]
fn read_pr_index(
    config: &std::path::Path,
    workspaces: &[gitterm_core::workspace_config::WorkspaceConfig],
    links: &[chat_facts::ChildLink],
    home: Option<&std::path::Path>,
) -> Vec<gitterm_core::chats::ChatIndexEntry> {
    // The Live reader already catches up unhosted chats and attaches facts.
    // A second catch-up with an empty hosted set rescans active conversations
    // that Iced leaves to their live writers.
    let mut index = home
        .map(|home| {
            #[cfg(test)]
            DISCOVERY_COUNTS.update(|mut counts| {
                counts.index_refreshes += 1;
                counts
            });
            let mut entries = crate::data::read_local_chat_index(home);
            crate::data::catch_up_workspace_index(config, workspaces, home, &mut entries);
            entries
        })
        .unwrap_or_default();
    let mut ids: HashSet<_> = index.iter().map(|entry| entry.id.clone()).collect();
    #[cfg(test)]
    DISCOVERY_COUNTS.update(|mut counts| {
        counts.facts_dir_listings += 1;
        counts
    });
    for entry in chat_facts::saved_facts_index(&chat_facts::facts_dir(config), links, |message| {
        eprintln!("{message}")
    }) {
        if ids.insert(entry.id.clone()) {
            index.push(entry);
        }
    }
    chat_facts::resolve_tree(&mut index, links);
    index
}
fn default_client() -> ClientFactory {
    Arc::new(|| Err("GPUI does not own the PR watch client".into()))
}
impl Global for LivePrs {}
impl LivePrs {
    pub fn install(
        services: Arc<gitterm_core::preview::service::ServiceContext>,
        auto_tell: bool,
        mirror: Option<Result<Arc<dyn crate::local_agent::LocalAgentLink>, String>>,
        cx: &mut App,
    ) {
        assert!(!services.is_preview());
        #[cfg(not(test))]
        let mirror = Some(mirror.unwrap_or_else(|| Err("Agent PR watch is unavailable".into())));
        let mirror_commands = mirror
            .as_ref()
            .and_then(|link| link.as_ref().ok())
            .map(|link| command_sender(link.clone(), cx.background_executor().clone()));
        let this = Self {
            mirror,
            mirror_commands,
            read_cache: Default::default(),
            workspace_catalog: cx
                .try_global::<crate::workspace_config::LiveWorkspaces>()
                .map(|live| live.0.clone()),
            root: services.state_root().into(),
            #[cfg(test)]
            home: Some(services.state_root().join("home")),
            services,
            snapshot: Default::default(),
            serial: Default::default(),
            user_ops: Default::default(),
            stopped: Default::default(),
            client: default_client(),
            wake: Default::default(),
            refresh_requested: Default::default(),
            discovery_dirty: Default::default(),
            #[cfg(test)]
            discovery: Default::default(),
            #[cfg(test)]
            branches_started: Default::default(),
            branches_pending: Default::default(),
            focused: Default::default(),
            worker_scans: Default::default(),
            auto_tell,
            pending_told: Default::default(),
        };
        #[cfg(test)]
        if this.mirror.is_none() {
            Self::start_fixture_watch(this, cx);
            return;
        }
        let link = this.mirror.as_ref().expect("PR watch mirrors the agent");
        this.snapshot.lock().expect("new PR snapshot").error = Some(
            link.as_ref()
                .err()
                .cloned()
                .unwrap_or("Waiting for agent PR watch".into()),
        );
        cx.set_global(this);
    }

    #[cfg(test)]
    fn start_fixture_watch(this: Self, cx: &mut App) {
        let drain = this.clone();
        if let Some(barrier) = cx.try_global::<crate::lifetime::Barrier>() {
            barrier.register("pr-watch", move || drain.finish());
        }
        cx.set_global(this.clone());
        if crate::safe_mode::active(cx) {
            return;
        }
        let workers = this.clone();
        cx.spawn(async move |cx| {
            loop {
                let worker = workers.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { worker.poll_worker_jobs() })
                    .await;
                if let Err(error) = result {
                    eprintln!("[worker-prs] {error}");
                }
                if workers.stopped.load(Ordering::SeqCst) {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(5)).await;
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            loop {
                if this.stopped.load(Ordering::SeqCst) {
                    break;
                }
                let worker = this.clone();
                let changed = cx
                    .background_executor()
                    .spawn(async move { worker.refresh_for_publish() })
                    .await;
                if changed {
                    cx.update(|cx| cx.refresh_windows());
                }
                let branches_pending =
                    crate::lock(&this.branches_pending, "Read pending PR branches")
                        .is_ok_and(|pending| !pending.is_empty());
                let delay = if branches_pending || this.read(|snapshot| snapshot.poll_due()) {
                    // Iced publishes one lookup and starts the next at its 200ms tick.
                    Duration::from_millis(200)
                } else {
                    crate::lock(&this.focused, "Read focused PR schedule")
                        .map(|focused| focused.delay(Instant::now()))
                        .unwrap_or(Duration::from_secs(5))
                };
                tokio::select! {
                    _ = cx.background_executor().timer(delay) => {},
                    _ = this.wake.notified() => {},
                }
            }
        })
        .detach();
    }
    pub fn read<R>(&self, read: impl FnOnce(&Snapshot) -> R) -> R {
        match crate::lock(&self.snapshot, "Read PR snapshot") {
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
        let saved = crate::lock(&self.snapshot, "Read PR snapshot")?;
        let mut snapshot = saved.clone();
        apply_told(
            &mut snapshot.watch,
            &*crate::lock(&self.pending_told, "Read pending PR news")?,
        );
        Ok(snapshot)
    }
    // Snapshot cloning, errors and rendered equality all stay on the worker.
    // The main thread receives only the notification decision.
    #[cfg(test)]
    fn refresh_for_publish(&self) -> bool {
        let before = self.snapshot();
        if let Err(error) = self.refresh() {
            eprintln!("[pr-watch] refresh: {error}");
            if let Ok(mut snapshot) = crate::lock(&self.snapshot, "Publish PR refresh error") {
                snapshot.error = Some(error);
            }
        }
        self.read(|after| !after.rendered_eq(&before))
    }
    #[cfg(test)]
    pub(crate) fn refresh(&self) -> Result<(), String> {
        self.read_cache.scope(|| self.refresh_cached())
    }
    #[cfg(test)]
    fn refresh_cached(&self) -> Result<(), String> {
        if self.mirror.is_some() {
            return self
                .forward(gitterm_core::work::pr_watch::Command::Refresh)
                .map(|_| ());
        }
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        drop(crate::lock(&self.snapshot, "Read PR snapshot")?);
        let mut snapshot = self.try_snapshot()?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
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
        let mut discovery_cache = crate::lock(&self.discovery, "Access PR discovery")?;
        let discovered = if explicit_refresh
            || dirty
            || discovery_cache
                .as_ref()
                .is_none_or(|d| d.at.elapsed() >= Duration::from_secs(5))
        {
            // Commit discovery with its published snapshot. If a later step
            // fails before publication, the next pass must rediscover too.
            *discovery_cache = None;
            match self.discover(&mut snapshot, explicit_refresh) {
                Ok(discovered) => Some(discovered),
                Err(error) => {
                    if explicit_refresh {
                        self.refresh_requested.store(true, Ordering::SeqCst);
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        let discovery = discovered
            .as_ref()
            .or(discovery_cache.as_ref())
            .expect("discovery initialized above");
        let branches = &discovery.branches;
        let branch_set: HashSet<_> = branches.iter().map(|(_, branch)| branch).collect();
        if discovered.is_some() {
            snapshot
                .branch_reads
                .retain(|branch, _| branch_set.contains(branch));
        }
        for id in crate::lock(&self.focused, "Read focused PR schedule")?.take_due(Instant::now()) {
            if let Some(pr) = snapshot.watch.prs.get_mut(&id)
                && !pr.done()
            {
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
            let mut pending = crate::lock(&self.branches_pending, "Access pending PR branches")?;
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
                groups.push(crate::work_sidebar::PullRequestGroup {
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
        let result = gitterm_core::work::pr_live::poll_and_save(
            &mut snapshot.watch,
            wanted,
            &snapshot.accounts,
            &prs::WatchFile::path_in(&self.root),
            &mut *client,
        );
        snapshot.watch_dirty = result.is_err();
        if let Ok(logins) = &result {
            snapshot.logins.extend(logins.clone());
        }
        for groups in snapshot.groups.values_mut() {
            for group in groups {
                for pr in &mut group.prs {
                    if let Some(watched) = snapshot.watch.prs.get(&pr.key.id()) {
                        *pr = watched.clone();
                    }
                }
            }
        }
        snapshot.error = result.as_ref().err().cloned();
        let mut published = crate::lock(&self.snapshot, "Access PR snapshot")?;
        *published = snapshot;
        if result.is_ok() {
            crate::lock(&self.pending_told, "Access pending PR news")?.retain(|(pr, key)| {
                !published
                    .watch
                    .prs
                    .get(pr)
                    .is_some_and(|pr| pr.news.iter().any(|n| n.key == *key && n.told))
            });
        }
        if let Some(discovered) = discovered {
            *discovery_cache = Some(discovered);
        }
        result.map(|_| ())
    }
    #[cfg(test)]
    fn discover(
        &self,
        snapshot: &mut Snapshot,
        explicit_refresh: bool,
    ) -> Result<Discovery, String> {
        let workspaces = crate::workspace_config::live_read_document(
            self.workspace_catalog.as_ref(),
            &self.root,
        )
        .map_err(|error| format!("PR workspaces: {error}"))?;
        let store = gitterm_core::tasks::TaskStore::load_read_only(self.root.join("tasks.json"))
            .map_err(|e| e.to_string())?;
        let workspaces = &workspaces.workspaces;
        let links = crate::data::iced_chat_links(workspaces, &store);
        let facts = chat_facts::facts_dir(&self.root);
        if explicit_refresh && let Some(home) = &self.home {
            crate::data::clear_local_chat_repo_roots(home);
        }
        let index = read_pr_index(&self.root, workspaces, &links, self.home.as_deref());
        snapshot.plans = merge_plan::load_plans(&merge_plan::plans_dir(&self.root));
        snapshot.accounts = read_accounts(&self.root)?;
        snapshot.links = Arc::new(links);
        snapshot.index = Arc::new(index);
        let uid_to_chat = workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .filter_map(|t| Some((t.session_uid.clone()?, t.chat_session_id.clone()?)))
            .collect();
        let now = chrono::Utc::now();
        let branches = gitterm_core::work::pr_discovery::task_branches(&store, now, &uid_to_chat);
        #[cfg(test)]
        DISCOVERY_COUNTS.update(|mut counts| {
            counts.parents_map_builds += 1;
            counts
        });
        Ok(gitterm_core::work::pr_discovery::discover_roots(
            workspaces,
            &snapshot.index,
            &snapshot.links,
            &facts,
            branches,
            crate::workspace_config::iced_layout_key,
            now,
        ))
    }

    pub fn confirm(
        &self,
        guard: &Guard,
        confirm: &mut gitterm_core::work::pr_actions::PrActionConfirm,
    ) -> Result<String, String> {
        if self.mirror.is_some() {
            return self
                .forward(gitterm_core::work::pr_watch::Command::Confirm {
                    guard: Box::new(guard.clone()),
                    confirm: confirm.clone(),
                })?
                .as_str()
                .map(str::to_owned)
                .ok_or("Invalid PR confirmation response".into());
        }
        self.execute(guard, confirm, &mut *(self.client)()?)
    }
    pub fn execute(
        &self,
        guard: &Guard,
        confirm: &mut gitterm_core::work::pr_actions::PrActionConfirm,
        github: &mut (impl Github + ?Sized),
    ) -> Result<String, String> {
        if self.mirror.is_some() {
            return Err("PR execution belongs to the agent".into());
        }
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        let _user = self.user_ops.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let run = gitterm_core::work::pr_actions::RunPrAction {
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
        let result = guard.execute(confirm, github);
        // An action success or failure requests the next read, like Iced.
        // Read the whole saved document even if startup's first poll failed.
        let mut snapshot = crate::lock(&self.snapshot, "Access PR snapshot")?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
        if let Some(pr) = snapshot.watch.prs.get_mut(&confirm.key.id()) {
            pr.checked_at = None;
        }
        snapshot.save_watch(&prs::WatchFile::path_in(&self.root))?;
        self.wake();
        result
    }
    pub fn local_control(
        &self,
        store: &gitterm_core::desktop_store::DesktopStore,
        control: gitterm_core::work::pr_actions::LocalControl,
    ) -> Result<(), String> {
        if self.mirror.is_some() {
            return self
                .forward(gitterm_core::work::pr_watch::Command::Control(control))
                .map(|_| ());
        }
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        let _user = self.user_ops.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let mut snapshot = crate::lock(&self.snapshot, "Access PR snapshot")?;
        // Flush any earlier failed poll save before changing a local field.
        if snapshot.watch_dirty {
            snapshot.save_watch(&prs::WatchFile::path_in(&self.root))?;
        }
        if store.root() != self.root {
            return Err("PR persistence root changed".into());
        }
        store
            .pr_control(control, chat_facts::runtime::now_stamp())
            .wait()?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
        snapshot.plans = merge_plan::load_plans(&merge_plan::plans_dir(&self.root));
        let watch = snapshot.watch.clone();
        for groups in snapshot.groups.values_mut() {
            for group in groups {
                for pr in &mut group.prs {
                    if let Some(saved) = watch.prs.get(&pr.key.id()) {
                        *pr = saved.clone();
                    }
                }
            }
        }
        Ok(())
    }
    /// A finished worker requests its own branch again, as Iced does.
    pub(crate) fn request_task_branch(
        &self,
        branch: &gitterm_core::work::pr_discovery::TaskBranch,
    ) {
        if self.mirror.is_some() {
            self.queue(gitterm_core::work::pr_watch::Command::TaskBranch(
                branch.clone(),
            ));
            return;
        }
        let Ok(mut snapshot) = crate::lock(&self.snapshot, "Access PR snapshot") else {
            return;
        };
        self.discovery_dirty.store(true, Ordering::SeqCst);
        if let Some((stamp, _)) = snapshot.branch_reads.get_mut(branch) {
            stamp.clear();
        }
        drop(snapshot);
        let Ok(mut pending) = crate::lock(&self.branches_pending, "Access pending PR branches")
        else {
            return;
        };
        pending.retain(|queued| queued != branch);
        pending.push_front(branch.clone());
        self.wake();
    }
    pub fn wake(&self) {
        if self.mirror.is_some() {
            self.queue(gitterm_core::work::pr_watch::Command::Wake);
            return;
        }
        self.discovery_dirty.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }
    pub(crate) fn row_opened(&self, id: String, now: Instant) {
        if self.mirror.is_some() {
            self.queue(gitterm_core::work::pr_watch::Command::RowOpened(id));
            return;
        }
        let Ok(mut focused) = crate::lock(&self.focused, "Request focused PR refresh") else {
            return;
        };
        focused.request([id].into(), now);
        self.wake();
    }
    pub fn window_focused(&self, now: Instant) {
        if self.mirror.is_some() {
            self.queue(gitterm_core::work::pr_watch::Command::WindowFocused);
            return;
        }
        let Ok(mut focused) = crate::lock(&self.focused, "Request focused PR refresh") else {
            return;
        };
        focused.request(self.read(|s| s.open_prs.clone()), now);
        self.wake();
    }
    pub fn request_worker_scan(&self, cx: &App) {
        if self.mirror.is_some() {
            self.queue(gitterm_core::work::pr_watch::Command::WorkerScan);
            return;
        }
        let worker = self.clone();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = worker.poll_worker_jobs() {
                    eprintln!("[worker-prs] {error}");
                }
            })
            .detach();
    }
    pub(crate) fn poll_worker_jobs(&self) -> Result<(), String> {
        self.read_cache.scope(|| self.poll_worker_jobs_cached())
    }
    fn poll_worker_jobs_cached(&self) -> Result<(), String> {
        if self.mirror.is_some() {
            return Ok(());
        }
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        let document = crate::workspace_config::live_read_document(
            self.workspace_catalog.as_ref(),
            &self.root,
        )?;
        let store = gitterm_core::tasks::TaskStore::load_read_only(self.root.join("tasks.json"))
            .map_err(|e| e.to_string())?;
        let all = &document.workspaces;
        #[cfg(not(test))]
        if let Some(home) = dirs::home_dir()
            && self.scan_workers(&store, all, &home, chrono::Utc::now())
        {
            self.wake();
        }
        #[cfg(test)]
        let _ = (store, all);
        Ok(())
    }
    fn scan_workers(
        &self,
        store: &gitterm_core::tasks::TaskStore,
        workspaces: &[gitterm_core::workspace_config::WorkspaceConfig],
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
        let Ok(mut scans) = crate::lock(&self.worker_scans, "Scan worker PRs") else {
            return false;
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
                    let path = chat_facts::facts_path(
                        &dir,
                        gitterm_core::chats::ChatBackend::Claude,
                        parent,
                    )?;
                    let lock = chat_facts::runtime::facts_write_lock(&path);
                    let _held = lock.lock().map_err(|_| "parent facts lock poisoned")?;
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
        let recorded = gitterm_core::worker_prs::run(due, &self.root, home);
        scans.running = false;
        // The next index/facts read incorporates newly recorded parent PRs.
        !recorded.is_empty()
    }
    fn mark_told(&self, items: &[(String, String)]) -> Result<(), String> {
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        let _user = self.user_ops.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut snapshot = crate::lock(&self.snapshot, "Access PR snapshot")?;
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
        snapshot.save_watch(&prs::WatchFile::path_in(&self.root))?;
        let mut pending = crate::lock(&self.pending_told, "Access pending PR news")?;
        for item in items {
            pending.remove(item);
        }
        Ok(())
    }
    pub fn request_refresh(&self) {
        if self.mirror.is_some() {
            self.queue(gitterm_core::work::pr_watch::Command::Refresh);
            return;
        }
        self.refresh_requested.store(true, Ordering::SeqCst);
        self.wake();
    }
    pub fn note_live_prs(&self, chat: &str, prs: &[PrRef]) -> Result<(), String> {
        if self.mirror.is_some() {
            return self
                .forward(gitterm_core::work::pr_watch::Command::Note {
                    chat: chat.into(),
                    prs: prs.to_vec(),
                })
                .map(|_| ());
        }
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        let _user = self.user_ops.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let dir = chat_facts::facts_dir(&self.root);
        let path = chat_facts::facts_path(&dir, gitterm_core::chats::ChatBackend::Claude, chat)?;
        let lock = chat_facts::runtime::facts_write_lock(&path);
        let _facts = lock.lock().map_err(|_| "PR facts lock poisoned")?;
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
        let mut snapshot = crate::lock(&self.snapshot, "Access PR snapshot")?;
        let root = chat_facts::root_chat_of(&snapshot.index, chat, || (*snapshot.links).clone());
        let found = snapshot.found.entry(root).or_default();
        for pr in prs {
            if !found
                .iter()
                .any(|p| p.number == pr.number && p.repo.eq_ignore_ascii_case(&pr.repo))
            {
                found.push(pr.clone());
            }
        }
        self.wake();
        Ok(())
    }
    pub fn review(&self, key: &merge_plan::PrKey) -> Result<(), String> {
        if self.mirror.is_some() {
            return self
                .forward(gitterm_core::work::pr_watch::Command::Review(key.clone()))
                .map(|_| ());
        }
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        let _user = self.user_ops.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Err("PR watch is shutting down".into());
        }
        let mut snapshot = crate::lock(&self.snapshot, "Access PR snapshot")?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
        if gitterm_core::work::pr_actions::take_unseen_comments(&mut snapshot.watch, key) {
            snapshot.save_watch(&prs::WatchFile::path_in(&self.root))?;
        }
        Ok(())
    }
    fn current_tree(
        &self,
        links: &[chat_facts::ChildLink],
    ) -> Vec<gitterm_core::chats::ChatIndexEntry> {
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
    /// Quit: stop new rounds and save told notifications. Like Iced's
    /// periodic_task, the PR and worker-PR polls are not waited for; only
    /// user-started writes are.
    #[cfg(test)]
    fn finish(&self) -> anyhow::Result<()> {
        self.stopped.store(true, Ordering::SeqCst);
        let _user = self
            .user_ops
            .lock()
            .map_err(|_| anyhow::anyhow!("PR watch lock poisoned"))?;
        let mut snapshot =
            crate::lock(&self.snapshot, "Access PR snapshot").map_err(anyhow::Error::msg)?;
        let pending = crate::lock(&self.pending_told, "Access pending PR news")
            .map_err(anyhow::Error::msg)?;
        if !pending.is_empty() {
            snapshot
                .reload_watch(&prs::WatchFile::path_in(&self.root))
                .map_err(anyhow::Error::msg)?;
            apply_told(&mut snapshot.watch, &pending);
            snapshot
                .save_watch(&prs::WatchFile::path_in(&self.root))
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn with_client(
        root: &std::path::Path,
        snapshot: Snapshot,
        client: ClientFactory,
    ) -> Self {
        Self {
            mirror: None,
            mirror_commands: None,
            read_cache: Default::default(),
            workspace_catalog: None,
            root: root.into(),
            home: Some(root.join("home")),
            services: Arc::new(
                gitterm_core::preview::service::ServiceContext::production(root, "example-pr-test")
                    .unwrap()
                    .for_gpui_live(),
            ),
            snapshot: Arc::new(Mutex::new(snapshot)),
            serial: Default::default(),
            user_ops: Default::default(),
            stopped: Default::default(),
            client,
            wake: Default::default(),
            refresh_requested: Default::default(),
            discovery_dirty: Default::default(),
            discovery: Default::default(),
            branches_started: Default::default(),
            branches_pending: Default::default(),
            focused: Default::default(),
            worker_scans: Default::default(),
            auto_tell: true,
            pending_told: Default::default(),
        }
    }
    pub fn merge_plan(
        &self,
        conversation: &str,
        links: &[chat_facts::ChildLink],
    ) -> serde_json::Value {
        if self.is_mirror() {
            return self.read(|s| {
                let root =
                    chat_facts::root_chat_of(&s.index, conversation, || s.links.as_ref().clone());
                prs::merge_plan_value(
                    &root,
                    s.plans.get(&root),
                    &s.watch,
                    s.found.get(&root).cloned().unwrap_or_default(),
                )
            });
        }
        let mut snapshot = self.snapshot();
        snapshot.links = Arc::new(links.to_vec());
        snapshot.index = Arc::new(self.current_tree(links));
        let root =
            chat_facts::root_chat_of(&snapshot.index, conversation, || (*snapshot.links).clone());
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
pub(crate) fn read_accounts(root: &std::path::Path) -> Result<BTreeMap<String, String>, String> {
    let path = root.join("github-accounts.json");
    gitterm_core::file_read_cache::read(&path, || match std::fs::read(&path) {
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
    #[cfg(test)]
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
            if let Some(at) = self.last.get(&id).copied()
                && now < at + Duration::from_secs(10)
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
    #[cfg(test)]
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

fn apply_told(watch: &mut prs::WatchFile, items: &HashSet<(String, String)>) {
    for (pr, key) in items {
        if let Some(item) = watch
            .prs
            .get_mut(pr)
            .and_then(|pr| pr.news.iter_mut().find(|n| n.key == *key))
        {
            item.told = true;
        }
    }
}
struct Tell {
    root: String,
    prompt: String,
    items: Vec<(String, String)>,
}
fn auto_tells(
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
                    format!(" \"{}\"", gitterm_core::work::summary::shorten(title, 80))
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
        .map(|(root, mut items)| {
            items.sort_by(|a, b| a.0.cmp(&b.0));
            Tell {
                root,
                prompt: gitterm_core::delegations::from_gitterm(
                    &items
                        .iter()
                        .map(|i| i.3.as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                items: items.into_iter().map(|(_, pr, key, _)| (pr, key)).collect(),
            }
        })
        .collect()
}
impl crate::Shell {
    pub(crate) fn auto_tell_pr_news(&self, cx: &mut gpui::Context<Self>) {
        let Some(live) = cx
            .try_global::<LivePrs>()
            .cloned()
            .filter(|l| l.auto_tell && !l.is_mirror())
        else {
            return;
        };
        let mut chats = HashMap::new();
        for workspace in &self.workspaces {
            if self
                .owner
                .read(cx)
                .iced_workspace(workspace.workspace.id)
                .is_some_and(|w| !crate::work_background::local(w))
            {
                continue;
            }
            for pane in workspace.panes.values() {
                if let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content {
                    if chat.read(cx).is_working() {
                        continue;
                    }
                    for root in live.read(|s| {
                        s.groups
                            .values()
                            .flatten()
                            .map(|g| g.root.clone())
                            .collect::<HashSet<_>>()
                    }) {
                        if chat.read(cx).matches_chat(&root) {
                            chats.entry(root).or_insert_with(|| chat.clone());
                        }
                    }
                }
            }
        }
        let eligible = chats.keys().cloned().collect();
        for tell in auto_tells(&live.snapshot(), &eligible, chrono::Utc::now()) {
            let Some(chat) = chats.get(&tell.root) else {
                continue;
            };
            eprintln!(
                "[pr-watch] told coordinator {} by itself ({} item(s)): {}",
                tell.root,
                tell.items.len(),
                tell.prompt
            );
            let receipt = chat.update(cx, |chat, cx| chat.submit_prompt(tell.prompt, cx));
            if receipt.state == gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted {
                let Ok(mut pending) = crate::lock(&live.pending_told, "Queue told PR news") else {
                    continue;
                };
                pending.extend(tell.items.iter().cloned());
                drop(pending);
                let live = live.clone();
                cx.background_executor()
                    .spawn(async move {
                        if let Err(error) = live.mark_told(&tell.items) {
                            eprintln!("[pr-watch] save told news: {error}");
                        }
                    })
                    .detach();
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[test]
    fn incremental_fixture_home_refresh_skips_parses_and_index_only_redraw() {
        let (dir, live, _) = fixture();
        git2::Repository::init(dir.path()).unwrap();
        std::fs::write(
            dir.path().join("workspaces.json"),
            r#"{"active_workspace":0,"workspaces":[]}"#,
        )
        .unwrap();
        let home = dir.path().join("home");
        let transcript = home.join(".claude/projects/example/root.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            serde_json::json!({
                "type":"user", "cwd":dir.path(),
                "message":{"content":"Example fixture title"}
            })
            .to_string(),
        )
        .unwrap();
        live.refresh_for_publish();
        assert_eq!(live.snapshot().index.len(), 1);
        assert_eq!(
            gitterm_core::find::shared_local_index(live.home.as_deref().unwrap())
                .counts()
                .transcripts_parsed,
            1
        );
        live.wake();
        assert!(!live.refresh_for_publish());
        let before = live.snapshot();
        for _ in 0..5 {
            assert!(!live.refresh_for_publish());
            assert_eq!(
                gitterm_core::find::shared_local_index(live.home.as_deref().unwrap()).counts(),
                Default::default()
            );
        }
        assert_eq!(
            gitterm_core::find::shared_local_index(live.home.as_deref().unwrap()).counts(),
            Default::default()
        );
        let old = std::fs::metadata(&transcript).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_modified(old + Duration::from_secs(1))
            .unwrap();
        // This is the exact decision controlling refresh_windows in install().
        live.wake();
        assert!(!live.refresh_for_publish());
        let after = live.snapshot();
        assert_ne!(before.index, after.index);
        assert!(before.rendered_eq(&after));
        assert_eq!(
            gitterm_core::find::shared_local_index(live.home.as_deref().unwrap())
                .counts()
                .transcripts_parsed,
            1
        );
        // A title change for an admitted group is a rendered change.
        std::fs::write(
            dir.path().join("workspaces.json"),
            serde_json::json!({
                "active_workspace":0, "workspaces":[{"name":"Example", "dir":dir.path(),
                "abbrev":"E", "color":"blue", "chats":["root"], "tabs":[]}]
            })
            .to_string(),
        )
        .unwrap();
        live.wake();
        assert!(live.refresh_for_publish());
        assert!(!live.refresh_for_publish());
        std::fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_modified(old + Duration::from_secs(2))
            .unwrap();
        live.wake();
        assert!(
            !live.refresh_for_publish(),
            "mtime alone must not redraw an admitted group"
        );
        std::fs::write(
            &transcript,
            serde_json::json!({"type":"user",
            "cwd":dir.path(), "message":{"content":"Changed title"}})
            .to_string(),
        )
        .unwrap();
        live.wake();
        assert!(live.refresh_for_publish());
        live.request_refresh();
        live.refresh_for_publish();
        assert_eq!(
            gitterm_core::find::shared_local_index(live.home.as_deref().unwrap())
                .counts()
                .transcripts_parsed,
            0
        );
        assert_eq!(
            gitterm_core::find::shared_local_index(live.home.as_deref().unwrap())
                .counts()
                .git_calls,
            1
        );
    }

    #[test]
    fn pr_index_catches_up_once_and_leaves_hosted_chats_to_live_writer() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let transcript = home.join(".claude/projects/placeholder/placeholder-chat.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let lines = [
            serde_json::json!({"type":"user","cwd":root.path(),"timestamp":"2026-11-29T10:00:00Z","message":{"content":"Placeholder request"}}),
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","id":"create","input":{"command":"gh pr create"}}]}}),
            serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"create","content":"https://github.com/example/placeholder/pull/1"}]}}),
        ];
        std::fs::write(
            &transcript,
            lines
                .iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let mut workspace: gitterm_core::workspace_config::WorkspaceConfig = serde_json::from_value(serde_json::json!({
            "name":"Placeholder", "dir":root.path(), "abbrev":"P", "color":"blue", "chats":["placeholder-chat"],
            "tabs":[{"dir":root.path(), "tab_kind":"agent", "chat_session_id":"placeholder-chat", "agent_config":{"backend":"claude", "model":"default"}}]
        })).unwrap();
        let facts = chat_facts::facts_path(
            &chat_facts::facts_dir(root.path()),
            gitterm_core::chats::ChatBackend::Claude,
            "placeholder-chat",
        )
        .unwrap();
        let index = read_pr_index(root.path(), &[workspace.clone()], &[], Some(&home));
        assert!(index.iter().any(|entry| entry.id == "placeholder-chat"));
        assert!(
            !facts.exists(),
            "hosted chat must not be caught up a second time"
        );
        workspace.tabs.clear();
        let index = read_pr_index(root.path(), &[workspace], &[], Some(&home));
        assert!(index.iter().any(|entry| entry.id == "placeholder-chat"));
        let saved = chat_facts::load_facts(&facts).unwrap().unwrap();
        assert_eq!(saved.prs.len(), 1);
        assert_eq!(saved.prs[0].key().id(), "example/placeholder#1");
    }

    use gitterm_core::{
        merge_plan::{PrKey, PrState},
        prs::{Fetched, PrSnapshot, PullCore, WatchedPr},
        work::pr_actions::RunPrAction,
    };
    #[derive(Clone)]
    pub(crate) struct Fake {
        pub watched: WatchedPr,
        pub writes: Arc<Mutex<Vec<RunPrAction>>>,
    }
    impl Github for Fake {
        type Credential = String;
        fn identity(&mut self, _: Option<&str>) -> Result<(String, String), String> {
            Ok(("fixture".into(), "reviewer".into()))
        }
        fn fetch(
            &mut self,
            _: &PrKey,
            _: &PrSnapshot,
            _: &BTreeMap<String, String>,
            _: &String,
        ) -> Result<Fetched, String> {
            Ok(Fetched {
                snapshot: self.watched.snapshot.clone(),
                etags: Default::default(),
            })
        }
        fn run(&mut self, run: &RunPrAction, _: &str, _: &String) -> Result<String, String> {
            self.writes.lock().unwrap().push(run.clone());
            Ok("done".into())
        }
    }
    #[test]
    fn poll_backlog_wakes_for_due_listed_prs_only() {
        let (_root, live, fake) = fixture();
        let mut snapshot = live.snapshot();
        assert!(
            !snapshot.poll_due(),
            "unlisted watch entries do not spin the poller"
        );
        snapshot.open_prs.insert(fake.watched.key.id());
        snapshot.groups.insert(
            "fixture".into(),
            vec![crate::work_sidebar::PullRequestGroup {
                root: "fixture-chat".into(),
                title: "Fixture".into(),
                prs: vec![fake.watched],
            }],
        );
        assert!(snapshot.poll_due());
        snapshot.groups.get_mut("fixture").unwrap()[0].prs[0].checked_at =
            Some(chrono::Utc::now().to_rfc3339());
        assert!(!snapshot.poll_due());
    }

    pub(crate) fn fixture() -> (tempfile::TempDir, LivePrs, Fake) {
        let dir = tempfile::tempdir().unwrap();
        let mut watched = WatchedPr::new(PrKey::new("owner/repo", 53));
        watched.snapshot.core = Some(PullCore {
            title: "Example".into(),
            head_sha: "head-one".into(),
            state: Some(PrState::Open),
            ..Default::default()
        });
        watched.unseen_comments = 2;
        let fake = Fake {
            watched: watched.clone(),
            writes: Default::default(),
        };
        let mut snapshot = Snapshot::default();
        snapshot.watch.prs.insert(watched.key.id(), watched);
        snapshot
            .watch
            .save(&prs::WatchFile::path_in(dir.path()))
            .unwrap();
        let clone = fake.clone();
        let live = LivePrs::with_client(
            dir.path(),
            snapshot,
            Arc::new(move || Ok(Box::new(clone.clone()))),
        );
        (dir, live, fake)
    }
    #[test]
    fn quit_skips_in_flight_polls_but_waits_for_user_writes_like_iced() {
        use std::time::{Duration, Instant};
        let (_dir, live, _fake) = fixture();
        // A periodic refresh or worker-PR scan in flight (e.g. a slow gh call).
        let serial = live.serial.clone();
        let scans = live.worker_scans.clone();
        let (ready, polling) = std::sync::mpsc::channel();
        let poll = std::thread::spawn(move || {
            let _serial = serial.lock().unwrap();
            let _scans = scans.lock().unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(400));
        });
        polling.recv().unwrap();
        let started = Instant::now();
        live.finish().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "quit waited for a periodic PR poll"
        );
        assert!(live.stopped.load(Ordering::SeqCst));
        poll.join().unwrap();
        // A user-started write in flight is waited for.
        let user = live.user_ops.clone();
        let (ready, writing) = std::sync::mpsc::channel();
        let write = std::thread::spawn(move || {
            let _user = user.lock().unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        writing.recv().unwrap();
        let started = Instant::now();
        live.finish().unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "quit must wait for a user PR write in flight"
        );
        write.join().unwrap();
    }
    #[test]
    fn work_sidebar_review_f1_backfill_and_live_prs_share_merge_lock() {
        use gitterm_core::{chat_facts::runtime as facts, chats::ChatBackend};
        use std::{io::Write, sync::mpsc};
        let (dir, live, fake) = fixture();
        let transcript = dir.path().join("placeholder.jsonl");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(&transcript)
                .status()
                .unwrap()
                .success()
        );
        let facts_dir = chat_facts::facts_dir(dir.path());
        let path = chat_facts::facts_path(&facts_dir, ChatBackend::Claude, "placeholder").unwrap();
        let lock = facts::facts_write_lock(&path);
        let source = transcript.clone();
        let scan = std::thread::spawn(move || {
            facts::backfill_claude(
                vec![facts::BackfillTarget {
                    id: "placeholder".into(),
                    path: source,
                    mtime: std::time::SystemTime::now(),
                }],
                &facts_dir,
                &Default::default(),
                &[],
                1,
                facts::FactPaths::default(),
            )
        });
        // Connecting the FIFO proves backfill has read the old facts and is
        // waiting for transcript bytes, while it still holds the core lock.
        let (connected, pipe) = mpsc::channel();
        std::thread::spawn(move || {
            connected
                .send(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(transcript)
                        .unwrap(),
                )
                .unwrap();
        });
        let mut fifo = pipe.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(lock.try_lock().is_err());
        let pr = PrRef {
            extra: Default::default(),
            repo: fake.watched.key.repo.clone(),
            number: fake.watched.key.number,
            url: format!(
                "https://github.com/{}/pull/{}",
                fake.watched.key.repo, fake.watched.key.number
            ),
        };
        let expected = pr.key().id();
        let (started, begin) = mpsc::channel();
        let (finished, end) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            started.send(()).unwrap();
            let result = live.note_live_prs("placeholder", &[pr]);
            finished.send(()).unwrap();
            result
        });
        begin.recv_timeout(Duration::from_secs(5)).unwrap();
        let blocked = end.recv_timeout(Duration::from_millis(100)).is_err();
        // Always release the scanner before asserting, including on regression.
        writeln!(
            fifo,
            "{{\"type\":\"user\",\"message\":{{\"content\":\"Implement TRU-274 placeholder\"}}}}"
        )
        .unwrap();
        drop(fifo);
        assert_eq!(scan.join().unwrap().scanned, 1);
        writer.join().unwrap().unwrap();
        let saved = chat_facts::load_facts(&path).unwrap().unwrap();
        assert!(saved.backfilled && saved.documents_backfilled);
        assert_eq!(saved.issue_keys, ["TRU-274"]);
        assert!(saved.prs.iter().any(|pr| pr.key().id() == expected));
        assert!(saved.live_created_prs.contains(&expected));
        assert!(blocked, "live PR writer bypassed backfill's merge lock");
    }

    #[test]
    fn live_pr_f3_failed_save_retains_news_and_retries_without_refetch() {
        struct FailSaveOnce {
            fake: Fake,
            path: PathBuf,
            failed: Arc<AtomicBool>,
        }
        impl Github for FailSaveOnce {
            type Credential = String;
            fn identity(&mut self, account: Option<&str>) -> Result<(String, String), String> {
                self.fake.identity(account)
            }
            fn fetch(
                &mut self,
                key: &PrKey,
                previous: &PrSnapshot,
                etags: &BTreeMap<String, String>,
                credential: &String,
            ) -> Result<Fetched, String> {
                let fetched = self.fake.fetch(key, previous, etags, credential)?;
                if !self.failed.swap(true, Ordering::SeqCst) {
                    std::fs::rename(&self.path, self.path.with_extension("old")).unwrap();
                    std::fs::create_dir(&self.path).unwrap();
                } else {
                    panic!("retry should save the dirty watch before another fetch is due");
                }
                Ok(fetched)
            }
            fn run(
                &mut self,
                run: &RunPrAction,
                head: &str,
                credential: &String,
            ) -> Result<String, String> {
                self.fake.run(run, head, credential)
            }
        }
        let (dir, _live, mut fake) = fixture();
        std::fs::write(dir.path().join("workspaces.json"), serde_json::to_vec(&serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Example","abbrev":"EX","color":"blue","dir":dir.path(),"tabs":[],"chats":["root"]}]})).unwrap()).unwrap();
        let plan = serde_json::from_value(serde_json::json!({"root_chat_id":"root", "entries":[{"repo":"owner/repo", "number":53,"step":1}]})).unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(dir.path()), &plan).unwrap();
        fake.watched.snapshot.comments.push(prs::Activity {
            id: "comment:1".into(),
            author: "author".into(),
            review_state: String::new(),
        });
        let path = prs::WatchFile::path_in(dir.path());
        let factory_path = path.clone();
        let failed = Arc::new(AtomicBool::new(false));
        let live = LivePrs::with_client(
            dir.path(),
            Snapshot::default(),
            Arc::new(move || {
                Ok(Box::new(FailSaveOnce {
                    fake: fake.clone(),
                    path: factory_path.clone(),
                    failed: failed.clone(),
                }))
            }),
        );
        assert!(live.refresh().unwrap_err().contains("cannot write"));
        let dirty = live.snapshot();
        let pr = &dirty.watch.prs["owner/repo#53"];
        assert_eq!(pr.unseen_comments, 3);
        assert!(!pr.news.is_empty());
        assert!(dirty.error.is_some());
        assert!(dirty.watch_dirty);
        assert_eq!(
            live.merge_plan("root", &[])["entries"][0]["live"]["checked_at"],
            serde_json::json!(pr.checked_at)
        );
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(path.with_extension("old"), &path).unwrap();
        live.refresh().unwrap();
        assert_eq!(live.snapshot().watch, dirty.watch);
        assert_eq!(prs::WatchFile::load(&path), dirty.watch);
        assert!(!live.snapshot().watch_dirty);
        assert!(live.snapshot().error.is_none());
    }

    #[test]
    fn live_pr_f4_merge_plan_set_and_get_resolve_current_links() {
        let (dir, live, fake) = fixture();
        let link = |parent: &str| chat_facts::ChildLink {
            parent: parent.into(),
            child: serde_json::from_value(
                serde_json::json!({"session_id":"child", "kind":"worker"}),
            )
            .unwrap(),
        };
        let old_links = vec![link("old-root")];
        {
            let mut snapshot = live.snapshot.lock().unwrap();
            snapshot.index = Arc::new(chat_facts::saved_facts_index(
                &chat_facts::facts_dir(dir.path()),
                &old_links,
                |_| {},
            ));
            chat_facts::resolve_tree(
                Arc::make_mut(&mut snapshot.index).as_mut_slice(),
                &old_links,
            );
        }
        let links = vec![link("new-root")];
        let root = live.root_chat("child", &links);
        assert_eq!(root, "new-root");
        let plan = serde_json::from_value(serde_json::json!({"root_chat_id":root,"entries":[{"repo":"owner/repo","number":53,"step":1}]})).unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(dir.path()), &plan).unwrap();
        let value = live.merge_plan("child", &links);
        assert_eq!(value["root_chat_id"], root);
        assert_eq!(value["entries"][0]["number"], 53);
        assert!(fake.writes.lock().unwrap().is_empty());
    }
    #[test]
    fn live_pr_mcp_uses_full_watch_and_unplanned_live_sources() {
        let (dir, live, fake) = fixture();
        let plan = serde_json::from_value(serde_json::json!({"root_chat_id":"root", "entries":[{"repo":"owner/repo", "number":53,"step":1,"method":"squash"}]})).unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(dir.path()), &plan).unwrap();
        let found = PrRef {
            extra: Default::default(),
            repo: "owner/repo".into(),
            number: 54,
            url: "https://github.com/owner/repo/pull/54".into(),
        };
        live.snapshot
            .lock()
            .unwrap()
            .found
            .insert("root".into(), vec![found.clone()]);
        let value = live.merge_plan("root", &[]);
        assert_eq!(
            value,
            prs::merge_plan_value("root", Some(&plan), &live.snapshot().watch, vec![found])
        );
        assert_eq!(value["entries"][0]["live"]["title"], "Example");
        assert_eq!(value["unplanned_prs"][0]["number"], 54);
        assert!(fake.writes.lock().unwrap().is_empty());
    }
    #[test]
    fn live_pr_action_preserves_watch_before_first_poll() {
        let (dir, _live, fake) = fixture();
        let clone = fake.clone();
        let live = LivePrs::with_client(
            dir.path(),
            Snapshot::default(),
            Arc::new(move || Ok(Box::new(clone.clone()))),
        );
        let guard = Guard::capture(Some(&fake.watched), Some("reviewer")).unwrap();
        let mut confirm = gitterm_core::work::pr_actions::PrActionConfirm::open(
            fake.watched.key.clone(),
            gitterm_core::work::pr_actions::ActionKind::Approve,
            [],
            &BTreeMap::new(),
        );
        live.confirm(&guard, &mut confirm).unwrap();
        let reloaded = prs::WatchFile::load(&prs::WatchFile::path_in(dir.path()));
        assert_eq!(
            reloaded.prs[&fake.watched.key.id()].snapshot,
            fake.watched.snapshot
        );
        assert_eq!(reloaded.prs[&fake.watched.key.id()].unseen_comments, 2);
    }
    #[test]
    fn live_pr_review_reset_is_saved_for_iced() {
        let (dir, live, fake) = fixture();
        live.review(&fake.watched.key).unwrap();
        let reloaded = prs::WatchFile::load(&prs::WatchFile::path_in(dir.path()));
        assert_eq!(reloaded.prs[&fake.watched.key.id()].unseen_comments, 0);
        assert_eq!(
            reloaded.prs[&fake.watched.key.id()].snapshot,
            fake.watched.snapshot
        );
        assert!(fake.writes.lock().unwrap().is_empty());
    }
    #[test]
    fn live_pr_workspace_watch_reloads_in_iced_format() {
        let (dir, live, fake) = fixture();
        let file = serde_json::json!({"active_workspace":0,"workspaces":[
            {"name":"Example one","abbrev":"ONE","color":"blue","dir":dir.path(),"tabs":[],"chats":["root-one"]},
            {"name":"Example two","abbrev":"TWO","color":"blue","dir":dir.path(),"tabs":[],"chats":["root-two"],"active":false}
        ]});
        std::fs::write(
            dir.path().join("workspaces.json"),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
        let plan = serde_json::from_value(serde_json::json!({"root_chat_id":"root-one", "entries":[{"repo":"owner/repo", "number":53,"step":1}]})).unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(dir.path()), &plan).unwrap();
        live.note_live_prs(
            "root-two",
            &[PrRef {
                extra: Default::default(),
                repo: "owner/repo".into(),
                number: 54,
                url: "https://github.com/owner/repo/pull/54".into(),
            }],
        )
        .unwrap();
        live.refresh().unwrap();
        let first = live.snapshot();
        assert_eq!(
            first
                .groups
                .values()
                .map(|groups| groups.iter().map(|g| g.prs.len()).sum::<usize>())
                .sum::<usize>(),
            2
        );
        assert!(first.watch.prs["owner/repo#53"].checked_at.is_some());
        assert!(first.watch.prs["owner/repo#54"].checked_at.is_some());
        let path = prs::WatchFile::path_in(dir.path());
        let bytes = std::fs::read(&path).unwrap();
        let clone = fake.clone();
        let reloaded = LivePrs::with_client(
            dir.path(),
            Snapshot::default(),
            Arc::new(move || Ok(Box::new(clone.clone()))),
        );
        reloaded.refresh().unwrap();
        assert_eq!(reloaded.snapshot().watch, prs::WatchFile::load(&path));
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert!(fake.writes.lock().unwrap().is_empty());
    }
    #[test]
    fn live_pr_created_facts_join_the_merge_plan_before_polling() {
        let (dir, live, _) = fixture();
        let pr = PrRef {
            extra: Default::default(),
            repo: "owner/repo".into(),
            number: 54,
            url: "https://github.com/owner/repo/pull/54".into(),
        };
        live.note_live_prs("root", std::slice::from_ref(&pr))
            .unwrap();
        assert_eq!(
            live.merge_plan("root", &[])["unplanned_prs"][0]["number"],
            54
        );
        let path = chat_facts::facts_path(
            &chat_facts::facts_dir(dir.path()),
            gitterm_core::chats::ChatBackend::Claude,
            "root",
        )
        .unwrap();
        let facts = chat_facts::load_facts(&path).unwrap().unwrap();
        assert_eq!(facts.prs, vec![pr]);
        assert_eq!(facts.live_created_prs, vec!["owner/repo#54"]);
    }

    #[test]
    fn tru274_review_f2_focus_preserves_baseline_completed_pr_retention_on_disk() {
        let (dir, live, _) = fixture();
        std::fs::write(
            dir.path().join("workspaces.json"),
            br#"{"active_workspace":0,"workspaces":[]}"#,
        )
        .unwrap();
        let now = chrono::Utc::now();
        let checked = (now - chrono::Duration::hours(25)).to_rfc3339();
        let ids = ["owner/repo#54", "owner/repo#55"];
        {
            let mut snapshot = live.snapshot.lock().unwrap();
            for (number, state) in [(54, PrState::Merged), (55, PrState::Closed)] {
                let mut pr = WatchedPr::new(PrKey::new("owner/repo", number));
                pr.snapshot.core = Some(PullCore {
                    state: Some(state),
                    ..Default::default()
                });
                pr.checked_at = Some(checked.clone());
                assert!(pr.news.is_empty());
                snapshot.watch.prs.insert(pr.key.id(), pr);
            }
            snapshot.open_prs.extend(ids.map(str::to_owned));
            snapshot
                .watch
                .save(&prs::WatchFile::path_in(dir.path()))
                .unwrap();
        }
        live.window_focused(Instant::now());
        live.refresh().unwrap();
        for snapshot in [
            live.snapshot().watch,
            prs::WatchFile::load(&prs::WatchFile::path_in(dir.path())),
        ] {
            for id in ids {
                assert_eq!(
                    snapshot.prs[id].checked_at.as_deref(),
                    Some(checked.as_str())
                );
                assert!(!prs::done_pr_shown(snapshot.prs[id].done_at(), now));
            }
        }
        live.request_refresh();
        live.refresh().unwrap();
        for id in ids {
            assert_eq!(
                live.snapshot().watch.prs[id].checked_at.as_deref(),
                Some(checked.as_str())
            );
        }
    }

    #[test]
    fn row81_window_focus_refreshes_only_open_prs_and_debounces() {
        let (_dir, live, _) = fixture();
        live.snapshot
            .lock()
            .unwrap()
            .open_prs
            .insert("owner/repo#53".into());
        let now = Instant::now();
        live.window_focused(now);
        assert_eq!(
            live.focused.lock().unwrap().take_due(now),
            HashSet::from(["owner/repo#53".into()])
        );
        live.window_focused(now + Duration::from_secs(1));
        assert!(
            live.focused
                .lock()
                .unwrap()
                .take_due(now + Duration::from_secs(9))
                .is_empty()
        );
        assert_eq!(
            live.focused
                .lock()
                .unwrap()
                .take_due(now + Duration::from_secs(10)),
            HashSet::from(["owner/repo#53".into()])
        );
        live.snapshot.lock().unwrap().open_prs.clear();
        live.window_focused(now + Duration::from_secs(20));
        assert!(
            live.focused
                .lock()
                .unwrap()
                .take_due(now + Duration::from_secs(20))
                .is_empty()
        );
    }
    #[test]
    fn row82_auto_tell_waits_for_idle_coordinator_and_marks_news_once() {
        let (dir, live, _) = fixture();
        let now: chrono::DateTime<chrono::Utc> = "2026-11-29T10:00:00Z".parse().unwrap();
        let mut snapshot = live.snapshot();
        let pr = snapshot.watch.prs.get_mut("owner/repo#53").unwrap();
        pr.snapshot.core.as_mut().unwrap().mergeable = Some(false);
        pr.snapshot.core.as_mut().unwrap().mergeable_state = "dirty".into();
        pr.news.push(prs::NewsItem {
            key: "conflicting:head-one".into(),
            kind: prs::NewsKind::Conflicting,
            text: "conflicts".into(),
            at: now.to_rfc3339(),
            dismissed: false,
            told: false,
            approvals_only: false,
        });
        snapshot.groups.insert(
            "example".into(),
            vec![crate::work_sidebar::PullRequestGroup {
                root: "root".into(),
                title: "Example".into(),
                prs: vec![pr.clone()],
            }],
        );
        assert!(auto_tells(&snapshot, &HashSet::new(), now).is_empty());
        let eligible = HashSet::from(["root".into()]);
        let tells = auto_tells(&snapshot, &eligible, now);
        assert_eq!(tells.len(), 1);
        assert_eq!(
            tells[0].prompt,
            gitterm_core::delegations::from_gitterm(
                "GitTerm PR watch: owner/repo#53 \"Example\": conflicts. https://github.com/owner/repo/pull/53"
            )
        );
        snapshot
            .watch
            .save(&prs::WatchFile::path_in(dir.path()))
            .unwrap();
        *live.snapshot.lock().unwrap() = snapshot;
        live.pending_told
            .lock()
            .unwrap()
            .extend(tells[0].items.iter().cloned());
        assert!(auto_tells(&live.snapshot(), &eligible, now).is_empty());
        live.mark_told(&tells[0].items).unwrap();
        assert!(live.pending_told.lock().unwrap().is_empty());
        assert!(auto_tells(&live.snapshot(), &eligible, now).is_empty());
        assert!(
            prs::WatchFile::load(&prs::WatchFile::path_in(dir.path())).prs["owner/repo#53"].news[0]
                .told
        );
        assert!(live.auto_tell);
    }
    #[test]
    fn row84_ev275_worker_transcript_pr_attaches_to_parent_once() {
        worker_attribution(true, false);
    }
    #[test]
    fn tru274_review_f1_worker_pr_establishes_unflushed_coordinator_facts() {
        worker_attribution(false, false);
    }
    #[test]
    fn tru274_rereview_f1_worker_pr_keeps_coordinator_transcript_stale() {
        crate::work_background::tests::fixture_process(
            "pr_live::tests::tru274_rereview_f1_worker_pr_keeps_coordinator_transcript_stale",
            |root| {
                std::fs::write(
                    root.join("bin/git"),
                    "#!/bin/sh\ncase \"$*\" in\n  '--no-optional-locks worktree list --porcelain') printf 'worktree %s\\nbranch refs/heads/example\\n\\n' \"$PWD\" ;;\n  *) exit 99 ;;\nesac\n",
                )
                .unwrap();
                worker_attribution(false, true);
            },
        );
    }
    fn worker_attribution(saved_parent: bool, catch_up: bool) {
        use gitterm_core::tasks::*;
        let (dir, live, _) = fixture();
        let home = dir.path().join("home");
        let transcript = home.join(".claude/projects/example/worker-chat.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, concat!(
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"id\":\"create\",\"input\":{\"command\":\"gh pr create\"}}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"create\",\"content\":\"https://github.com/example/docs/pull/20\"}]}}\n"
        )).unwrap();
        let facts = chat_facts::facts_path(
            &chat_facts::facts_dir(dir.path()),
            gitterm_core::chats::ChatBackend::Claude,
            "parent-chat",
        )
        .unwrap();
        if saved_parent {
            chat_facts::write_facts(&facts, &chat_facts::ChatFacts::default()).unwrap();
        }
        let coordinator = transcript.with_file_name("parent-chat.jsonl");
        let checkout = dir.path().join("example-checkout");
        let plan = checkout.join("notes/plan.md");
        if catch_up {
            std::fs::create_dir_all(checkout.join(".git")).unwrap();
            let lines = [
                serde_json::json!({"type":"user","message":{"content":"Implement TEST-42"}}),
                serde_json::json!({"type":"assistant","timestamp":"2026-11-29T09:00:00Z",
                    "message":{"content":[{"type":"tool_use","id":"write-plan","name":"Write",
                        "input":{"file_path":plan}}]}}),
            ];
            std::fs::write(
                &coordinator,
                lines
                    .iter()
                    .map(serde_json::Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
            // Ensure the fixture transcript predates the PR-only facts write.
            std::fs::File::options()
                .write(true)
                .open(&coordinator)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
                )
                .unwrap();
        }
        let at = "2026-11-29T10:00:00Z";
        let mut worker = Delegation::new_requested(
            NewDelegation {
                kind: DelegationKind::Implement,
                parent: DelegationParent {
                    session_uid: "example-tab".into(),
                    chat_session_id: Some("parent-chat".into()),
                    workspace: "Example".into(),
                    cwd: dir.path().into(),
                },
                child: DelegationChild::TaskSession {
                    task_id: "example-task".into(),
                    task_session_id: None,
                    conversation: Some(HarnessConversationRef {
                        backend: HarnessConversationBackend::Claude,
                        session_id: "worker-chat".into(),
                    }),
                    preset_name: None,
                    model: None,
                    role: None,
                },
                brief: "Example worker".into(),
                target: None,
                previous: None,
                options: Default::default(),
            },
            at,
        );
        worker.status = DelegationStatus::Completed;
        worker.result = Some(DelegationResult {
            handoff: Some(TaskHandoff {
                summary: "Example result".into(),
                decisions: vec![],
                next_steps: vec![],
                blockers: vec![],
                updated_by_session_id: None,
                updated_at: at.into(),
            }),
            ..Default::default()
        });
        let document = TaskStoreDocument {
            delegations: vec![worker.clone()],
            ..Default::default()
        };
        let tasks = dir.path().join("tasks.json");
        std::fs::write(&tasks, serde_json::to_vec(&document).unwrap()).unwrap();
        let store = TaskStore::load(tasks).unwrap();
        live.scan_workers(&store, &[], &home, at.parse().unwrap());
        let recorded = chat_facts::load_facts(&facts).unwrap().unwrap();
        assert_eq!(recorded.prs[0].key().id(), "example/docs#20");
        assert!(
            dir.path()
                .join("worker-pr-scans")
                .join(&worker.delegation_id)
                .is_file()
        );
        std::fs::write(transcript, b"invalid transcript").unwrap();
        live.scan_workers(&store, &[], &home, at.parse().unwrap());
        assert_eq!(chat_facts::load_facts(&facts).unwrap().unwrap(), recorded);
        if catch_up {
            chat_facts::runtime::flush_live(
                facts.parent().unwrap(),
                gitterm_core::chats::ChatBackend::Claude,
                "parent-chat",
                chat_facts::runtime::RawFacts::default(),
                vec![],
                Some(&coordinator),
                chat_facts::runtime::FactPaths {
                    home: Some(&home),
                    repos: &[],
                },
            )
            .unwrap();
            let caught = chat_facts::load_facts(&facts).unwrap().unwrap();
            assert_eq!(caught.issue_keys, ["TEST-42"]);
            assert_eq!(caught.documents, [plan]);
            assert_eq!(caught.checkouts.len(), 1);
            assert_eq!(caught.checkouts[0].dir, checkout.canonicalize().unwrap());
            assert_eq!(caught.checkouts[0].edits, 1);
            assert!(caught.backfilled && caught.documents_backfilled);
            assert_eq!(caught.prs, recorded.prs);
            assert_eq!(caught.live_created_prs, recorded.live_created_prs);
        }
    }
}

#[cfg(test)]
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

#[cfg(test)]
mod w6b_tests {
    use super::*;
    #[test]
    fn w6b_bg86_prune_unlisted_thirty_day_prs_and_match_iced_writer_bytes() {
        let (root, live, _) = super::tests::fixture();
        std::fs::write(root.path().join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Placeholder","dir":root.path(),"color":"blue","abbrev":"P","tabs":[],"chats":["root"]}]}).to_string()).unwrap();
        let now = chrono::Utc::now();
        let mut watch = prs::WatchFile::default();
        for (number, days) in [(1, 31), (2, 29), (3, 30), (4, 31), (5, -1)] {
            let key = merge_plan::PrKey {
                repo: "owner/placeholder".into(),
                number,
            };
            let mut pr = prs::WatchedPr::new(key.clone());
            pr.checked_at = Some((now - chrono::Duration::days(days)).to_rfc3339());
            watch.prs.insert(key.id(), pr);
        }
        watch.prs.get_mut("owner/placeholder#4").unwrap().checked_at = Some("invalid".into());
        watch.save(&prs::WatchFile::path_in(root.path())).unwrap();
        // Only #3 is listed; Iced retains it even on the exact boundary.
        let plan: merge_plan::MergePlan = serde_json::from_value(serde_json::json!({"root_chat_id":"root", "entries":[{"repo":"owner/placeholder","number":3,"step":1}]})).unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(root.path()), &plan).unwrap();
        live.refresh().unwrap();
        let result = live.snapshot().watch;
        assert!(!result.prs.contains_key("owner/placeholder#1"));
        for number in [2, 3, 4, 5] {
            assert!(
                result
                    .prs
                    .contains_key(&format!("owner/placeholder#{number}"))
            );
        }
        let iced = root.path().join("iced-watch.json");
        result.save(&iced).unwrap();
        assert_eq!(
            std::fs::read(iced).unwrap(),
            std::fs::read(prs::WatchFile::path_in(root.path())).unwrap()
        );
    }
}
#[cfg(test)]
impl LivePrs {
    pub(crate) fn idle_read_fixture(
        root: &std::path::Path,
        cache: Arc<gitterm_core::file_read_cache::ReadCache>,
    ) -> Self {
        let fake = tests::Fake {
            watched: prs::WatchedPr::new(merge_plan::PrKey::new("placeholder/repo", 1)),
            writes: Default::default(),
        };
        let mut live = Self::with_client(
            root,
            Snapshot::default(),
            Arc::new(move || Ok(Box::new(fake.clone()))),
        );
        live.read_cache = cache;
        live
    }
    pub(crate) fn test_due_pr(&self, id: &str) -> bool {
        self.focused.lock().unwrap().due.contains(id)
    }
}

#[cfg(test)]
pub(crate) fn run_refresh_churn(
    config: &std::path::Path,
    root: &std::path::Path,
) -> (usize, usize) {
    let log = root.join("gh.log");
    let count = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .count()
    };
    let live = LivePrs::with_client(
        config,
        Snapshot::default(),
        Arc::new(|| Ok(Box::new(gitterm_core::work::pr_live::Gh::new()?))),
    );
    std::fs::write(&log, "").unwrap();
    // Drain Iced's one-at-a-time startup branch queue, then simulate 3 minutes
    // by aging observations (the production due gate still selects each poll).
    for _ in 0..3 {
        live.refresh().unwrap();
    }
    for _ in (5..=180).step_by(5) {
        let mut watch = prs::WatchFile::load(&prs::WatchFile::path_in(config));
        for watched in watch.prs.values_mut() {
            if let Some(at) = watched.checked_at.as_ref() {
                watched.checked_at = Some(
                    (chrono::DateTime::parse_from_rfc3339(at).unwrap()
                        - chrono::Duration::seconds(5))
                    .to_rfc3339(),
                );
            }
        }
        watch.save(&prs::WatchFile::path_in(config)).unwrap();
        live.refresh().unwrap();
    }
    let gpui = count();
    let snapshot = live.snapshot();
    assert_eq!(snapshot.watch.prs.len(), 20);
    assert!(
        snapshot.watch.prs.values().all(|pr| pr.error.is_none()),
        "{:?}",
        snapshot
            .watch
            .prs
            .values()
            .filter_map(|pr| pr.error.as_ref())
            .collect::<Vec<_>>()
    );
    assert_eq!(snapshot.branch_reads.len(), 3);
    // Iced service and selection: 20 open PRs, initial read then 120s;
    // 3 startup branch lookups. Include gh binary detection in both budgets.
    std::fs::write(&log, "").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut watch = prs::WatchFile::default();
    let now = chrono::Utc::now();
    for second in (0..=180).step_by(5) {
        let at = now + chrono::Duration::seconds(second);
        let items = (0..20)
            .filter_map(|i| {
                let key = merge_plan::PrKey::new(&format!("example/repo-{i:02}"), 1);
                let w = watch
                    .prs
                    .entry(key.id())
                    .or_insert_with(|| prs::WatchedPr::new(key.clone()));
                w.due(w.interval_for(prs::OPEN_INTERVAL), at)
                    .then(|| prs::PollItem {
                        key,
                        account: None,
                        snapshot: w.snapshot.clone(),
                        etags: w.etags.clone(),
                    })
            })
            .collect::<Vec<_>>();
        if !items.is_empty() {
            let outcome = rt.block_on(prs::poll(prs::PollRequest { items }));
            for result in outcome.results {
                let (fetched, login) = result.fetched.unwrap();
                watch.prs.get_mut(&result.key.id()).unwrap().absorb(
                    fetched,
                    &login,
                    &at.to_rfc3339(),
                );
            }
        }
    }
    for i in 0..3 {
        rt.block_on(prs::branch_prs(
            &format!("example/repo-{i:02}"),
            "TRU-274-fixture",
            None,
        ))
        .unwrap();
    }
    let iced = count() + 1; // OnceLock gh --version ran only in the first path.
    eprintln!("churn 3min gh GPUI={gpui} Iced={iced}");
    (gpui, iced)
}

#[test]
fn poisoned_pr_snapshot_reports_error_and_stops_refresh() {
    let (_root, live, _) = tests::fixture();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = live.snapshot.lock().unwrap();
        panic!("fixture interrupted publication");
    }));
    assert!(live.read(|snapshot| snapshot.error.is_some()));
    assert!(
        live.try_snapshot()
            .map(drop)
            .unwrap_err()
            .contains("Read PR snapshot")
    );
    assert!(live.refresh().unwrap_err().contains("Read PR snapshot"));
    live.request_task_branch(&gitterm_core::work::pr_discovery::TaskBranch {
        repo: "owner/repo".into(),
        branch: "fixture".into(),
    });
}

fn mirror_command(
    link: &Arc<dyn crate::local_agent::LocalAgentLink>,
    command: gitterm_core::work::pr_watch::Command,
) -> Result<serde_json::Value, String> {
    use gitterm_core::remote::client::{HostAction, PrWatchAction};
    let command_json =
        serde_json::to_string(&command).map_err(|e| format!("Encode PR command: {e}"))?;
    link.host_action(HostAction::PrWatch(PrWatchAction { command_json }))
}
fn command_sender(
    link: Arc<dyn crate::local_agent::LocalAgentLink>,
    executor: gpui::BackgroundExecutor,
) -> tokio::sync::mpsc::UnboundedSender<gitterm_core::work::pr_watch::Command> {
    let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
    let requests = executor.clone();
    executor
        .spawn(async move {
            while let Some(command) = commands.recv().await {
                let link = link.clone();
                requests
                    .spawn(async move {
                        if let Err(error) = mirror_command(&link, command) {
                            eprintln!("[pr-watch] {error}");
                        }
                    })
                    .detach();
            }
        })
        .detach();
    sender
}

#[test]
fn slow_forwarded_pr_command_does_not_delay_unrelated_command() {
    struct Link {
        entered: std::sync::mpsc::Sender<()>,
        completed: std::sync::mpsc::Sender<()>,
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }
    impl crate::local_agent::LocalAgentLink for Link {
        fn connect(
            &self,
            _: crate::local_agent::Hello,
        ) -> Result<crate::local_agent::Connection, String> {
            Err("unused".into())
        }
        fn host_action(
            &self,
            action: gitterm_core::remote::client::HostAction,
        ) -> Result<serde_json::Value, String> {
            let gitterm_core::remote::client::HostAction::PrWatch(action) = action else {
                panic!("expected PR action");
            };
            if matches!(
                serde_json::from_str(&action.command_json).unwrap(),
                gitterm_core::work::pr_watch::Command::Wake
            ) {
                self.entered.send(()).unwrap();
                let (mutex, ready) = &*self.release;
                let _done = ready
                    .wait_while(mutex.lock().unwrap(), |done| !*done)
                    .unwrap();
            } else {
                self.completed.send(()).unwrap();
            }
            Ok(serde_json::json!({"ok":true}))
        }
    }
    let (entered, started) = std::sync::mpsc::channel();
    let (completed, finished) = std::sync::mpsc::channel();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let executor = gpui::BackgroundExecutor::new(Arc::new(gpui::ThreadedDispatcher::new()));
    let sender = command_sender(
        Arc::new(Link {
            entered,
            completed,
            release: release.clone(),
        }),
        executor,
    );
    sender
        .send(gitterm_core::work::pr_watch::Command::Wake)
        .unwrap();
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    sender
        .send(gitterm_core::work::pr_watch::Command::WindowFocused)
        .unwrap();
    let responsive = finished.recv_timeout(Duration::from_millis(500));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    responsive.expect("forwarding queue serialized unrelated commands");
}

impl LivePrs {
    pub(crate) fn local_fact_writes(cx: &App) -> bool {
        cx.try_global::<Self>().is_none_or(|live| !live.is_mirror())
    }
    pub(crate) fn is_mirror(&self) -> bool {
        self.mirror.is_some()
    }
    fn forward(
        &self,
        command: gitterm_core::work::pr_watch::Command,
    ) -> Result<serde_json::Value, String> {
        let link = self
            .mirror
            .as_ref()
            .ok_or("PR mirror unavailable")?
            .as_ref()
            .map_err(Clone::clone)?;
        mirror_command(link, command)
    }
    fn queue(&self, command: gitterm_core::work::pr_watch::Command) {
        if let Some(sender) = &self.mirror_commands {
            let _ = sender.send(command);
        }
    }
    pub(crate) fn mirror_unavailable(&self, error: String) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.error = Some(error);
        }
    }
    pub(crate) fn prepare_snapshot(
        &self,
        json: String,
        previous_json: Option<&str>,
    ) -> Result<Option<PreparedSnapshot>, String> {
        if previous_json == Some(json.as_str()) {
            return Ok(None);
        }
        #[cfg(test)]
        crate::roster_sync_tests::PR_PARSES.set(crate::roster_sync_tests::PR_PARSES.get() + 1);
        let agent: gitterm_core::work::pr_watch::Snapshot =
            serde_json::from_str(&json).map_err(|e| format!("Read agent PR snapshot: {e}"))?;
        let snapshot = Snapshot {
            watch: agent.watch,
            plans: agent.plans,
            accounts: agent.accounts,
            logins: agent.logins,
            groups: agent.groups,
            found: agent.found,
            index: agent.index.into(),
            links: agent.links.into(),
            error: agent.error,
            ..Default::default()
        };
        let previous = crate::lock(&self.snapshot, "Compare agent PR snapshot")?;
        let rendered_changed = !snapshot.rendered_eq(&previous);
        let timestamp_changed = !rendered_changed
            && (snapshot.groups != previous.groups || snapshot.watch != previous.watch);
        Ok(Some(PreparedSnapshot {
            json,
            snapshot,
            rendered_changed,
            timestamp_changed,
        }))
    }

    pub(crate) fn accept_snapshot(&self, prepared: PreparedSnapshot) -> Result<String, String> {
        let mut snapshot = crate::lock(&self.snapshot, "Publish agent PR snapshot")?;
        *snapshot = prepared.snapshot;
        Ok(prepared.json)
    }
    pub(crate) fn facts_job(
        &self,
        command: gitterm_core::work::pr_watch::Command,
    ) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let live = self.clone();
        move || live.forward(command).map(|_| ())
    }
}

// Frozen pre-split path for full Snapshot equivalence fixtures.
#[cfg(test)]
impl LivePrs {
    fn legacy_refresh_cached(&self) -> Result<(), String> {
        let _serial = self.serial.lock().map_err(|_| "PR watch lock poisoned")?;
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        drop(crate::lock(&self.snapshot, "Read PR snapshot")?);
        let catalog = crate::workspace_config::IcedCatalog::read(&self.root)
            .map_err(|e| format!("PR workspaces: {e:#}"))?;
        let store = gitterm_core::tasks::TaskStore::load_read_only(self.root.join("tasks.json"))
            .map_err(|e| e.to_string())?;
        let workspaces: Vec<_> = catalog
            .workspaces()
            .iter()
            .chain(catalog.closed())
            .cloned()
            .collect();
        let links = crate::data::iced_chat_links(&workspaces, &store);
        #[cfg(not(test))]
        if let Some(home) = dirs::home_dir() {
            self.scan_workers(&store, &workspaces, &home, chrono::Utc::now());
        }
        let facts = chat_facts::facts_dir(&self.root);
        let explicit_refresh = self.refresh_requested.swap(false, Ordering::SeqCst);
        if explicit_refresh && let Some(home) = &self.home {
            crate::data::clear_local_chat_repo_roots(home);
        }
        let index = read_pr_index(&self.root, &workspaces, &links, self.home.as_deref());
        let mut snapshot = self.try_snapshot()?;
        snapshot.reload_watch(&prs::WatchFile::path_in(&self.root))?;
        snapshot.plans = merge_plan::load_plans(&merge_plan::plans_dir(&self.root));
        snapshot.accounts = read_accounts(&self.root)?;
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
        snapshot.links = Arc::new(links);
        snapshot.index = Arc::new(index);
        for id in crate::lock(&self.focused, "Read focused PR schedule")?.take_due(Instant::now()) {
            if let Some(pr) = snapshot.watch.prs.get_mut(&id)
                && !pr.done()
            {
                pr.checked_at = None;
            }
        }
        snapshot.open_prs.clear();
        snapshot.groups.clear();
        snapshot.found.clear();
        let uid_to_chat = workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .filter_map(|t| Some((t.session_uid.clone()?, t.chat_session_id.clone()?)))
            .collect();
        let branches = gitterm_core::work::pr_discovery::task_branches(
            &store,
            chrono::Utc::now(),
            &uid_to_chat,
        );
        snapshot
            .branch_reads
            .retain(|branch, _| branches.iter().any(|(_, wanted)| branch == wanted));
        let mut client = (self.client)()?;
        let next_branch = {
            // Keep requests outside the published snapshot: a completion while
            // gh is running must survive publication of that older snapshot.
            let mut pending = crate::lock(&self.branches_pending, "Access pending PR branches")?;
            pending.retain(|branch| branches.iter().any(|(_, b)| b == branch));
            if !self.branches_started.swap(true, Ordering::SeqCst) || explicit_refresh {
                for (_, branch) in &branches {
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
        for workspace in &workspaces {
            if workspace.is_legacy_remote()
                || matches!(
                    workspace.location,
                    Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
                )
                || (!workspace.active && !workspace.is_parked())
            {
                continue;
            }
            let mut roots: Vec<_> = if workspace.chats.is_empty() {
                let chats = gitterm_core::work::summary::work_chats(
                    &snapshot.index,
                    std::path::Path::new(&workspace.dir),
                );
                gitterm_core::work::summary::coordinators(
                    &chats,
                    &snapshot.index,
                    std::time::SystemTime::now(),
                )
                .into_iter()
                .filter(|c| c.recent)
                .map(|c| (c.id, c.title))
                .collect()
            } else {
                workspace
                    .chats
                    .iter()
                    .map(|id| {
                        (
                            id.clone(),
                            snapshot
                                .index
                                .iter()
                                .find(|e| e.id == *id)
                                .map(|e| e.title.clone())
                                .unwrap_or_else(|| id.chars().take(8).collect()),
                        )
                    })
                    .collect()
            };
            for chat in workspace
                .tabs
                .iter()
                .filter_map(|t| t.chat_session_id.as_deref())
            {
                let root =
                    chat_facts::root_chat_of(&snapshot.index, chat, || (*snapshot.links).clone());
                if !roots.iter().any(|(id, _)| *id == root) {
                    roots.push((root.clone(), root.chars().take(8).collect()));
                }
            }
            let interval = if workspace.active {
                prs::OPEN_INTERVAL
            } else {
                prs::PARKED_INTERVAL
            };
            let mut groups = Vec::new();
            for (root, title) in roots {
                DISCOVERY_COUNTS.update(|mut counts| {
                    counts.parents_map_builds += 1;
                    counts
                });
                let saved = chat_facts::load_root_prs(
                    &facts,
                    &snapshot.index,
                    &snapshot.links,
                    &root,
                    |m| eprintln!("{m}"),
                );
                let branch_prs = branches
                    .iter()
                    .filter(|(origin, _)| {
                        chat_facts::root_chat_of(&snapshot.index, &origin.chat, || {
                            (*snapshot.links).clone()
                        }) == root
                    })
                    .flat_map(|(origin, branch)| {
                        snapshot
                            .branch_reads
                            .get(branch)
                            .into_iter()
                            .flat_map(|(_, prs)| prs)
                            .filter(move |found| {
                                found.created_at >= origin.started_at
                                    && origin.before.is_none_or(|before| found.created_at < before)
                            })
                            .map(|found| &found.pr)
                    });
                let found =
                    chat_facts::root_prs(&snapshot.index, &root, saved.iter().chain(branch_prs));
                let mut keys: Vec<_> = snapshot
                    .plans
                    .get(&root)
                    .into_iter()
                    .flat_map(|p| &p.entries)
                    .map(|e| e.key())
                    .collect();
                for pr in &found {
                    if !keys.iter().any(|k| k.id() == pr.key().id()) {
                        keys.push(pr.key());
                    }
                }
                snapshot.found.insert(root.clone(), found);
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
                groups.push(crate::work_sidebar::PullRequestGroup { root, title, prs });
            }
            snapshot
                .groups
                .insert(crate::workspace_config::iced_layout_key(workspace), groups);
        }
        prune_unlisted(
            &mut snapshot.watch,
            &wanted.iter().map(|(key, _)| key.id()).collect(),
            chrono::Utc::now(),
        );
        let result = gitterm_core::work::pr_live::poll_and_save(
            &mut snapshot.watch,
            wanted,
            &snapshot.accounts,
            &prs::WatchFile::path_in(&self.root),
            &mut *client,
        );
        snapshot.watch_dirty = result.is_err();
        if let Ok(logins) = &result {
            snapshot.logins.extend(logins.clone());
        }
        for groups in snapshot.groups.values_mut() {
            for group in groups {
                for pr in &mut group.prs {
                    if let Some(watched) = snapshot.watch.prs.get(&pr.key.id()) {
                        *pr = watched.clone();
                    }
                }
            }
        }
        snapshot.error = result.as_ref().err().cloned();
        let mut published = crate::lock(&self.snapshot, "Access PR snapshot")?;
        *published = snapshot;
        if result.is_ok() {
            crate::lock(&self.pending_told, "Access pending PR news")?.retain(|(pr, key)| {
                !published
                    .watch
                    .prs
                    .get(pr)
                    .is_some_and(|pr| pr.news.iter().any(|n| n.key == *key && n.told))
            });
        }
        result.map(|_| ())
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use gitterm_core::{
        merge_plan::PrKey,
        prs::{Fetched, PrSnapshot},
        work::pr_actions::RunPrAction,
    };

    #[derive(Clone, Default)]
    struct Polls(Arc<Mutex<Vec<String>>>);
    impl Github for Polls {
        type Credential = String;
        fn identity(&mut self, _: Option<&str>) -> Result<(String, String), String> {
            Ok(("fixture-token".into(), "fixture-login".into()))
        }
        fn fetch(
            &mut self,
            key: &PrKey,
            _: &PrSnapshot,
            _: &BTreeMap<String, String>,
            _: &String,
        ) -> Result<Fetched, String> {
            self.0.lock().unwrap().push(key.id());
            Ok(Fetched {
                snapshot: Default::default(),
                etags: Default::default(),
            })
        }
        fn run(&mut self, _: &RunPrAction, _: &str, _: &String) -> Result<String, String> {
            panic!("read-only fixture")
        }
    }
    fn fixture(transcripts: usize, facts: usize) -> (tempfile::TempDir, LivePrs, Polls) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home/.claude/projects/fixture");
        std::fs::create_dir_all(&home).unwrap();
        for i in 0..transcripts {
            std::fs::write(home.join(format!("chat-{i}.jsonl")),
                serde_json::json!({"type":"user", "cwd":root.path(), "message":{"content":format!("Chat {i}")}}).to_string()).unwrap();
        }
        let dir = chat_facts::facts_dir(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..facts {
            let value = serde_json::json!({"prs":[{"repo":"example/fixture", "number":i+1, "url":format!("https://github.com/example/fixture/pull/{}",i+1)}]});
            std::fs::write(
                chat_facts::facts_path(
                    &dir,
                    gitterm_core::chats::ChatBackend::Claude,
                    &format!("chat-{i}"),
                )
                .unwrap(),
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
        }
        // Hosted chats leave facts to their live writer: catch-up must not rewrite
        // these files from the intentionally minimal transcript fixture.
        let chats: Vec<_> = (0..facts).map(|i| format!("chat-{i}")).collect();
        let tabs: Vec<_> = chats
            .iter()
            .map(|chat| {
                serde_json::json!({"dir":root.path(), "tab_kind":"agent", "chat_session_id":chat,
            "agent_config":{"backend":"claude", "model":"default"}})
            })
            .collect();
        std::fs::write(root.path().join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[
            {"name":"Fixture", "dir":root.path(), "abbrev":"F", "color":"blue", "chats":chats, "tabs":tabs}
        ]}).to_string()).unwrap();
        let polls = Polls::default();
        let client = polls.clone();
        let live = LivePrs::with_client(
            root.path(),
            Snapshot::default(),
            Arc::new(move || Ok(Box::new(client.clone()))),
        );
        (root, live, polls)
    }

    fn add_task_delegation(root: &std::path::Path, chat: &str, branch: &str) {
        use gitterm_core::tasks::*;
        let now = chrono::Utc::now().to_rfc3339();
        let task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: "fixture-task".into(),
                title: "Fixture task".into(),
                objective: "Fixture".into(),
                workspace: WorkspaceIdentity {
                    name: "Fixture".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: root.to_path_buf(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: root.join(".git"),
                    remote_url: Some("https://github.com/example/fixture.git".into()),
                },
                issue: None,
                base: GitBase {
                    reference: "main".into(),
                    commit: "fixture-sha".into(),
                },
                branch: branch.into(),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
            },
            now.clone(),
        );
        let delegation = Delegation::new_requested(
            NewDelegation {
                kind: DelegationKind::Implement,
                parent: DelegationParent {
                    session_uid: "fixture-tab".into(),
                    chat_session_id: Some(chat.into()),
                    workspace: "Fixture".into(),
                    cwd: root.into(),
                },
                child: DelegationChild::TaskSession {
                    task_id: "fixture-task".into(),
                    task_session_id: None,
                    conversation: None,
                    preset_name: None,
                    model: None,
                    role: None,
                },
                brief: "Fixture".into(),
                target: None,
                previous: None,
                options: Default::default(),
            },
            now,
        );
        let document = TaskStoreDocument {
            tasks: vec![task],
            delegations: vec![delegation],
            ..Default::default()
        };
        std::fs::write(
            root.join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn requested_branch_survives_fast_pass_before_discovery() {
        let (root, mut live, _) = fixture(2, 2);
        live.refresh().unwrap(); // Cache discovery without the new task branch.
        let branch = gitterm_core::work::pr_discovery::TaskBranch {
            repo: "example/fixture".into(),
            branch: "TRU-274-fixture".into(),
        };
        add_task_delegation(root.path(), "chat-0", &branch.branch);
        #[derive(Clone)]
        struct RequestOnFetch(LivePrs, gitterm_core::work::pr_discovery::TaskBranch);
        impl Github for RequestOnFetch {
            type Credential = String;
            fn identity(&mut self, _: Option<&str>) -> Result<(String, String), String> {
                Ok(("fixture-token".into(), "fixture-login".into()))
            }
            fn fetch(
                &mut self,
                _: &PrKey,
                _: &PrSnapshot,
                _: &BTreeMap<String, String>,
                _: &String,
            ) -> Result<Fetched, String> {
                self.0.request_task_branch(&self.1);
                Ok(Fetched {
                    snapshot: Default::default(),
                    etags: Default::default(),
                })
            }
            fn run(&mut self, _: &RunPrAction, _: &str, _: &String) -> Result<String, String> {
                panic!("read-only fixture")
            }
        }
        let request_live = live.clone();
        let request_branch = branch.clone();
        live.client = Arc::new(move || {
            Ok(Box::new(RequestOnFetch(
                request_live.clone(),
                request_branch.clone(),
            )))
        });
        if let Ok(mut snapshot) = live.snapshot.lock() {
            for watched in snapshot.watch.prs.values_mut() {
                watched.checked_at = None;
            }
            snapshot.watch_dirty = true;
        }
        // The request arrives while poll_and_save is in flight, after this
        // fast pass has already selected its discovery snapshot.
        live.discovery_dirty.store(false, Ordering::SeqCst);
        live.refresh().unwrap();
        assert!(live.branches_pending.lock().unwrap().contains(&branch));

        live.wake();
        live.refresh().unwrap();
        assert!(live.snapshot().branch_reads.contains_key(&branch));
    }

    #[test]
    fn fast_passes_poll_backlog_once_without_rediscovering_3000_transcripts_600_facts() {
        let (_root, live, polls) = fixture(3000, 600);
        DISCOVERY_COUNTS.set(Default::default());
        live.refresh().unwrap();
        let counts = live.read_cache.counts();
        assert_eq!(polls.0.lock().unwrap().len(), 25);
        assert_eq!(live.snapshot().index.len(), 3000);
        assert_eq!(
            DISCOVERY_COUNTS.get(),
            DiscoveryCounts {
                index_refreshes: 1,
                facts_dir_listings: 1,
                parents_map_builds: 1
            }
        );
        // Prevent wall-clock scheduling noise from turning this deterministic
        // backlog test into a periodic rediscovery test on a slow CI host.
        for _ in 1..24 {
            live.discovery.lock().unwrap().as_mut().unwrap().at = Instant::now();
            live.refresh().unwrap();
        }
        let polled = polls.0.lock().unwrap();
        assert_eq!(polled.len(), 600);
        assert_eq!(polled.iter().collect::<HashSet<_>>().len(), 600);
        assert_eq!(
            DISCOVERY_COUNTS.get(),
            DiscoveryCounts {
                index_refreshes: 1,
                facts_dir_listings: 1,
                parents_map_builds: 1
            }
        );
        // A few watch-file reads are allowed after each atomic poll save. No
        // discovery input may be read/parsed again during backlog draining.
        let after_counts = live.read_cache.counts();
        for (path, before) in counts {
            if path != prs::WatchFile::path_in(&live.root) {
                assert_eq!(after_counts.get(&path), Some(&before), "{}", path.display());
            }
        }
        eprintln!(
            "600 PRs: 24 batches; discovery index/list/parents=1/1/1 (pre-split would be 24/24/14400)"
        );
    }

    #[test]
    fn noted_pr_mid_burst_and_wake_refresh_discover_on_next_pass() {
        let (_root, live, polls) = fixture(60, 60);
        DISCOVERY_COUNTS.set(Default::default());
        live.refresh().unwrap();
        assert!(live.snapshot().poll_due());
        let noted = PrRef {
            extra: Default::default(),
            repo: "Example/New".into(),
            number: 900,
            url: "https://github.com/Example/New/pull/900".into(),
        };
        live.note_live_prs("chat-0", std::slice::from_ref(&noted))
            .unwrap();
        assert!(live.discovery_dirty.load(Ordering::SeqCst));
        live.refresh().unwrap();
        let snapshot = live.snapshot();
        assert!(snapshot.found["chat-0"].contains(&noted));
        assert!(
            snapshot
                .groups
                .values()
                .flatten()
                .find(|group| group.root == "chat-0")
                .unwrap()
                .prs
                .iter()
                .any(|pr| pr.key.id() == "example/new#900")
        );
        assert_eq!(DISCOVERY_COUNTS.get().index_refreshes, 2);
        live.wake();
        live.refresh().unwrap();
        assert_eq!(DISCOVERY_COUNTS.get().index_refreshes, 3);
        // The full cadence is independent of the shorter follow-up schedule.
        live.discovery.lock().unwrap().as_mut().unwrap().at =
            Instant::now() - Duration::from_secs(5);
        live.refresh().unwrap();
        assert_eq!(DISCOVERY_COUNTS.get().index_refreshes, 4);
        live.request_refresh();
        live.refresh().unwrap();
        assert_eq!(DISCOVERY_COUNTS.get().index_refreshes, 5);
        assert!(!polls.0.lock().unwrap().is_empty());
    }

    #[test]
    fn backlog_discovery_counters_match_pre_split_baseline() {
        let (_root, mut live, _) = fixture(60, 60);
        live.read_cache = Arc::new(gitterm_core::file_read_cache::ReadCache::recording());
        DISCOVERY_COUNTS.set(Default::default());
        for _ in 0..3 {
            live.read_cache
                .scope(|| live.legacy_refresh_cached())
                .unwrap();
        }
        let before = DISCOVERY_COUNTS.get();
        let old_reads = live
            .read_cache
            .counts()
            .values()
            .map(|count| count.reads)
            .sum::<usize>();
        let old_parses = live
            .read_cache
            .counts()
            .values()
            .map(|count| count.parses)
            .sum::<usize>();
        assert_eq!(
            before,
            DiscoveryCounts {
                index_refreshes: 3,
                facts_dir_listings: 3,
                parents_map_builds: 180
            }
        );
        DISCOVERY_COUNTS.set(Default::default());
        live.read_cache = Arc::new(gitterm_core::file_read_cache::ReadCache::recording());
        for _ in 0..3 {
            live.refresh().unwrap();
        }
        let after = DISCOVERY_COUNTS.get();
        assert_eq!(
            after,
            DiscoveryCounts {
                index_refreshes: 1,
                facts_dir_listings: 1,
                parents_map_builds: 1
            }
        );
        let new_reads = live
            .read_cache
            .counts()
            .values()
            .map(|count| count.reads)
            .sum::<usize>();
        let new_parses = live
            .read_cache
            .counts()
            .values()
            .map(|count| count.parses)
            .sum::<usize>();
        assert!(new_reads < old_reads && new_parses < old_parses);
        eprintln!(
            "3 passes / 60 roots: before={before:?}; after={after:?}; ReadCache reads/parses={old_reads}/{old_parses} -> {new_reads}/{new_parses}"
        );
    }

    #[test]
    fn wake_during_poll_survives_discovery_publication() {
        let (_root, mut live, polls) = fixture(2, 2);
        let dirty = live.discovery_dirty.clone();
        let client = polls.clone();
        live.client = Arc::new(move || {
            dirty.store(true, Ordering::SeqCst);
            Ok(Box::new(client.clone()))
        });
        DISCOVERY_COUNTS.set(Default::default());
        live.refresh().unwrap();
        assert!(live.discovery_dirty.load(Ordering::SeqCst));
        live.client = Arc::new(move || Ok(Box::new(polls.clone())));
        live.refresh().unwrap();
        assert_eq!(DISCOVERY_COUNTS.get().index_refreshes, 2);
        assert!(!live.discovery_dirty.load(Ordering::SeqCst));
    }

    #[test]
    fn unpublished_discovery_retries_after_client_error() {
        let (_root, mut live, polls) = fixture(2, 2);
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        live.client = Arc::new(move || {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err("fixture client unavailable".into());
            }
            Ok(Box::new(polls.clone()))
        });
        assert_eq!(live.refresh().unwrap_err(), "fixture client unavailable");
        assert!(live.discovery.lock().unwrap().is_none());
        live.refresh().unwrap();
        assert_eq!(live.snapshot().index.len(), 2);
        assert_eq!(live.snapshot().found.len(), 2);
        assert_eq!(live.snapshot().watch.prs.len(), 2);
    }

    #[test]
    fn refresh_retries_after_discovery_error() {
        let (root, live, polls) = fixture(2, 2);
        git2::Repository::init(root.path()).unwrap();
        live.refresh().unwrap();
        let branch = gitterm_core::work::pr_discovery::TaskBranch {
            repo: "example/fixture".into(),
            branch: "TRU-274-fixture".into(),
        };
        live.read_cache
            .scope(|| {
                let mut snapshot = live.snapshot.lock().unwrap();
                for watched in snapshot.watch.prs.values_mut() {
                    watched.checked_at = Some(chrono::Utc::now().to_rfc3339());
                }
                snapshot
                    .branch_reads
                    .insert(branch.clone(), ("read".into(), Vec::new()));
                Ok::<_, String>(())
            })
            .unwrap();
        let poll_count = polls.0.lock().unwrap().len();
        live.refresh_requested.store(true, Ordering::SeqCst);
        std::fs::write(root.path().join("tasks.json"), b"invalid tasks").unwrap();
        assert!(live.refresh().is_err());
        assert!(live.refresh_requested.load(Ordering::SeqCst));
        assert!(
            live.snapshot()
                .watch
                .prs
                .values()
                .all(|pr| pr.checked_at.is_some())
        );

        add_task_delegation(root.path(), "chat-0", &branch.branch);
        live.refresh().unwrap();
        assert!(!live.refresh_requested.load(Ordering::SeqCst));
        assert!(live.snapshot().branch_reads.contains_key(&branch));
        assert!(polls.0.lock().unwrap().len() > poll_count);
        assert!(
            gitterm_core::find::shared_local_index(live.home.as_deref().unwrap())
                .counts()
                .git_calls
                > 0
        );
        assert!(
            live.snapshot().watch.prs["example/fixture#1"]
                .checked_at
                .is_some()
        );
    }

    #[test]
    fn split_discovery_snapshot_equals_pre_split_path() {
        let (root, live, _) = fixture(8, 8);
        let path = root.path().join("workspaces.json");
        let mut catalog: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        catalog["workspaces"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name":"Parked", "dir":root.path(), "abbrev":"P", "color":"blue", "active":false,
                "chats":["chat-0", "chat-1"], "tabs":[]
            }));
        std::fs::write(path, serde_json::to_vec(&catalog).unwrap()).unwrap();
        catalog["workspaces"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name":"Coordinators", "dir":root.path(), "abbrev":"C", "color":"blue",
                "chats":[], "tabs":[]
            }));
        std::fs::write(
            root.path().join("workspaces.json"),
            serde_json::to_vec(&catalog).unwrap(),
        )
        .unwrap();
        add_task_delegation(root.path(), "chat-0", "TRU-274-fixture");
        let plan = serde_json::from_value(serde_json::json!({"root_chat_id":"chat-0", "entries":[
            {"repo":"EXAMPLE/fixture", "number":1, "step":1},
            {"repo":"example/plan-only", "number":100, "step":2}
        ]}))
        .unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(root.path()), &plan).unwrap();
        live.branches_started.store(true, Ordering::SeqCst);
        live.refresh().unwrap();
        let branch = gitterm_core::work::pr_discovery::TaskBranch {
            repo: "example/fixture".into(),
            branch: "TRU-274-fixture".into(),
        };
        live.request_task_branch(&branch);
        live.discovery_dirty.store(false, Ordering::SeqCst);
        live.refresh().unwrap(); // Branch lookup merges on a fast pass.
        assert!(live.snapshot().branch_reads.contains_key(&branch));
        let expected = live.snapshot();
        live.read_cache
            .scope(|| live.legacy_refresh_cached())
            .unwrap();
        assert!(
            expected == live.snapshot(),
            "full Snapshot must match pre-split path"
        );
        live.refresh().unwrap();
        assert!(
            expected == live.snapshot(),
            "fast path must preserve the full Snapshot"
        );
    }
}

#[test]
fn mirror_mode_never_starts_local_input_watcher_probe_or_safety_walk() {
    let root = tempfile::tempdir().unwrap();
    let mut live = LivePrs::with_client(
        root.path(),
        Snapshot::default(),
        Arc::new(|| panic!("mirror cannot create a local GitHub client")),
    );
    live.mirror = Some(Err("fixture agent unavailable".into()));
    let home = live.home.clone().unwrap();
    let owner = gitterm_core::find::shared_local_index(&home);
    DISCOVERY_COUNTS.set(DiscoveryCounts::default());
    let before = owner.inputs.counts();
    for _ in 0..70 {
        assert!(live.refresh().is_err());
        live.poll_worker_jobs().unwrap();
    }
    let after = owner.inputs.counts();
    assert_eq!(after.stream_starts, before.stream_starts);
    assert_eq!(after.probes, before.probes);
    assert_eq!(owner.counts(), Default::default());
    assert!(!owner.inputs.registered());
    assert_eq!(DISCOVERY_COUNTS.get(), DiscoveryCounts::default());
}
