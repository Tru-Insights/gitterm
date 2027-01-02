//! The Find projection of the existing PR discovery pass. The joined entries
//! share their allocation with PR discovery. Reads take only an Arc.
use crate::{
    chat_facts::ChildLink, chats::ChatIndexEntry, find::IndexSnapshot,
    remote::config::WorkspaceLocationConfig, workspace_config::WorkspaceConfig,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Scope {
    Host,
    Workspace(String),
    Checkout(PathBuf),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Links {
    pub workspace_uid: Option<String>,
    pub owner_workspace_uid: Option<String>,
    pub session_uid: Option<String>,
    pub task_ids: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub links: Links,
    pub task_chat: bool,
    scopes: Vec<Scope>,
}

impl Row {
    pub fn in_scope(&self, scope: &Scope) -> bool {
        *scope == Scope::Host || self.scopes.contains(scope)
    }

    pub fn visible_to_workspace(&self, scope: &Scope) -> bool {
        let Scope::Workspace(uid) = scope else {
            return false;
        };
        self.links
            .owner_workspace_uid
            .as_ref()
            .map_or_else(|| self.in_scope(scope), |owner| owner == uid)
    }
}

pub struct Change {
    pub id: String,
    scopes: Vec<Scope>,
}

impl Change {
    pub fn in_scope(&self, scope: &Scope) -> bool {
        *scope == Scope::Host || self.scopes.contains(scope)
    }
}

#[derive(Default)]
pub struct Snapshot {
    pub seq: u64,
    pub previous_seq: u64,
    pub entries: Arc<Vec<ChatIndexEntry>>,
    pub rows: Vec<Row>,
    pub changes: Vec<Change>,
    pub reset: bool,
    pub transcript_home: PathBuf,
    partitions: HashMap<Scope, Vec<usize>>,
    ambiguous_workspace_uids: HashSet<String>,
    by_id: HashMap<String, Vec<usize>>,
    by_session: HashMap<String, usize>,
}

impl Snapshot {
    pub fn partition(&self, scope: &Scope) -> &[usize] {
        self.partitions.get(scope).map_or(&[], Vec::as_slice)
    }

    pub fn workspace_is_ambiguous(&self, uid: &str) -> bool {
        self.ambiguous_workspace_uids.contains(uid)
    }

    pub fn by_id(&self, id: &str) -> Option<&ChatIndexEntry> {
        self.position_by_id(id)
            .map(|position| &self.entries[position])
    }

    pub fn position_by_id(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).map(|positions| positions[0])
    }

    pub fn positions_by_id(&self, id: &str) -> &[usize] {
        self.by_id.get(id).map_or(&[], Vec::as_slice)
    }

    pub fn row_by_session(&self, uid: &str) -> Option<&Row> {
        self.by_session
            .get(uid)
            .map(|&position| &self.rows[position])
    }

    pub fn by_session(&self, uid: &str) -> Option<&ChatIndexEntry> {
        self.by_session
            .get(uid)
            .map(|&position| &self.entries[position])
    }
}

pub struct Publication {
    pub epoch: String,
    updates: watch::Sender<Arc<Snapshot>>,
    reset_requested: AtomicBool,
    repo_inputs: watch::Sender<Option<RepoInput>>,
}

#[derive(Clone)]
pub struct RepoInput {
    pub version: u64,
    pub entries: Arc<Vec<ChatIndexEntry>>,
}

impl Default for Publication {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            updates: watch::channel(Arc::new(Snapshot::default())).0,
            reset_requested: AtomicBool::new(false),
            repo_inputs: watch::channel(None).0,
        }
    }
}

impl Publication {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.updates.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.updates.subscribe()
    }

    pub fn subscribe_repo_inputs(&self) -> watch::Receiver<Option<RepoInput>> {
        self.repo_inputs.subscribe()
    }

    #[cfg(any(feature = "agent-host", test))]
    pub(crate) fn reset_after_backfill(&self) {
        self.reset_requested.store(true, Ordering::Release);
    }

    /// Called by the serialized discovery owner, after attaching facts.
    pub(crate) fn publish(
        &self,
        entries: Arc<Vec<ChatIndexEntry>>,
        index: &IndexSnapshot,
        home: &Path,
        workspaces: &[WorkspaceConfig],
        links: &[ChildLink],
        tasks: &[crate::tasks::TaskRecord],
    ) {
        let previous = self.snapshot();
        let mut next = partition(entries, index, workspaces, links, tasks);
        next.transcript_home = home.to_owned();
        let reset = self.reset_requested.swap(false, Ordering::AcqRel);
        let unchanged = !reset
            && previous.seq != 0
            && previous.ambiguous_workspace_uids == next.ambiguous_workspace_uids
            && previous.rows == next.rows
            && previous.entries[..previous.rows.len()] == next.entries[..next.rows.len()];
        let entries = next.entries.clone();
        if !unchanged {
            next.previous_seq = previous.seq;
            next.seq = previous.seq + 1;
            // A new subscriber that raced publication gets a reset, as does one
            // that skipped an update. No delta work without a subscriber.
            if !reset && previous.seq != 0 && self.updates.receiver_count() > 0 {
                next.changes = changes(&previous, &next);
            } else {
                next.reset = true;
            }
            self.updates.send_replace(Arc::new(next));
        }
        // Compare on the publisher's blocking worker, outside the watch
        // lock. A late claim still sees the latest entries and their order.
        let prior = self.repo_inputs.borrow().clone();
        let same = prior.as_ref().is_some_and(|prior| {
            let matched_prefix = if unchanged && Arc::ptr_eq(&prior.entries, &previous.entries) {
                previous.rows.len()
            } else {
                0
            };
            same_repo_inputs(&prior.entries[matched_prefix..], &entries[matched_prefix..])
        });
        let version = prior.map_or(0, |prior| prior.version) + u64::from(!same);
        self.repo_inputs.send_if_modified(|published| {
            *published = Some(RepoInput { version, entries });
            !same
        });
    }
}

fn same_repo_inputs(before: &[ChatIndexEntry], after: &[ChatIndexEntry]) -> bool {
    if before.len() != after.len() {
        return false;
    }
    fn identity(entry: &ChatIndexEntry) -> (crate::chats::ChatBackend, &str, &Path) {
        (entry.backend, &entry.id, &entry.path)
    }
    fn same(before: &ChatIndexEntry, after: &ChatIndexEntry) -> bool {
        identity(before) == identity(after)
            && before.cwd == after.cwd
            && before.repo_root == after.repo_root
            && before.root_id == after.root_id
            && same_repo_facts(before.facts.as_ref(), after.facts.as_ref())
    }
    let Some((old, new)) = before
        .iter()
        .zip(after)
        .find(|(before, after)| !same(before, after))
    else {
        return true;
    };
    if identity(old) == identity(new) {
        return false;
    }
    // A title or activity update can move a transcript to another position.
    // Paths distinguish duplicate IDs. Ambiguous paths conservatively rejoin.
    let mut by_id: HashMap<_, _> = before
        .iter()
        .map(|entry| (identity(entry), entry))
        .collect();
    by_id.len() == before.len()
        && after.iter().all(|entry| {
            by_id
                .remove(&identity(entry))
                .is_some_and(|prior| same(prior, entry))
        })
}

fn same_repo_facts(
    before: Option<&crate::chat_facts::ChatFacts>,
    after: Option<&crate::chat_facts::ChatFacts>,
) -> bool {
    use crate::chat_facts::{ChatFacts, ChildKind};
    fn touches(facts: &ChatFacts) -> impl Iterator<Item = &std::path::PathBuf> {
        facts
            .repos_touched
            .iter()
            .filter(|repo| repo.edits > 0)
            .map(|repo| &repo.dir)
    }
    fn checkouts(
        facts: &ChatFacts,
    ) -> impl Iterator<Item = (&std::path::PathBuf, &std::path::PathBuf, bool)> {
        facts
            .checkouts
            .iter()
            .map(|checkout| (&checkout.dir, &checkout.repo, checkout.edits > 0))
    }
    fn workers(facts: &ChatFacts) -> impl Iterator<Item = &str> {
        facts
            .children
            .iter()
            .filter(|child| child.kind == ChildKind::Worker)
            .filter_map(|child| child.task_id.as_deref())
    }
    before
        .into_iter()
        .flat_map(touches)
        .eq(after.into_iter().flat_map(touches))
        && before
            .into_iter()
            .flat_map(checkouts)
            .eq(after.into_iter().flat_map(checkouts))
        && before
            .into_iter()
            .flat_map(workers)
            .eq(after.into_iter().flat_map(workers))
        && before
            .into_iter()
            .flat_map(|facts| &facts.repo_work)
            .eq(after.into_iter().flat_map(|facts| &facts.repo_work))
}

fn partition(
    entries: Arc<Vec<ChatIndexEntry>>,
    index: &IndexSnapshot,
    workspaces: &[WorkspaceConfig],
    links: &[ChildLink],
    records: &[crate::tasks::TaskRecord],
) -> Snapshot {
    let mut owners = HashMap::new();
    let mut tabs = HashMap::new();
    let mut folders: HashMap<PathBuf, Vec<&str>> = HashMap::new();
    let mut tasks: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut task_chats = BTreeSet::new();
    let mut workspace_uids = HashSet::new();
    let mut next = Snapshot::default();
    for w in workspaces {
        if w.remote_session.is_some()
            || !matches!(
                w.location,
                None | Some(WorkspaceLocationConfig::Local { .. })
            )
        {
            continue;
        }
        let Some(uid) = w.workspace_uid.as_deref() else {
            continue;
        };
        if !workspace_uids.insert(uid) {
            next.ambiguous_workspace_uids.insert(uid.to_owned());
        }
        for id in &w.chats {
            owners.entry(id.as_str()).or_insert(uid);
        }
        for tab in &w.tabs {
            if let Some(id) = tab.chat_session_id.as_deref() {
                tabs.entry(id).or_insert((uid, tab.session_uid.as_deref()));
                if let Some(task) = tab.task_id.as_deref() {
                    tasks.entry(id).or_default().insert(task);
                    task_chats.insert(id);
                }
            }
        }
        for dir in std::iter::once(&w.dir).chain(&w.repos) {
            let path = Path::new(dir);
            folders.entry(path.to_owned()).or_default().push(uid);
        }
    }
    for link in links {
        if link.child.kind != crate::chat_facts::ChildKind::Subagent {
            task_chats.insert(link.child.session_id.as_str());
        }
        if let Some(task) = link.child.task_id.as_deref() {
            tasks
                .entry(link.child.session_id.as_str())
                .or_default()
                .insert(task);
            tasks.entry(link.parent.as_str()).or_default().insert(task);
        }
    }
    let mut session_tasks: HashMap<_, BTreeSet<_>> = HashMap::new();
    for task in records {
        for conversation in task
            .sessions
            .iter()
            .filter_map(|session| session.conversation.as_ref())
        {
            use crate::{chats::ChatBackend, tasks::HarnessConversationBackend as Backend};
            let backend = match conversation.backend {
                Backend::Claude => ChatBackend::Claude,
                Backend::Codex => ChatBackend::Codex,
                Backend::Pi => ChatBackend::Pi,
            };
            session_tasks
                .entry((backend, conversation.session_id.as_str()))
                .or_default()
                .insert(task.task_id.as_str());
        }
    }
    let indexed_count = index.entries.len();
    next.partitions
        .insert(Scope::Host, (0..indexed_count).collect());
    for (position, entry) in entries[..indexed_count].iter().enumerate() {
        let id = entry.id.as_str();
        let tab = tabs.get(id).copied();
        let owner = owners
            .get(id)
            .copied()
            .or_else(|| tab.map(|(workspace, _)| workspace))
            .or_else(|| owners.get(entry.root_id.as_deref()?).copied());
        let mut workspace_ids = BTreeSet::new();
        workspace_ids.extend(owner);
        for dir in entry
            .cwd
            .ancestors()
            .chain(entry.repo_root.iter().flat_map(|root| root.ancestors()))
        {
            if let Some(uids) = folders.get(dir) {
                workspace_ids.extend(uids.iter().copied());
            }
        }
        let session_tasks = session_tasks.get(&(entry.backend, id));
        let task_ids: BTreeSet<_> = tasks
            .get(id)
            .into_iter()
            .flatten()
            .chain(session_tasks.into_iter().flatten())
            .copied()
            .collect();
        let links = Links {
            workspace_uid: owner
                .or_else(|| workspace_ids.first().copied())
                .map(str::to_owned),
            owner_workspace_uid: owner.map(str::to_owned),
            session_uid: tab.and_then(|(_, session)| session).map(str::to_owned),
            task_ids: task_ids.into_iter().map(str::to_owned).collect(),
        };
        let mut scopes: Vec<_> = workspace_ids
            .into_iter()
            .map(|uid| Scope::Workspace(uid.to_owned()))
            .collect();
        let checkout = index.checkout_root(&entry.cwd);
        scopes.push(Scope::Checkout(checkout.to_owned()));
        for scope in &scopes {
            next.partitions
                .entry(scope.clone())
                .or_default()
                .push(position);
        }
        let id = format!("{}:{}", entry.backend.label(), id);
        next.by_id.entry(id.clone()).or_default().push(position);
        if let Some(uid) = &links.session_uid {
            next.by_session.entry(uid.clone()).or_insert(position);
        }
        next.rows.push(Row {
            id,
            links,
            task_chat: session_tasks.is_some() || task_chats.contains(entry.id.as_str()),
            scopes,
        });
    }
    next.entries = entries;
    next
}

fn changes(previous: &Snapshot, next: &Snapshot) -> Vec<Change> {
    let mut changed = BTreeMap::<&str, Vec<Scope>>::new();
    for (before, after) in [(previous, next), (next, previous)] {
        for (id, positions) in &before.by_id {
            let unchanged = after.by_id.get(id).is_some_and(|other| {
                positions.len() == other.len()
                    && positions.iter().zip(other).all(|(&a, &b)| {
                        before.rows[a] == after.rows[b] && before.entries[a] == after.entries[b]
                    })
            });
            if !unchanged {
                let scopes = changed.entry(id).or_default();
                for scope in positions.iter().flat_map(|&i| &before.rows[i].scopes) {
                    if !scopes.contains(scope) {
                        scopes.push(scope.clone());
                    }
                }
            }
        }
    }
    changed
        .into_iter()
        .map(|(id, scopes)| Change {
            id: id.to_owned(),
            scopes,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chat_facts::ChatFacts, chats::ChatBackend};
    use std::time::SystemTime;

    #[test]
    fn repo_join_inputs_only_signal_changed_facts_or_paths() {
        let source = Publication::default();
        let mut joins = source.subscribe_repo_inputs();
        let chat = |id: &str| ChatIndexEntry {
            id: id.into(),
            backend: ChatBackend::Claude,
            path: Path::new("/fixture/transcripts").join(id),
            cwd: "/fixture/workspace".into(),
            repo_root: None,
            is_worktree: false,
            branch: None,
            title: id.into(),
            latest: None,
            mtime: SystemTime::UNIX_EPOCH,
            size: 0,
            dead_cwd: false,
            facts: None,
            root_id: None,
        };
        let mut entries = vec![chat("one"), chat("two")];
        let publish = |entries: &[ChatIndexEntry]| {
            let mut index = IndexSnapshot::default();
            index.entries = Arc::new(entries.to_vec());
            source.publish(
                index.entries.clone(),
                &index,
                Path::new("/fixture"),
                &[],
                &[],
                &[],
            );
        };
        publish(&entries);
        assert_eq!(joins.borrow_and_update().as_ref().unwrap().version, 1);
        publish(&entries);
        entries[0].title = "New title".into();
        entries.reverse();
        publish(&entries);
        assert!(!joins.has_changed().unwrap());
        assert_eq!(
            joins.borrow().as_ref().unwrap().entries[1].title,
            "New title"
        );

        entries[0].facts = Some(ChatFacts {
            repo_work: vec!["/fixture/repo".into()],
            ..Default::default()
        });
        publish(&entries);
        assert!(joins.has_changed().unwrap());
        assert_eq!(joins.borrow_and_update().as_ref().unwrap().version, 2);
        entries[0].cwd = "/fixture/other-workspace".into();
        publish(&entries);
        assert!(joins.has_changed().unwrap());
        entries.pop();
        publish(&entries);
        assert_eq!(joins.borrow_and_update().as_ref().unwrap().version, 4);
    }

    #[test]
    fn find_first_publication_resets_instead_of_listing_every_id() {
        let publication = Publication::default();
        let watcher = publication.subscribe();
        let index = IndexSnapshot::default();
        publication.publish(
            index.entries.clone(),
            &index,
            Path::new("/fixture"),
            &[],
            &[],
            &[],
        );
        let first = watcher.borrow();
        assert_eq!(first.seq, 1);
        assert!(first.reset);
        assert!(first.changes.is_empty());
    }

    #[test]
    fn find_publishes_workspace_id_ambiguity_even_without_chat_rows() {
        let publication = Publication::default();
        let index = IndexSnapshot::default();
        let workspace = |name| {
            serde_json::from_value::<WorkspaceConfig>(serde_json::json!({
                "name": name, "abbrev": "FX", "color": "blue", "dir": "/fixture/workspace",
                "workspace_uid": "duplicate", "tabs": [],
            }))
            .unwrap()
        };
        let a = workspace("First");
        let b = workspace("Second");
        let publish = |workspaces: &[WorkspaceConfig]| {
            publication.publish(
                index.entries.clone(),
                &index,
                Path::new("/fixture"),
                workspaces,
                &[],
                &[],
            );
        };
        publish(&[a.clone(), b]);
        let duplicate = publication.snapshot();
        assert!(duplicate.workspace_is_ambiguous("duplicate"));
        publish(&[a]);
        let unique = publication.snapshot();
        assert!(!unique.workspace_is_ambiguous("duplicate"));
        assert!(unique.seq > duplicate.seq);
    }
}
