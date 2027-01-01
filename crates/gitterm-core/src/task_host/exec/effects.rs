//! GPUI-free execution of task effects. Process and delivery owners drive the returned effects.
use super::delegate::PendingWorker;
use super::{CallerFacts, DeliverySink, Executor, WorkerTerminals};
use crate::preview::service::{preview_notice, Access, AuthorizedTargets, Class};
use crate::task_host::{task_control_value, HostEffect};
use crate::{task_commands::*, task_mcp::*, task_worktree::*, tasks::*};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub(super) const STORE_UNAVAILABLE: &str = "GitTerm's task store is unavailable";
pub(super) const SHUT_DOWN: &str = "GitTerm's task host has shut down";

/// Work for the adjacent slices or the runtime owner. Replies travel with the
/// effect so accepting a launch never claims that its session already exists.
#[derive(Debug)]
pub enum ExecutorEffect {
    Forward(HostEffect),
    WorkerLaunch {
        reply: TaskControlReply,
        launch: SessionLaunch,
        preset_index: usize,
        delegation_id: String,
        caller_guard: Option<Box<crate::delegation_state::Caller>>,
        response: Value,
    },
    WorkerHandoff {
        session_id: String,
        status: HandoffStatus,
    },
    Run {
        id: String,
        run: crate::codex_runner::CodexRun,
        environment: crate::codex_runner::CodexEnvironment,
    },
}

/// S2 reports its real launch outcome before S1 answers delegate_task.
pub enum WorkerLaunchResult {
    Session(String),
    Queued(usize),
}

pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("task check stopped: {error}"))?
}

/// Check the live workspace grant after filesystem work and before the next
/// side effect. The saved UID must be present for a guarded ACP operation.
pub(super) fn recheck_acp_task_grant(
    callers: &dyn CallerFacts,
    expected: &crate::delegation_state::Caller,
    workspace_uid: Option<&str>,
    repository: &Path,
    add_dirs: &[PathBuf],
) -> Result<(), String> {
    let uid = &expected.tab.session_uid;
    let granted = callers.task_workspace_uid(Some(uid), &expected.tab.workspace, repository)?;
    if workspace_uid.is_none_or(str::is_empty) || granted.as_deref() != workspace_uid {
        return Err("The ACP task workspace grant changed".into());
    }
    check_worker_add_dirs(expected, add_dirs)?;
    if callers.task_caller_guard(Some(uid))?.as_ref() != Some(expected) {
        return Err("The calling GitTerm tab changed during worktree authorization".into());
    }
    Ok(())
}

fn check_worker_add_dirs(
    expected: &crate::delegation_state::Caller,
    add_dirs: &[PathBuf],
) -> Result<(), String> {
    for path in add_dirs {
        if crate::delegations::resolve_add_dir(path, &expected.tab)? != *path {
            return Err(format!(
                "Worker additional directory changed: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(super) struct PendingCreate {
    pub(super) reply: Option<TaskControlReply>,
    pub(super) manual: bool,
    pub(super) caller: Option<String>,
    caller_guard: Option<crate::delegation_state::Caller>,
    pub(super) label: &'static str,
    pub(super) request: PrepareTaskWorktreeRequest,
    pub(super) task_id: String,
    pub(super) workspace_name: String,
    pub(super) title: String,
    pub(super) objective: String,
    pub(super) issue_key: Option<String>,
    pub(super) stopping_boundary: StoppingBoundary,
    pub(super) targets: Vec<PathBuf>,
    pub(super) authorized: AuthorizedTargets,
    pub(super) worktree: Option<PathBuf>,
    pub(super) worker: Option<PendingWorker>,
}
impl PendingCreate {
    fn respond(self, result: Result<Value, String>) {
        if let Some(reply) = self.reply {
            reply.send(result);
        }
    }
}

impl<W: WorkerTerminals, D: DeliverySink> Executor<W, D> {
    pub fn take_effects(&mut self) -> Vec<ExecutorEffect> {
        std::mem::take(&mut self.effects.outbox)
    }

    pub fn worker_launch_finished(
        &mut self,
        delegation_id: &str,
        reply: TaskControlReply,
        mut response: Value,
        result: Result<WorkerLaunchResult, String>,
    ) {
        if !self.continues("worker launch") {
            reply.send(Err(SHUT_DOWN.into()));
            return;
        }
        let (session, position) = match result {
            Ok(WorkerLaunchResult::Session(session)) => (Some(session), None),
            Ok(WorkerLaunchResult::Queued(position)) => (None, Some(position)),
            Err(error) => {
                let message = format!("the worker could not start: {error}");
                if let Err(error) = self.writable_store().and_then(|store| {
                    store
                        .set_delegation_status(
                            delegation_id,
                            DelegationStatus::Failed {
                                message: message.clone(),
                            },
                            &chrono::Utc::now().to_rfc3339(),
                        )
                        .map_err(|error| error.to_string())
                }) {
                    eprintln!("[delegation] {delegation_id}: {error}");
                }
                reply.send(Err(format!(
                    "Created task {} at {}, but {message}",
                    response["task_id"].as_str().unwrap_or_default(),
                    response["worktree_path"].as_str().unwrap_or_default()
                )));
                return;
            }
        };
        response["task_session_id"] = json!(session);
        response["queued"] = json!(position.is_some());
        response["queue_position"] = json!(position);
        response["detail"] = json!(if position.is_some() {
            "The worker is queued until plan limits and concurrency permit it. Do not wait or poll: its report appears as a card in the requesting chat tab, and delegation_get reads it."
        } else {
            "The worker is running in a background tab. Do not wait or poll: its report appears as a card in the requesting chat tab, and delegation_get reads it."
        });
        reply.send(Ok(response));
    }

    pub async fn execute_effect(
        &mut self,
        effect: HostEffect,
        label: &'static str,
    ) -> Vec<ExecutorEffect> {
        match effect {
            HostEffect::PlanLimits { reply } => reply.send(
                serde_json::to_value(self.policy().report)
                    .map_err(|error| format!("cannot encode plan_limits result: {error}")),
            ),
            HostEffect::Read { reply, effect } => {
                let result = (|| match effect.projection? {
                    TaskProjection::List(tasks) => Ok(
                        json!({"tasks":tasks.iter().map(|task| self.task_value(task)).collect::<Result<Vec<_>,_>>()?, "available_presets":self.settings().agent_presets.iter().map(|p| &p.name).collect::<Vec<_>>()}),
                    ),
                    TaskProjection::Get(task) => self.task_value(&task),
                })();
                reply.send(result);
            }
            HostEffect::DelegationRecord { reply, record, .. } => reply.send(Ok(record)),
            HostEffect::Create {
                reply,
                caller,
                request,
            } => self.create(reply, caller, request, label).await,
            HostEffect::UpdateHandoff {
                reply,
                caller,
                request,
            } => {
                let result = self.update_handoff(request, caller.as_deref(), label);
                reply.send(result);
            }
            effect @ HostEffect::TurnEnded { .. } => {
                let HostEffect::TurnEnded {
                    reply,
                    task_id,
                    session_id,
                } = &effect
                else {
                    unreachable!()
                };
                // S2 owns worker live-state changes and aggregate lifecycle signals.
                if self.workers.session_states().iter().any(|s| {
                    s.target.task_id.as_ref() == Some(task_id)
                        && s.target.task_session_id.as_ref() == Some(session_id)
                }) {
                    self.effects.outbox.push(ExecutorEffect::Forward(effect));
                } else {
                    reply.send(self.turn_ended(task_id, session_id, label));
                }
            }
            HostEffect::AcpTurnEnded {
                reply,
                task_id,
                session_id,
                turn,
            } => reply.send(self.acp_worker_turn_ended(&task_id, &session_id, turn)),
            HostEffect::MergePlanSet {
                reply,
                caller,
                request,
            } => reply.send(self.merge_plan_set(caller.as_deref(), request, label)),
            HostEffect::MergePlanGet { reply, caller } => {
                reply.send(self.merge_plan_get(caller.as_deref()))
            }
            HostEffect::RequestReview {
                reply,
                caller,
                request,
            } => {
                self.request_codex_run(
                    reply,
                    caller,
                    super::runs::CodexRequest::Review(request),
                    label,
                )
                .await
            }
            HostEffect::RequestConsult {
                reply,
                caller,
                request,
            } => {
                self.request_codex_run(
                    reply,
                    caller,
                    super::runs::CodexRequest::Consult(request),
                    label,
                )
                .await
            }
            HostEffect::DelegateTask {
                reply,
                caller,
                request,
            } => self.delegate_task(reply, caller, request, label).await,
            HostEffect::HtmlRender {
                reply,
                caller,
                request,
            } => {
                let result = (|| {
                    if !crate::content::html_render::NATIVE_HTML_SUPPORTED {
                        return Err("html_render currently requires GitTerm for macOS; this platform lacks the required native subframe navigation guard".into());
                    }
                    request.validate()?;
                    if !self
                        .callers
                        .chat_sessions()
                        .iter()
                        .any(|chat| Some(chat.target.session_uid.as_str()) == caller.as_deref())
                    {
                        return Err("html_render requires an open local native Claude or ACP chat tab (Pi does not restore conversation history)".into());
                    }
                    serde_json::to_value(crate::chat::html_render::HtmlRenderResult {
                        html_render: request,
                    })
                    .map_err(|error| format!("cannot encode visual reply: {error}"))
                })();
                reply.send(result);
            }
            effect @ HostEffect::LaunchSession { .. } => {
                self.effects.outbox.push(ExecutorEffect::Forward(effect))
            }
        }
        std::mem::take(&mut self.effects.outbox)
    }

    pub(super) fn authorize_write(
        &self,
        label: &'static str,
        targets: &[PathBuf],
    ) -> Result<AuthorizedTargets, String> {
        self.host
            .services()
            .authorize_targets(
                Class {
                    label,
                    access: Access::Write,
                },
                targets,
            )
            .map_err(|denied| denied.notice().to_string())
    }
    pub(super) fn task_worktree(&self, task_id: &str) -> Vec<PathBuf> {
        self.host
            .store()
            .as_ref()
            .and_then(|store| store.get(task_id)?.worktree.path.clone())
            .into_iter()
            .collect()
    }
    pub(super) fn writable_store(&mut self) -> Result<&mut TaskStore, String> {
        if self.effects.shut_down {
            return Err(SHUT_DOWN.into());
        }
        self.drain_store()
    }

    pub(super) fn drain_store(&mut self) -> Result<&mut TaskStore, String> {
        let expected = TaskStore::path_for_config_root(&self.task_store_root);
        if self.host.services().is_preview() {
            self.preview_roots()?
                .scoped(&expected)
                .map_err(|error| format!("task store {}: {error}", expected.display()))?;
        }
        let store = self.host.store_mut().as_mut().ok_or(STORE_UNAVAILABLE)?;
        if store.path() != expected {
            return Err("Live task store differs from locked root".into());
        }
        Ok(store)
    }
    pub(super) fn continues(&self, _stage: &'static str) -> bool {
        !self.effects.shut_down
    }
    pub fn stop_effects(&mut self) {
        self.effects.shut_down = true;
        self.host.shutdown();
        for stop in self.effects.runs.values() {
            stop.stop();
        }
    }
    pub(super) fn mutation_facts(&self) -> TaskMutationFacts {
        TaskMutationFacts {
            sessions: self
                .callers
                .chat_sessions()
                .into_iter()
                .chain(self.workers.session_states())
                .collect(),
            working_sessions: self.workers.working_sessions(),
            ..Default::default()
        }
    }
    fn update_handoff(
        &mut self,
        request: UpdateTaskHandoffRequest,
        caller: Option<&str>,
        label: &'static str,
    ) -> Result<serde_json::Value, String> {
        self.authorize_write(label, &self.task_worktree(&request.task_id))?;
        if !self.host.services().is_preview() {
            self.host.require_issued_caller(caller, label)?;
        }
        let facts = self.mutation_facts();
        let timestamp = chrono::Utc::now().to_rfc3339();
        let task_id = request.task_id.clone();
        let mutation = TaskMutation::UpdateHandoff(HandoffUpdate {
            task_id: request.task_id,
            summary: request.summary,
            decisions: request.decisions,
            next_steps: request.next_steps,
            blockers: request.blockers,
            session_id: request.session_id,
            caller: caller.map(str::to_string),
            status: request.status.unwrap_or_default(),
            timestamp: timestamp.clone(),
        });
        let TaskMutationAction::PersistHandoff {
            handoff,
            status,
            hosted_session,
            ..
        } = self.reduce(mutation, &facts)?
        else {
            return Err("task_update_handoff: the reducer did not persist a handoff".into());
        };
        let guarded = self.terminals.uses_worker_guard()
            && hosted_session
                .as_ref()
                .is_some_and(|session| self.workers.launched.contains_key(session));
        let worker_report = match status {
            HandoffStatus::Done => Some(crate::tasks::WorkerReportStatus::Done),
            HandoffStatus::Blocked => Some(crate::tasks::WorkerReportStatus::Blocked),
            HandoffStatus::Progress => None,
        };
        if let (Some(report), Some(session), Some(delegation)) = (
            worker_report,
            hosted_session.as_deref(),
            hosted_session
                .as_ref()
                .and_then(|session| self.workers.launched.get(session))
                .filter(|worker| worker.managed_acp)
                .and_then(|worker| worker.guarding_delegation.clone()),
        ) {
            let store = self.writable_store()?;
            let row = store
                .delegation(&delegation)
                .ok_or("ACP delegation disappeared")?;
            if !row.status.is_active() || row.result.is_some() {
                return Err("The ACP delegation is already settled".into());
            }
            let mut completion = store
                .acp_worker_completion(&task_id, session)
                .cloned()
                .unwrap_or_default();
            if completion.report.is_some() || completion.end.is_some() {
                return Err("This ACP worker already submitted its final handoff".into());
            }
            let mut handoff = handoff;
            handoff.updated_by_session_id = Some(session.to_owned());
            completion.report = Some(WorkerReport {
                status: report,
                handoff,
            });
            store
                .save_acp_worker_completion(&task_id, session, completion, None, &timestamp)
                .map_err(|error| error.to_string())?;
            let task = store
                .get(&task_id)
                .cloned()
                .ok_or("ACP worker task disappeared")?;
            let mut value = self.task_value(&task)?;
            value["handoff_status"] = json!(status.label());
            value["delegation_id"] = json!(delegation);
            value["delegation_status"] = json!("running");
            value["detail"] = json!(
                "Handoff saved. GitTerm will deliver it when this turn ends and the worker closes."
            );
            return Ok(value);
        }
        let store = self.writable_store()?;
        let report_to = match (guarded, worker_report, hosted_session.as_deref()) {
            (true, Some(report), Some(session)) => crate::delegations::record_agent_worker_report(
                store, &task_id, handoff, report, session, &timestamp,
            )?,
            _ => crate::delegations::record_handoff(
                store,
                &task_id,
                handoff,
                status,
                hosted_session.as_deref(),
                &timestamp,
            )?,
        };
        let delegation_status = report_to.as_deref().and_then(|delegation_id| {
            store
                .delegation(delegation_id)
                .map(|delegation| delegation.status.label())
        });
        if let Some(delegation_id) = report_to.as_ref().filter(|_| !guarded) {
            // Iced's worker_reported: the task mirrors the worker's report.
            let lifecycle = if status == HandoffStatus::Done {
                TaskLifecycle::Completed
            } else {
                TaskLifecycle::WaitingForInput
            };
            if let Err(error) = store.record_lifecycle_signal(
                &task_id,
                lifecycle,
                None,
                &chrono::Utc::now().to_rfc3339(),
            ) {
                eprintln!("[delegation] {delegation_id}: task lifecycle not updated: {error}");
            }
        }
        let task = store
            .get(&task_id)
            .cloned()
            .ok_or_else(|| format!("Task {task_id} disappeared after updating its handoff"))?;
        if let Some(session_id) = hosted_session {
            if status == HandoffStatus::Progress {
                if let Some(worker) = self.workers.launched.get_mut(&session_id) {
                    worker.prompt = Default::default();
                }
            }
            self.effects
                .outbox
                .push(ExecutorEffect::WorkerHandoff { session_id, status });
        }
        if status != HandoffStatus::Progress {
            if let Some(id) = &report_to {
                self.request_finished_prs(id);
            }
        }
        let mut value = self.task_value(&task)?;
        value["handoff_status"] = serde_json::Value::String(status.label().to_string());
        value["delegation_id"] = report_to
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null);
        value["delegation_status"] = delegation_status
            .map(|label| serde_json::Value::String(label.to_string()))
            .unwrap_or(serde_json::Value::Null);
        if status != HandoffStatus::Progress && value["delegation_id"].is_null() {
            value["detail"] = serde_json::Value::String(
                "No worker delegation is open on this task, so nobody was notified; the handoff \
                 is saved on the task."
                    .to_string(),
            );
        }
        Ok(value)
    }

    fn acp_worker_turn_ended(
        &mut self,
        task: &str,
        session: &str,
        turn: AcpWorkerTurn,
    ) -> Result<Value, String> {
        let worker = self
            .workers
            .launched
            .get(session)
            .filter(|worker| worker.task_id == task && !worker.exited)
            .ok_or("ACP notify does not name an open managed worker session")?;
        if worker.acp_keep_open {
            return Ok(json!({"acp_action": AcpWorkerAction::KeepOpen}));
        }
        if !worker.managed_acp {
            return Err("ACP notify does not name an open managed worker session".into());
        }
        let delegation = worker
            .guarding_delegation
            .clone()
            .ok_or("ACP delegation missing")?;
        let store = self.writable_store()?;
        let row = store
            .delegation(&delegation)
            .ok_or("ACP delegation disappeared")?;
        if row.status == DelegationStatus::Cancelled {
            // Stop tracking hands the terminal back to the user.
            self.workers.terminal_turn_ended(task, session);
            self.apply_worker_session_signal(task, None)?;
            let worker = self.workers.launched.get_mut(session).unwrap();
            worker.managed_acp = false;
            worker.acp_keep_open = true;
            return Ok(json!({"acp_action": AcpWorkerAction::KeepOpen}));
        }
        if !row.status.is_active() || row.result.is_some() {
            return Ok(json!({"acp_action": AcpWorkerAction::Close}));
        }
        let completion = store.acp_worker_completion(task, session);
        // A lost response must replay the initial turn's action even if
        // the worker submitted a handoff in the meantime.
        if !turn.after_report_prompt
            && completion.is_some_and(|completion| completion.report_prompt_requested)
        {
            return Ok(json!({"acp_action": AcpWorkerAction::Report}));
        }
        if completion.is_some_and(|completion| completion.end.is_some()) {
            return Ok(json!({"acp_action": AcpWorkerAction::Close}));
        }
        let mut completion = completion.cloned().unwrap_or_default();
        let action = if completion.report.is_none()
            && turn.end.status == crate::chat::types::TurnStatus::Completed
            && !turn.after_report_prompt
        {
            completion.report_prompt_requested = true;
            AcpWorkerAction::Report
        } else {
            completion.end = Some(turn.end);
            AcpWorkerAction::Close
        };
        let close_delegation = completion.end.is_some().then_some(delegation.as_str());
        store
            .save_acp_worker_completion(
                task,
                session,
                completion,
                close_delegation,
                &chrono::Utc::now().to_rfc3339(),
            )
            .map_err(|error| error.to_string())?;
        Ok(json!({"acp_action": action}))
    }

    pub(super) fn begin_create(
        &mut self,
        reply: TaskControlReply,
        caller: Option<String>,
        request: CreateTaskRequest,
        label: &'static str,
    ) -> Result<PendingCreate, String> {
        self.authorize_write(label, std::slice::from_ref(&request.repository_path))?;
        if !self.host.services().is_preview() {
            self.host.require_issued_caller(caller.as_deref(), label)?;
        }
        let input = TaskCreate {
            title: request.title,
            objective: request.objective,
            repository_path: request.repository_path,
            workspace_name: request.workspace_name,
            issue_key: request.issue_key,
            base_reference: request.base_reference,
            stopping_boundary: crate::task_host::stopping_boundary_from_control(
                request.stopping_boundary,
            ),
            origin: TaskCreateOrigin::Control,
        };
        self.begin_create_input(Some(reply), caller, input, label)
    }

    fn begin_create_input(
        &mut self,
        reply: Option<TaskControlReply>,
        caller: Option<String>,
        input: TaskCreate,
        label: &'static str,
    ) -> Result<PendingCreate, String> {
        let manual = input.origin == TaskCreateOrigin::Form;
        let mutation = TaskMutation::Create(input);
        let TaskMutationAction::PrepareTask(input) = self.reduce(mutation, &Default::default())?
        else {
            return Err("task_create: the reducer did not prepare a task".into());
        };
        let original_repository_path = input.repository_path.clone();
        let assembled = crate::task_host::assemble_task_create(
            self.host.store().as_ref(),
            input,
            |repository_path| {
                if self.host.services().is_preview() {
                    self.fixture_worktree_root(repository_path, label)
                } else {
                    crate::task_host::create::resolve_task_worktree_root(
                        self.host.desktop_root(),
                        &self.default_worktree_root,
                    )
                }
            },
        )?;
        let targets = vec![
            original_repository_path,
            assembled.workspace_dir.clone(),
            assembled.request.worktree_root.clone(),
        ];
        let authorized = self.authorize_write(label, &targets)?;
        let caller_guard = self.callers.task_caller_guard(caller.as_deref())?;
        Ok(PendingCreate {
            reply,
            manual,
            caller,
            caller_guard,
            label,
            task_id: assembled.task_id,
            workspace_name: assembled.workspace_name,
            title: assembled.title,
            objective: assembled.objective,
            issue_key: assembled.issue_key,
            stopping_boundary: assembled.stopping_boundary,
            request: assembled.request,
            targets,
            authorized,
            worktree: None,
            worker: None,
        })
    }

    /// `<fixture>/worktrees` for the fixture holding `repository`. Git
    /// refuses a worktree root inside the source checkout, so a fixture
    /// whose root is the repository itself fails preparation.
    fn fixture_worktree_root(
        &self,
        repository: &Path,
        label: &'static str,
    ) -> Result<PathBuf, String> {
        let actual = std::fs::canonicalize(repository)
            .map_err(|error| format!("{}: {error}", repository.display()))?;
        self.effects
            .fixtures
            .iter()
            .find(|fixture| actual.starts_with(fixture))
            .map(|fixture| fixture.join("worktrees"))
            .ok_or_else(|| preview_notice(label))
    }

    /// Iced's `TaskMetadataResolved` arm: recheck, authorize the resolved
    /// repository and worktree, save the preparing record, then prepare.
    pub(super) async fn resolve_create(&mut self, mut pending: PendingCreate) {
        let request = pending.request.clone();
        let callers = self.callers.clone();
        let caller = pending.caller.clone();
        let name = pending.workspace_name.clone();
        let expected = pending.caller_guard.clone();
        let extra_dirs = pending
            .worker
            .as_ref()
            .map(|worker| worker.options.add_dirs.clone())
            .unwrap_or_default();
        let resolved = blocking(move || {
            let resolved =
                resolve_task_preparation_blocking(&request).map_err(|error| error.to_string())?;
            let workspace_uid = callers.task_workspace_uid(
                caller.as_deref(),
                &name,
                &resolved.repository.top_level,
            )?;
            if let Some(expected) = &expected {
                if workspace_uid.as_deref().is_none_or(str::is_empty) {
                    return Err("Missing ACP task workspace grant".into());
                }
                check_worker_add_dirs(expected, &extra_dirs)?;
            }
            Ok((resolved, workspace_uid))
        })
        .await;
        let repository = resolved
            .as_ref()
            .ok()
            .map(|(resolved, _)| resolved.repository.clone());
        let workspace_uid = resolved.as_ref().ok().and_then(|(_, uid)| uid.clone());
        if let Err(error) = self.save_preparing(&mut pending, resolved) {
            if let Some(worker) = &pending.worker {
                self.cancel_worker_preparation(worker.authority());
            }
            pending.respond(Err(error));
            return;
        }
        let request = pending.request.clone();
        let callers = self.callers.clone();
        let guard = pending.caller_guard.clone();
        let add_dirs = pending
            .worker
            .as_ref()
            .map(|worker| worker.options.add_dirs.clone())
            .unwrap_or_default();
        let services = self.host.services().clone();
        let authorized = pending.authorized.clone();
        let prepared = blocking(move || {
            let repository = repository.as_ref().ok_or("missing saved task repository")?;
            let recheck = || {
                services
                    .recheck(&authorized)
                    .map_err(|denied| denied.notice().to_string())?;
                if let Some(expected) = &guard {
                    recheck_acp_task_grant(
                        callers.as_ref(),
                        expected,
                        workspace_uid.as_deref(),
                        &repository.top_level,
                        &add_dirs,
                    )?;
                }
                Ok::<(), String>(())
            };
            prepare_task_worktree_for_repository_blocking(&request, repository, recheck)
                .map_err(|error| error.to_string())
        })
        .await;
        self.create_prepared(pending, prepared);
    }

    fn save_preparing(
        &mut self,
        pending: &mut PendingCreate,
        resolved: Result<(ResolvedTaskPreparation, Option<String>), String>,
    ) -> Result<(), String> {
        use crate::tasks::{
            ExecutorTarget, IssueProvider, IssueReference, NewTaskRecord, TaskCreator,
            TaskCreatorKind, TaskWorktree, TaskWorktreeState, WorkspaceIdentity,
            WorkspaceLocationIdentity,
        };
        self.host
            .services()
            .recheck(&pending.authorized)
            .map_err(|denied| denied.notice().to_string())?;
        // A worker's authority holds before anything is saved.
        if let Some(worker) = pending.worker.take() {
            let checked = self.check_worker(&worker);
            pending.worker = Some(worker);
            checked?;
        }
        let (resolved, workspace_uid) = resolved?;
        if pending.caller_guard.is_some() && workspace_uid.as_deref().is_none_or(str::is_empty) {
            return Err("Missing ACP task workspace grant".into());
        }
        if self.callers.task_caller_guard(pending.caller.as_deref())? != pending.caller_guard {
            return Err("The calling GitTerm tab changed before task creation".into());
        }
        pending.targets.push(resolved.repository.top_level.clone());
        pending.targets.push(resolved.proposal.path.clone());
        pending.authorized = self.authorize_write(pending.label, &pending.targets)?;
        let timestamp = chrono::Utc::now().to_rfc3339();
        let mut record = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: pending.task_id.clone(),
                title: pending.title.clone(),
                objective: pending.objective.clone(),
                workspace: WorkspaceIdentity {
                    name: pending.caller_guard.as_ref().map_or_else(
                        || pending.workspace_name.clone(),
                        |caller| caller.tab.workspace.clone(),
                    ),
                    location: WorkspaceLocationIdentity::Local {
                        directory: resolved.repository.top_level.clone(),
                    },
                },
                repository: resolved.repository.identity.clone(),
                issue: pending.issue_key.as_ref().map(|key| IssueReference {
                    provider: IssueProvider::Linear,
                    key: key.clone(),
                    url: None,
                }),
                base: resolved.base.clone(),
                branch: resolved.proposal.branch.clone(),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: pending.stopping_boundary,
            },
            timestamp.clone(),
        );
        record.workspace_uid = workspace_uid;
        record.created_by = Some(TaskCreator {
            kind: if pending.manual {
                TaskCreatorKind::Manual
            } else {
                TaskCreatorKind::Coordinator
            },
            session_id: pending.caller.clone(),
            harness_label: None,
            created_at: timestamp,
        });
        record.lifecycle = TaskLifecycle::Preparing;
        record.worktree = TaskWorktree {
            state: TaskWorktreeState::Preparing,
            path: None,
        };
        let mutation = TaskMutation::InsertPreparing {
            record: Box::new(record),
        };
        let TaskMutationAction::PersistPreparing { record } =
            self.reduce(mutation, &Default::default())?
        else {
            return Err("task_create: the reducer did not persist the task".into());
        };
        self.writable_store()?
            .insert(*record)
            .map_err(|error| error.to_string())?;
        self.effects.own_tasks.insert(pending.task_id.clone());
        if let Some(worker) = pending.worker.take() {
            let bound = self.bind_worker(&worker, &pending.task_id, &resolved);
            pending.worker = Some(worker);
            bound?;
        }
        pending.worktree = Some(resolved.proposal.path);
        Ok(())
    }

    /// Iced's `TaskWorktreePrepared` arm, after the targets' recheck: a
    /// target that no longer resolves as authorized fails the task with the
    /// notice, and its path is left alone.
    fn create_prepared(
        &mut self,
        mut pending: PendingCreate,
        prepared: Result<PreparedTaskWorktree, String>,
    ) {
        let authority = self
            .host
            .services()
            .recheck(&pending.authorized)
            .map_err(|denied| denied.notice().to_string())
            .and_then(|()| {
                if self.callers.task_caller_guard(pending.caller.as_deref())?
                    != pending.caller_guard
                {
                    return Err(
                        "The calling GitTerm tab changed before saving the prepared task".into(),
                    );
                }
                Ok(())
            });
        let prepared = match authority {
            Ok(()) => {
                if let Some(worker) = pending.worker.take() {
                    return self.worker_prepared(pending, worker, prepared);
                }
                prepared
            }
            Err(error) => {
                if let Some(worker) = pending.worker.take() {
                    self.cancel_worker_preparation(worker.authority());
                }
                Err(error)
            }
        };
        let cleanup_path = pending.worktree.clone();
        let facts = TaskMutationFacts {
            existing_paths: cleanup_path
                .iter()
                .filter(|path| path.exists())
                .cloned()
                .collect(),
            ..Default::default()
        };
        let mutation = TaskMutation::PreparationCompleted {
            task_id: pending.task_id.clone(),
            result: prepared.map(Into::into),
            cleanup_path,
        };
        let now = chrono::Utc::now().to_rfc3339();
        let result = match self.reduce(mutation, &facts) {
            Ok(TaskMutationAction::PersistPreparation { prepared, .. }) => self
                .writable_store()
                .and_then(|store| {
                    store
                        .complete_worktree_preparation(&pending.task_id, prepared, &now)
                        .map_err(|error| error.to_string())?;
                    store.get(&pending.task_id).cloned().ok_or_else(|| {
                        format!(
                            "Task {} disappeared after worktree preparation",
                            pending.task_id
                        )
                    })
                })
                .and_then(|task| self.task_value(&task)),
            Ok(TaskMutationAction::PersistWorkerPreparationFailure {
                error,
                cleanup_path,
                ..
            }) => {
                let saved = self.writable_store().and_then(|store| {
                    store
                        .fail_worktree_preparation(
                            &pending.task_id,
                            error.clone(),
                            cleanup_path,
                            &now,
                        )
                        .map_err(|error| error.to_string())
                });
                if let Err(store_error) = saved {
                    eprintln!("GitTerm GPUI could not save the failed task: {store_error}");
                }
                Err(error)
            }
            Ok(_) => Err("task_create: the reducer did not settle the preparation".into()),
            Err(error) => Err(error),
        };
        pending.respond(result);
    }

    pub(super) fn reduce(
        &mut self,
        mutation: TaskMutation,
        facts: &TaskMutationFacts,
    ) -> Result<TaskMutationAction, String> {
        let id = match &mutation {
            TaskMutation::CheckWorkerPreparation { id }
            | TaskMutation::BindWorkerPreparation { id, .. }
            | TaskMutation::ReuseWorkerCheckout { id, .. }
            | TaskMutation::WorkerCheckoutReuseSaved { id, .. }
            | TaskMutation::WorkerPrepared { id, .. }
            | TaskMutation::WorkerPreparationSaved { id, .. } => Some(*id),
            _ => None,
        };
        if let Some(id) = id {
            if let Some(expected) = self.effects.worker_callers.get(&id) {
                if self.callers.caller(&expected.tab.session_uid).ok().as_ref() != Some(expected) {
                    self.cancel_worker_preparation(id);
                    return Err("The calling GitTerm tab changed while the checkout was checked; request the delegation again".into());
                }
            }
        }
        self.host
            .reduce_mutation(
                TaskMutationCommand {
                    reply: None,
                    mutation,
                },
                facts,
            )
            .action
    }

    async fn create(
        &mut self,
        reply: TaskControlReply,
        caller: Option<String>,
        request: CreateTaskRequest,
        label: &'static str,
    ) {
        match self.begin_create(reply.clone(), caller, request, label) {
            Ok(pending) => self.resolve_create(pending).await,
            Err(error) => reply.send(Err(error)),
        }
    }
    fn turn_ended(
        &mut self,
        task_id: &str,
        session_id: &str,
        label: &'static str,
    ) -> Result<Value, String> {
        if !self.host.services().is_preview() {
            return Err("notify does not name an open Live worker session".into());
        }
        self.authorize_write(label, &self.task_worktree(task_id))?;
        let hosted = self.callers.chat_sessions().iter().any(|s| {
            s.target.task_id.as_deref() == Some(task_id)
                && s.target.task_session_id.as_deref() == Some(session_id)
        });
        if hosted {
            let store = self.writable_store()?;
            if !store.worker_session_is_final(task_id, Some(session_id)) {
                store
                    .record_lifecycle_signal(
                        task_id,
                        TaskLifecycle::WaitingForInput,
                        None,
                        &chrono::Utc::now().to_rfc3339(),
                    )
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(json!({"task_id":task_id,"session_id":session_id,"waiting_for_input":hosted}))
    }
    /// Task bindings come from stored sessions and live targets. An open
    /// session without an id cannot be attributed to a task by these seams.
    pub(super) fn task_value(&self, task: &TaskRecord) -> Result<Value, String> {
        let live = self.mutation_facts().sessions;
        let sessions = self
            .callers
            .open_sessions()
            .into_iter()
            .filter(|open| {
                open.session_id.as_ref().is_some_and(|id| {
                    task.sessions
                        .iter()
                        .any(|saved| &saved.task_session_id == id)
                        || live.iter().any(|state| {
                            state.target.task_id.as_deref() == Some(task.task_id.as_str())
                                && state.target.task_session_id.as_ref() == Some(id)
                        })
                })
            })
            .collect::<Vec<_>>();
        task_control_value(task, &sessions)
    }
    pub(super) fn preview_roots(&self) -> Result<&crate::preview::Preview, String> {
        let roots = self
            .effects
            .preview
            .as_deref()
            .ok_or("preview executor has no scoped state root")?;
        if roots.root() != self.host.services().state_root() {
            return Err("preview executor state root differs from service root".into());
        }
        Ok(roots)
    }
    pub(super) fn saved_workspaces(
        &self,
    ) -> Result<Vec<crate::workspace_config::WorkspaceConfig>, String> {
        self.callers
            .workspace_document()
            .ok_or_else(|| "workspace catalog unavailable".to_owned())?
            .map(|file| file.workspaces.clone())
    }
    fn caller_conversation(
        &self,
        tool: &str,
        caller: Option<&str>,
    ) -> Result<(String, Vec<crate::chat_facts::ChildLink>), String> {
        let uid = caller.ok_or_else(|| missing_plan_caller_error(tool))?;
        let callers = self.callers.open_chat_callers();
        let caller = callers
            .iter()
            .find(|caller| caller.tab.session_uid == uid)
            .cloned()
            .map_or_else(|| self.callers.caller(uid), Ok)?;
        let conversation = caller.tab.chat_session_id.ok_or_else(|| {
            format!(
                "{tool}: this tab has no conversation id yet; call it again after your first reply"
            )
        })?;
        let file = self
            .callers
            .workspace_document()
            .ok_or("workspace catalog unavailable")??;
        let mut uids = file
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .filter_map(|tab| Some((tab.session_uid.clone()?, tab.chat_session_id.clone()?)))
            .collect::<std::collections::HashMap<_, _>>();
        for caller in callers {
            if let Some(chat) = caller.tab.chat_session_id {
                uids.insert(caller.tab.session_uid, chat);
            }
        }
        let links = self
            .host
            .store()
            .as_ref()
            .map(|store| {
                for delegation in store.delegations() {
                    if let Some(chat) = &delegation.parent.chat_session_id {
                        uids.entry(delegation.parent.session_uid.clone())
                            .or_insert_with(|| chat.clone());
                    }
                }
                crate::chat_facts::runtime::store_links(store.delegations(), store.tasks(), &uids)
            })
            .unwrap_or_default();
        Ok((conversation, links))
    }
    fn merge_plan_set(
        &mut self,
        caller: Option<&str>,
        request: MergePlanSetRequest,
        label: &'static str,
    ) -> Result<Value, String> {
        use crate::merge_plan::{self, MergePlan};
        let targets = caller
            .and_then(|uid| self.callers.caller(uid).ok())
            .map(|c| c.tab.cwd)
            .into_iter()
            .collect::<Vec<_>>();
        self.authorize_write(label, &targets)?;
        let (conversation, links) = self.caller_conversation("merge_plan_set", caller)?;
        let live_prs = self.effects.prs.clone();
        let _pr_serial = live_prs
            .as_ref()
            .map(|p| p.serial.lock().map_err(|_| "PR watch lock poisoned"))
            .transpose()?;
        let config = self.host.work_root();
        let root = facts_root(&crate::chat_facts::facts_dir(config), &links, &conversation).1;
        let entries = merge_plan::validate_entries(request.entries)?;
        let dir = merge_plan::plans_dir(config);
        let mut plan = merge_plan::load_plans(&dir)
            .remove(&root)
            .unwrap_or_else(|| MergePlan {
                root_chat_id: root.clone(),
                ..Default::default()
            });
        let kept = plan.replace_entries(
            entries,
            &chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        if self.host.services().is_preview() {
            let roots = self.preview_roots()?;
            roots
                .create_private_dir(&dir)
                .map_err(|error| format!("the merge plan was not saved: {error}"))?;
            roots
                .scoped(&merge_plan::plan_path(&dir, &root)?)
                .map_err(|error| format!("the merge plan was not saved: {error}"))?;
        }
        merge_plan::write_plan(&dir, &plan)
            .map_err(|error| format!("the merge plan was not saved: {error}"))?;
        if let Some(prs) = &live_prs {
            prs.wake();
        }
        let mut value = live_prs
            .as_ref()
            .map(|p| p.merge_plan(&conversation, &links))
            .unwrap_or_else(|| merge_plan_value(config, &links, &conversation));
        value["kept_holds"] = json!(kept.iter().map(|key| key.label()).collect::<Vec<_>>());
        Ok(value)
    }
    pub(super) fn request_finished_prs(&self, id: &str) {
        if let (Some(prs), Some(store)) = (&self.effects.prs, self.host.store().as_ref()) {
            prs.task_finished(store, id);
        }
    }
    /// The agent-owned watcher supplies the same live overlay as the desktop.
    fn merge_plan_get(&self, caller: Option<&str>) -> Result<Value, String> {
        let (conversation, links) = self.caller_conversation("merge_plan_get", caller)?;
        if let Some(prs) = &self.effects.prs {
            return Ok(prs.merge_plan(&conversation, &links));
        }
        Ok(merge_plan_value(
            self.host.work_root(),
            &links,
            &conversation,
        ))
    }
}
fn facts_root(
    dir: &Path,
    links: &[crate::chat_facts::ChildLink],
    conversation: &str,
) -> (Vec<crate::chats::ChatIndexEntry>, String) {
    let mut index =
        crate::chat_facts::saved_facts_index(dir, links, |message| eprintln!("{message}"));
    crate::chat_facts::resolve_tree(&mut index, links);
    let root = crate::chat_facts::root_chat_of(&index, conversation, || links.to_vec());
    (index, root)
}
fn merge_plan_value(
    config: &Path,
    links: &[crate::chat_facts::ChildLink],
    conversation: &str,
) -> Value {
    use crate::{chat_facts, merge_plan, prs};
    let dir = chat_facts::facts_dir(config);
    let (index, root) = facts_root(&dir, links, conversation);
    let plans = merge_plan::load_plans(&merge_plan::plans_dir(config));
    let watch = prs::WatchFile::load(&prs::WatchFile::path_in(config));
    let saved =
        chat_facts::load_root_prs(&dir, &index, links, &root, |message| eprintln!("{message}"));
    prs::merge_plan_value(
        &root,
        plans.get(&root),
        &watch,
        chat_facts::root_prs(&index, &root, &saved),
    )
}
