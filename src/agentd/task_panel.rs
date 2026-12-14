//! Human task-panel effects, admitted by the local agent and its task store.
use super::{
    protocol::v6::{
        publish_task_action::Kind, CleanupTaskWorktreeAction, PublishTaskAction,
        ReleaseWorkerFolderAction,
    },
    task_executor::ActionReply,
    task_host::AgentExecutor,
};
use gitterm_core::{
    task_commands::{TaskMutation, TaskMutationAction, TaskMutationFacts, TaskPublish},
    task_worktree::{self, CleanupContext, CleanupInspection, DeliveryDiscovery},
    tasks::{state::TaskAuthority, TaskLifecycle, TaskStore},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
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

fn inspect_cleanup(exec: &AgentExecutor, task_id: &str) -> Result<TaskMutationAction, String> {
    let store = exec
        .host
        .store()
        .as_ref()
        .ok_or("GitTerm's task store is unavailable")?;
    if store.worker_requiring_recovery(task_id).is_some()
        || store.get(task_id).is_some_and(|task| {
            !task.worker_recovery_fences.is_empty()
                || task.sessions.iter().any(|session| {
                    session
                        .worker
                        .as_ref()
                        .is_some_and(|worker| worker.guarded && worker.exit.is_none())
                })
        })
    {
        return Err("Worker recovery is required before deleting this worktree".into());
    }
    let facts = TaskMutationFacts {
        sessions: exec
            .callers
            .chat_sessions()
            .into_iter()
            .chain(exec.workers.session_states())
            .filter(|session| session.target.task_id.as_deref() == Some(task_id))
            .collect(),
        ..Default::default()
    };
    let action = plan(
        exec,
        TaskMutation::InspectDelete {
            task_id: task_id.into(),
        },
        &facts,
    )?;
    authorize(exec, &action, None)?;
    if matches!(
        action,
        TaskMutationAction::InspectCleanup {
            process_running: true,
            ..
        }
    ) {
        return Err("The task still has active work".into());
    }
    Ok(action)
}

pub(super) enum CleanupStep {
    Inspected(CleanupInspection),
    Removed,
}

type CleanupResult = Result<CleanupStep, String>;
pub(super) type CleanupEvent = Result<(Id, CleanupResult), tokio::task::JoinError>;

struct PendingCleanup {
    request: CleanupTaskWorktreeAction,
    path: PathBuf,
    reply: ActionReply,
}

#[derive(Default)]
pub(super) struct Cleanups {
    jobs: JoinSet<CleanupResult>,
    pending: HashMap<Id, PendingCleanup>,
}

impl Cleanups {
    pub(super) fn start(
        &mut self,
        exec: &mut AgentExecutor,
        request: CleanupTaskWorktreeAction,
        reply: ActionReply,
    ) {
        let result = self.inspect(exec, &request);
        match result {
            Ok((id, path)) => {
                exec.effects
                    .worktree_cleanups
                    .insert(request.task_id.clone());
                self.pending.insert(
                    id,
                    PendingCleanup {
                        request,
                        path,
                        reply,
                    },
                );
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn inspect(
        &mut self,
        exec: &AgentExecutor,
        request: &CleanupTaskWorktreeAction,
    ) -> Result<(Id, PathBuf), String> {
        exec.check_worktree_cleanup(&request.task_id)?;
        let TaskMutationAction::InspectCleanup {
            repository,
            path,
            branch,
            base_commit,
            process_running,
            pull_request_url,
            ..
        } = inspect_cleanup(exec, &request.task_id)?
        else {
            return Err("Cleanup did not resolve a task worktree".into());
        };
        if path != Path::new(&request.expected_worktree) {
            return Err("The task worktree changed; inspect it again".into());
        }
        let checkout = path.clone();
        let job = self.jobs.spawn(async move {
            task_worktree::inspect_task_cleanup(
                repository,
                checkout,
                branch,
                base_commit,
                CleanupContext {
                    process_running,
                    pull_request_url,
                },
            )
            .await
            .map(CleanupStep::Inspected)
            .map_err(|error| error.to_string())
        });
        Ok((job.id(), path))
    }

    pub(super) async fn next(&mut self) -> Option<CleanupEvent> {
        self.jobs.join_next_with_id().await
    }

    pub(super) fn finish(&mut self, exec: &mut AgentExecutor, event: CleanupEvent, stopping: bool) {
        let (id, result) = match event {
            Ok((id, result)) => (id, result),
            Err(error) => (
                error.id(),
                Err(format!("Join task worktree cleanup: {error}")),
            ),
        };
        let Some(pending) = self.pending.remove(&id) else {
            return;
        };
        let task_id = &pending.request.task_id;
        let result = match result {
            Ok(CleanupStep::Inspected(_)) if stopping => {
                Err("Agent stopped before worktree cleanup".into())
            }
            Ok(CleanupStep::Inspected(inspection)) => {
                match self.commit_inspection(exec, &pending, inspection) {
                    Ok(Some(id)) => {
                        self.pending.insert(id, pending);
                        return;
                    }
                    Ok(None) => clear_worktree(exec, task_id, false),
                    Err(error) => Err(error),
                }
            }
            Ok(CleanupStep::Removed) => clear_worktree(exec, task_id, true),
            Err(error) => Err(error),
        };
        exec.effects.worktree_cleanups.remove(task_id);
        if let Err(Err(error)) = pending.reply.send(result.map(|()| json!({"ok": true}))) {
            eprintln!("[agent] task cleanup {task_id}: {error}");
        }
    }

    fn commit_inspection(
        &mut self,
        exec: &AgentExecutor,
        pending: &PendingCleanup,
        inspection: CleanupInspection,
    ) -> Result<Option<Id>, String> {
        let request = &pending.request;
        inspect_cleanup(exec, &request.task_id)?;
        let action = plan(
            exec,
            TaskMutation::DeleteWorktree {
                task_id: request.task_id.clone(),
                path: pending.path.clone(),
                inspection,
            },
            &Default::default(),
        )?;
        match &action {
            TaskMutationAction::ClearWorktree { .. } => {
                authorize(exec, &action, None)?;
                Ok(None)
            }
            TaskMutationAction::RemoveWorktree {
                repository, path, ..
            } => {
                if !request.remove_checkout {
                    return Err(
                        "The worktree is now registered; inspect it again before deleting it"
                            .into(),
                    );
                }
                authorize(exec, &action, Some(path))?;
                let (repository, path) = (repository.clone(), path.clone());
                let job = self.jobs.spawn(async move {
                    task_worktree::remove_task_worktree(repository, path, false)
                        .await
                        .map(|()| CleanupStep::Removed)
                        .map_err(|error| error.to_string())
                });
                Ok(Some(job.id()))
            }
            _ => Err(
                "The task worktree now has active work, local changes, or unpushed commits".into(),
            ),
        }
    }
}

fn clear_worktree(exec: &mut AgentExecutor, task_id: &str, removed: bool) -> Result<(), String> {
    store_mut(exec)?
        .clear_worktree(task_id, &chrono::Utc::now().to_rfc3339())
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
        exec.check_worktree_cleanup(&task_id)?;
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
        // Tokio waits for spawn_blocking work when the agent runtime exits.
        // The publish thread holds only git inputs and cannot persist task data.
        let (send, result) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("task-publish".into())
            .spawn(move || {
                let published = match publish {
                    TaskPublish::PushBranch => {
                        task_worktree::push_task_branch_blocking(&path, &branch, account.as_deref())
                    }
                    TaskPublish::OpenDraftPr => task_worktree::open_task_draft_pr_blocking(
                        &path,
                        &branch,
                        &base,
                        &title,
                        &body,
                        account.as_deref(),
                    ),
                }
                .map_err(|error| error.to_string());
                let _ = send.send(published);
            })
            .map_err(|error| format!("Start task publish: {error}"))?;
        let job = self.jobs.spawn(async move {
            result
                .await
                .map_err(|_| "Task publish worker stopped".to_string())?
        });
        Ok((job.id(), task_id))
    }

    pub(super) fn stop_waiting(&mut self) {
        self.jobs.abort_all();
        for (task_id, reply) in self.pending.drain().map(|(_, pending)| pending) {
            let error = format!("Agent stopped waiting for task {task_id} to publish; check its remote branch before retrying");
            eprintln!("[agent] {error}");
            let _ = reply.send(Err(error));
        }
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

pub(super) async fn release_worker_folder(
    exec: &mut AgentExecutor,
    request: ReleaseWorkerFolderAction,
) -> Result<Value, String> {
    if !request.attested_safe {
        return Err("Release folder requires the local owner's safety attestation".into());
    }
    exec.check_worktree_cleanup(&request.task_id)?;
    exec.drain_worker_exits()?;
    let fence: gitterm_core::tasks::WorkerRecoveryFence =
        serde_json::from_str(&request.recovery_fence_json)
            .map_err(|error| format!("Decode worker recovery fence: {error}"))?;
    for state in exec.workers.session_states() {
        if state.target.task_id.as_deref() != Some(request.task_id.as_str()) {
            continue;
        }
        if let Some(id) = state
            .target
            .task_session_id
            .as_deref()
            .and_then(|session| exec.workers.worker_id(session))
        {
            use gitterm_core::task_host::exec::{WorkerState, WorkerTerminals};
            if matches!(exec.terminals.state(id)?, WorkerState::Running) {
                return Err("A worker still owns this task's checkout".into());
            }
        }
    }
    let mut store = exec
        .host
        .store_mut()
        .take()
        .ok_or("Task store is unavailable")?;
    let receipts = exec.terminals.receipt_dir().map(Path::to_path_buf);
    let (returned, result) = tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        let actor = format!("local-owner:uid:{}", unsafe { libc::geteuid() });
        #[cfg(not(unix))]
        let actor = "local-owner".to_string();
        use gitterm_core::tasks::WorkerRecoveryReason::{
            CheckoutInUse, InspectionUnavailable, LiveWorker, TrackedGroupsLive,
        };
        if matches!(
            fence.reason,
            InspectionUnavailable | TrackedGroupsLive | CheckoutInUse { .. }
        ) {
            let session = store.get(&request.task_id).and_then(|task| {
                task.sessions.iter().find(|session| {
                    Some(session.task_session_id.as_str()) == fence.session_id.as_deref()
                })
            });
            let guarded_target = receipts
                .as_deref()
                .zip(fence.session_id.as_deref())
                .and_then(|(receipts, session)| {
                    let mut target =
                        store.worker_recovery_target_for_session(&request.task_id, session)?;
                    // Check the cwd separately against the occupant the owner reviewed.
                    target.checkout = None;
                    Some((receipts, target))
                });
            let guarded_evidence = guarded_target.as_ref().map(|(receipts, target)| {
                super::worker_recovery::inspect(receipts, target, false, false)
            });
            use gitterm_core::tasks::WorkerRecoveryEvidence;
            let guarded_block = matches!(
                guarded_evidence,
                Some(WorkerRecoveryEvidence::Fenced(
                    LiveWorker | TrackedGroupsLive
                ))
            ) || (fence.reason == TrackedGroupsLive
                && !matches!(guarded_evidence, Some(WorkerRecoveryEvidence::Drained(_))));
            if guarded_block
                || (guarded_evidence.is_none()
                    && session.is_some_and(|session| {
                        session.launch_identity.as_ref().is_some_and(|identity| {
                            let guarded =
                                session.worker.as_ref().is_some_and(|worker| worker.guarded);
                            super::worker_recovery::inspect_launch(identity, guarded) == Ok(true)
                        })
                    }))
            {
                return (
                    store,
                    Err("A worker still owns this task's checkout".into()),
                );
            }
            if matches!(
                guarded_evidence,
                Some(WorkerRecoveryEvidence::Fenced(InspectionUnavailable))
            ) {
                if let Some((receipts, target)) = guarded_target {
                    match super::worker_recovery::target_marker_live(receipts, &target) {
                        Ok(false) => (),
                        Ok(true) => {
                            return (
                                store,
                                Err("A worker still owns this task's checkout".into()),
                            )
                        }
                        Err(error) => return (store, Err(error)),
                    }
                }
            }
        }
        if let Some(checkout) = store
            .get(&request.task_id)
            .and_then(|task| task.worktree.path.as_deref())
        {
            match super::worker_recovery::checkout_process(checkout) {
                Ok(Some(reason)) if !reason.same_observation(&fence.reason) => {
                    return (
                        store,
                        Err(format!(
                            "{}; reopen worker recovery to confirm",
                            reason.summary()
                        )),
                    );
                }
                Ok(_) => (),
                Err(error) => return (store, Err(error)),
            }
        }
        let result = store
            .attest_worker_folder(
                &request.task_id,
                Path::new(&request.expected_worktree),
                &request.expected_task_updated_at,
                &fence,
                &actor,
                &chrono::Utc::now().to_rfc3339(),
            )
            .map_err(|error| error.to_string());
        (store, result)
    })
    .await
    .map_err(|error| format!("Release worker folder: {error}"))?;
    *exec.host.store_mut() = Some(returned);
    result.map(|changed| json!({"changed":changed,"disposition":"owner-attested"}))
}
