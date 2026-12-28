mod worker;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use gitterm_core::{
    chat_facts::{self, ChatFacts},
    chats::{ChatBackend, ChatIndexEntry},
    find::publication::{Scope, Snapshot},
    remote::catalog::CatalogDelta,
    tasks::{TaskLifecycle, TaskRecord, TaskStore},
    work::{
        documents::{GitDiscovery, ScanRequest},
        summary::{chats_under, work_chats, WorktreeInfo},
    },
    workspace_config::WorkspaceConfig,
};
use tokio::{
    sync::{watch, Notify},
    task::AbortHandle,
};

use crate::agentd::{
    task_host::AgentTaskHost,
    workspace_catalog::{admission, CatalogWriter},
};
use worker::{Feed, Inputs};

#[derive(Default)]
pub(super) struct Hub(Mutex<HashMap<String, Weak<Lease>>>);

impl Hub {
    pub(super) fn watch(
        &self,
        uid: String,
        catalog: CatalogWriter,
        tasks: Arc<AgentTaskHost>,
        worktrees: tokio::sync::broadcast::Receiver<PathBuf>,
    ) -> Result<Arc<Lease>, String> {
        let mut feeds = self.0.lock().unwrap();
        feeds.retain(|_, weak| weak.strong_count() > 0);
        if let Some(feed) = feeds.get(&uid).and_then(Weak::upgrade) {
            return Ok(feed);
        }
        let feed = Arc::new(
            Feed::open(None, RepoGit(tokio::runtime::Handle::current()))
                .map_err(|error| format!("Start Work documents: {error}"))?,
        );
        let refresh = Arc::new(Notify::new());
        let driver = tokio::spawn(drive(
            uid.clone(),
            catalog,
            tasks,
            feed.clone(),
            refresh.clone(),
            worktrees,
        ))
        .abort_handle();
        let lease = Arc::new(Lease {
            feed,
            refresh,
            driver,
        });
        feeds.insert(uid, Arc::downgrade(&lease));
        Ok(lease)
    }
}

pub(super) struct Lease {
    feed: Arc<Feed>,
    refresh: Arc<Notify>,
    driver: AbortHandle,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct View {
    pub(super) json: Arc<[u8]>,
    pub(super) running: Arc<BTreeMap<PathBuf, usize>>,
    pub(super) notice: Option<String>,
}

pub(super) type Updates = watch::Receiver<Option<Arc<View>>>;

impl Lease {
    pub(super) fn updates(&self) -> Updates {
        self.feed.updates()
    }

    pub(super) fn refresh(&self) {
        self.refresh.notify_one();
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// The feed runs on its own thread, and bounded Git reads need a runtime.
struct RepoGit(tokio::runtime::Handle);

impl GitDiscovery for RepoGit {
    fn list_worktrees(&mut self, repo: &Path) -> Result<Vec<WorktreeInfo>, String> {
        let _runtime = self.0.enter();
        crate::agentd::repo_feed::document_worktrees(repo)
    }

    fn git_common_dir(&mut self, root: &Path) -> Result<PathBuf, String> {
        common_dir(root)
    }
}

fn common_dir(path: &Path) -> Result<PathBuf, String> {
    let gitdir = path
        .ancestors()
        .find_map(gitterm_core::workspace_overview::gitdir_of)
        .ok_or_else(|| format!("Missing repository metadata in {}", path.display()))?;
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(common) => gitdir.join(common.trim_end()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => gitdir,
        Err(error) => {
            return Err(format!(
                "Read common directory in {}: {error}",
                gitdir.display()
            ))
        }
    };
    common
        .canonicalize()
        .map_err(|error| format!("Resolve repository {}: {error}", path.display()))
}

#[derive(Default)]
struct Projector {
    store: Option<Arc<TaskStore>>,
    tasks: HashMap<usize, TaskInput>,
    running: HashMap<PathBuf, usize>,
    trees: HashMap<PathBuf, usize>,
    workspace: Option<WorkspaceConfig<String>>,
    request: Option<ScanRequest>,
    repos: Vec<RepoInput>,
    written: Vec<PathBuf>,
    written_chats: HashSet<String>,
    published_running: BTreeMap<PathBuf, usize>,
    unavailable: bool,
}

struct RepoInput {
    path: PathBuf,
    canonical: Option<PathBuf>,
    common: Option<PathBuf>,
}

impl RepoInput {
    fn resolve(path: PathBuf) -> Self {
        let canonical = path.canonicalize().ok();
        let common = common_dir(canonical.as_deref().unwrap_or(&path)).ok();
        Self {
            path,
            canonical,
            common,
        }
    }

    fn matches(&self, root: &Path) -> bool {
        self.path == root || self.canonical.as_deref() == Some(root)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Demand {
    refresh: bool,
    rebind: bool,
    facts: bool,
}

#[derive(Default, PartialEq, Eq)]
struct TaskInput {
    running: Option<PathBuf>,
    tree: Option<PathBuf>,
}

impl From<&TaskRecord> for TaskInput {
    fn from(task: &TaskRecord) -> Self {
        Self {
            running: (task.lifecycle == TaskLifecycle::Running).then(|| {
                task.repository
                    .common_dir
                    .canonicalize()
                    .unwrap_or_else(|_| task.repository.common_dir.clone())
            }),
            tree: task.worktree.path.clone(),
        }
    }
}

fn adjust(
    counts: &mut HashMap<PathBuf, usize>,
    old: Option<PathBuf>,
    new: Option<PathBuf>,
) -> bool {
    if old == new {
        return false;
    }
    if let Some(old) = old {
        let count = counts.get_mut(&old).expect("projected path");
        *count -= 1;
        if *count == 0 {
            counts.remove(&old);
        }
    }
    if let Some(new) = new {
        *counts.entry(new).or_default() += 1;
    }
    true
}

impl Projector {
    fn update_tasks(&mut self, host: &AgentTaskHost) -> bool {
        let Some(store) = host.work_task_view() else {
            return false;
        };
        if self
            .store
            .as_ref()
            .is_some_and(|old| old.revision() == store.revision())
        {
            return false;
        }
        let changes = self
            .store
            .as_ref()
            .and_then(|old| host.work_task_changes(old.revision(), store.revision()));
        let mut changed_trees = false;
        if let Some(changes) = changes {
            for row in changes.tasks {
                let slot = row.slot as usize;
                if let Some(task) = store
                    .tasks()
                    .get(slot)
                    .filter(|task| task.task_id == row.id)
                {
                    let next = TaskInput::from(task);
                    let previous = self
                        .tasks
                        .insert(
                            slot,
                            TaskInput {
                                running: next.running.clone(),
                                tree: next.tree.clone(),
                            },
                        )
                        .unwrap_or_default();
                    adjust(&mut self.running, previous.running, next.running);
                    changed_trees |= adjust(&mut self.trees, previous.tree, next.tree);
                }
            }
        } else {
            self.tasks.clear();
            self.running.clear();
            self.trees.clear();
            for (slot, task) in store.tasks().iter().enumerate() {
                let input = TaskInput::from(task);
                adjust(&mut self.running, None, input.running.clone());
                adjust(&mut self.trees, None, input.tree.clone());
                self.tasks.insert(slot, input);
            }
            changed_trees = true;
        }
        self.store = Some(store);
        changed_trees
    }

    fn inputs(
        &mut self,
        uid: &str,
        catalog: &CatalogWriter,
        host: &AgentTaskHost,
        find: Option<&Snapshot>,
        demand: Demand,
    ) -> Option<Inputs> {
        let workspace = catalog.snapshot().ok().and_then(|snapshot| {
            admission::workspace(&snapshot, &snapshot.catalog_id, uid)
                .ok()
                .filter(|workspace| workspace.active)
        });
        let Some(mut workspace) = workspace else {
            self.workspace = None;
            self.request = None;
            if std::mem::replace(&mut self.unavailable, true) {
                return None;
            }
            self.published_running.clear();
            return Some(Inputs {
                notice: Some("Work documents require an open local workspace.".into()),
                clear: true,
                ..Default::default()
            });
        };
        let home = workspace.home_dir().to_owned();
        workspace.repos.retain(|path| *path != home);
        workspace.repos.insert(0, home);
        let scope_changed = self.workspace.as_ref().is_none_or(|old| {
            old.dir != workspace.dir
                || old.home != workspace.home
                || old.repos != workspace.repos
                || old.chats != workspace.chats
                || old.tabs != workspace.tabs
        });
        if scope_changed || demand.refresh || demand.rebind {
            self.repos = workspace
                .repos
                .iter()
                .map(|repo| RepoInput::resolve(repo.into()))
                .collect();
        }
        if scope_changed || demand.refresh || demand.facts {
            (self.written, self.written_chats) =
                written_documents(&workspace, find, &host.chat_facts_dir());
        }
        let trees_changed = self.update_tasks(host);
        let request =
            if scope_changed || demand.refresh || demand.rebind || demand.facts || trees_changed {
                let mut task_worktrees: Vec<_> = self.trees.keys().cloned().collect();
                task_worktrees.sort_unstable();
                let request = ScanRequest {
                    docs_dir: gitterm_core::workspace_config::document_roots(Path::new(
                        &workspace.dir,
                    ))
                    .1,
                    written: self.written.clone(),
                    repos: self.repos.iter().map(|repo| repo.path.clone()).collect(),
                    task_worktrees,
                };
                if demand.refresh || demand.rebind || self.request.as_ref() != Some(&request) {
                    self.request = Some(request.clone());
                    Some(request)
                } else {
                    None
                }
            } else {
                None
            };
        self.workspace = Some(workspace);
        let running = self
            .repos
            .iter()
            .filter_map(|repo| {
                let running = self.running.get(repo.common.as_ref()?)?;
                (*running > 0).then(|| (repo.path.clone(), *running))
            })
            .collect::<BTreeMap<_, _>>();
        if !std::mem::take(&mut self.unavailable)
            && request.is_none()
            && self.published_running == running
        {
            return None;
        }
        self.published_running.clone_from(&running);
        Some(Inputs {
            request,
            running,
            ..Default::default()
        })
    }
}

/// What a catalog change asks of this workspace's documents. A plain row change
/// (a tab switch writes one) only compares the scope: rebinding runs git once
/// per repo.
fn catalog_demand(delta: &CatalogDelta, uid: &str) -> Option<Demand> {
    let rebind = delta.removed.iter().any(|removed| removed == uid)
        || delta.repo.is_some()
        || delta
            .owner
            .as_ref()
            .is_some_and(|owner| owner.repos.is_some());
    (rebind || delta.rows.iter().any(|row| row.workspace_uid == uid)).then(|| Demand {
        rebind,
        ..Default::default()
    })
}

async fn drive(
    uid: String,
    catalog: CatalogWriter,
    host: Arc<AgentTaskHost>,
    feed: Arc<Feed>,
    refresh: Arc<Notify>,
    mut worktrees: tokio::sync::broadcast::Receiver<PathBuf>,
) {
    let mut catalogs = catalog.subscribe();
    let mut tasks = host.work_task_updates();
    let find = host.find_source().map(|(publication, _)| publication);
    let mut find = find.map(|publication| publication.subscribe());
    let scope = Scope::Workspace(uid.clone());
    let mut find_revision = 0;
    let facts_stream = host.work_facts_stream();
    let mut fact_revisions = facts_stream.work_facts_revision();
    let mut fact_revision = *fact_revisions.borrow_and_update();
    let mut projector = Projector::default();
    let mut demand = Demand {
        facts: true,
        ..Default::default()
    };
    loop {
        let snapshot = find.as_mut().map(|find| find.borrow_and_update().clone());
        if let Some(snapshot) = &snapshot {
            demand.facts |= snapshot.seq != find_revision
                && (snapshot.reset
                    || snapshot.previous_seq != find_revision
                    || snapshot
                        .changes
                        .iter()
                        .any(|change| change.in_scope(&scope)));
            find_revision = snapshot.seq;
        }
        let (next, inputs) = match tokio::task::spawn_blocking({
            let uid = uid.clone();
            let catalog = catalog.clone();
            let host = host.clone();
            move || {
                let inputs = projector.inputs(&uid, &catalog, &host, snapshot.as_deref(), demand);
                (projector, inputs)
            }
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                feed.configure(Inputs {
                    notice: Some(format!("Read Work document inputs: {error}")),
                    ..Default::default()
                });
                return;
            }
        };
        projector = next;
        if let Some(inputs) = inputs {
            feed.configure(inputs);
        }
        if demand.refresh {
            feed.refresh();
        }
        demand = Demand::default();
        loop {
            tokio::select! {
                _ = refresh.notified() => {
                    demand.refresh = true;
                    break;
                }
                event = catalogs.recv() => match event {
                    Ok(delta) => {
                        if let Some(change) = catalog_demand(&delta, &uid) {
                            demand = change;
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        demand.rebind = true;
                        demand.facts = true;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                event = tasks.changed() => {
                    if event.is_err() { return; }
                    break;
                }
                event = fact_revisions.changed() => {
                    if event.is_err() { return; }
                    let next = *fact_revisions.borrow_and_update();
                    if facts_stream.work_facts_changed(fact_revision, &projector.written_chats) {
                        demand.facts = true;
                        fact_revision = next;
                        break;
                    }
                    fact_revision = next;
                }
                event = worktrees.recv() => match event {
                    Ok(root) if projector.repos.iter().any(|repo| repo.matches(&root)) => {
                        demand.rebind = true;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        demand.rebind = true;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    _ => {}
                },
                event = async { find.as_mut().expect("Find subscription").changed().await }, if find.is_some() => {
                    if event.is_err() {
                        find = None;
                        continue;
                    }
                    let sample = find.as_mut().expect("Find subscription").borrow_and_update();
                    if sample.reset || sample.previous_seq != find_revision
                        || sample.changes.iter().any(|change| change.in_scope(&scope))
                    {
                        demand.facts = true;
                        break;
                    }
                    find_revision = sample.seq;
                }
            }
        }
    }
}

fn written_documents(
    workspace: &WorkspaceConfig<String>,
    find: Option<&Snapshot>,
    facts_dir: &Path,
) -> (Vec<PathBuf>, HashSet<String>) {
    let entries = find.map_or(&[][..], |sample| &sample.entries[..sample.rows.len()]);
    let rows = if workspace.chats.is_empty() {
        work_chats(entries, Path::new(&workspace.dir))
    } else {
        chats_under(entries, &workspace.chats)
    };
    let mut written: Vec<_> = rows
        .iter()
        .filter_map(|entry| entry.facts.as_ref())
        .flat_map(|facts| facts.documents.iter().cloned())
        .collect();

    // Chats that are present only in saved facts still belong to their
    // owning Work and can contribute authored documents.
    let mut roots = workspace.chats.clone();
    if roots.is_empty() {
        roots.extend(
            workspace
                .tabs
                .iter()
                .filter_map(|tab| tab.chat_session_id.clone()),
        );
    }
    roots.extend(rows.iter().map(|row| row.id.clone()));
    let known: HashMap<&str, &ChatIndexEntry> =
        rows.iter().map(|row| (row.id.as_str(), *row)).collect();
    let mut chats = HashSet::new();
    while let Some(id) = roots.pop() {
        if !chats.insert(id.clone()) {
            continue;
        }
        if let Some(row) = known.get(id.as_str()) {
            roots.extend(
                row.facts
                    .iter()
                    .flat_map(|facts| facts.children.iter())
                    .map(|child| child.session_id.clone()),
            );
        } else if let Some(facts) = read_facts(facts_dir, &id) {
            written.extend(facts.documents);
            roots.extend(facts.children.into_iter().map(|child| child.session_id));
        }
    }
    (written, chats)
}

fn read_facts(dir: &Path, id: &str) -> Option<ChatFacts> {
    for backend in ChatBackend::ALL {
        let path = chat_facts::facts_path(dir, backend, id).ok()?;
        match chat_facts::load_facts(&path) {
            Ok(Some(facts)) => return Some(facts),
            Ok(None) => {}
            Err(error) => eprintln!("[work-documents] read facts for {id}: {error}"),
        }
    }
    None
}

#[cfg(test)]
#[test]
fn work_documents_rebind_for_repo_events_on_canonical_checkouts() {
    let root = tempfile::tempdir().unwrap();
    let checkout = root.path().join("checkout");
    let alias = root.path().join("alias");
    std::fs::create_dir(&checkout).unwrap();
    std::os::unix::fs::symlink(&checkout, &alias).unwrap();
    let repo = RepoInput::resolve(alias.clone());
    assert!(repo.matches(&alias));
    assert!(repo.matches(&checkout.canonicalize().unwrap()));
    assert!(!repo.matches(&root.path().join("elsewhere")));
}

#[test]
fn a_tab_switch_does_not_rebind_document_roots() {
    use gitterm_core::remote::catalog::ChangedRow;

    let mut delta = CatalogDelta {
        catalog_id: "host".into(),
        from_revision: 1,
        revision: 2,
        rows: vec![ChangedRow {
            workspace_uid: "w".into(),
            row: serde_json::json!({"workspace_uid": "w", "active_tab": 1}),
        }],
        order: None,
        removed: vec![],
        active_workspace: Some(0),
        phone_allow_auto_mode: None,
        repo: None,
        owner: None,
    };
    assert_eq!(catalog_demand(&delta, "w"), Some(Demand::default()));
    assert_eq!(catalog_demand(&delta, "other"), None);
    delta.removed.push("w".into());
    assert!(catalog_demand(&delta, "w").unwrap().rebind);
}
