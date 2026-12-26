//! Commit-fed worker summaries, indexed by the same workspace names as the unary API.
use super::*;
use crate::agentd::{
    stage7_stream::{require_stage7, Edit, Journal, Stream},
    workspace_catalog::{CatalogWriter, Snapshot},
};
use gitterm_core::remote::protocol::v6 as pb;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

pub(in crate::agentd) const CAPABILITY: &str = "worker_summaries_watch_v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Task(usize),
    Delegation(usize),
}
impl Key {
    fn wire(self) -> String {
        match self {
            Self::Task(slot) => format!("task:{slot}"),
            Self::Delegation(slot) => format!("delegation:{slot}"),
        }
    }
}

#[derive(PartialEq)]
enum Provenance {
    Directory(PathBuf),
    Parent(PathBuf),
}

#[derive(PartialEq)]
struct Entry {
    row: Arc<WorkerSummary>,
    provenance: Provenance,
}

type Changes = Vec<Edit<Key, Entry>>;

#[derive(Default)]
struct Index {
    partitions: HashMap<String, Journal<Key, Entry>>,
    locations: BTreeMap<Key, String>,
    tasks: HashMap<String, Arc<WorkerSummary>>,
    children: HashMap<String, BTreeSet<usize>>,
    parent_tasks: HashMap<usize, String>,
    seq: u64,
}

pub(in crate::agentd) struct WorkerIndex {
    epoch: String,
    index: Mutex<Index>,
}

fn child_task(delegation: &gitterm_core::tasks::Delegation) -> Option<&str> {
    match &delegation.child {
        DelegationChild::TaskSession { task_id, .. } => Some(task_id),
        _ => None,
    }
}

impl WorkerIndex {
    pub(in crate::agentd) fn new(store: &TaskStore) -> Arc<Self> {
        let index = Arc::new(Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            index: Mutex::default(),
        });
        index.update(
            store,
            0..store.tasks().len(),
            0..store.delegations().len(),
            true,
        );
        index
    }

    pub(in crate::agentd) fn update(
        &self,
        store: &TaskStore,
        tasks: impl IntoIterator<Item = usize>,
        delegations: impl IntoIterator<Item = usize>,
        seed: bool,
    ) {
        let mut index = self.index.lock().unwrap();
        let mut delegations: BTreeSet<_> = delegations.into_iter().collect();
        let mut changes = HashMap::<String, Changes>::new();
        for slot in tasks {
            let task = &store.tasks()[slot];
            let row = Arc::new(task_summary(task));
            if index.tasks.get(&task.task_id) != Some(&row) {
                index.tasks.insert(task.task_id.clone(), row.clone());
                if let Some(children) = index.children.get(&task.task_id) {
                    delegations.extend(children);
                }
            }
            let entry = match &task.workspace.location {
                WorkspaceLocationIdentity::Local { directory } => Some((
                    task.workspace.name.as_str(),
                    Entry {
                        row,
                        provenance: Provenance::Directory(directory.into()),
                    },
                )),
                _ => None,
            };
            index.put(Key::Task(slot), entry, &mut changes, seed);
        }
        for slot in delegations {
            let delegation = &store.delegations()[slot];
            let task_id = child_task(delegation);
            if index.parent_tasks.get(&slot).map(String::as_str) != task_id {
                if let Some(old) = index.parent_tasks.remove(&slot) {
                    if let Some(children) = index.children.get_mut(&old) {
                        children.remove(&slot);
                        if children.is_empty() {
                            index.children.remove(&old);
                        }
                    }
                }
                if let Some(task_id) = task_id {
                    index.parent_tasks.insert(slot, task_id.into());
                    index
                        .children
                        .entry(task_id.into())
                        .or_default()
                        .insert(slot);
                }
            }
            let task = task_id.and_then(|id| index.tasks.get(id));
            let entry = Entry {
                row: Arc::new(delegation_summary(
                    delegation,
                    task.map(|row| (**row).clone()),
                )),
                provenance: Provenance::Parent(delegation.parent.cwd.clone()),
            };
            index.put(
                Key::Delegation(slot),
                Some((&delegation.parent.workspace, entry)),
                &mut changes,
                seed,
            );
        }
        if !changes.is_empty() {
            index.seq += 1;
            let seq = index.seq;
            for (workspace, edits) in changes {
                index
                    .partitions
                    .get_mut(&workspace)
                    .unwrap()
                    .publish(seq, edits);
            }
        }
    }

    fn pending(
        &self,
        scope: &[Workspace],
        binding: &str,
        cursor: Option<&pb::Stage7Cursor>,
    ) -> Batch {
        let index = self.index.lock().unwrap();
        let parts = || {
            scope
                .iter()
                .enumerate()
                .filter_map(|(position, workspace)| {
                    index
                        .partitions
                        .get(&workspace.name)
                        .map(|partition| (position, partition))
                })
        };
        if let Some(cursor) = cursor.filter(|cursor| {
            cursor.agent_epoch == self.epoch
                && cursor.scope == binding
                && cursor.seq <= index.seq
                && parts().all(|(_, partition)| cursor.seq >= partition.floor)
        }) {
            let next = parts()
                .filter_map(|(_, part)| {
                    part.history
                        .iter()
                        .find(|(seq, _)| *seq > cursor.seq)
                        .map(|(seq, _)| *seq)
                })
                .min();
            return Batch {
                seq: next.unwrap_or(index.seq),
                snapshot: false,
                rows: next
                    .into_iter()
                    .flat_map(|next| {
                        parts().filter_map(move |(position, part)| {
                            part.history
                                .iter()
                                .find(|(seq, _)| *seq == next)
                                .map(|(_, edits)| (position, edits.clone()))
                        })
                    })
                    .collect(),
            };
        }
        Batch {
            seq: index.seq,
            snapshot: true,
            rows: parts()
                .map(|(position, part)| {
                    let rows = part
                        .rows
                        .iter()
                        .map(|(&key, row)| Edit {
                            key,
                            before: None,
                            after: Some(row.clone()),
                        })
                        .collect();
                    (position, rows)
                })
                .collect(),
        }
    }
}

impl Index {
    fn put(
        &mut self,
        key: Key,
        entry: Option<(&str, Entry)>,
        changes: &mut HashMap<String, Changes>,
        seed: bool,
    ) {
        let name = entry.as_ref().map(|(name, _)| *name);
        if self.locations.get(&key).map(String::as_str) != name {
            if let Some(previous) = self.locations.remove(&key) {
                if let Some(edit) = self.partitions.get_mut(&previous).unwrap().edit(key, None) {
                    changes.entry(previous).or_default().push(edit);
                }
            }
            if let Some(name) = name {
                self.locations.insert(key, name.into());
            }
        }
        if let Some((name, row)) = entry {
            let partition = self.partitions.entry(name.into()).or_default();
            if seed {
                partition.rows.insert(key, Arc::new(row));
            } else if let Some(edit) = partition.edit(key, Some(Arc::new(row))) {
                changes.entry(name.into()).or_default().push(edit);
            }
        }
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct Workspace {
    uid: String,
    name: String,
    dir: PathBuf,
    repos: Vec<String>,
}

impl Workspace {
    fn permits(&self, entry: &Entry, roots: &[PathBuf]) -> bool {
        match &entry.provenance {
            Provenance::Directory(dir) => dir == &self.dir,
            Provenance::Parent(dir) => provenance_path(dir)
                .is_some_and(|dir| roots.iter().any(|root| dir.starts_with(root))),
        }
    }
}

type BatchRows = Vec<(usize, Arc<[Edit<Key, Entry>]>)>;

struct Batch {
    seq: u64,
    snapshot: bool,
    rows: BatchRows,
}

impl Batch {
    fn encode(
        self,
        scope: &[Workspace],
        cursor: pb::Stage7Cursor,
        reset: bool,
    ) -> pb::WatchWorkerSummariesEvent {
        let rows = self
            .rows
            .into_iter()
            .flat_map(|(position, edits)| {
                let workspace = &scope[position];
                let roots: Vec<_> = std::iter::once(workspace.dir.as_path())
                    .chain(workspace.repos.iter().map(Path::new))
                    .filter_map(provenance_path)
                    .collect();
                edits
                    .iter()
                    .filter_map(|edit| {
                        let row = edit
                            .after
                            .as_ref()
                            .filter(|row| workspace.permits(row, &roots))
                            .map(|row| (*row.row).clone());
                        let previous = edit
                            .before
                            .as_ref()
                            .filter(|row| workspace.permits(row, &roots));
                        if row.as_ref() == previous.map(|row| row.row.as_ref()) {
                            return None;
                        }
                        Some(pb::WorkerSummaryChange {
                            workspace_uid: workspace.uid.clone(),
                            row_id: edit.key.wire(),
                            row,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        pb::WatchWorkerSummariesEvent {
            cursor: Some(cursor),
            snapshot: self.snapshot,
            reset: self.snapshot && reset,
            rows,
        }
    }
}

#[allow(clippy::result_large_err)]
fn scope(snapshot: &Snapshot, uids: &[String]) -> Result<Vec<Workspace>, Status> {
    use crate::agentd::workspace_catalog::{admission, rpc::status};
    let rows = crate::agentd::workspace_catalog::projection::rows(snapshot).map_err(status)?;
    let mut names = HashMap::<&str, usize>::new();
    for row in &rows {
        *names.entry(row.name.as_str()).or_default() += 1;
    }
    uids.iter()
        .map(|uid| {
            let row = admission::workspace(snapshot, &snapshot.catalog_id, uid).map_err(status)?;
            if names.get(row.name.as_str()) != Some(&1) {
                return Err(Status::permission_denied(
                    "workspace is missing or has a duplicate name",
                ));
            }
            Ok(Workspace {
                uid: uid.clone(),
                name: row.name,
                dir: row.dir.into(),
                repos: row.repos,
            })
        })
        .collect()
}

#[allow(clippy::result_large_err)]
pub(in crate::agentd) fn validate_selection(uids: &[String]) -> Result<(), Status> {
    if uids.is_empty()
        || uids.len() > 256
        || uids.iter().any(String::is_empty)
        || uids.iter().collect::<BTreeSet<_>>().len() != uids.len()
    {
        return Err(Status::invalid_argument(
            "expected 1 to 256 distinct workspace UIDs",
        ));
    }
    Ok(())
}

async fn workspace_changed(
    writer: CatalogWriter,
    catalog_id: String,
    uids: Vec<String>,
    expected: Arc<[Workspace]>,
    mut changes: tokio::sync::broadcast::Receiver<Arc<crate::agentd::workspace_catalog::Delta>>,
) {
    loop {
        if !writer.snapshot().is_ok_and(|snapshot| {
            snapshot.catalog_id == catalog_id
                && scope(&snapshot, &uids).is_ok_and(|mut rows| {
                    rows.sort_unstable_by(|a, b| a.uid.cmp(&b.uid));
                    rows == *expected
                })
        }) {
            return;
        }
        if matches!(
            changes.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ) {
            return;
        }
    }
}

#[allow(clippy::result_large_err)]
pub(in crate::agentd) async fn watch(
    agent: &GitTermAgentService,
    request: Request<pb::WatchWorkerSummariesRequest>,
) -> Result<Stream<pb::WatchWorkerSummariesEvent>, Status> {
    require_stage7(request.metadata())?;
    let (mut revoked, request) =
        if crate::agentd::local_owner_server::owner_proof(&request).is_some() {
            let services = agent
                .stage4()
                .ok_or_else(|| Status::unavailable("desktop identity is unavailable"))?;
            let (_, revoked, request) =
                crate::agentd::stage4::relay::watch_device(&services, request).await?;
            (Some(revoked), request)
        } else {
            // The shared bearer was authenticated on the remote listener.
            (None, request.into_inner())
        };
    validate_selection(&request.workspace_uids)?;
    let writer = agent.workspace_catalog()?.writer();
    let changes = writer.subscribe();
    let catalog = writer
        .snapshot()
        .map_err(crate::agentd::workspace_catalog::rpc::status)?;
    let mut selected = scope(&catalog, &request.workspace_uids)?;
    selected.sort_unstable_by(|a, b| a.uid.cmp(&b.uid));
    let selected = Arc::<[Workspace]>::from(selected);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    catalog.catalog_id.hash(&mut hasher);
    selected.hash(&mut hasher);
    let binding = hasher.finish().to_string();
    let owner = agent
        .task_host()
        .filter(|owner| owner.owns_tasks())
        .ok_or_else(|| Status::unavailable("Agent task store is unavailable"))?;
    let index = owner.worker_index().clone();
    let stopped = owner.worker_index_stopped();
    let mut signals: Vec<_> = {
        let mut state = index.index.lock().unwrap();
        selected
            .iter()
            .map(|workspace| {
                state
                    .partitions
                    .entry(workspace.name.clone())
                    .or_default()
                    .changed
                    .subscribe()
            })
            .collect()
    };
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let ended = async {
            if let Some(revoked) = &mut revoked {
                let _ = revoked.changed().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let revoked_scope = workspace_changed(
            writer,
            catalog.catalog_id.clone(),
            request.workspace_uids,
            selected.clone(),
            changes,
        );
        let send = async {
            let mut cursor = request.from;
            loop {
                for signal in &mut signals {
                    signal.borrow_and_update();
                }
                let batch = index.pending(&selected, &binding, cursor.as_ref());
                if batch.snapshot || !batch.rows.is_empty() {
                    let next = pb::Stage7Cursor {
                        agent_epoch: index.epoch.clone(),
                        seq: batch.seq,
                        scope: binding.clone(),
                    };
                    let cursor_for_event = next.clone();
                    let selected = selected.clone();
                    let reset = cursor.is_some();
                    let event = tokio::task::spawn_blocking(move || {
                        batch.encode(&selected, cursor_for_event, reset)
                    })
                    .await
                    .map_err(|_| Status::internal("worker summary projection stopped"))?;
                    if (event.snapshot || !event.rows.is_empty())
                        && tx.send(Ok(event)).await.is_err()
                    {
                        return Ok(());
                    }
                    cursor = Some(next);
                    continue;
                }
                let next = signals
                    .iter_mut()
                    .map(|signal| Box::pin(watch::Receiver::changed(signal)));
                let _ = futures_util::future::select_all(next).await;
            }
        };
        let result = tokio::select! {
            biased;
            _ = tx.closed() => return,
            _ = ended => Err(Status::unauthenticated("desktop authorization changed")),
            _ = stopped.cancelled() => Err(Status::unavailable("Agent task store stopped")),
            _ = revoked_scope => Err(Status::permission_denied("worker workspace grant changed")),
            result = send => result,
        };
        if let Err(status) = result {
            let _ = tx.send(Err(status)).await;
        }
    });
    Ok(Stream::new(tokio_stream::wrappers::ReceiverStream::new(rx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_worker_index_only_wakes_changed_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tasks.json");
        let mut document = super::super::tests::document();
        let consult = document.delegations.pop().unwrap();
        for slot in 0..2_800 {
            let mut row = consult.clone();
            row.delegation_id = format!("consult-{slot}");
            row.brief = "fixture ".repeat(1_200);
            document.delegations.push(row);
        }
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let mut store = TaskStore::load(&path).unwrap();
        let workers = WorkerIndex::new(&store);
        let (orchard, other) = {
            let index = workers.index.lock().unwrap();
            assert_eq!(index.partitions["Orchard"].rows.len(), 2_802);
            (
                index.partitions["Orchard"].changed.subscribe(),
                index.partitions["Other"].changed.subscribe(),
            )
        };
        let index = workers.clone();
        store.add_commit_observer(move |store, tasks, delegations| {
            index.update(
                store,
                tasks.iter().copied(),
                delegations.iter().copied(),
                false,
            );
        });
        let mut task = store.tasks()[1].clone();
        task.title = "Changed Other worker".into();
        store.replace(task).unwrap();
        assert!(!orchard.has_changed().unwrap());
        assert!(other.has_changed().unwrap());
        let index = workers.index.lock().unwrap();
        assert_eq!(index.partitions["Other"].history.back().unwrap().1.len(), 1);
        assert!(index.partitions["Orchard"].history.is_empty());
    }
}
