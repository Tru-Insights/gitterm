use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use gitterm_core::status::{
    GitStatusSnapshot, GitStatusState, RepoStatus, StatusCommand, StatusEvent,
};
use tokio::{
    sync::{watch, Notify},
    task::JoinSet,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{pb, require_scoped_path, wire};
use pb::{
    repo_checkout_event::Update, RepoCheckoutDelta, RepoCheckoutEvent, RepoCheckoutSnapshot,
    RepoCursor, RepoDemandEvent, RepoSetDemandRequest,
};

const DEMAND_INTERVAL: Duration = Duration::from_millis(100);
const WORKTREE_INTERVAL: Duration = Duration::from_secs(15);
// This catches hung Git processes, not slow but legitimate checkout runs.
const REPO_GIT_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const HISTORY_LIMIT: usize = 256;

pub(in crate::agentd) struct Feeds {
    pub epoch: String,
    serial: AtomicU64,
    git: wire::Git,
    registry: Mutex<Registry>,
    progress: std::sync::RwLock<std::sync::Weak<super::super::task_host::progress::Inbox>>,
    pub(super) branches: super::branches::BranchFeeds,
    pub(in crate::agentd) worktree_changes: tokio::sync::broadcast::Sender<PathBuf>,
    #[cfg(test)]
    pub collects: AtomicU64,
    #[cfg(all(test, target_os = "macos"))]
    pub completed_status: AtomicU64,
    #[cfg(test)]
    pub before_worktree_git: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub after_status_git: Mutex<Option<watch::Sender<Instant>>>,
}

#[derive(Default)]
struct Registry {
    feeds: HashMap<PathBuf, Arc<CheckoutFeed>>,
    streams: HashMap<String, PathBuf>,
}

struct CheckoutFeed {
    root: PathBuf,
    state: Mutex<FeedState>,
    wake: Notify,
    published: watch::Sender<u64>,
}

#[derive(Default)]
struct FeedState {
    viewers: HashMap<String, Viewer>,
    pending: HashSet<String>,
    focused: usize,
    worktrees: usize,
    force_worktrees: bool,
    sweep: Option<CancellationToken>,
    snapshot: Option<Arc<Snapshot>>,
    history: VecDeque<Change>,
}

impl FeedState {
    fn push_change(&mut self, change: Change) {
        if self.history.len() == HISTORY_LIMIT {
            self.history.pop_front();
        }
        self.history.push_back(change);
    }
}

#[derive(Clone)]
pub(super) struct Snapshot {
    revision: u64,
    status_revision: u64,
    status: Arc<RepoStatus>,
    worktrees: Option<Arc<pb::RepoWorktrees>>,
    worktree_access: WorktreeAccess,
}

#[derive(Clone)]
pub(super) struct Change {
    prior: u64,
    revision: u64,
    delta: Arc<RepoCheckoutDelta>,
}

struct Viewer {
    principal: super::Principal,
    focused: bool,
    fields: Fields,
    grants: Option<Arc<[PathBuf]>>,
    last_demand: Option<Instant>,
    pending: Demand,
}

#[derive(Clone, Default, PartialEq, Eq)]
enum WorktreeAccess {
    All,
    #[default]
    NoDemand,
    Granted(Arc<std::collections::BTreeSet<PathBuf>>),
}

impl WorktreeAccess {
    fn allows(&self, path: &Path) -> bool {
        match self {
            Self::All => true,
            Self::NoDemand => false,
            Self::Granted(grants) => path.ancestors().any(|parent| grants.contains(parent)),
        }
    }

    fn covers(&self, demand: &Self) -> bool {
        match demand {
            Self::NoDemand => true,
            Self::All => matches!(self, Self::All),
            Self::Granted(grants) => grants.iter().all(|grant| self.allows(grant)),
        }
    }

    fn for_viewers<'a>(viewers: impl Iterator<Item = &'a Viewer>) -> Self {
        let mut paths = std::collections::BTreeSet::new();
        for viewer in viewers.filter(|viewer| viewer.fields.worktrees) {
            let Some(grants) = &viewer.grants else {
                return Self::All;
            };
            paths.extend(grants.iter().cloned());
        }
        if paths.is_empty() {
            Self::NoDemand
        } else {
            Self::Granted(Arc::new(paths))
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Fields {
    pub status: bool,
    pub worktrees: bool,
}

#[derive(Default)]
struct Demand {
    focused: Option<bool>,
    reset: bool,
    wake: bool,
    input: bool,
}

impl Demand {
    fn merge(&mut self, request: RepoSetDemandRequest, event: RepoDemandEvent) {
        self.focused = request.focused.or(self.focused);
        match event {
            RepoDemandEvent::Unspecified => {}
            RepoDemandEvent::Wake | RepoDemandEvent::EnterGit => self.wake = true,
            RepoDemandEvent::Input => self.input = true,
            RepoDemandEvent::ContextChanged => {
                self.reset = true;
                self.wake = true;
            }
        }
    }

    fn ready(&self) -> bool {
        self.focused.is_some() || self.reset || self.wake || self.input
    }

    fn reduce(self, reducer: &mut GitStatusState, now: Instant) {
        for (apply, event) in [
            (self.reset, StatusEvent::Reset),
            (self.wake, StatusEvent::Wake),
            (self.input, StatusEvent::Input),
        ] {
            if apply {
                reducer.reduce(event, now.into_std());
            }
        }
    }
}

pub(super) struct Subscription {
    registry: Arc<Feeds>,
    feed: Arc<CheckoutFeed>,
    pub id: String,
    pub updates: watch::Receiver<u64>,
    fields: Fields,
    required_worktrees: WorktreeAccess,
    worktrees_deferred: bool,
}

pub(super) enum Published {
    Snapshot { current: Arc<Snapshot>, reset: bool },
    Change(Change),
    Resumed(u64),
}

impl Feeds {
    pub fn new() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            serial: AtomicU64::new(0),
            git: wire::Git::with_timeout(REPO_GIT_TIMEOUT),
            registry: Mutex::default(),
            progress: std::sync::RwLock::default(),
            branches: super::branches::BranchFeeds::default(),
            worktree_changes: tokio::sync::broadcast::channel(32).0,
            #[cfg(test)]
            collects: AtomicU64::new(0),
            #[cfg(all(test, target_os = "macos"))]
            completed_status: AtomicU64::new(0),
            #[cfg(test)]
            before_worktree_git: Mutex::new(None),
            #[cfg(test)]
            after_status_git: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(in crate::agentd) fn with_test_git(path: PathBuf, timeout: Duration) -> Self {
        Self {
            git: wire::Git {
                path: Some(path),
                timeout,
            },
            ..Self::new()
        }
    }

    #[cfg(test)]
    pub(in crate::agentd) fn has_sweep(&self, root: &Path) -> bool {
        self.registry
            .lock()
            .unwrap()
            .feeds
            .get(root)
            .is_some_and(|feed| feed.state.lock().unwrap().sweep.is_some())
    }

    #[cfg(test)]
    pub(in crate::agentd) fn worktree_demand_ended(&self, root: &Path) -> bool {
        self.registry
            .lock()
            .unwrap()
            .feeds
            .get(root)
            .is_some_and(|feed| feed.state.lock().unwrap().worktrees == 0)
    }

    pub fn next_revision(&self) -> u64 {
        self.serial.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) fn subscribe(
        self: &Arc<Self>,
        root: PathBuf,
        principal: super::Principal,
        fields: Fields,
        focused: bool,
        grants: Option<Arc<[PathBuf]>>,
    ) -> Subscription {
        let id = uuid::Uuid::new_v4().to_string();
        let required_worktrees = if fields.worktrees {
            grants.as_ref().map_or(WorktreeAccess::All, |grants| {
                WorktreeAccess::Granted(Arc::new(grants.iter().cloned().collect()))
            })
        } else {
            WorktreeAccess::NoDemand
        };
        let mut registry = self.registry.lock().unwrap();
        let feed = registry
            .feeds
            .entry(root.clone())
            .or_insert_with(|| {
                let feed = Arc::new(CheckoutFeed {
                    root: root.clone(),
                    state: Mutex::default(),
                    wake: Notify::new(),
                    published: watch::channel(0).0,
                });
                tokio::spawn(run(self.clone(), feed.clone()));
                feed
            })
            .clone();
        registry.streams.insert(id.clone(), root);
        let reused_snapshot = {
            let mut state = feed.state.lock().unwrap();
            let reused_snapshot = state.viewers.is_empty() && state.snapshot.is_some();
            state.focused += usize::from(focused);
            state.worktrees += usize::from(fields.worktrees);
            if fields.worktrees
                && state
                    .snapshot
                    .as_ref()
                    .is_none_or(|snapshot| !snapshot.worktree_access.covers(&required_worktrees))
            {
                state.force_worktrees = true;
            }
            state.viewers.insert(
                id.clone(),
                Viewer {
                    principal,
                    focused,
                    fields,
                    grants,
                    last_demand: None,
                    pending: Demand::default(),
                },
            );
            reused_snapshot
        };
        drop(registry);
        if reused_snapshot {
            self.progress_status_changed(&feed.root);
        }
        feed.wake.notify_one();
        let updates = feed.published.subscribe();
        Subscription {
            registry: self.clone(),
            feed,
            id,
            updates,
            fields,
            required_worktrees,
            worktrees_deferred: false,
        }
    }

    pub(super) fn demand(
        &self,
        principal: &super::Principal,
        request: RepoSetDemandRequest,
    ) -> Result<(), Status> {
        let event = RepoDemandEvent::try_from(request.event)
            .map_err(|_| Status::invalid_argument("unknown Repo demand event"))?;
        let registry = self.registry.lock().unwrap();
        let feed = registry
            .streams
            .get(&request.stream_id)
            .and_then(|root| registry.feeds.get(root))
            .ok_or_else(|| Status::not_found("Repo checkout stream ended"))?;
        let mut state = feed.state.lock().unwrap();
        let viewer = state
            .viewers
            .get_mut(&request.stream_id)
            .expect("registered stream");
        if &viewer.principal != principal {
            return Err(Status::permission_denied(
                "Repo demand must name the caller's stream",
            ));
        }
        let pending = viewer.pending.ready();
        let id = request.stream_id.clone();
        viewer.pending.merge(request, event);
        if !pending && viewer.pending.ready() {
            state.pending.insert(id);
            feed.wake.notify_one();
        }
        Ok(())
    }

    pub fn refresh_worktrees(&self, root: &Path) {
        if self.worktree_changes.receiver_count() > 0 {
            let _ = self.worktree_changes.send(root.to_owned());
        }
        let registry = self.registry.lock().unwrap();
        if let Some(feed) = registry.feeds.get(root) {
            feed.state.lock().unwrap().force_worktrees = true;
            feed.wake.notify_one();
        }
    }

    pub fn current_revision(&self, root: &Path) -> u64 {
        self.current(root).map_or(0, |snapshot| snapshot.revision)
    }

    fn current(&self, root: &Path) -> Option<Arc<Snapshot>> {
        let registry = self.registry.lock().unwrap();
        let snapshot = registry
            .feeds
            .get(root)?
            .state
            .lock()
            .unwrap()
            .snapshot
            .clone();
        snapshot
    }

    pub(in crate::agentd) fn progress_counts(&self, root: &Path) -> Option<[usize; 3]> {
        let registry = self.registry.lock().unwrap();
        let state = registry.feeds.get(root)?.state.lock().unwrap();
        let status = &state.snapshot.as_ref()?.status;
        if state.viewers.is_empty() || !status.is_git_repo {
            return None;
        }
        Some([
            status.staged.len(),
            status.unstaged.len(),
            status.untracked.len(),
        ])
    }

    pub(in crate::agentd) fn install_progress(
        &self,
        progress: &Arc<super::super::task_host::progress::Inbox>,
    ) {
        *self.progress.write().unwrap() = Arc::downgrade(progress);
    }

    fn progress_status_changed(&self, root: &Path) {
        // Call outside the feed locks. The inbox reads current status so a
        // publish racing an unsubscribe cannot bring retired counts back.
        let progress = self.progress.read().unwrap().upgrade();
        if let Some(progress) = progress {
            progress.repo_status_changed(root);
        }
    }

    pub fn status_at(&self, root: &Path, revision: u64) -> Result<Arc<RepoStatus>, Status> {
        let registry = self.registry.lock().unwrap();
        let feed = registry.feeds.get(root).ok_or_else(|| wire::stale(0))?;
        let state = feed.state.lock().unwrap();
        let snapshot = state.snapshot.as_ref().ok_or_else(|| wire::stale(0))?;
        if revision == snapshot.revision
            || revision == snapshot.status_revision
            || (revision > snapshot.status_revision
                && state.history.iter().any(|event| event.prior == revision))
        {
            return Ok(snapshot.status.clone());
        }
        Err(wire::stale(snapshot.revision))
    }

    fn retire_if_idle(&self, feed: &CheckoutFeed) -> bool {
        let mut registry = self.registry.lock().unwrap();
        if !feed.state.lock().unwrap().viewers.is_empty() {
            return false;
        }
        registry.feeds.remove(&feed.root);
        true
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut registry = self.registry.registry.lock().unwrap();
        registry.streams.remove(&self.id);
        let mut state = self.feed.state.lock().unwrap();
        state.pending.remove(&self.id);
        let removed = state.viewers.remove(&self.id);
        let last_viewer = removed.is_some() && state.viewers.is_empty();
        if let Some(viewer) = removed {
            state.focused -= usize::from(viewer.focused);
            state.worktrees -= usize::from(viewer.fields.worktrees);
            if let Some(sweep) = state.sweep.as_ref().filter(|_| state.worktrees == 0) {
                sweep.cancel();
            }
        }
        drop(state);
        drop(registry);
        if last_viewer {
            self.registry.progress_status_changed(&self.feed.root);
        }
        self.feed.wake.notify_one();
    }
}

impl Subscription {
    pub fn output_fields(&self) -> Fields {
        Fields {
            status: self.fields.status,
            worktrees: self.fields.worktrees && !self.worktrees_deferred,
        }
    }

    pub fn next(&mut self, cursor: Option<&RepoCursor>, initial: bool) -> Option<Published> {
        let state = self.feed.state.lock().unwrap();
        let snapshot = state.snapshot.as_ref()?;
        let was_deferred = self.worktrees_deferred;
        self.worktrees_deferred =
            self.fields.worktrees && !snapshot.worktree_access.covers(&self.required_worktrees);
        if self.worktrees_deferred && !self.fields.status {
            return None;
        }
        // A partial stream needs a full worktree baseline when its sweep completes.
        if was_deferred && !self.worktrees_deferred {
            return Some(Published::Snapshot {
                current: snapshot.clone(),
                reset: cursor.is_some(),
            });
        }
        let Some(cursor) = cursor else {
            return Some(Published::Snapshot {
                current: snapshot.clone(),
                reset: false,
            });
        };
        if cursor.agent_epoch == self.registry.epoch {
            if cursor.seq == snapshot.revision {
                return initial.then_some(Published::Resumed(cursor.seq));
            }
            if let Some(change) = state.history.iter().find(|event| event.prior == cursor.seq) {
                return Some(Published::Change(change.clone()));
            }
        }
        Some(Published::Snapshot {
            current: snapshot.clone(),
            reset: true,
        })
    }
}

impl Published {
    pub fn encode(
        self,
        epoch: String,
        id: String,
        workspace_uid: String,
        fields: Fields,
        grants: Option<&[PathBuf]>,
    ) -> (RepoCursor, Option<RepoCheckoutEvent>) {
        let resumed = matches!(self, Self::Resumed(_));
        let (seq, reset, mut update) = match self {
            Self::Resumed(revision) => (revision, false, None),
            Self::Snapshot { current, reset } => (
                current.revision,
                reset,
                Some(Update::Snapshot(RepoCheckoutSnapshot {
                    status: fields
                        .status
                        .then(|| wire::status(&current.status, &workspace_uid)),
                    worktrees: fields
                        .worktrees
                        .then(|| current.worktrees.as_deref().cloned())
                        .flatten(),
                })),
            ),
            Self::Change(change) => {
                let delta = RepoCheckoutDelta {
                    status: fields.status.then(|| change.delta.status.clone()).flatten(),
                    worktrees: fields
                        .worktrees
                        .then(|| change.delta.worktrees.clone())
                        .flatten(),
                };
                let update = (delta.status.is_some() || delta.worktrees.is_some())
                    .then_some(Update::Delta(delta));
                (change.revision, false, update)
            }
        };
        if let Some(grants) = grants {
            match &mut update {
                Some(Update::Snapshot(snapshot)) => {
                    if let Some(rows) = &mut snapshot.worktrees {
                        wire::project_worktrees(rows, grants);
                    }
                }
                Some(Update::Delta(delta)) => {
                    wire::project_delta(delta, grants);
                    if delta.status.is_none() && delta.worktrees.is_none() {
                        update = None;
                    }
                }
                None => {}
            }
        }
        let cursor = RepoCursor {
            agent_epoch: epoch,
            seq,
        };
        let event = (update.is_some() || resumed).then(|| RepoCheckoutEvent {
            stream_id: id,
            cursor: Some(cursor.clone()),
            revision: seq,
            reset,
            update,
        });
        (cursor, event)
    }
}

fn status_schedule(
    reducer: &mut GitStatusState,
    focused: bool,
    root: &Path,
    now: Instant,
) -> Option<StatusCommand> {
    reducer
        .reduce(
            StatusEvent::VisibilityChanged {
                focused,
                root: root.into(),
            },
            now.into_std(),
        )
        .into_iter()
        .next()
}

async fn run(registry: Arc<Feeds>, feed: Arc<CheckoutFeed>) {
    let now = Instant::now().into_std();
    let mut reducer = GitStatusState::new(String::new(), true, now);
    // Opening a checkout collects immediately even when the sidebar is closed.
    reducer.reduce(StatusEvent::Wake, now);
    let mut worktrees_collected = None;
    let mut sweeps = JoinSet::new();
    loop {
        if registry.retire_if_idle(&feed) {
            break;
        }
        let now = Instant::now();
        let (focused, pending_at, previous) = {
            let mut state = feed.state.lock().unwrap();
            let mut focused = state.focused;
            let mut pending_at = None;
            let pending = std::mem::take(&mut state.pending);
            for id in pending {
                let viewer = state
                    .viewers
                    .get_mut(&id)
                    .expect("pending demand has a viewer");
                let due = viewer
                    .last_demand
                    .map_or(now, |last| last + DEMAND_INTERVAL);
                if due > now {
                    pending_at = Some(pending_at.map_or(due, |at: Instant| at.min(due)));
                    state.pending.insert(id);
                    continue;
                }
                let demand = std::mem::take(&mut viewer.pending);
                if let Some(next) = demand.focused {
                    focused = focused - usize::from(viewer.focused) + usize::from(next);
                    viewer.focused = next;
                }
                demand.reduce(&mut reducer, now);
                viewer.last_demand = Some(now);
            }
            state.focused = focused;
            (focused > 0, pending_at, state.snapshot.clone())
        };
        let status_due = status_schedule(&mut reducer, focused, &feed.root, now);
        if matches!(status_due, Some(StatusCommand::CollectStatus { .. })) {
            let root = feed.root.clone();
            let git = registry.git.clone();
            #[cfg(test)]
            registry.collects.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            let after_status_git = registry.after_status_git.lock().unwrap().clone();
            let was_non_repo = previous
                .as_ref()
                .is_some_and(|prev| !prev.status.is_git_repo);
            let retry_reducer = reducer.clone();
            let result = tokio::task::spawn_blocking(move || {
                if root.canonicalize().ok().as_deref() != Some(root.as_path()) {
                    return Err((true, format!("Repo checkout moved: {}", root.display())));
                }
                let status = match git.checkout_status(&root) {
                    Ok(status) => status,
                    Err(error) => return Err((false, error)),
                };
                #[cfg(test)]
                if let Some(finished) = after_status_git {
                    finished.send_replace(Instant::now());
                }
                reducer.reduce(
                    StatusEvent::Completed(GitStatusSnapshot {
                        tab_id: 0,
                        repo_path: status.root.clone(),
                        repo_name: status.repo_name.clone(),
                        branch_name: status.branch_name.clone(),
                        is_git_repo: status.is_git_repo,
                        staged: status.staged.clone(),
                        unstaged: status.unstaged.clone(),
                        untracked: status.untracked.clone(),
                        error: None,
                    }),
                    Instant::now().into_std(),
                );
                let non_repo = (!status.is_git_repo).then(pb::RepoWorktrees::default);
                let delta = previous
                    .as_ref()
                    .map_or_else(RepoCheckoutDelta::default, |prev| RepoCheckoutDelta {
                        status: wire::status_delta(&prev.status, &status),
                        worktrees: non_repo
                            .as_ref()
                            .and_then(|rows| wire::worktree_delta(prev.worktrees.as_deref(), rows)),
                    });
                Ok((reducer, status, non_repo, delta))
            })
            .await
            .map_err(|error| (false, format!("Repo status worker: {error}")))
            .and_then(|result| result);
            let (updated, status, non_repo, delta) = match result {
                Ok(result) => result,
                Err((moved, error)) => {
                    eprintln!("[agent] Repo status for {}: {error}", feed.root.display());
                    if moved {
                        let mut state = registry.registry.lock().unwrap();
                        state.feeds.remove(&feed.root);
                        let feed_state = feed.state.lock().unwrap();
                        if let Some(sweep) = &feed_state.sweep {
                            sweep.cancel();
                        }
                        for viewer in feed_state.viewers.keys() {
                            state.streams.remove(viewer);
                        }
                        feed.published.send_replace(u64::MAX);
                        drop(feed_state);
                        drop(state);
                        registry.progress_status_changed(&feed.root);
                        break;
                    }
                    reducer = retry_reducer;
                    reducer.reduce(
                        StatusEvent::DiscardCompletion { clear_hash: false },
                        Instant::now().into_std(),
                    );
                    continue;
                }
            };
            reducer = updated;
            if non_repo.is_some() {
                let state = feed.state.lock().unwrap();
                if let Some(sweep) = &state.sweep {
                    sweep.cancel();
                }
                worktrees_collected = None;
            } else if was_non_repo {
                worktrees_collected = None;
            }
            let worktrees = non_repo.map(|rows| (rows, WorktreeAccess::All));
            feed.publish(&registry, Some(status), worktrees, delta);
            #[cfg(all(test, target_os = "macos"))]
            registry.completed_status.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let worktrees_at = if let Some(previous) = previous.as_ref() {
            let mut state = feed.state.lock().unwrap();
            if state.worktrees == 0 {
                worktrees_collected = None;
            }
            if state.worktrees == 0 || !previous.status.is_git_repo || !sweeps.is_empty() {
                None
            } else {
                let due = worktrees_collected.map_or(now, |last| last + WORKTREE_INTERVAL);
                if state.force_worktrees || due <= now {
                    let access = WorktreeAccess::for_viewers(state.viewers.values());
                    let stop = CancellationToken::new();
                    state.sweep = Some(stop.clone());
                    state.force_worktrees = false;
                    let root = feed.root.clone();
                    let git = registry.git.clone();
                    let previous = previous.clone();
                    sweeps.spawn_blocking(move || {
                        let Some(rows) = wire::collect_worktrees(
                            &git,
                            &root,
                            &previous.status,
                            previous.worktrees.as_deref(),
                            &stop,
                            |path| access.allows(path),
                        )?
                        else {
                            return Ok::<_, String>(None);
                        };
                        let delta = wire::worktree_delta(previous.worktrees.as_deref(), &rows);
                        Ok(Some((rows, access, delta)))
                    });
                    None
                } else {
                    Some(due)
                }
            }
        } else {
            None
        };
        let status_at = match status_due {
            Some(StatusCommand::SchedulePoll { after }) => Some(now + after),
            _ => None,
        };
        let deadline = [status_at, worktrees_at, pending_at]
            .into_iter()
            .flatten()
            .min();
        tokio::select! {
            () = feed.wake.notified() => {},
            () = async {
                if let Some(at) = deadline { tokio::time::sleep_until(at).await; }
                else { std::future::pending::<()>().await; }
            } => {},
            Some(result) = sweeps.join_next(), if !sweeps.is_empty() => {
                let stop = feed.state.lock().unwrap().sweep.take().expect("active sweep");
                if stop.is_cancelled() {
                    worktrees_collected = None;
                    continue;
                }
                worktrees_collected = Some(Instant::now());
                match result {
                    Ok(Ok(Some((rows, access, delta)))) => feed.publish(
                        &registry,
                        None,
                        Some((rows, access)),
                        RepoCheckoutDelta { status: None, worktrees: delta },
                    ),
                    Ok(Ok(None)) => {},
                    Ok(Err(error)) => eprintln!("[agent] Repo worktree sweep for {}: {error}", feed.root.display()),
                    Err(error) => eprintln!("[agent] Repo worktree worker for {}: {error}", feed.root.display()),
                }
            }
        }
    }
}

impl CheckoutFeed {
    fn publish(
        &self,
        registry: &Feeds,
        status: Option<RepoStatus>,
        worktrees: Option<(pb::RepoWorktrees, WorktreeAccess)>,
        delta: RepoCheckoutDelta,
    ) {
        let mut state = self.state.lock().unwrap();
        let previous = state.snapshot.as_deref();
        if registry.worktree_changes.receiver_count() > 0 {
            if let Some((new, _)) = worktrees.as_ref() {
                let old = previous.and_then(|prior| prior.worktrees.as_deref());
                let changed = old.is_none_or(|old| {
                    old.worktrees.len() != new.worktrees.len()
                        || old.worktrees.iter().zip(&new.worktrees).any(|(a, b)| {
                            a.path != b.path || a.branch != b.branch || a.prunable != b.prunable
                        })
                });
                if changed {
                    let _ = registry.worktree_changes.send(self.root.clone());
                }
            }
        }
        let changed = previous.is_none() || delta.status.is_some() || delta.worktrees.is_some();
        let access = worktrees.as_ref().map(|(_, access)| access);
        if !changed {
            if let Some((access, previous)) = access
                .zip(state.snapshot.as_mut())
                .filter(|(access, previous)| *access != &previous.worktree_access)
            {
                Arc::make_mut(previous).worktree_access = access.clone();
                self.published.send_replace(previous.revision);
            }
            return;
        }

        let revision = registry.next_revision();
        let status_revision = previous
            .filter(|_| delta.status.is_none())
            .map_or(revision, |previous| previous.status_revision);
        let (worktrees, worktree_access) = worktrees
            .map(|(rows, access)| (Some(Arc::new(rows)), access))
            .or_else(|| {
                previous
                    .map(|previous| (previous.worktrees.clone(), previous.worktree_access.clone()))
            })
            .unwrap_or_default();
        let status = status
            .map(Arc::new)
            .unwrap_or_else(|| previous.expect("initial status").status.clone());
        let prior = previous.map(|previous| previous.revision);
        state.snapshot = Some(Arc::new(Snapshot {
            revision,
            status_revision,
            status,
            worktrees,
            worktree_access,
        }));
        if let Some(prior) = prior {
            state.push_change(Change {
                prior,
                revision,
                delta: Arc::new(delta),
            });
        }
        self.published.send_replace(revision);
        drop(state);
        if status_revision == revision {
            registry.progress_status_changed(&self.root);
        }
    }
}

pub(super) fn validate_file(root: &Path, file: &str) -> Result<(), Status> {
    let path = Path::new(file);
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(Status::invalid_argument("diff file must be repo-relative"));
    }
    require_scoped_path(root, &root.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::status::GitFileStatus;

    async fn fixture() -> (tempfile::TempDir, Arc<Feeds>, Subscription) {
        fixture_with_focus(true).await
    }

    async fn fixture_with_focus(focused: bool) -> (tempfile::TempDir, Arc<Feeds>, Subscription) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&root)
            .args(["init", "-qb", "main"])
            .status()
            .unwrap()
            .success());
        let feeds = Arc::new(Feeds::new());
        let mut sub = feeds.subscribe(
            root,
            super::super::Principal::Shared,
            Fields {
                status: true,
                worktrees: false,
            },
            focused,
            None,
        );
        tokio::time::timeout(
            Duration::from_secs(3),
            sub.updates.wait_for(|revision| *revision != 0),
        )
        .await
        .unwrap()
        .unwrap();
        (temp, feeds, sub)
    }

    #[tokio::test]
    async fn task_progress_reads_existing_repo_status_without_git() {
        use crate::agentd::task_host::progress::{tests, Inbox};
        use gitterm_core::tasks::TaskStore;

        let (_temp, feeds, sub) = fixture_with_focus(false).await;
        let root = &sub.feed.root;
        let tasks = tempfile::tempdir().unwrap();
        let alias = tasks.path().join("checkout-alias");
        std::os::unix::fs::symlink(root, &alias).unwrap();
        let mut store = TaskStore::load(tasks.path().join("tasks.json")).unwrap();
        let inbox = Arc::new(Inbox::new());
        std::thread::scope(|scope| {
            scope
                .spawn(|| tests::register_repo_fixture(&inbox, &mut store, alias))
                .join()
                .unwrap();
        });
        tests::install_repo_feed(&inbox, &feeds);
        let mut status = (*feeds.current(root).unwrap().status).clone();
        status.untracked.push(GitFileStatus {
            path: "fixture.txt".into(),
            status: "??".into(),
            is_staged: false,
        });
        let before = feeds.collects.load(Ordering::Relaxed);
        tokio::time::pause();
        sub.feed.publish(
            &feeds,
            Some(status),
            None,
            RepoCheckoutDelta {
                status: Some(Default::default()),
                worktrees: None,
            },
        );
        assert_eq!(feeds.progress_counts(root), Some([0, 0, 1]));
        assert_eq!(feeds.progress_counts(&root.join("other")), None);
        let row = tests::repo_progress_row(&inbox).await;
        assert_eq!((row.changed, row.staged), (Some(1), Some(0)));
        let mut status = (*feeds.current(root).unwrap().status).clone();
        status.staged.push(GitFileStatus {
            path: "staged-fixture.txt".into(),
            status: "A".into(),
            is_staged: true,
        });
        sub.feed.publish(
            &feeds,
            Some(status),
            None,
            RepoCheckoutDelta {
                status: Some(Default::default()),
                worktrees: None,
            },
        );
        let row = tests::repo_progress_row(&inbox).await;
        assert_eq!((row.changed, row.staged), (Some(1), Some(1)));

        let root = root.clone();
        drop(sub);
        assert!(feeds.progress_counts(&root).is_none());
        let row = tests::repo_progress_row(&inbox).await;
        assert_eq!((row.changed, row.staged), (None, None));
        assert_eq!(feeds.collects.load(Ordering::Relaxed), before);
    }

    #[tokio::test]
    async fn repo_feed_last_unsubscribe_stops_git() {
        let (_temp, feeds, sub) = fixture().await;
        assert_eq!(feeds.collects.load(Ordering::Relaxed), 1);
        drop(sub);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !feeds.registry.lock().unwrap().feeds.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(90)).await;
        assert_eq!(feeds.collects.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn repo_feed_slow_subscriber_reset() {
        let (_temp, feeds, mut sub) = fixture().await;
        let old = *sub.updates.borrow();
        let cursor = |seq| RepoCursor {
            agent_epoch: feeds.epoch.clone(),
            seq,
        };
        let from = cursor(old);
        let mut state = sub.feed.state.lock().unwrap();
        for _ in 0..=HISTORY_LIMIT {
            let snapshot = Arc::make_mut(state.snapshot.as_mut().unwrap());
            let prior = snapshot.revision;
            let revision = feeds.next_revision();
            snapshot.revision = revision;
            state.push_change(Change {
                prior,
                revision,
                delta: Arc::new(RepoCheckoutDelta::default()),
            });
        }
        let current = state.snapshot.as_ref().unwrap().revision;
        assert_eq!(state.history.len(), HISTORY_LIMIT);
        drop(state);
        assert!(matches!(
            sub.next(Some(&from), false),
            Some(Published::Snapshot { reset: true, .. })
        ));
        assert!(matches!(
            sub.next(Some(&cursor(current - 1)), false),
            Some(Published::Change(_))
        ));
    }

    #[test]
    fn repo_feed_cadence_matches_v6() {
        let root = Path::new("/checkout");
        let now = Instant::now();
        for (is_repo, dirty, streak, focused, expect_seconds) in [
            (true, true, 0, true, 5),
            (true, true, 3, true, 10),
            (true, true, 9, true, 15),
            (true, false, 0, false, 15),
            (true, false, 0, true, 5),
            (true, false, 2, true, 10),
            (true, false, 5, true, 15),
            (true, false, 9, true, 30),
            (false, false, 0, true, 20),
        ] {
            let mut reducer = GitStatusState::new("test".into(), is_repo, now.into_std());
            for _ in 0..=streak {
                reducer.reduce(
                    StatusEvent::Completed(GitStatusSnapshot {
                        tab_id: 0,
                        repo_path: root.into(),
                        repo_name: "test".into(),
                        branch_name: "main".into(),
                        is_git_repo: is_repo,
                        staged: vec![],
                        unstaged: vec![],
                        untracked: if dirty {
                            vec![GitFileStatus {
                                path: "new.txt".into(),
                                status: "?".into(),
                                is_staged: false,
                            }]
                        } else {
                            vec![]
                        },
                        error: None,
                    }),
                    now.into_std(),
                );
            }
            assert_eq!(
                status_schedule(&mut reducer, focused, root, now),
                Some(StatusCommand::SchedulePoll {
                    after: Duration::from_secs(expect_seconds)
                })
            );
            Demand {
                input: true,
                ..Demand::default()
            }
            .reduce(&mut reducer, now);
            assert_eq!(
                status_schedule(&mut reducer, true, root, now),
                Some(StatusCommand::SchedulePoll {
                    after: Duration::from_secs(5)
                })
            );
            Demand {
                wake: true,
                ..Demand::default()
            }
            .reduce(&mut reducer, now);
            assert_eq!(
                status_schedule(&mut reducer, focused, root, now),
                Some(StatusCommand::CollectStatus { root: root.into() })
            );
        }
    }
}
