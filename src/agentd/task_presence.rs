//! Visibility-scoped projection of owner task worktree presence.
use gitterm_core::tasks::{ExecutorTarget, TaskRecord, TaskStore, WorkspaceLocationIdentity};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    os::unix::fs::{DirEntryExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::{
    protocol::v6::{TaskPresenceRow, TaskPresenceUpdate, TaskWorkspaceScope, WatchTasksEvent},
    vnode_watch,
};

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) enum Scope {
    Local { dir: PathBuf, root: PathBuf },
    Remote { remote_id: String, root: String },
}

impl Scope {
    pub(super) fn from_wire(scope: TaskWorkspaceScope) -> Result<Self, String> {
        if let Some(remote_id) = scope.remote_id {
            if remote_id.is_empty() || scope.root.is_empty() || !scope.dir.is_empty() {
                return Err("Invalid remote task workspace".into());
            }
            return Ok(Self::Remote {
                remote_id,
                root: scope.root,
            });
        }
        let dir = PathBuf::from(scope.dir);
        let root = PathBuf::from(scope.root);
        if !dir.is_absolute() || !root.is_absolute() {
            return Err("Task workspace paths must be absolute".into());
        }
        Ok(Self::Local { dir, root })
    }

    pub(super) fn resolve(self) -> Self {
        match self {
            Self::Local { dir, root } => {
                let resolved_dir = canonical(&dir);
                let root = if dir == root {
                    resolved_dir.clone()
                } else {
                    canonical(&root)
                };
                Self::Local {
                    dir: resolved_dir,
                    root,
                }
            }
            remote => remote,
        }
    }

    pub(super) fn contains(
        &self,
        task: &TaskRecord,
        resolved: &mut HashMap<PathBuf, PathBuf>,
    ) -> bool {
        match (self, &task.workspace.location) {
            (Self::Local { dir, root }, WorkspaceLocationIdentity::Local { directory }) => {
                let path = resolved
                    .entry(directory.clone())
                    .or_insert_with(|| canonical(directory));
                path.as_path() == dir || path.as_path() == root
            }
            (
                Self::Remote { remote_id, root },
                WorkspaceLocationIdentity::RemoteAgent {
                    remote_id: task_remote,
                    root: task_root,
                },
            ) => remote_id == task_remote && root == task_root,
            _ => false,
        }
    }
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

pub(super) fn local_worktree(task: &TaskRecord) -> Option<&Path> {
    if task.executor == ExecutorTarget::Local {
        task.worktree.path.as_deref()
    } else {
        None
    }
}

pub(super) fn archivable<'a>(store: &'a TaskStore, scope: &Scope) -> Vec<&'a TaskRecord> {
    use gitterm_core::tasks::TaskLifecycle;
    let mut directories = HashMap::new();
    let mut missing = HashMap::new();
    store
        .tasks()
        .iter()
        .filter(|task| {
            !task.lifecycle.is_active()
                && task.lifecycle != TaskLifecycle::Archived
                && scope.contains(task, &mut directories)
                && local_worktree(task)
                    .is_some_and(|path| *missing.entry(path).or_insert_with(|| !path.is_dir()))
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Hub {
    source: Mutex<Source>,
}

#[derive(Default)]
struct Source {
    store: Option<Arc<TaskStore>>,
    feeds: HashMap<Scope, Weak<Feed>>,
}

struct Feed {
    wake: vnode_watch::Wake,
    shared: Arc<Shared>,
}

type Publication = Result<Arc<TaskPresenceUpdate>, Arc<str>>;

struct Shared {
    stopped: AtomicBool,
    #[cfg(test)]
    probes: std::sync::atomic::AtomicUsize,
    pending: Mutex<Pending>,
    publication: Mutex<Published>,
}

#[derive(Default)]
struct Pending {
    store: Option<Arc<TaskStore>>,
    changes: HashSet<usize>,
}

struct Published {
    missing: HashSet<String>,
    error: Option<Arc<str>>,
    ready: bool,
    changes: broadcast::Sender<Publication>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        if let Err(error) = self.wake.signal() {
            eprintln!("[task-presence] close watcher: {error}");
        }
    }
}

impl Hub {
    #[cfg(test)]
    pub(super) fn test_probes(&self, scope: &Scope) -> Option<usize> {
        let source = self.source.lock().unwrap();
        source
            .feeds
            .get(scope)?
            .upgrade()
            .map(|feed| feed.shared.probes.load(Ordering::Relaxed))
    }

    pub(super) fn store_view(&self) -> Option<Arc<TaskStore>> {
        self.source.lock().unwrap().store.clone()
    }

    pub(super) fn seed(&self, store: &TaskStore) {
        self.source.lock().unwrap().store = Some(store.shared_committed_view());
    }

    pub(super) fn committed(&self, store: &TaskStore, tasks: &[usize]) {
        if tasks.is_empty() {
            return;
        }
        let mut source = self.source.lock().unwrap();
        let store = store.shared_committed_view();
        source.store = Some(store.clone());
        source.feeds.retain(|_, feed| {
            let Some(feed) = feed.upgrade() else {
                return false;
            };
            let mut pending = feed.shared.pending.lock().unwrap();
            let wake = pending.store.is_none();
            pending.store = Some(store.clone());
            pending.changes.extend(tasks);
            if wake {
                if let Err(error) = feed.wake.signal() {
                    eprintln!("[task-presence] queue task changes: {error}");
                }
            }
            true
        });
    }

    fn feed(&self, scope: Scope) -> Result<Arc<Feed>, String> {
        let mut source = self.source.lock().unwrap();
        source.feeds.retain(|_, feed| feed.strong_count() > 0);
        if let Some(feed) = source.feeds.get(&scope).and_then(Weak::upgrade) {
            return Ok(feed);
        }
        let store = source.store.clone().ok_or("Task store is unavailable")?;
        let (watch, wake) = vnode_watch::Watch::new().map_err(|error| error.to_string())?;
        let shared = Arc::new(Shared {
            stopped: AtomicBool::default(),
            #[cfg(test)]
            probes: Default::default(),
            pending: Mutex::default(),
            publication: Mutex::new(Published {
                missing: HashSet::new(),
                error: None,
                ready: false,
                changes: broadcast::channel(32).0,
            }),
        });
        let feed = Arc::new(Feed {
            wake,
            shared: shared.clone(),
        });
        let scope_key = scope.clone();
        std::thread::Builder::new()
            .name("task-presence".into())
            .spawn(move || {
                if let Err(error) = run(watch, scope.resolve(), &store, &shared) {
                    let mut publication = shared.publication.lock().unwrap();
                    let error: Arc<str> = format!("Watch task worktrees: {error}").into();
                    publication.error = Some(error.clone());
                    let _ = publication.changes.send(Err(error));
                }
            })
            .map_err(|error| error.to_string())?;
        source.feeds.insert(scope_key, Arc::downgrade(&feed));
        Ok(feed)
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn watch(
        &self,
        scope: Scope,
        stopped: CancellationToken,
    ) -> Result<
        tokio_stream::wrappers::ReceiverStream<Result<WatchTasksEvent, tonic::Status>>,
        tonic::Status,
    > {
        let feed = self.feed(scope).map_err(tonic::Status::unavailable)?;
        let (initial, mut changes) = feed.shared.subscribe();
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let mut pending = initial;
            loop {
                if let Some(update) = pending.take() {
                    let frame = update
                        .map(|update| WatchTasksEvent {
                            task_presence: Some((*update).clone()),
                            ..Default::default()
                        })
                        .map_err(|error| tonic::Status::unavailable(error.to_string()));
                    let terminal = frame.is_err();
                    tokio::select! {
                        _ = stopped.cancelled() => return,
                        sent = tx.send(frame) => if sent.is_err() || terminal { return; },
                    }
                }
                pending = tokio::select! {
                    _ = tx.closed() => return,
                    _ = stopped.cancelled() => return,
                    event = changes.recv() => match event {
                        Ok(event) => Some(event),
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let (initial, next) = feed.shared.subscribe();
                            changes = next;
                            initial
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                };
            }
        });
        Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
    }
}

impl Shared {
    fn subscribe(&self) -> (Option<Publication>, broadcast::Receiver<Publication>) {
        let published = self.publication.lock().unwrap();
        let initial = if let Some(error) = &published.error {
            Some(Err(error.clone()))
        } else if published.ready {
            Some(Ok(Arc::new(TaskPresenceUpdate {
                replace: true,
                rows: published
                    .missing
                    .iter()
                    .map(|task_id| TaskPresenceRow {
                        task_id: task_id.clone(),
                        missing: true,
                    })
                    .collect(),
            })))
        } else {
            None
        };
        (initial, published.changes.subscribe())
    }

    fn publish(&self, mut rows: HashMap<String, bool>, first: bool) {
        let mut published = self.publication.lock().unwrap();
        rows.retain(|task_id, missing| {
            if *missing {
                published.missing.insert(task_id.clone())
            } else {
                published.missing.remove(task_id)
            }
        });
        published.ready = true;
        if first || !rows.is_empty() {
            let _ = published.changes.send(Ok(Arc::new(TaskPresenceUpdate {
                replace: first,
                rows: rows
                    .into_iter()
                    .map(|(task_id, missing)| TaskPresenceRow { task_id, missing })
                    .collect(),
            })));
        }
    }
}

struct PathState {
    users: HashSet<String>,
    missing: bool,
    binding: Option<Binding>,
}

struct Binding {
    parent: PathBuf,
    child: OsString,
    inode: Option<u64>,
}

#[derive(Default)]
struct Paths {
    by_task: HashMap<String, PathBuf>,
    by_path: HashMap<PathBuf, PathState>,
    by_parent: HashMap<PathBuf, HashSet<PathBuf>>,
    rows: HashMap<String, bool>,
    #[cfg(test)]
    probes: usize,
}

impl Paths {
    fn update(&mut self, task: &TaskRecord, admitted: bool, watch: &mut vnode_watch::Watch) {
        let path = admitted.then(|| local_worktree(task)).flatten();
        let id = &task.task_id;
        if self.by_task.get(id).map(PathBuf::as_path) == path {
            if let Some(path) = path {
                if self.by_path[path].binding.is_none() {
                    let binding = self.bind_path(path, watch);
                    self.by_path.get_mut(path).expect("known path").binding = binding;
                }
                self.probe(path);
            }
            return;
        }
        if let Some(old) = self.by_task.remove(id) {
            self.rows.insert(id.clone(), false);
            let previous = self.by_path.get_mut(&old).expect("bound task");
            previous.users.remove(id);
            if previous.users.is_empty() {
                if let Some(binding) = self.by_path.remove(&old).expect("bound path").binding {
                    self.unbind(&old, &binding.parent, watch);
                }
            }
        }
        if let Some(path) = path {
            if !self.by_path.contains_key(path) {
                let binding = self.bind_path(path, watch);
                let missing = self.missing(path);
                self.by_path.insert(
                    path.to_owned(),
                    PathState {
                        users: HashSet::new(),
                        missing,
                        binding,
                    },
                );
            }
            let row = self.by_path.get_mut(path).expect("bound path");
            row.users.insert(id.clone());
            self.by_task.insert(id.clone(), path.to_owned());
            self.rows.insert(id.clone(), row.missing);
        }
    }

    fn bind_path(&mut self, path: &Path, watch: &mut vnode_watch::Watch) -> Option<Binding> {
        match self.bind(path, watch) {
            Ok(binding) => Some(binding),
            Err(error) => {
                eprintln!(
                    "[task-presence] watch parent for {}: {error}",
                    path.display()
                );
                None
            }
        }
    }

    fn bind(&mut self, path: &Path, watch: &mut vnode_watch::Watch) -> io::Result<Binding> {
        let mut component = path;
        loop {
            let parent = component
                .parent()
                .ok_or_else(|| io::Error::other("worktree has no parent"))?;
            if parent.is_dir() {
                match watch.add(parent, libc::NOTE_WRITE) {
                    Ok(()) => {
                        self.by_parent
                            .entry(parent.to_owned())
                            .or_default()
                            .insert(path.to_owned());
                        let inode = fs::symlink_metadata(component).ok().map(|info| info.ino());
                        return Ok(Binding {
                            parent: parent.to_owned(),
                            child: component.file_name().unwrap_or_default().to_owned(),
                            inode,
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            component = parent;
        }
    }

    fn unbind(&mut self, path: &Path, parent: &Path, watch: &mut vnode_watch::Watch) {
        let children = self.by_parent.get_mut(parent).expect("bound parent");
        children.remove(path);
        if children.is_empty() {
            self.by_parent.remove(parent);
            watch.remove(parent);
        }
    }

    fn missing(&mut self, path: &Path) -> bool {
        #[cfg(test)]
        {
            self.probes += 1;
        }
        !path.is_dir()
    }

    fn probe(&mut self, path: &Path) {
        let missing = self.missing(path);
        let state = self.by_path.get_mut(path).expect("bound path");
        if state.missing != missing {
            state.missing = missing;
            self.rows
                .extend(state.users.iter().cloned().map(|id| (id, missing)));
        }
    }

    fn events(
        &mut self,
        changes: Vec<(PathBuf, u32)>,
        watch: &mut vnode_watch::Watch,
    ) -> io::Result<()> {
        let mut affected = HashSet::new();
        for (parent, flags) in changes {
            let Some(paths) = self.by_parent.get(&parent) else {
                continue;
            };
            if flags & vnode_watch::MOVED != 0 {
                watch.remove(&parent);
                affected.extend(paths.iter().cloned());
                continue;
            }
            let names: HashMap<_, _> = match fs::read_dir(&parent) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .map(|entry| (entry.file_name(), entry.ino()))
                    .collect(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => HashMap::new(),
                Err(error) => return Err(error),
            };
            affected.extend(
                paths
                    .iter()
                    .filter(|path| {
                        let binding = self.by_path[*path].binding.as_ref().expect("bound parent");
                        names.get(&binding.child).copied() != binding.inode
                    })
                    .cloned(),
            );
        }
        for path in affected {
            let parent = self.by_path[&path]
                .binding
                .as_ref()
                .expect("bound parent")
                .parent
                .clone();
            self.unbind(&path, &parent, watch);
            let binding = self.bind_path(&path, watch);
            self.by_path.get_mut(&path).expect("bound path").binding = binding;
            self.probe(&path);
        }
        Ok(())
    }
}

fn run(
    mut watch: vnode_watch::Watch,
    scope: Scope,
    store: &TaskStore,
    shared: &Shared,
) -> io::Result<()> {
    let mut paths = Paths::default();
    let mut resolved = HashMap::new();
    for task in store.tasks() {
        if shared.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let admitted = scope.contains(task, &mut resolved);
        paths.update(task, admitted, &mut watch);
    }
    #[cfg(test)]
    shared.probes.store(paths.probes, Ordering::Relaxed);
    shared.publish(std::mem::take(&mut paths.rows), true);
    loop {
        let events = watch.next()?;
        if shared.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        if events.wake {
            let work = std::mem::take(&mut *shared.pending.lock().unwrap());
            if let Some(store) = work.store {
                let mut resolved = HashMap::new();
                for slot in work.changes {
                    if let Some(task) = store.tasks().get(slot) {
                        paths.update(task, scope.contains(task, &mut resolved), &mut watch);
                    }
                }
            }
        }
        paths.events(events.changed, &mut watch)?;
        #[cfg(test)]
        shared.probes.store(paths.probes, Ordering::Relaxed);
        shared.publish(std::mem::take(&mut paths.rows), false);
    }
}

#[cfg(test)]
pub(in crate::agentd) mod tests {
    use super::*;
    use gitterm_core::tasks::{
        GitBase, NewTaskRecord, RepositoryIdentity, StoppingBoundary, TaskLifecycle,
        TaskStoreDocument, TaskWorktree, TaskWorktreeState, WorkspaceIdentity,
    };
    use tokio_stream::StreamExt;

    #[test]
    fn unwatchable_task_parent_keeps_other_bindings() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let checkout = path.join("checkout");
        fs::create_dir(&checkout).unwrap();
        let (mut watch, _) = vnode_watch::Watch::new().unwrap();
        let mut paths = Paths::default();
        paths.update(&fixture_task(0, &path, checkout.clone()), true, &mut watch);
        paths.update(&fixture_task(1, &path, PathBuf::new()), true, &mut watch);
        assert!(paths.by_path[&checkout].binding.is_some());
        assert!(paths.by_path[Path::new("")].binding.is_none());
        assert!(paths.rows["fixture-1"]);
        fs::rename(&checkout, path.join("moved")).unwrap();
        paths
            .events(vec![(path, libc::NOTE_WRITE)], &mut watch)
            .unwrap();
        assert!(paths.rows["fixture-0"]);
    }

    pub(in crate::agentd) fn fixture_task(
        id: usize,
        workspace: &Path,
        path: PathBuf,
    ) -> TaskRecord {
        let mut task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: format!("fixture-{id}"),
                title: "Fixture task".into(),
                objective: "Test worktree presence".into(),
                workspace: WorkspaceIdentity {
                    name: "Fixture".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: workspace.to_owned(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: workspace.join(".git"),
                    remote_url: None,
                },
                issue: None,
                base: GitBase {
                    reference: "main".into(),
                    commit: "abcdef".into(),
                },
                branch: format!("task/fixture-{id}"),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
            },
            "2026-01-01T00:00:00Z",
        );
        task.lifecycle = TaskLifecycle::Completed;
        task.worktree = TaskWorktree {
            state: TaskWorktreeState::Ready,
            path: Some(path),
        };
        task
    }

    #[tokio::test]
    async fn task_worktree_presence_is_owner_driven() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let parent = home.join("linked");
        let first = parent.join("0");
        fs::create_dir_all(first.join("build")).unwrap();
        let store_path = home.join("fixture-tasks.json");
        let tasks = TaskStoreDocument {
            tasks: (0..1000)
                .map(|index| fixture_task(index, home, parent.join(index.to_string())))
                .collect(),
            ..Default::default()
        };
        fs::write(&store_path, serde_json::to_vec(&tasks).unwrap()).unwrap();
        let store = TaskStore::load(&store_path).unwrap();
        let hub = Hub::default();
        hub.seed(&store);
        let scope = Scope::Local {
            dir: home.to_owned(),
            root: home.to_owned(),
        };
        assert!(hub.source.lock().unwrap().feeds.is_empty());
        let mut watch = hub.watch(scope.clone(), CancellationToken::new()).unwrap();
        let initial = receive(&mut watch).await;
        let counts = hub.source.lock().unwrap().feeds[&scope]
            .upgrade()
            .unwrap()
            .shared
            .clone();
        assert_eq!(counts.probes.load(Ordering::Relaxed), 1000);
        assert!(initial.replace);
        assert_eq!(initial.rows.len(), 999);
        for index in 0..1000 {
            fs::write(first.join("build").join(index.to_string()), b"fixture").unwrap();
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), watch.next())
                .await
                .is_err()
        );

        assert_eq!(
            counts.probes.load(Ordering::Relaxed),
            1000,
            "nested build writes"
        );
        fs::rename(&first, home.join("elsewhere")).unwrap();
        assert_eq!(
            receive(&mut watch).await.rows,
            [TaskPresenceRow {
                task_id: "fixture-0".into(),
                missing: true
            }]
        );
        assert_eq!(
            counts.probes.load(Ordering::Relaxed),
            1001,
            "one affected worktree"
        );
        fs::create_dir(&first).unwrap();
        assert_eq!(
            receive(&mut watch).await.rows,
            [TaskPresenceRow {
                task_id: "fixture-0".into(),
                missing: false
            }]
        );

        // A stale missing badge cannot authorize archive after the folder reappears.
        let eligible = archivable(&store, &scope.clone().resolve());
        assert_eq!(eligible.len(), 999);
        assert!(eligible.iter().all(|task| task.task_id != "fixture-0"));

        drop(watch);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if hub.source.lock().unwrap().feeds[&scope].strong_count() == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        fs::rename(&parent, home.join("moved-parent")).unwrap();
        let mut watch = hub.watch(scope, CancellationToken::new()).unwrap();
        assert_eq!(receive(&mut watch).await.rows.len(), 1000);
        fs::create_dir_all(&first).unwrap();
        assert_eq!(
            receive(&mut watch).await.rows,
            [TaskPresenceRow {
                task_id: "fixture-0".into(),
                missing: false
            }]
        );
    }

    async fn receive(
        watch: &mut tokio_stream::wrappers::ReceiverStream<Result<WatchTasksEvent, tonic::Status>>,
    ) -> TaskPresenceUpdate {
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.next())
            .await
            .expect("delivery deadline")
            .expect("stream open")
            .expect("presence feed")
            .task_presence
            .expect("presence-only event")
    }
}
