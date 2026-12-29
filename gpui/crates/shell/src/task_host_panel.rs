//! Trusted task-panel ingress. Decisions use TaskAuthority; effects stay on
//! the same owner and services as task MCP, with Preview always read-only.
use super::*;
use gitterm_core::task_commands::TaskPublish;

#[derive(serde::Deserialize)]
pub(crate) struct ArchiveFinishedReceipt {
    pub(crate) archived: Vec<String>,
    pub(crate) errors: Vec<String>,
}

impl TaskHostOwner {
    pub(crate) fn panel_facts(&self, cx: &App) -> TaskMutationFacts {
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        self.launch_facts(&settings, cx)
    }

    pub(crate) fn create_from_panel(
        &mut self,
        input: TaskCreate,
        cx: &mut Context<Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        use gitterm_core::task_mcp::{TaskControlOperation, TaskStoppingBoundary};
        let link = self.mirror_link()?;
        let request = CreateTaskRequest {
            title: input.title,
            objective: input.objective,
            repository_path: input.repository_path,
            workspace_name: input.workspace_name,
            issue_key: input.issue_key,
            base_reference: input.base_reference,
            stopping_boundary: Some(match input.stopping_boundary {
                StoppingBoundary::PlanOnly => TaskStoppingBoundary::PlanOnly,
                StoppingBoundary::ImplementUntilTestsPass => {
                    TaskStoppingBoundary::ImplementUntilTestsPass
                }
                StoppingBoundary::PrepareDraftPr => TaskStoppingBoundary::PrepareDraftPr,
            }),
        };
        let operation_json = serde_json::to_string(&TaskControlOperation::Create(request))
            .map_err(|error| error.to_string())?;
        let (send, receive) = tokio::sync::oneshot::channel();
        let result = cx.background_spawn(async move {
            link.task_control(gitterm_core::remote::client::TaskControlRequest {
                caller: None,
                operation_json,
            })
        });
        cx.spawn(async move |_, _| {
            let result = result.await;
            let _ = send.send(result);
        })
        .detach();
        Ok(receive)
    }

    pub(crate) fn panel_authorize(&self, action: &TaskMutationAction) -> Result<(), String> {
        if self.host.services().is_preview() {
            return Err(preview_notice(
                gitterm_core::preview::service::classify_task_action(action).label,
            ));
        }
        self.host
            .services()
            .task_action(action, None)
            .map_err(|e| e.notice().to_owned())
    }

    pub(crate) fn release_worker_folder(
        &mut self,
        action: gitterm_core::remote::client::ReleaseWorkerFolderAction,
        cx: &mut Context<Self>,
    ) -> Result<Task<Result<(), String>>, String> {
        self.mirror_action(
            gitterm_core::remote::client::HostAction::ReleaseWorkerFolder(action),
            cx,
        )
    }

    pub(crate) fn archive_finished(
        &self,
        workspace: gitterm_core::remote::client::TaskWorkspaceScope,
        cx: &Context<Self>,
    ) -> Result<Task<Result<ArchiveFinishedReceipt, String>>, String> {
        use gitterm_core::remote::client::ArchiveFinishedTasksAction;
        self.archive_task_batch(
            ArchiveFinishedTasksAction {
                workspace: Some(workspace),
                stopped_task_ids: Vec::new(),
            },
            cx,
        )
    }

    pub(crate) fn archive_worker_tasks(
        &self,
        ids: Vec<String>,
        cx: &App,
    ) -> Result<Task<Result<ArchiveFinishedReceipt, String>>, String> {
        self.archive_task_batch(
            gitterm_core::remote::client::ArchiveFinishedTasksAction {
                workspace: None,
                stopped_task_ids: ids,
            },
            cx,
        )
    }

    fn archive_task_batch(
        &self,
        action: gitterm_core::remote::client::ArchiveFinishedTasksAction,
        cx: &App,
    ) -> Result<Task<Result<ArchiveFinishedReceipt, String>>, String> {
        use gitterm_core::remote::client::HostAction;
        let link = self.mirror_link()?;
        let stopped_archive = !action.stopped_task_ids.is_empty();
        let action = HostAction::ArchiveFinishedTasks(action);
        Ok(cx.background_spawn(async move {
            let reply = link.host_action(action).map_err(|error| {
                if error.contains("HostAction requires an action")
                    || (stopped_archive && error.contains("Select a task workspace"))
                {
                    let kind = if stopped_archive {
                        "stopped"
                    } else {
                        "finished"
                    };
                    format!("Update the GitTerm agent to archive {kind} tasks")
                } else {
                    error
                }
            })?;
            serde_json::from_value(reply)
                .map_err(|error| format!("Decode archived task IDs: {error}"))
        }))
    }

    /// Only the UI calls this: control callers keep their issued-caller gate.
    pub(crate) fn execute_panel_action(
        &mut self,
        action: TaskMutationAction,
        cx: &mut Context<Self>,
    ) -> Result<Task<Result<(), String>>, String> {
        use gitterm_core::remote::client::{
            ArchiveTaskAction, CancelTaskQueueAction, CleanupTaskWorktreeAction, CloseWorkerAction,
            HostAction, PublishTaskAction, ResumeTaskWorkerAction, StopTaskAction,
            publish_task_action::Kind,
        };
        self.panel_authorize(&action)?;
        let worktree = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or("Task worktree path must be UTF-8")
        };
        let action = match action {
            TaskMutationAction::None => return Ok(Task::ready(Ok(()))),
            TaskMutationAction::ArchiveTask { task_id } => {
                HostAction::ArchiveTask(ArchiveTaskAction { task_id })
            }
            TaskMutationAction::CancelQueue { task_id } => {
                HostAction::CancelTaskQueue(CancelTaskQueueAction { task_id })
            }
            TaskMutationAction::Publish {
                task_id,
                action,
                path,
                branch,
                ..
            } => {
                let kind = match action {
                    TaskPublish::PushBranch => Kind::PushBranch,
                    TaskPublish::OpenDraftPr => Kind::OpenDraftPr,
                };
                HostAction::PublishTask(PublishTaskAction {
                    task_id,
                    kind: kind.into(),
                    expected_worktree: worktree(&path)?,
                    expected_branch: branch,
                })
            }
            TaskMutationAction::ClearWorktree { task_id } => {
                let path = self
                    .host
                    .store()
                    .as_ref()
                    .and_then(|store| store.get(&task_id))
                    .and_then(|task| task.worktree.path.as_deref())
                    .ok_or("The task has no worktree")?;
                HostAction::CleanupTaskWorktree(CleanupTaskWorktreeAction {
                    expected_worktree: worktree(path)?,
                    task_id,
                    remove_checkout: false,
                })
            }
            TaskMutationAction::RemoveWorktree { task_id, path, .. } => {
                HostAction::CleanupTaskWorktree(CleanupTaskWorktreeAction {
                    expected_worktree: worktree(&path)?,
                    task_id,
                    remove_checkout: true,
                })
            }
            TaskMutationAction::ResumeConversation { task_id, session } => {
                let conversation = session
                    .conversation
                    .ok_or("The task has no recorded conversation")?;
                HostAction::ResumeTaskWorker(ResumeTaskWorkerAction {
                    task_id,
                    conversation_id: conversation.session_id,
                })
            }
            TaskMutationAction::StopTask { task_id, .. } => {
                HostAction::StopTask(StopTaskAction { task_id })
            }
            TaskMutationAction::Session(session::Effect::Close(target)) => {
                HostAction::CloseWorker(CloseWorkerAction {
                    task_id: target.task_id.ok_or("Task identity is missing")?,
                    task_session_id: target
                        .task_session_id
                        .ok_or("Task session identity is missing")?,
                })
            }
            _ => return Err("Unsupported task panel effect".into()),
        };
        self.mirror_action(action, cx)
    }
}
