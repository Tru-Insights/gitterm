use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use gitterm_core::{
    task_worktree::{self, AdoptWorktreeRequest},
    tasks::{
        ObjectiveDeliveryState, TaskLifecycle, TaskRecord, TaskSessionRecord, TaskStore,
        TaskWorktree, TaskWorktreeState,
    },
    workspace_config::RepoKey,
};
use tokio::{
    sync::oneshot,
    task::{Id, JoinSet},
};
use tonic::Status;

use crate::agentd::task_host::{AgentExecutor, AgentTaskHost};

use super::{admit, checkout::Feeds, pb, wire, Scope};
use pb::{repo_worktree_action_request::Action, RepoWorktreeReceipt};

pub(in crate::agentd) struct WorktreeJob {
    feeds: Arc<Feeds>,
    device: String,
    scope: Scope,
    request_id: String,
    worktree: PathBuf,
    action: Action,
    reply: Reply,
}

impl WorktreeJob {
    pub(in crate::agentd) fn refuse_for_update(self) {
        let _ = self.reply.send(Err(Status::unavailable("Agent updating")));
    }
}

type Reply = oneshot::Sender<Result<RepoWorktreeReceipt, Status>>;
type WorktreeResult = Result<Option<Adoption>, Status>;
pub(in crate::agentd) struct Adoption {
    task: TaskRecord,
    tabs: Vec<pb::RepoAdoptedTab>,
}
pub(in crate::agentd) type WorktreeEvent = Result<(Id, WorktreeResult), tokio::task::JoinError>;

struct PendingWorktree {
    request_key: (String, String),
    retry_key: (String, PathBuf, PathBuf),
    target: PathBuf,
    feeds: Arc<Feeds>,
    scope: Scope,
    force: bool,
    reply: Reply,
    _work: crate::agentd::lifecycle::TaskWork,
}

#[derive(Default)]
pub(in crate::agentd) struct WorktreeActions {
    receipts: HashMap<(String, String), RepoWorktreeReceipt>,
    failed_removals: HashMap<(String, PathBuf, PathBuf), String>,
    jobs: JoinSet<WorktreeResult>,
    pending: HashMap<Id, PendingWorktree>,
}

pub(super) async fn submit(
    host: Arc<AgentTaskHost>,
    feeds: Arc<Feeds>,
    device: String,
    scope: Scope,
    request_id: String,
    worktree: String,
    action: Option<Action>,
) -> Result<RepoWorktreeReceipt, Status> {
    if request_id.trim().is_empty() || request_id.len() > 128 {
        return Err(Status::invalid_argument(
            "worktree request_id must contain 1–128 bytes",
        ));
    }
    let worktree = PathBuf::from(worktree);
    if !worktree.is_absolute()
        || worktree
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(Status::invalid_argument(
            "worktree path must be absolute without parent components",
        ));
    }
    let action = action.ok_or_else(|| Status::invalid_argument("a worktree action is required"))?;
    let (reply, receipt) = oneshot::channel();
    host.submit_repo_worktree(WorktreeJob {
        feeds,
        device,
        scope,
        request_id,
        worktree,
        action,
        reply,
    })?;
    receipt.await.map_err(|_| {
        Status::unavailable("Agent task store stopped before finishing the worktree action")
    })?
}

impl WorktreeActions {
    pub(in crate::agentd) fn start(
        &mut self,
        exec: &AgentExecutor,
        request: WorktreeJob,
        work: crate::agentd::lifecycle::TaskWork,
    ) {
        let key = (request.device.clone(), request.request_id.clone());
        if let Some(receipt) = self.receipts.get(&key) {
            let _ = request.reply.send(Ok(receipt.clone()));
            return;
        }
        let (target, force) = match self.check(exec, &request, &key) {
            Ok(checked) => checked,
            Err(error) => {
                let _ = request.reply.send(Err(error));
                return;
            }
        };
        let WorktreeJob {
            feeds,
            device,
            scope,
            worktree,
            action,
            reply,
            ..
        } = request;
        let root = scope.checkout.clone();
        let retry_key = (device, root.clone(), worktree.clone());
        let writer = scope.writer.clone();
        let uid = scope.uid.clone();
        let catalog_id = scope.catalog_id.clone();
        let allow_linked = scope.allow_linked;
        #[cfg(test)]
        let before_git = feeds.before_worktree_git.lock().unwrap().take();
        let job = self.jobs.spawn_blocking(move || {
            let fresh = admit(writer, uid, &root.to_string_lossy(), allow_linked, false)?;
            if fresh.catalog_id != catalog_id || fresh.repo()? != root {
                return Err(Status::permission_denied(
                    "worktree action checkout grant changed",
                ));
            }
            #[cfg(test)]
            if let Some(before_git) = before_git {
                before_git();
            }
            match action {
                Action::Adopt(adopt) => adopted_task(
                    &root,
                    &fresh.name,
                    &worktree,
                    &fresh.writer,
                    &adopt.mounted_parked_tab_ids,
                )
                .map(Some),
                Action::Remove(_) => {
                    task_worktree::remove_unmanaged_worktree_blocking(&root, &worktree, force)
                        .map(|()| None)
                        .map_err(Status::failed_precondition)
                }
            }
        });
        self.pending.insert(
            job.id(),
            PendingWorktree {
                request_key: key,
                retry_key,
                target,
                feeds,
                scope,
                force,
                reply,
                _work: work,
            },
        );
    }

    fn check(
        &self,
        exec: &AgentExecutor,
        request: &WorktreeJob,
        key: &(String, String),
    ) -> Result<(PathBuf, bool), Status> {
        let root = request.scope.repo()?;
        let path = &request.worktree;
        let target = resolve_existing_prefix(path);
        if self.pending.values().any(|entry| {
            &entry.request_key == key
                || target.starts_with(&entry.target)
                || entry.target.starts_with(&target)
                || root.starts_with(&entry.target)
                || entry.scope.checkout.starts_with(&target)
        }) {
            return Err(Status::failed_precondition(
                "A worktree action is already pending on this path",
            ));
        }
        let store = exec
            .host
            .store()
            .as_ref()
            .ok_or_else(task_store_unavailable)?;
        let owner = owning_task(
            path,
            store
                .tasks()
                .iter()
                .filter_map(|task| Some((task.worktree.path.as_deref()?, task.title.as_str()))),
        );
        let force = match &request.action {
            Action::Adopt(_) => {
                if owner.is_some() {
                    return Err(Status::failed_precondition(
                        "Worktree already belongs to a task",
                    ));
                }
                false
            }
            Action::Remove(remove) => {
                check_removal(root, path, owner)?;
                let current = request.feeds.current_revision(root);
                if current == 0 || current != remove.revision {
                    return Err(wire::stale(current));
                }
                let retry = (request.device.clone(), root.to_path_buf(), path.clone());
                task_worktree::removal_force(
                    remove.force,
                    self.failed_removals.get(&retry).map(String::as_str),
                )
                .map_err(Status::failed_precondition)?
            }
        };
        Ok((target, force))
    }

    pub(in crate::agentd) fn blocks_creation(&self, path: &Path) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let path = resolve_existing_prefix(path);
        self.pending
            .values()
            .any(|entry| path.starts_with(&entry.target))
    }

    pub(in crate::agentd) async fn next(&mut self) -> Option<WorktreeEvent> {
        self.jobs.join_next_with_id().await
    }

    pub(in crate::agentd) fn finish(&mut self, exec: &mut AgentExecutor, event: WorktreeEvent) {
        let (id, result) = match event {
            Ok((id, result)) => (id, result),
            Err(error) => (
                error.id(),
                Err(Status::internal(format!("Repo worktree worker: {error}"))),
            ),
        };
        let pending = self
            .pending
            .remove(&id)
            .expect("pending Repo worktree action");
        let result = match result {
            Ok(Some(Adoption { task, tabs })) => {
                let task_id = task.task_id.clone();
                if pending.scope.is_current() {
                    exec.host
                        .store_mut()
                        .as_mut()
                        .ok_or_else(task_store_unavailable)
                        .and_then(|store| insert_task(store, task))
                        .map(|()| (Some(task_id), tabs))
                } else {
                    Err(Status::permission_denied(
                        "worktree action checkout grant changed",
                    ))
                }
            }
            Ok(None) => {
                self.failed_removals.remove(&pending.retry_key);
                pending.feeds.refresh_worktrees(&pending.scope.checkout);
                Ok((None, Vec::new()))
            }
            Err(error) => {
                if !pending.force && task_worktree::offer_force(error.message()) {
                    self.failed_removals
                        .insert(pending.retry_key, error.message().to_owned());
                }
                Err(error)
            }
        };
        let result = result.map(|(task_id, adopted_tabs)| {
            let receipt = RepoWorktreeReceipt {
                request_id: pending.request_key.1.clone(),
                task_id,
                adopted_tabs,
            };
            self.receipts.insert(pending.request_key, receipt.clone());
            receipt
        });
        let _ = pending.reply.send(result);
    }
}

// Keep the same reservation key while the worker is deleting the target.
fn resolve_existing_prefix(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|ancestor| {
            let prefix = ancestor.canonicalize().ok()?;
            Some(prefix.join(path.strip_prefix(ancestor).ok()?))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

fn task_store_unavailable() -> Status {
    Status::unavailable("Agent task store is unavailable; reconnect before changing a worktree")
}

fn owning_task<'a>(
    worktree: &Path,
    mut owned: impl Iterator<Item = (&'a Path, &'a str)>,
) -> Option<&'a str> {
    let target = RepoKey::local(worktree);
    owned
        .find(|(path, _)| RepoKey::local(path) == target)
        .map(|(_, title)| title)
}

fn check_removal(root: &Path, worktree: &Path, owner: Option<&str>) -> Result<(), Status> {
    task_worktree::check_unmanaged_removal(Some(root), worktree, owner)
        .map_err(Status::failed_precondition)
}

fn adopted_task(
    root: &Path,
    workspace: &str,
    worktree: &Path,
    writer: &super::CatalogWriter,
    mounted_parked_tab_ids: &[String],
) -> Result<Adoption, Status> {
    let resolution = task_worktree::resolve_worktree_adoption_blocking(&AdoptWorktreeRequest {
        repository_path: root.into(),
        worktree_path: worktree.into(),
    })
    .map_err(|error| Status::failed_precondition(error.to_string()))?;
    let worktree = worktree.canonicalize().map_err(|error| {
        Status::failed_precondition(format!("resolve adopted worktree: {error}"))
    })?;
    let task_id = format!("task-{}", &TaskRecord::fresh_id()[..8]);
    let timestamp = chrono::Utc::now().to_rfc3339();
    let mut task = task_worktree::adopted_task_record(
        &resolution,
        workspace.into(),
        &worktree,
        task_id,
        &timestamp,
    );
    // An already registered checkout can enter Ready in one store transaction.
    task.lifecycle = TaskLifecycle::Ready;
    task.worktree = TaskWorktree {
        state: TaskWorktreeState::Ready,
        path: Some(worktree.clone()),
    };
    let snapshot = writer
        .snapshot()
        .map_err(super::workspace_catalog::rpc::status)?;
    let mounted_parked: std::collections::HashSet<_> =
        mounted_parked_tab_ids.iter().map(String::as_str).collect();
    let mut tabs = Vec::new();
    for workspace in snapshot.document["workspaces"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if !workspace["remote_session"].is_null()
            || !workspace["location"].is_null() && workspace["location"]["kind"] != "local"
        {
            continue;
        }
        let Some(workspace_uid) = workspace["workspace_uid"].as_str() else {
            continue;
        };
        let open = workspace["active"].as_bool().unwrap_or(true);
        if !open && mounted_parked.is_empty() {
            continue;
        }
        for tab in workspace["tabs"].as_array().into_iter().flatten() {
            let Some(catalog_tab_id) = tab[gitterm_core::remote::catalog::CATALOG_TAB_ID].as_str()
            else {
                continue;
            };
            if !open && !mounted_parked.contains(catalog_tab_id) {
                continue;
            }
            if !tab["task_id"].is_null()
                || ![&tab["dir"], &tab["repo_dir"]].into_iter().any(|dir| {
                    dir.as_str().is_some_and(|dir| {
                        resolve_existing_prefix(Path::new(dir)).starts_with(&worktree)
                    })
                })
            {
                continue;
            }
            let task_session_id = TaskRecord::fresh_id();
            let session_uid = tab["session_uid"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(TaskRecord::fresh_id);
            let label = if tab["tab_kind"] == "agent" {
                "Agent"
            } else {
                "Terminal"
            };
            task.sessions.push(TaskSessionRecord {
                task_session_id: task_session_id.clone(),
                label: label.into(),
                harness: None,
                conversation: None,
                objective_delivery: ObjectiveDeliveryState::NotDelivered,
                worker: None,
                extra: Default::default(),
                launch_identity: None,
                created_at: timestamp.clone(),
                updated_at: timestamp.clone(),
            });
            tabs.push(pb::RepoAdoptedTab {
                workspace_uid: workspace_uid.into(),
                catalog_tab_id: catalog_tab_id.into(),
                session_uid,
                task_session_id,
            });
        }
    }
    Ok(Adoption { task, tabs })
}

fn insert_task(store: &mut TaskStore, task: TaskRecord) -> Result<(), Status> {
    store
        .insert(task)
        .map_err(|error| Status::failed_precondition(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_action_keeps_task_protection() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("worktree");
        std::fs::create_dir(&path).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let task = owning_task(&alias, std::iter::once((path.as_path(), "existing task"))).unwrap();
        let refusal = check_removal(temp.path(), &alias, Some(task)).unwrap_err();
        assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
        assert!(refusal
            .message()
            .contains("belongs to task \"existing task\""));
    }
}
