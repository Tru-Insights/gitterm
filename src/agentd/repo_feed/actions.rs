use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use gitterm_core::{
    task_worktree::{self, AdoptWorktreeRequest},
    tasks::{TaskLifecycle, TaskRecord, TaskStore, TaskWorktree, TaskWorktreeState},
    workspace_config::RepoKey,
};
use tokio::sync::{oneshot, Mutex};
use tonic::Status;

use crate::agentd::task_host::{AgentExecutor, AgentTaskHost};

use super::{admit, checkout::Feeds, job, pb, wire, Scope};
use pb::{repo_worktree_action_request::Action, RepoWorktreeReceipt};

pub(in crate::agentd) struct WorktreeJob {
    feeds: Arc<Feeds>,
    device: String,
    scope: Scope,
    request_id: String,
    worktree: PathBuf,
    action: Action,
    reply: oneshot::Sender<Result<RepoWorktreeReceipt, Status>>,
}

#[derive(Default)]
pub(in crate::agentd) struct WorktreeActions {
    receipts: HashMap<(String, String), RepoWorktreeReceipt>,
    failed_removals: HashMap<(String, PathBuf, PathBuf), String>,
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
    pub(in crate::agentd) async fn run(
        &mut self,
        executor: &Arc<Mutex<AgentExecutor>>,
        request: WorktreeJob,
    ) {
        let WorktreeJob {
            feeds,
            device,
            scope,
            request_id,
            worktree,
            action,
            reply,
        } = request;
        let key = (device.clone(), request_id.clone());
        let result = if let Some(receipt) = self.receipts.get(&key) {
            Ok(receipt.clone())
        } else {
            self.act(executor, &feeds, device, scope, worktree, action)
                .await
                .map(|task_id| {
                    let receipt = RepoWorktreeReceipt {
                        request_id,
                        task_id,
                    };
                    self.receipts.insert(key, receipt.clone());
                    receipt
                })
        };
        let _ = reply.send(result);
    }

    async fn act(
        &mut self,
        executor: &Arc<Mutex<AgentExecutor>>,
        feeds: &Feeds,
        device: String,
        scope: Scope,
        worktree: PathBuf,
        action: Action,
    ) -> Result<Option<String>, Status> {
        let scope = job(move || {
            let fresh = admit(
                scope.writer.clone(),
                scope.uid.clone(),
                &scope.checkout.to_string_lossy(),
                scope.allow_linked,
            )?;
            if fresh.catalog_id != scope.catalog_id || fresh.checkout != scope.checkout {
                return Err(Status::permission_denied(
                    "worktree action checkout grant changed",
                ));
            }
            Ok(fresh)
        })
        .await?;
        let root = scope.repo()?.to_path_buf();
        let owned = {
            let exec = executor.lock().await;
            let store = exec
                .host
                .store()
                .as_ref()
                .ok_or_else(task_store_unavailable)?;
            store
                .tasks()
                .iter()
                .filter_map(|task| {
                    task.worktree
                        .path
                        .as_ref()
                        .map(|path| (path.clone(), task.title.clone()))
                })
                .collect::<Vec<_>>()
        };
        let owner = job({
            let worktree = worktree.clone();
            move || Ok(owning_task(&worktree, &owned))
        })
        .await?;

        match action {
            Action::Adopt(_) => {
                if owner.is_some() {
                    return Err(Status::failed_precondition(
                        "Worktree already belongs to a task",
                    ));
                }
                let root = root.clone();
                let task = job(move || adopted_task(&root, &scope.name, &worktree)).await?;
                let task_id = task.task_id.clone();
                let executor = executor.clone();
                job(move || {
                    let mut exec = executor.blocking_lock();
                    let store = exec
                        .host
                        .store_mut()
                        .as_mut()
                        .ok_or_else(task_store_unavailable)?;
                    insert_task(store, task)
                })
                .await?;
                Ok(Some(task_id))
            }
            Action::Remove(remove) => {
                check_removal(&root, &worktree, owner.as_deref())?;
                let current = feeds.current_revision(&root);
                if current == 0 || current != remove.revision {
                    return Err(wire::stale(current));
                }
                let retry = (device, root.clone(), worktree.clone());
                let force = task_worktree::removal_force(
                    remove.force,
                    self.failed_removals.get(&retry).map(String::as_str),
                )
                .map_err(Status::failed_precondition)?;
                let result = job({
                    let worktree = worktree.clone();
                    let root = root.clone();
                    move || {
                        task_worktree::remove_unmanaged_worktree_blocking(&root, &worktree, force)
                            .map_err(Status::failed_precondition)
                    }
                })
                .await;
                match result {
                    Ok(()) => {
                        self.failed_removals.remove(&retry);
                        feeds.refresh_worktrees(&root);
                        Ok(None)
                    }
                    Err(error) => {
                        if !force && task_worktree::offer_force(error.message()) {
                            self.failed_removals
                                .insert(retry, error.message().to_owned());
                        }
                        Err(error)
                    }
                }
            }
        }
    }
}

fn task_store_unavailable() -> Status {
    Status::unavailable("Agent task store is unavailable; reconnect before changing a worktree")
}

fn owning_task(worktree: &Path, owned: &[(PathBuf, String)]) -> Option<String> {
    let target = RepoKey::local(worktree);
    owned
        .iter()
        .find(|(path, _)| RepoKey::local(path) == target)
        .map(|(_, title)| title.clone())
}

fn check_removal(root: &Path, worktree: &Path, owner: Option<&str>) -> Result<(), Status> {
    task_worktree::check_unmanaged_removal(Some(root), worktree, owner)
        .map_err(Status::failed_precondition)
}

fn adopted_task(root: &Path, workspace: &str, worktree: &Path) -> Result<TaskRecord, Status> {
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
        path: Some(worktree),
    };
    Ok(task)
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
        let task = owning_task(&alias, &[(path, "existing task".into())]).unwrap();
        let refusal = check_removal(temp.path(), &alias, Some(&task)).unwrap_err();
        assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
        assert!(refusal
            .message()
            .contains("belongs to task \"existing task\""));
    }
}
