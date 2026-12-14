//! Human task-panel effects, admitted by the local agent and its task store.
use super::{
    protocol::v6::{publish_task_action::Kind, CleanupTaskWorktreeAction, PublishTaskAction},
    task_executor::ActionReply,
    task_host::AgentExecutor,
};
use gitterm_core::{
    task_commands::{TaskMutation, TaskMutationAction, TaskMutationFacts, TaskPublish},
    task_worktree::{self, CleanupContext, DeliveryDiscovery},
    tasks::{state::TaskAuthority, TaskLifecycle, TaskStore},
};
use serde_json::{json, Value};
use std::{collections::HashMap, path::Path};
use tokio::task::{Id, JoinSet};

pub(super) fn plan(
    exec: &AgentExecutor,
    mutation: TaskMutation,
    facts: &TaskMutationFacts,
) -> Result<TaskMutationAction, String> {
    TaskAuthority::plan_panel_mutation(exec.host.store().as_ref(), mutation, facts)
}

fn authorize(
    exec: &AgentExecutor,
    action: &TaskMutationAction,
    path: Option<&Path>,
) -> Result<(), String> {
    exec.host
        .services()
        .task_action(action, path)
        .map_err(|error| error.notice().to_owned())
}

fn store_mut(exec: &mut AgentExecutor) -> Result<&mut TaskStore, String> {
    exec.host
        .store_mut()
        .as_mut()
        .ok_or_else(|| "GitTerm's task store is unavailable".into())
}

pub(super) fn archive(exec: &mut AgentExecutor, task_id: String) -> Result<(), String> {
    let action = plan(
        exec,
        TaskMutation::Close {
            task_id: task_id.clone(),
        },
        &Default::default(),
    )?;
    authorize(exec, &action, None)?;
    store_mut(exec)?
        .archive(&task_id, &chrono::Utc::now().to_rfc3339())
        .map_err(|error| error.to_string())
}

pub(super) fn cancel_queue(exec: &mut AgentExecutor, task_id: String) -> Result<(), String> {
    let action = plan(
        exec,
        TaskMutation::CancelQueue {
            task_id: task_id.clone(),
        },
        &Default::default(),
    )?;
    authorize(exec, &action, None)?;
    let store = store_mut(exec)?;
    if !store
        .get(&task_id)
        .is_some_and(|task| task.lifecycle == TaskLifecycle::Queued)
    {
        return Err("The task is no longer queued".into());
    }
    store
        .record_lifecycle_signal(
            &task_id,
            TaskLifecycle::Ready,
            None,
            &chrono::Utc::now().to_rfc3339(),
        )
        .map_err(|error| error.to_string())?;
    exec.host
        .launch_queue_mut()
        .retain(|entry| entry.task_id != task_id);
    Ok(())
}

pub(super) async fn cleanup(
    exec: &mut AgentExecutor,
    request: CleanupTaskWorktreeAction,
) -> Result<(), String> {
    let task_id = request.task_id;
    let store = exec
        .host
        .store()
        .as_ref()
        .ok_or("GitTerm's task store is unavailable")?;
    if store.worker_requiring_recovery(&task_id).is_some() {
        return Err("Worker recovery is required before deleting this worktree".into());
    }
    let mut facts = TaskMutationFacts {
        sessions: exec
            .callers
            .chat_sessions()
            .into_iter()
            .chain(exec.workers.session_states())
            .collect(),
        ..Default::default()
    };
    facts
        .sessions
        .retain(|session| session.target.task_id.as_deref() == Some(&task_id));
    let action = plan(
        exec,
        TaskMutation::InspectDelete {
            task_id: task_id.clone(),
        },
        &facts,
    )?;
    authorize(exec, &action, None)?;
    let TaskMutationAction::InspectCleanup {
        repository,
        path,
        branch,
        base_commit,
        process_running,
        pull_request_url,
        ..
    } = action
    else {
        return Err("Cleanup did not resolve a task worktree".into());
    };
    if path != Path::new(&request.expected_worktree) {
        return Err("The task worktree changed; inspect it again".into());
    }
    let inspection = task_worktree::inspect_task_cleanup(
        repository,
        path.clone(),
        branch,
        base_commit,
        CleanupContext {
            process_running,
            pull_request_url,
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    let action = plan(
        exec,
        TaskMutation::DeleteWorktree {
            task_id: task_id.clone(),
            path,
            inspection,
        },
        &facts,
    )?;
    let removed = match &action {
        TaskMutationAction::ClearWorktree { .. } => {
            authorize(exec, &action, None)?;
            false
        }
        TaskMutationAction::RemoveWorktree {
            repository, path, ..
        } => {
            if !request.remove_checkout {
                return Err(
                    "The worktree is now registered; inspect it again before deleting it".into(),
                );
            }
            authorize(exec, &action, Some(path))?;
            let (repository, path) = (repository.clone(), path.clone());
            tokio::task::spawn_blocking(move || {
                task_worktree::remove_task_worktree_blocking(&repository, &path, false)
            })
            .await
            .map_err(|error| format!("Join task worktree cleanup: {error}"))?
            .map_err(|error| error.to_string())?;
            true
        }
        _ => {
            return Err(
                "The task worktree now has active work, local changes, or unpushed commits".into(),
            )
        }
    };
    store_mut(exec)?
        .clear_worktree(&task_id, &chrono::Utc::now().to_rfc3339())
        .map_err(|error| {
            if removed {
                format!("Worktree deleted, but the task record could not be updated: {error}")
            } else {
                error.to_string()
            }
        })
}

type PublishResult = Result<DeliveryDiscovery, String>;
type PublishEvent = Result<(Id, PublishResult), tokio::task::JoinError>;

/// Keep slow network work outside the serialized executor. Drain accepted
/// publishes before releasing the lease, even if the requesting app exits.
#[derive(Default)]
pub(super) struct Publishes {
    jobs: JoinSet<PublishResult>,
    pending: HashMap<Id, (String, ActionReply)>,
}

impl Publishes {
    pub(super) fn busy(&self, task_id: &str) -> bool {
        self.pending.values().any(|(id, _)| id == task_id)
    }

    pub(super) fn start(
        &mut self,
        exec: &AgentExecutor,
        request: PublishTaskAction,
        reply: ActionReply,
    ) {
        if self.busy(&request.task_id) {
            let _ = reply.send(Ok(json!({"ok": true})));
            return;
        }
        match self.spawn(exec, request) {
            Ok((id, task_id)) => {
                self.pending.insert(id, (task_id, reply));
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn spawn(
        &mut self,
        exec: &AgentExecutor,
        request: PublishTaskAction,
    ) -> Result<(Id, String), String> {
        let task_id = request.task_id;
        let publish = match Kind::try_from(request.kind) {
            Ok(Kind::PushBranch) => TaskPublish::PushBranch,
            Ok(Kind::OpenDraftPr) => TaskPublish::OpenDraftPr,
            _ => return Err("Unknown task publish action".into()),
        };
        let action = plan(
            exec,
            TaskMutation::Publish {
                task_id: task_id.clone(),
                action: publish,
                confirmed: true,
            },
            &Default::default(),
        )?;
        let TaskMutationAction::Publish {
            path,
            branch,
            base,
            title,
            body,
            ..
        } = &action
        else {
            return Err("The task has no publishable worktree".into());
        };
        if path != Path::new(&request.expected_worktree) || branch != &request.expected_branch {
            return Err("The task worktree or branch changed; try publishing again".into());
        }
        authorize(exec, &action, Some(path))?;
        let store = exec
            .host
            .store()
            .as_ref()
            .ok_or("GitTerm's task store is unavailable")?;
        let account = gitterm_core::task_host::task_workspace_gh_account(
            exec.host.services().state_root(),
            store,
            &task_id,
        )?;
        let (path, branch, base, title, body) = (
            path.clone(),
            branch.clone(),
            base.clone(),
            title.clone(),
            body.clone(),
        );
        let job = self.jobs.spawn(async move {
            match publish {
                TaskPublish::PushBranch => {
                    task_worktree::push_task_branch(path, branch, account).await
                }
                TaskPublish::OpenDraftPr => {
                    task_worktree::open_task_draft_pr(path, branch, base, title, body, account)
                        .await
                }
            }
            .map_err(|error| error.to_string())
        });
        Ok((job.id(), task_id))
    }

    pub(super) async fn next(&mut self) -> Option<PublishEvent> {
        self.jobs.join_next_with_id().await
    }

    pub(super) fn finish(&mut self, exec: &mut AgentExecutor, event: PublishEvent) {
        let (id, result) = match event {
            Ok((id, result)) => (id, result),
            Err(error) => (error.id(), Err(format!("Join task publish: {error}"))),
        };
        if let Some((task_id, reply)) = self.pending.remove(&id) {
            let result = result.and_then(|found| persist_delivery(exec, &task_id, found));
            if let Err(Err(error)) = reply.send(result) {
                eprintln!("[agent] task publish {task_id}: {error}");
            }
        }
    }
}

fn persist_delivery(
    exec: &mut AgentExecutor,
    task_id: &str,
    found: DeliveryDiscovery,
) -> Result<Value, String> {
    if let TaskMutationAction::PersistDelivery { delivery, .. } = exec
        .host
        .reduce_mutation(
            gitterm_core::task_commands::TaskMutationCommand {
                reply: None,
                mutation: TaskMutation::RecordDelivery {
                    task_id: task_id.into(),
                    commit_sha: found.local_head,
                    pr_url: found.pull_request.as_ref().map(|pr| pr.url.clone()),
                    pr_number: found.pull_request.map(|pr| pr.number),
                },
            },
            &Default::default(),
        )
        .action?
    {
        store_mut(exec)?
            .record_delivery(task_id, delivery, &chrono::Utc::now().to_rfc3339())
            .map_err(|error| error.to_string())?;
    }
    Ok(json!({"ok": true}))
}
