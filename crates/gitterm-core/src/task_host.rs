//! The shared task host: one owner per process for the task command ingress,
//! the task authority (store and pending worker preparations), the service
//! gate and the reply lifecycle.
//!
//! The frontend polls [`command_stream`], the only consumer of the process
//! ingress, and hands every envelope to [`TaskHost::dispatch`]. The host asks
//! the [`ServiceContext`] first, answers what it can decide from the store
//! alone, and returns a typed [`HostEffect`] for the rest. Each effect carries
//! its reply and plain-data facts only. The frontend executes it with its own
//! live state (tabs, presets, launches) and answers the reply once its store
//! write has succeeded.
//!
//! Replies stay at-most-once runtime tickets: dropping every clone without an
//! answer releases the waiter, and a transport timeout never rolls back
//! accepted work. [`TaskHost::shutdown`] stops ingress and resolves pending
//! replies.
//!
//! Starting work is decided here too (H4b): the host admits task-session
//! launches, owns the launch queue and publishes a session only after it is
//! saved ([`launch`]); it owns the delegation lifecycle state and admits
//! headless Codex runs ([`runner`]). The frontend still builds commands,
//! starts terminals and spawns runs. Delivering finished results into the
//! requesting chat is decided here as well (H4c, [`delivery`]): the host
//! holds, reserves and records each submission, and the frontend writes the
//! prompt into its chat and reports the outcome.
use crate::content::html_render::HtmlRenderRequest;
use crate::delegations;
use crate::preview::service::ServiceContext;
use crate::task_commands::{
    SessionLaunch, TaskLaunchOrigin, TaskMutationCommand, TaskMutationEffect, TaskMutationFacts,
    TaskRead, TaskReadCommand, TaskReadEffect,
};
use crate::task_mcp::{
    missing_caller_error, ConsultDelegationRequest, CreateTaskRequest, DelegateTaskRequest,
    GetDelegationRequest, ListDelegationsRequest, MergePlanSetRequest, ReviewDelegationRequest,
    TaskControlEnvelope, TaskControlOperation, TaskControlReceiver, TaskControlReply,
    TaskControlSender, TaskSessionEventRequest, UpdateTaskHandoffRequest,
};
use crate::tasks::state::TaskAuthority;
use crate::tasks::{Delegation, DelegationChild, DelegationStatus, TaskRecord, TaskStore};
use serde::Serialize;
use serde_json::{json, Value};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio_stream::Stream;

pub mod command;
mod create;
mod delivery;
#[cfg(any(feature = "agent-host", test))]
pub mod exec;
mod final_worker;
mod launch;
mod live;
mod restore;
mod runner;
pub use create::task_workspace_gh_account;
pub use create::{
    assemble_task_create, canonical_task_workspace_directory, saved_task_worktree_root,
    stopping_boundary_from_control, AssembledTaskCreate,
};
pub use delivery::{
    waiting_delegation_log_lines, DeliveryChat, DeliveryCompletion, DeliveryEffect,
    DeliveryReceipt, DeliveryTick, Dismissal, Submission,
};
pub use final_worker::{
    closed_worker_task_outcomes, final_worker_closes, worker_delivery_allows_close,
    worker_session_is_working, WorkerSession,
};
pub use launch::{
    cancel_queued_worker_launch, launch_provider, restore_task_launch_queue,
    update_queued_task_request, AwaitingWorker, LaunchAdmission, LaunchPolicy, LaunchRequest,
    LaunchTicket, LaunchedSession, Promotion, QueuedTaskLaunch,
};
pub use live::{
    aggregate_task_live_states, input_resumes_waiting, task_session_signal, LinkedSession,
    TaskSessionLiveState, TaskSessionOutcome,
};
#[cfg(any(feature = "agent-host", test))]
pub use restore::load_task_store_for_startup;
pub use restore::{
    claude_transcript_exists, conversation_resume_command, prune_phantom_claude_conversations,
    restored_startup, resume_for_preassigned_claude_launch, RestoredStartup,
};
pub use runner::RunnerCapacity;

const STORE_UNAVAILABLE: &str = "GitTerm's task store is unavailable";

/// Work the frontend executes for one command, with the reply it must answer.
#[derive(Debug)]
pub enum HostEffect {
    /// `plan_limits`: the snapshot needs live sessions and settings.
    PlanLimits { reply: TaskControlReply },
    /// `html_render`: needs the caller's open native chat tab.
    HtmlRender {
        reply: TaskControlReply,
        caller: Option<String>,
        request: HtmlRenderRequest,
    },
    /// `task_list` / `task_get`: the authority's projection. The frontend adds
    /// open sessions and presets before replying.
    Read {
        reply: TaskControlReply,
        effect: TaskReadEffect,
    },
    /// `task_create`: deferred; replies after the preparation is saved.
    Create {
        reply: TaskControlReply,
        caller: Option<String>,
        request: CreateTaskRequest,
    },
    /// `task_launch_session`. The host fixes the MCP origin; the frontend
    /// runs admission and launch with it.
    LaunchSession {
        reply: TaskControlReply,
        launch: SessionLaunch,
    },
    UpdateHandoff {
        reply: TaskControlReply,
        caller: Option<String>,
        request: UpdateTaskHandoffRequest,
    },
    DelegateTask {
        reply: TaskControlReply,
        caller: Option<String>,
        request: DelegateTaskRequest,
    },
    /// A task session's turn ended and no worker report explains it: mark
    /// that session's tabs as waiting for input.
    TurnEnded {
        reply: TaskControlReply,
        task_id: String,
        session_id: String,
    },
    AcpTurnEnded {
        reply: TaskControlReply,
        task_id: String,
        session_id: String,
        turn: crate::task_mcp::AcpWorkerTurn,
    },
    RequestReview {
        reply: TaskControlReply,
        caller: Option<String>,
        request: ReviewDelegationRequest,
    },
    RequestConsult {
        reply: TaskControlReply,
        caller: Option<String>,
        request: ConsultDelegationRequest,
    },
    /// `delegation_get`: the stored record; the frontend adds the live
    /// worker card.
    DelegationRecord {
        reply: TaskControlReply,
        delegation: Box<Delegation>,
        record: Value,
    },
    MergePlanSet {
        reply: TaskControlReply,
        caller: Option<String>,
        request: MergePlanSetRequest,
    },
    MergePlanGet {
        reply: TaskControlReply,
        caller: Option<String>,
    },
}

/// One open session of a task, as `task_get` and `task_list` report it in
/// `open_sessions`: the frontend's tab or pane bound to the task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenSession {
    pub session_id: Option<String>,
    pub label: String,
    pub workspace: String,
    pub is_active: bool,
}

/// A task as the task tools answer it: the stored record plus the
/// frontend's `open_sessions` for it.
pub fn task_control_value(task: &TaskRecord, sessions: &[OpenSession]) -> Result<Value, String> {
    let mut value = serde_json::to_value(task)
        .map_err(|error| format!("could not serialize task {}: {error}", task.task_id))?;
    let sessions = serde_json::to_value(sessions).map_err(|error| {
        format!(
            "could not serialize task {} sessions: {error}",
            task.task_id
        )
    })?;
    let record = value
        .as_object_mut()
        .ok_or_else(|| format!("task {} did not serialize as an object", task.task_id))?;
    // Migration keeps opaque data on disk without widening the tool payload.
    for key in task.extra.keys() {
        record.remove(key);
    }
    if let Some(rows) = record.get_mut("sessions").and_then(Value::as_array_mut) {
        for (row, session) in rows.iter_mut().zip(&task.sessions) {
            if let Some(row) = row.as_object_mut() {
                for key in session.extra.keys() {
                    row.remove(key);
                }
            }
        }
    }
    if let Some(rows) = record.get_mut("attempts").and_then(Value::as_array_mut) {
        for (row, attempt) in rows.iter_mut().zip(&task.attempts) {
            if let Some(row) = row.as_object_mut() {
                for key in attempt.extra.keys() {
                    row.remove(key);
                }
            }
        }
    }
    record.insert("open_sessions".to_string(), sessions);
    Ok(value)
}

pub const TASKS_READ_ONLY_NOTICE: &str = "Tasks are run by the agent on this Mac; read-only here";

pub struct TaskHost {
    read_only: bool,
    read_only_store: Option<TaskStore>,
    authority: TaskAuthority,
    services: ServiceContext,
    desktop_root: std::path::PathBuf,
    work_root: std::path::PathBuf,
    commands: TaskControlSender,
    launch_queue: Vec<QueuedTaskLaunch>,
    delegations: crate::delegation_state::State,
    issued_callers: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl TaskHost {
    /// `commands` is the sender of the ingress whose receiver
    /// [`command_stream`] (or a fixture) feeds to [`Self::dispatch`].
    #[cfg(any(feature = "agent-host", test))]
    pub fn new(
        store: Option<TaskStore>,
        services: ServiceContext,
        commands: TaskControlSender,
        desktop_root: &std::path::Path,
        work_root: &std::path::Path,
    ) -> Self {
        Self::with_store(store, services, commands, desktop_root, work_root)
    }

    fn with_store(
        store: Option<TaskStore>,
        services: ServiceContext,
        commands: TaskControlSender,
        desktop_root: &std::path::Path,
        work_root: &std::path::Path,
    ) -> Self {
        Self {
            read_only: false,
            read_only_store: None,
            authority: store.into(),
            services,
            desktop_root: desktop_root.into(),
            work_root: work_root.into(),
            commands,
            launch_queue: Vec::new(),
            delegations: Default::default(),
            issued_callers: Default::default(),
        }
    }

    /// An inert read projection for Iced while the agent owns task execution.
    /// No store is installed in the mutable authority, and no ingress is served.
    pub fn read_only(
        store: Option<TaskStore>,
        services: ServiceContext,
        commands: TaskControlSender,
        desktop_root: &std::path::Path,
    ) -> Self {
        let mut view = Self::with_store(None, services, commands, desktop_root, desktop_root);
        view.read_only = true;
        view.read_only_store = store;
        view
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn services(&self) -> &ServiceContext {
        &self.services
    }

    pub fn desktop_root(&self) -> &std::path::Path {
        &self.desktop_root
    }

    pub fn work_root(&self) -> &std::path::Path {
        &self.work_root
    }

    #[cfg(all(feature = "agent-host", target_os = "macos"))]
    pub fn set_work_root(&mut self, root: std::path::PathBuf) {
        self.work_root = root;
    }

    /// Register only when the frontend issues this session's MCP descriptors.
    /// Saved session IDs and imported process IDs are not caller authority.
    pub fn issue_caller(&self, caller: &str) {
        if !caller.is_empty() {
            self.issued_callers
                .lock()
                .unwrap()
                .insert(caller.to_string());
        }
    }

    /// Revoke before a frontend session closes, exits or is replaced.
    pub fn revoke_caller(&self, caller: &str) {
        self.issued_callers.lock().unwrap().remove(caller);
    }

    pub fn require_issued_caller(&self, caller: Option<&str>, tool: &str) -> Result<(), String> {
        let caller = caller.ok_or_else(|| missing_caller_error(tool))?;
        if !self.issued_callers.lock().unwrap().contains(caller) {
            return Err("The calling GitTerm tab changed; request the delegation again".into());
        }
        Ok(())
    }

    /// Transitional frontend seam (see [`TaskAuthority::store`]).
    pub fn store(&self) -> &Option<TaskStore> {
        if self.read_only {
            &self.read_only_store
        } else {
            self.authority.store()
        }
    }

    pub fn store_mut(&mut self) -> &mut Option<TaskStore> {
        self.authority.store_mut()
    }

    /// A new authority for this store: pending worker preparations belonged
    /// to the store being replaced and are dropped with it. The launch queue
    /// and delegation state are kept, as before they moved here.
    pub fn replace_store(&mut self, store: Option<TaskStore>) {
        if self.read_only {
            self.read_only_store = store;
        } else {
            self.authority = store.into();
        }
    }

    /// The same ingress used by MCP and native composer delegation requests.
    pub fn command_sender(&self) -> TaskControlSender {
        self.commands.clone()
    }

    pub fn reduce(&self, command: TaskReadCommand) -> TaskReadEffect {
        self.authority.reduce(command)
    }

    pub fn reduce_mutation(
        &mut self,
        command: TaskMutationCommand,
        facts: &TaskMutationFacts,
    ) -> TaskMutationEffect {
        if self.read_only
            && !matches!(&command.mutation, crate::task_commands::TaskMutation::CloseSession { target, .. } if target.task_id.is_none())
        {
            return TaskMutationEffect {
                reply: command.reply,
                action: Err(TASKS_READ_ONLY_NOTICE.into()),
            };
        }
        self.authority.reduce_mutation(command, facts)
    }

    /// See [`TaskAuthority::pending_worker_subject`].
    pub fn pending_worker_subject(
        &self,
        id: crate::task_commands::WorkerPreparationId,
    ) -> Option<(&str, Option<&std::path::Path>)> {
        self.authority.pending_worker_subject(id)
    }

    /// Stops ingress and resolves every pending reply, even ones whose
    /// tickets are still held by deferred work.
    pub fn shutdown(&self) {
        self.commands.close();
    }

    /// `None` when the host has answered the command itself. The caller's
    /// own task is not known here, so an operation that would default to
    /// the caller's task worktree has no target (see
    /// [`Self::dispatch_with_caller_task`]).
    pub fn dispatch(&self, envelope: TaskControlEnvelope) -> Option<HostEffect> {
        self.dispatch_with_caller_task(envelope, None)
    }

    /// [`Self::dispatch`], with `caller_task` the task the calling tab
    /// belongs to: the frontend knows its tabs; the store knows the task's
    /// worktree. Every write target the operation resolves to must pass the
    /// gate, and an unresolved one is checked as no target, which a
    /// fixture-launch context denies.
    pub fn dispatch_with_caller_task(
        &self,
        envelope: TaskControlEnvelope,
        caller_task: Option<&str>,
    ) -> Option<HostEffect> {
        self.dispatch_with_caller(envelope, caller_task, None)
    }

    /// [`Self::dispatch_with_caller_task`], with `caller_checkout` the
    /// directory the calling chat works in: the target of a write that has
    /// no checkout of its own (`merge_plan_set`).
    pub fn dispatch_with_caller(
        &self,
        envelope: TaskControlEnvelope,
        caller_task: Option<&str>,
        caller_checkout: Option<&std::path::Path>,
    ) -> Option<HostEffect> {
        let TaskControlEnvelope {
            operation,
            caller,
            reply,
            ..
        } = envelope;
        if self.read_only {
            reply.send(Err(TASKS_READ_ONLY_NOTICE.into()));
            return None;
        }
        let authorized = match self.write_targets(&operation, caller_task, caller_checkout) {
            Some(targets) if !targets.is_empty() => targets
                .iter()
                .try_for_each(|target| self.services.operation(&operation, Some(target))),
            _ => self.services.operation(&operation, None),
        };
        if let Err(denied) = authorized {
            // Live keeps general notify ingress closed. An issued current
            // worker may report only the lifecycle edge its injected URL names.
            let worker_notify = match &operation {
                TaskControlOperation::SessionEvent(request)
                    if request.event_type == "agent-turn-complete" =>
                {
                    self.issued_callers
                        .lock()
                        .unwrap()
                        .contains(&request.session_id)
                        && self
                            .store()
                            .as_ref()
                            .and_then(|store| store.get(&request.task_id))
                            .is_some_and(|task| {
                                task.sessions
                                    .iter()
                                    .any(|session| session.task_session_id == request.session_id)
                                    && self
                                        .services
                                        .authorize(
                                            crate::preview::service::Class {
                                                label: "Worker notify",
                                                access: crate::preview::service::Access::Write,
                                            },
                                            task.worktree.path.as_deref(),
                                        )
                                        .is_ok()
                            })
                }
                _ => false,
            };
            if !worker_notify {
                reply.send(Err(denied.notice().to_string()));
                return None;
            }
        }
        use TaskControlOperation as Op;
        Some(match operation {
            Op::PlanLimits => HostEffect::PlanLimits { reply },
            Op::ChatList(_) | Op::ChatRead(_) => {
                reply.send(Err("Chat tools require the Mac agent task MCP".into()));
                return None;
            }
            Op::HtmlRender(request) => HostEffect::HtmlRender {
                reply,
                caller,
                request,
            },
            Op::List(request) => self.read(
                reply,
                TaskRead::List {
                    include_archived: request.include_archived,
                },
            ),
            Op::Get(request) => self.read(
                reply,
                TaskRead::Get {
                    task_id: request.task_id,
                },
            ),
            Op::Create(request) => HostEffect::Create {
                reply,
                caller,
                request,
            },
            Op::LaunchSession(request) => HostEffect::LaunchSession {
                reply,
                launch: SessionLaunch {
                    task_id: request.task_id,
                    preset_name: request.preset_name,
                    origin: TaskLaunchOrigin::Agent,
                    user_model_choice: request.user_model_choice,
                },
            },
            Op::UpdateHandoff(request) => HostEffect::UpdateHandoff {
                reply,
                caller,
                request,
            },
            Op::DelegateTask(request) => HostEffect::DelegateTask {
                reply,
                caller,
                request,
            },
            Op::SessionEvent(request) => return self.session_event(reply, request),
            Op::RequestReview(request) => HostEffect::RequestReview {
                reply,
                caller,
                request,
            },
            Op::RequestConsult(request) => HostEffect::RequestConsult {
                reply,
                caller,
                request,
            },
            Op::GetDelegation(request) => {
                return self.get_delegation(reply, caller.as_deref(), &request)
            }
            Op::ListDelegations(request) => {
                reply.send(self.list_delegations(caller.as_deref(), &request));
                return None;
            }
            Op::MergePlanSet(request) => HostEffect::MergePlanSet {
                reply,
                caller,
                request,
            },
            Op::MergePlanGet => HostEffect::MergePlanGet { reply, caller },
        })
    }

    /// Every path a write or launch would act in, from the request, the
    /// store and the caller. `None` when any one of them cannot be resolved,
    /// and for reads. `merge_plan_set` acts in the caller's checkout. Git
    /// admin dirs of each target are checked by the gate itself.
    fn write_targets(
        &self,
        operation: &TaskControlOperation,
        caller_task: Option<&str>,
        caller_checkout: Option<&std::path::Path>,
    ) -> Option<Vec<PathBuf>> {
        use TaskControlOperation as Op;
        let worktree = |task_id: &str| self.store().as_ref()?.get(task_id)?.worktree.path.clone();
        let checkout_or_caller =
            |checkout: Option<&PathBuf>| checkout.cloned().or_else(|| worktree(caller_task?));
        match operation {
            Op::Create(request) => Some(vec![request.repository_path.clone()]),
            Op::LaunchSession(request) => Some(vec![worktree(&request.task_id)?]),
            Op::UpdateHandoff(request) => Some(vec![worktree(&request.task_id)?]),
            Op::SessionEvent(request) => Some(vec![worktree(&request.task_id)?]),
            Op::RequestReview(request) => {
                Some(vec![checkout_or_caller(request.checkout.as_ref())?])
            }
            Op::RequestConsult(request) => {
                Some(vec![checkout_or_caller(request.checkout.as_ref())?])
            }
            Op::DelegateTask(request) => {
                let mut targets: Vec<_> = request
                    .checkout
                    .iter()
                    .chain(&request.repo)
                    .cloned()
                    .collect();
                if targets.is_empty() {
                    // The worker's worktree comes from the calling tab's
                    // repository, the folder it works in.
                    targets.push(match caller_checkout {
                        Some(checkout) => checkout.to_path_buf(),
                        None => worktree(caller_task?)?,
                    });
                }
                targets.extend(request.add_dirs.iter().cloned());
                Some(targets)
            }
            Op::MergePlanSet(_) => Some(vec![caller_checkout?.to_path_buf()]),
            Op::PlanLimits
            | Op::ChatList(_)
            | Op::ChatRead(_)
            | Op::HtmlRender(_)
            | Op::List(_)
            | Op::Get(_)
            | Op::GetDelegation(_)
            | Op::ListDelegations(_)
            | Op::MergePlanGet => None,
        }
    }

    fn read(&self, reply: TaskControlReply, query: TaskRead) -> HostEffect {
        let effect = self.authority.reduce(TaskReadCommand {
            reply: reply.id(),
            query,
        });
        HostEffect::Read { reply, effect }
    }

    fn session_event(
        &self,
        reply: TaskControlReply,
        request: TaskSessionEventRequest,
    ) -> Option<HostEffect> {
        // Only turn completion carries a lifecycle edge today; other notify
        // types are acknowledged and dropped.
        if request.event_type != "agent-turn-complete" {
            reply.send(Ok(json!({ "ignored": request.event_type })));
            return None;
        }
        if let Some(turn) = request.acp {
            return Some(HostEffect::AcpTurnEnded {
                reply,
                task_id: request.task_id,
                session_id: request.session_id,
                turn,
            });
        }
        // A worker that reported done goes idle at its prompt; that turn end
        // is not a request for input (S6).
        let reported_done = self.store().as_ref().is_some_and(|store| {
            store.delegations().iter().any(|delegation| {
                delegation.status == DelegationStatus::Completed
                    && matches!(
                        &delegation.child,
                        DelegationChild::TaskSession {
                            task_session_id: Some(session),
                            ..
                        } if *session == request.session_id
                    )
            })
        });
        if reported_done {
            reply.send(Ok(json!({
                "task_id": request.task_id,
                "session_id": request.session_id,
                "waiting_for_input": false,
                "ignored": "the worker reported done",
            })));
            return None;
        }
        Some(HostEffect::TurnEnded {
            reply,
            task_id: request.task_id,
            session_id: request.session_id,
        })
    }

    fn get_delegation(
        &self,
        reply: TaskControlReply,
        caller: Option<&str>,
        request: &GetDelegationRequest,
    ) -> Option<HostEffect> {
        let id = request.delegation_id.trim();
        let found = caller
            .ok_or_else(|| missing_caller_error("delegation_get"))
            .and_then(|_| {
                self.store()
                    .as_ref()
                    .ok_or_else(|| STORE_UNAVAILABLE.into())
            })
            .and_then(|store| {
                store
                    .delegation(id)
                    .ok_or_else(|| format!("delegation {id} does not exist"))
            })
            .and_then(|delegation| {
                let log_exists = |root: &std::path::Path| {
                    let path = delegations::log_path(root, &delegation.delegation_id);
                    path.try_exists().map_err(|error| {
                        format!("inspect delegation log {}: {error}", path.display())
                    })
                };
                let root = if delegation.codex_child().is_some()
                    && self.work_root != self.desktop_root
                    && !log_exists(&self.work_root)?
                    && log_exists(&self.desktop_root)?
                {
                    &self.desktop_root
                } else {
                    &self.work_root
                };
                let record = delegations::delegation_record(delegation, root)?;
                Ok((Box::new(delegation.clone()), record))
            });
        match found {
            Ok((delegation, record)) => Some(HostEffect::DelegationRecord {
                reply,
                delegation,
                record,
            }),
            Err(error) => {
                reply.send(Err(error));
                None
            }
        }
    }

    fn list_delegations(
        &self,
        caller: Option<&str>,
        request: &ListDelegationsRequest,
    ) -> Result<Value, String> {
        let caller = caller.ok_or_else(|| missing_caller_error("delegation_list"))?;
        let store = self
            .store()
            .as_ref()
            .ok_or_else(|| STORE_UNAVAILABLE.to_string())?;
        delegations::delegation_list(
            &store.delegations_for_parent(caller),
            request.status.as_deref(),
        )
    }
}

/// The process's task commands in admission (FIFO) order. The receiver is
/// taken once per process; a later call yields an empty stream.
pub fn command_stream() -> impl Stream<Item = TaskControlEnvelope> + Send + 'static {
    commands(crate::task_mcp::take_command_receiver())
}

type NextCommand =
    Pin<Box<dyn Future<Output = Option<(TaskControlEnvelope, TaskControlReceiver)>> + Send>>;

struct Commands(Option<NextCommand>);

fn next_command(mut receiver: TaskControlReceiver) -> NextCommand {
    Box::pin(async move {
        let envelope = receiver.recv().await?;
        Some((envelope, receiver))
    })
}

fn commands(receiver: Option<TaskControlReceiver>) -> Commands {
    Commands(receiver.map(next_command))
}

impl Stream for Commands {
    type Item = TaskControlEnvelope;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(next) = self.0.as_mut() else {
            return Poll::Ready(None);
        };
        let polled = next.as_mut().poll(cx);
        match polled {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some((envelope, receiver))) => {
                self.0 = Some(next_command(receiver));
                Poll::Ready(Some(envelope))
            }
            Poll::Ready(None) => {
                self.0 = None;
                Poll::Ready(None)
            }
        }
    }
}

#[cfg(test)]
#[path = "task_host_tests.rs"]
mod tests;
