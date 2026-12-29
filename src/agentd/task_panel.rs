//! Task-panel effects, admitted by the local agent and its task store.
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
    sync::Arc,
};
use tokio::task::{Id, JoinSet};

#[cfg(target_os = "macos")]
use gitterm_core::tasks::{AttemptState, Delegation, TaskCreatorKind, TaskRecord};

#[cfg(all(test, target_os = "macos"))]
pub(super) mod archive_tests;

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

#[cfg(target_os = "macos")]
pub(super) fn archive_finished(
    exec: &mut AgentExecutor,
    action: super::protocol::v6::ArchiveFinishedTasksAction,
) -> Result<Value, String> {
    use super::task_presence::{archivable, Scope};

    use std::collections::HashSet;

    const MAX_STOPPED_TASK_IDS: usize = 4096;
    let ids = action.stopped_task_ids;
    let stopped = !ids.is_empty();
    if stopped && action.workspace.is_some() {
        return Err("Select one archive operation".into());
    }
    if ids.len() > MAX_STOPPED_TASK_IDS {
        return Err(format!(
            "Select at most {MAX_STOPPED_TASK_IDS} stopped workers to archive"
        ));
    }
    let store = exec
        .host
        .store()
        .as_ref()
        .ok_or("GitTerm's task store is unavailable")?;
    let mut errors = Vec::new();
    let eligible = if stopped {
        let ids: HashSet<_> = ids.iter().map(String::as_str).collect();
        let delegated: HashSet<_> = store
            .delegations()
            .iter()
            .filter_map(|row| row.child.task_id())
            .filter(|id| ids.contains(id))
            .collect();
        // Refuse the request before writing if any target cannot be established.
        let selected = store
            .tasks()
            .iter()
            .filter(|task| ids.contains(task.task_id.as_str()));
        if selected
            .clone()
            .filter(|task| {
                delegated.contains(task.task_id.as_str()) && task.is_local_worker_archive_target()
            })
            .count()
            != ids.len()
        {
            return Err("Only known local delegated worker tasks can be archived here".into());
        }
        let (eligible, busy) =
            stopped_archive_candidates(exec, store, |task| ids.contains(task.task_id.as_str()))
                .map_err(|error| error.to_string())?;
        if busy != 0 {
            errors.push(format!("{busy} workers still have open sessions, queued work, active delegations, or workers that need to finish closing or recover."));
        }
        if selected.clone().any(|task| {
            !task.stopped_archive_lifecycle() && task.lifecycle != TaskLifecycle::Archived
        }) {
            errors.push("Some requested workers are no longer stopped.".into());
        }
        eligible
    } else {
        let scope = Scope::from_wire(action.workspace.ok_or("Select a task workspace")?)?.resolve();
        archivable(store, &scope)
    };
    let updates = archive_updates(
        eligible,
        &chrono::Utc::now().to_rfc3339(),
        |action| authorize(exec, action, None),
        |id, failure| {
            errors.push(match failure {
                ArchiveCheckFailure::Recovery => {
                    format!("Worker recovery is required before archiving {id}")
                }
                ArchiveCheckFailure::Service(error) => format!("Archive {id}: {error}"),
            });
        },
    );
    let mut archived: Vec<_> = updates.iter().map(|task| task.task_id.clone()).collect();
    if let Err(error) = store_mut(exec)?.replace_many(updates) {
        if !stopped {
            return Err(error.to_string());
        }
        archived.clear();
        errors.push(error.to_string());
    }
    Ok(json!({ "archived": archived, "errors": errors }))
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub(super) enum AutomaticArchiveError {
    CatalogUnavailable(String),
    Updating,
    Other(String),
}

#[cfg(target_os = "macos")]
impl std::fmt::Display for AutomaticArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CatalogUnavailable(message) | Self::Other(message) => f.write_str(message),
            Self::Updating => f.write_str("agent updating"),
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn archive_old_workers(
    exec: &mut AgentExecutor,
) -> Result<usize, AutomaticArchiveError> {
    let store = exec
        .host
        .store()
        .as_ref()
        .ok_or_else(|| AutomaticArchiveError::Other("task store unavailable".into()))?;
    // The store appends new delegations. The last record for a child wins,
    // even if its outcome timestamp is missing or invalid.
    let mut newest = HashMap::new();
    for delegation in store.delegations() {
        if let Some(id) = delegation.child.task_id() {
            newest.insert(id, delegation);
        }
    }
    let now = chrono::Utc::now();
    let (eligible, _) = stopped_archive_candidates(exec, store, |task| {
        task.created_by
            .as_ref()
            .is_none_or(|creator| creator.kind != TaskCreatorKind::Manual)
            && newest
                .get(task.task_id.as_str())
                .is_some_and(|row| worker_stopped_long_enough(task, row, now))
    })?;
    let mut recovery = 0;
    let mut service = 0;
    let updates = archive_updates(
        eligible,
        &now.to_rfc3339(),
        |action| authorize(exec, action, None),
        |_, failure| match failure {
            ArchiveCheckFailure::Recovery => recovery += 1,
            ArchiveCheckFailure::Service(_) => service += 1,
        },
    );
    if recovery + service != 0 {
        eprintln!("[tasks] Automatic archive checks failed for {} workers (recovery: {recovery}, service gate: {service})", recovery + service);
    }
    commit_automatic_archives(exec.host.store_mut().as_mut(), updates)
        .map_err(AutomaticArchiveError::Other)
}

#[cfg(target_os = "macos")]
fn commit_automatic_archives(
    store: Option<&mut TaskStore>,
    updates: Vec<TaskRecord>,
) -> Result<usize, String> {
    let count = updates.len();
    if count != 0 {
        store
            .ok_or("task store unavailable")?
            .replace_many(updates)
            .map_err(|error| format!("failed to {} task records", error.operation()))?;
    }
    Ok(count)
}

#[cfg(target_os = "macos")]
fn worker_stopped_long_enough(
    task: &TaskRecord,
    delegation: &Delegation,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    use gitterm_core::chat::transcript_model::model::roster::STOPPED_ROW_MAX_AGE_MS;

    // Delivery and dismissal can update the delegation after the worker stops.
    let outcome = delegation.time_limit_reached_at.as_deref().or_else(|| {
        delegation
            .result
            .as_ref()?
            .handoff
            .as_ref()
            .map(|handoff| handoff.updated_at.as_str())
    });
    let attempt = task.attempts.last();
    let stops = [
        outcome,
        attempt.and_then(|attempt| attempt.ended_at.as_deref()),
    ];
    let mut ended = None;
    for stamp in stops.into_iter().flatten() {
        let Ok(time) = chrono::DateTime::parse_from_rfc3339(stamp) else {
            return false;
        };
        ended = ended.max(Some(time));
    }
    let Some(ended) = ended else { return false };
    now.signed_duration_since(ended)
        >= chrono::TimeDelta::milliseconds(STOPPED_ROW_MAX_AGE_MS as i64)
        && attempt.is_none_or(|attempt| {
            // A later run can leave the task stopped again. Its old
            // delegation outcome cannot establish when that run stopped.
            chrono::DateTime::parse_from_rfc3339(&attempt.started_at)
                .is_ok_and(|started| started <= ended)
        })
}

#[cfg(target_os = "macos")]
enum ArchiveCheckFailure {
    Recovery,
    Service(String),
}

#[cfg(target_os = "macos")]
fn archive_updates(
    eligible: Vec<&TaskRecord>,
    stamp: &str,
    mut authorize: impl FnMut(&TaskMutationAction) -> Result<(), String>,
    mut reject: impl FnMut(&str, ArchiveCheckFailure),
) -> Vec<TaskRecord> {
    let mut updates = Vec::new();
    for task in eligible {
        // Keep the single-task archive's recovery fence and service gate.
        if !task.worker_recovery_fences.is_empty() {
            reject(&task.task_id, ArchiveCheckFailure::Recovery);
            continue;
        }
        if let Err(error) = authorize(&TaskMutationAction::ArchiveTask {
            task_id: task.task_id.clone(),
        }) {
            reject(&task.task_id, ArchiveCheckFailure::Service(error));
            continue;
        }
        let mut task = task.clone();
        if let Some(attempt) = task.active_attempt_id.take().and_then(|id| {
            task.attempts
                .iter_mut()
                .find(|attempt| attempt.attempt_id == id)
        }) {
            attempt.state = AttemptState::Stopped;
            attempt.ended_at = Some(stamp.into());
        }
        task.lifecycle = TaskLifecycle::Archived;
        task.archived_at = Some(stamp.into());
        task.updated_at = stamp.into();
        updates.push(task);
    }
    updates
}

#[cfg(target_os = "macos")]
fn stopped_archive_candidates<'a>(
    exec: &AgentExecutor,
    store: &'a TaskStore,
    selected: impl FnMut(&TaskRecord) -> bool,
) -> Result<(Vec<&'a TaskRecord>, usize), AutomaticArchiveError> {
    // The committed catalog includes open tabs with no active turn. Worker ownership
    // and the launch queue are serialized by the same executor as this write.
    let workspaces = exec
        .callers
        .workspace_document()
        .ok_or_else(|| {
            AutomaticArchiveError::CatalogUnavailable(
                "Can't check open task tabs: the workspace catalog is unavailable".into(),
            )
        })?
        .map_err(|error| {
            AutomaticArchiveError::CatalogUnavailable(format!(
                "Can't check open task tabs: {error}"
            ))
        })?;
    Ok(select_stopped_tasks(
        store,
        &workspaces,
        &exec.workers.session_states(),
        exec.host.launch_queue(),
        selected,
    ))
}

#[cfg(target_os = "macos")]
fn select_stopped_tasks<'a>(
    store: &'a TaskStore,
    workspaces: &gitterm_core::workspace_config::WorkspacesFile,
    workers: &[gitterm_core::session::State],
    queue: &[gitterm_core::task_host::QueuedTaskLaunch],
    mut selected: impl FnMut(&TaskRecord) -> bool,
) -> (Vec<&'a TaskRecord>, usize) {
    use std::collections::HashSet;

    let tabs = workspaces
        .workspaces
        .iter()
        .filter(|row| row.may_hold_live_tabs())
        .flat_map(|row| &row.tabs);
    let open_sessions: HashSet<_> = tabs
        .clone()
        .filter_map(|tab| tab.task_session_id.as_deref())
        .collect();
    let mut busy_tasks = store.delegations_blocking_stopped_archive();
    busy_tasks.extend(tabs.filter_map(|tab| tab.task_id.as_deref()));
    busy_tasks.extend(
        workers
            .iter()
            .filter_map(|state| state.target.task_id.as_deref()),
    );
    busy_tasks.extend(queue.iter().map(|entry| entry.task_id.as_str()));

    let mut count_busy = 0;
    let eligible = store
        .tasks()
        .iter()
        .filter(|task| {
            if !task.stopped_archive_lifecycle() || !selected(task) {
                return false;
            }
            let busy = busy_tasks.contains(task.task_id.as_str())
                || task
                    .sessions
                    .iter()
                    .any(|session| open_sessions.contains(session.task_session_id.as_str()));
            let eligible = task.can_archive_stopped(busy);
            count_busy += usize::from(!eligible);
            eligible
        })
        .collect();
    (eligible, count_busy)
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

pub(super) fn inspect_worktree(
    exec: &AgentExecutor,
    task_id: &str,
    expected: &str,
) -> Result<
    impl std::future::Future<Output = Result<serde_json::Value, String>> + Send + use<>,
    String,
> {
    let action = inspect_cleanup(exec, task_id)?;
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
    if path != Path::new(expected) {
        return Err("The task worktree changed; inspect it again".into());
    }
    Ok(async move {
        let inspection = task_worktree::inspect_task_cleanup(
            repository,
            path,
            branch,
            base_commit,
            CleanupContext {
                process_running,
                pull_request_url,
            },
        )
        .await
        .map_err(|error| error.to_string())?;
        serde_json::to_value(inspection)
            .map_err(|error| format!("Encode task worktree inspection: {error}"))
    })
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
    _work: super::lifecycle::TaskWork,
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
        work: super::lifecycle::TaskWork,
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
                        _work: work,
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
    pending: HashMap<Id, (String, ActionReply, super::lifecycle::TaskWork)>,
}

impl Publishes {
    pub(super) fn busy(&self, task_id: &str) -> bool {
        self.pending.values().any(|(id, _, _)| id == task_id)
    }

    pub(super) fn start(
        &mut self,
        exec: &AgentExecutor,
        request: PublishTaskAction,
        reply: ActionReply,
        work: super::lifecycle::TaskWork,
    ) {
        if self.busy(&request.task_id) {
            let _ = reply.send(Ok(json!({"ok": true})));
            return;
        }
        match self.spawn(exec, request) {
            Ok((id, task_id)) => {
                self.pending.insert(id, (task_id, reply, work));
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
        let mut file = exec
            .callers
            .workspace_document()
            .ok_or("workspace catalog unavailable")??;
        let store = store.shared_committed_view();
        let publish_task_id = task_id.clone();
        let (path, branch, base, title, body) = (
            path.clone(),
            branch.clone(),
            base.clone(),
            title.clone(),
            body.clone(),
        );
        // Tokio waits for spawn_blocking work when the agent runtime exits.
        // The publish thread holds read-only inputs and cannot persist task data.
        let (send, result) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("task-publish".into())
            .spawn(move || {
                let published = (|| {
                    Arc::make_mut(&mut file).normalize_repos();
                    let account = gitterm_core::task_host::task_workspace_gh_account(
                        &file,
                        &store,
                        &publish_task_id,
                    )?;
                    match publish {
                        TaskPublish::PushBranch => task_worktree::push_task_branch_blocking(
                            &path,
                            &branch,
                            account.as_deref(),
                        ),
                        TaskPublish::OpenDraftPr => task_worktree::open_task_draft_pr_blocking(
                            &path,
                            &branch,
                            &base,
                            &title,
                            &body,
                            account.as_deref(),
                        ),
                    }
                    .map_err(|error| error.to_string())
                })();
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
        for (_, (task_id, reply, _work)) in self.pending.drain() {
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
        if let Some((task_id, reply, _work)) = self.pending.remove(&id) {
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
    executor: &tokio::sync::Mutex<AgentExecutor>,
    request: ReleaseWorkerFolderAction,
    fence: gitterm_core::tasks::WorkerRecoveryFence,
) -> Result<Value, String> {
    let (target, receipts) = {
        let mut exec = executor.lock().await;
        exec.check_worktree_cleanup(&request.task_id)?;
        exec.drain_worker_exits()?;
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
        let store = exec
            .host
            .store()
            .as_ref()
            .ok_or("Task store is unavailable")?;
        let target = store
            .get(&request.task_id)
            .filter(|task| {
                task.updated_at == request.expected_task_updated_at
                    && task.worktree.path.as_deref() == Some(Path::new(&request.expected_worktree))
            })
            .and_then(|_| store.worker_recovery_target_for_fence(&request.task_id, &fence));
        (target, exec.terminals.receipt_dir().map(Path::to_path_buf))
    };
    if let Some(mut target) = target {
        let reason = fence.reason.clone();
        tokio::task::spawn_blocking(move || {
            use gitterm_core::tasks::{
                WorkerRecoveryEvidence,
                WorkerRecoveryReason::{
                    CheckoutInUse, InspectionUnavailable, LiveWorker, TrackedGroupsLive,
                },
            };
            let checkout = target.checkout.take();
            if matches!(
                reason,
                InspectionUnavailable | TrackedGroupsLive | CheckoutInUse { .. }
            ) {
                if let Some(receipts) = receipts.as_deref().filter(|_| target.guarded) {
                    let evidence = super::worker_recovery::inspect(receipts, &target, false, false);
                    match evidence {
                        WorkerRecoveryEvidence::Fenced(LiveWorker | TrackedGroupsLive) => {
                            return Err("A worker still owns this task's checkout".into());
                        }
                        WorkerRecoveryEvidence::Fenced(InspectionUnavailable) => {
                            if reason == TrackedGroupsLive
                                || super::worker_recovery::target_marker_live(receipts, &target)?
                            {
                                return Err("A worker still owns this task's checkout".into());
                            }
                        }
                        WorkerRecoveryEvidence::Fenced(_) if reason == TrackedGroupsLive => {
                            return Err("A worker still owns this task's checkout".into());
                        }
                        _ => (),
                    }
                } else if target.identity.as_ref().is_some_and(|identity| {
                    super::worker_recovery::inspect_launch(identity, target.guarded) == Ok(true)
                }) {
                    return Err("A worker still owns this task's checkout".into());
                }
            }
            if let Some(checkout) = checkout {
                if let Some(current) = super::worker_recovery::checkout_process(&checkout)? {
                    if !current.same_observation(&reason) {
                        return Err(format!("{}; worker recovery changed", current.summary()));
                    }
                }
            }
            Ok::<(), String>(())
        })
        .await
        .map_err(|error| format!("Release worker folder: {error}"))??;
    }
    #[cfg(unix)]
    let actor = format!("local-owner:uid:{}", unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    let actor = "local-owner".to_string();
    let mut exec = executor.lock().await;
    store_mut(&mut exec)?
        .attest_worker_folder(
            &request.task_id,
            Path::new(&request.expected_worktree),
            &request.expected_task_updated_at,
            &fence,
            &actor,
            &chrono::Utc::now().to_rfc3339(),
        )
        .map(|changed| json!({"changed":changed,"disposition":"owner-attested"}))
        .map_err(|error| error.to_string())
}
