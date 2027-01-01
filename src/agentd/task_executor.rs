//! Agent runtime for the shared executor. All ingress, progress and ticks are
//! serialized by the owner; headless subprocesses run outside its mutex.
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    time::Instant,
};

use futures_util::FutureExt as _;
use gitterm_core::{
    codex_runner::{CodexRunEvent, CodexStop},
    preview::service::classify_operation,
    settings::DesktopSettings,
    task_commands::{
        SessionLaunch, TaskConversationFact, TaskLaunchOrigin, TaskMutation, TaskMutationAction,
        TaskMutationCommand,
    },
    task_host::{
        exec::{
            effects::{ExecutorEffect, WorkerLaunchResult},
            launch::{LaunchContext, Started},
            runs::Outcome,
            WorkerTerminals,
        },
        HostEffect,
    },
    task_mcp::{TaskControlEnvelope, TaskMcpConnection},
    tasks::{HandoffStatus, TaskLifecycle},
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::{
    protocol::v6::{ChatState, HostActionRequest},
    task_host::AgentExecutor,
};

pub(super) enum ActionResult {
    Ready(Value),
    GuardStops(Vec<gitterm_core::task_host::exec::GuardStopReply>),
}

impl ActionResult {
    pub(super) async fn reply(result: Result<Self, String>) -> Result<Value, String> {
        match result? {
            Self::Ready(value) => Ok(value),
            Self::GuardStops(stops) => {
                for mut stop in stops {
                    stop.wait_for(Option::is_some)
                        .await
                        .map_err(|_| "task driver stopped before worker shutdown completed")?
                        .clone()
                        .expect("completed stop")?;
                }
                Ok(json!({"ok":true}))
            }
        }
    }
}

pub(super) type ActionReply = oneshot::Sender<Result<Value, String>>;
pub(super) enum ActionRequest {
    Host(
        HostActionRequest,
        Option<Box<TaskConversationFact>>,
        ActionReply,
    ),
    #[cfg(target_os = "macos")]
    ArchiveOldWorkers(oneshot::Sender<Result<usize, super::task_panel::AutomaticArchiveError>>),
}
pub(super) struct LaunchInputs {
    root: PathBuf,
    home: PathBuf,
    task_env: Vec<(String, String)>,
    all_env: Vec<(String, String)>,
    notify: String,
    task_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    browser_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl LaunchInputs {
    pub fn new(
        root: &Path,
        connection: &TaskMcpConnection,
        browser: &gitterm_browser::browser_mcp::BrowserMcpConnection,
        task_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
        browser_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Self, String> {
        let home = dirs::home_dir().ok_or("worker launch requires a home directory")?;
        let task_env: Vec<_> = connection.terminal_environment(None).into();
        let mut all_env = task_env.clone();
        all_env.extend(browser.terminal_environment(None));
        Ok(Self {
            root: root.into(),
            home,
            task_env,
            all_env,
            notify: connection.notify_endpoint(),
            task_ready,
            browser_ready,
        })
    }
    fn workers_available(&self) -> bool {
        self.task_ready.load(std::sync::atomic::Ordering::Acquire)
    }
    fn settings(&self) -> Result<DesktopSettings, String> {
        read_settings(&self.root)
    }

    fn context<'a>(
        &'a self,
        settings: &'a DesktopSettings,
        caller: Option<&'a str>,
        runs: usize,
    ) -> LaunchContext<'a> {
        LaunchContext {
            settings,
            env: if self
                .browser_ready
                .load(std::sync::atomic::Ordering::Acquire)
            {
                &self.all_env
            } else {
                &self.task_env
            },
            notify_endpoint: &self.notify,
            home: &self.home,
            caller,
            codex_runs: runs,
            configure_browser: gitterm_browser::browser_mcp::configure_browser_command,
        }
    }
}

pub(super) enum RunEvent {
    Progress(String, CodexRunEvent),
    Finished(String, Outcome),
    Panicked(String),
}
struct Run {
    stop: Option<CodexStop>,
    task: tokio::task::JoinHandle<()>,
}
pub(super) struct Runs {
    activity: super::lifecycle::Activity,
    jobs: HashMap<String, Run>,
    sender: mpsc::UnboundedSender<RunEvent>,
    pub events: mpsc::UnboundedReceiver<RunEvent>,
}
impl Runs {
    pub(super) fn new(activity: super::lifecycle::Activity) -> Self {
        let (sender, events) = mpsc::unbounded_channel();
        Self {
            activity,
            jobs: HashMap::new(),
            sender,
            events,
        }
    }

    async fn drive(
        &mut self,
        exec: &mut AgentExecutor,
        effects: Vec<ExecutorEffect>,
        inputs: &LaunchInputs,
        caller: Option<&str>,
    ) {
        let mut effects: VecDeque<_> = effects.into();
        while let Some(effect) = effects.pop_front() {
            match effect {
                ExecutorEffect::Forward(HostEffect::LaunchSession { reply, launch }) => {
                    let result = match inputs.settings() {
                        Ok(settings) => exec
                            .launch_worker(
                                &launch,
                                &inputs.context(&settings, caller, self.jobs.len()),
                            )
                            .await
                            .map(started_value),
                        Err(error) => Err(error),
                    };
                    reply.send(result);
                }
                ExecutorEffect::Forward(HostEffect::TurnEnded {
                    reply,
                    task_id,
                    session_id,
                }) => {
                    let result = if exec.workers.terminal_turn_ended(&task_id, &session_id) {
                        exec.apply_worker_session_signal(&task_id, None)
                            .map(|()| json!({"task_id":task_id,"session_id":session_id,"waiting_for_input":true}))
                    } else {
                        Err("notify does not name an open Live worker session".into())
                    };
                    reply.send(result);
                }
                ExecutorEffect::Forward(_) => unreachable!("S1 forwards only launch and turn end"),
                ExecutorEffect::WorkerLaunch {
                    reply,
                    launch,
                    delegation_id,
                    caller_guard,
                    response,
                    ..
                } => {
                    // S1 captured/rechecked the caller before publishing this launch.
                    let caller = exec
                        .host
                        .store()
                        .as_ref()
                        .and_then(|store| store.delegation(&delegation_id))
                        .map(|delegation| delegation.parent.session_uid.clone());
                    let result = match inputs.settings() {
                        Ok(settings) => exec
                            .launch_delegated_worker(
                                &launch,
                                &inputs.context(&settings, caller.as_deref(), self.jobs.len()),
                                caller_guard.as_deref(),
                            )
                            .await
                            .and_then(|started| match started {
                                Started::Queued(position) => {
                                    Ok(WorkerLaunchResult::Queued(position))
                                }
                                Started::Session(value) => value["session_id"]
                                    .as_str()
                                    .map(|id| WorkerLaunchResult::Session(id.into()))
                                    .ok_or("worker launch returned no session id".into()),
                            }),
                        Err(error) => Err(error),
                    };
                    exec.worker_launch_finished(&delegation_id, reply, response, result);
                }
                ExecutorEffect::WorkerHandoff { session_id, status } => {
                    if status != HandoffStatus::Progress {
                        exec.workers
                            .accept_worker_report(&session_id, status == HandoffStatus::Done);
                    }
                }
                ExecutorEffect::Run {
                    id,
                    run,
                    environment,
                } => {
                    let sender = self.sender.clone();
                    let run_id = id.clone();
                    let stop = environment.stop.clone();
                    let task = tokio::spawn(async move {
                        let (progress, mut events) = mpsc::unbounded_channel();
                        let future = std::panic::AssertUnwindSafe(AgentExecutor::run_codex(
                            run,
                            environment,
                            progress,
                        ))
                        .catch_unwind();
                        tokio::pin!(future);
                        let outcome = loop {
                            tokio::select! {
                                biased;
                                Some(event) = events.recv() => { let _ = sender.send(RunEvent::Progress(run_id.clone(), event)); }
                                outcome = &mut future => break outcome,
                            }
                        };
                        while let Ok(event) = events.try_recv() {
                            let _ = sender.send(RunEvent::Progress(run_id.clone(), event));
                        }
                        let finished = match outcome {
                            Ok(outcome) => RunEvent::Finished(run_id, outcome),
                            Err(_) => RunEvent::Panicked(run_id),
                        };
                        let _ = sender.send(finished);
                    });
                    self.jobs.insert(id, Run { stop, task });
                    self.activity.runs_changed(self.jobs.len());
                }
            }
            effects.extend(exec.take_effects());
        }
    }
    pub async fn event(
        &mut self,
        exec: &mut AgentExecutor,
        event: RunEvent,
        inputs: &LaunchInputs,
    ) {
        match event {
            RunEvent::Progress(id, event) => exec.run_progress(&id, event),
            RunEvent::Finished(id, outcome) => {
                if let Some(run) = self.jobs.remove(&id) {
                    report_join(run.task.await);
                }
                let effects = exec.finish_run(&id, outcome).await;
                self.drive(exec, effects, inputs, None).await;
                self.activity.runs_changed(self.jobs.len());
            }
            RunEvent::Panicked(id) => {
                if let Some(run) = self.jobs.remove(&id) {
                    report_join(run.task.await);
                    let failure = gitterm_core::delegations::RunFailure::Failed(
                        "delegation run panicked".into(),
                    );
                    let effects = exec.finish_run(&id, Err(failure)).await;
                    self.drive(exec, effects, inputs, None).await;
                    self.activity.runs_changed(self.jobs.len());
                }
            }
        }
    }
    pub async fn shutdown(&mut self) {
        for run in self.jobs.values() {
            if let Some(stop) = &run.stop {
                stop.stop();
            }
        }
        let mut remaining = self.jobs.len();
        for (_, run) in self.jobs.drain() {
            report_join(run.task.await);
            remaining -= 1;
            self.activity.runs_changed(remaining);
        }
    }

    pub(super) async fn shutdown_for_update(&mut self) -> Vec<String> {
        let ids = self.jobs.keys().cloned().collect();
        self.shutdown().await;
        ids
    }
}
fn report_join(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        eprintln!("[agent] join delegation run: {error}");
    }
}
fn started_value(started: Started) -> Value {
    match started {
        Started::Session(value) => value,
        Started::Queued(position) => json!({"queued":true,"queue_position":position}),
    }
}
fn report(result: Result<(), String>) {
    if let Err(error) = result {
        eprintln!("[agent] task executor: {error}");
    }
}

pub(super) async fn dispatch(
    exec: &mut AgentExecutor,
    envelope: TaskControlEnvelope,
    inputs: &LaunchInputs,
    runs: &mut Runs,
    #[cfg(target_os = "macos")] worktree_actions: &super::repo_feed::actions::WorktreeActions,
) {
    if !inputs.workers_available()
        && matches!(
            envelope.operation,
            gitterm_core::task_mcp::TaskControlOperation::LaunchSession(_)
                | gitterm_core::task_mcp::TaskControlOperation::DelegateTask(_)
        )
    {
        envelope
            .reply
            .send(Err("Worker launch requires the agent task MCP".into()));
        return;
    }
    let caller_uid = envelope.caller.clone();
    let label = classify_operation(&envelope.operation).label;
    let worker = envelope
        .caller
        .as_deref()
        .filter(|_| envelope.admission.is_none())
        .and_then(|uid| {
            exec.workers
                .session_states()
                .into_iter()
                .find(|state| state.target.session_uid == uid)
        });
    let (task, cwd) = if let Some(worker) = worker {
        let task = worker.target.task_id;
        let cwd = task
            .as_deref()
            .and_then(|id| exec.host.store().as_ref()?.get(id)?.worktree.path.clone());
        (task, cwd)
    } else {
        let admitted = match envelope.caller.as_deref() {
            Some(uid) => exec.callers.authorize_task_caller(uid).await.map(Some),
            None => Ok(None),
        };
        match admitted {
            Err(error) => {
                envelope.reply.send(Err(error));
                return;
            }
            Ok(caller) => {
                let current = caller
                    .as_ref()
                    .and_then(|(_, admission)| admission.as_ref());
                if (envelope.admission.is_some()
                    || current.is_some_and(|admission| admission.runtime_generation.is_some()))
                    && current != envelope.admission.as_ref()
                {
                    envelope.reply.send(Err(
                        "Task caller authorization changed while the request was queued".into(),
                    ));
                    return;
                }
                let caller = caller.map(|(caller, _)| caller);
                if let Some(uid) = &envelope.caller {
                    exec.host.issue_caller(uid);
                }
                (
                    caller
                        .as_ref()
                        .and_then(|caller| caller.target.task_id.clone()),
                    caller.map(|caller| caller.tab.cwd),
                )
            }
        }
    };
    #[cfg(target_os = "macos")]
    {
        use gitterm_core::task_mcp::TaskControlOperation;
        let source = match &envelope.operation {
            TaskControlOperation::Create(request) => Some(request.repository_path.as_path()),
            TaskControlOperation::DelegateTask(request) => request
                .checkout
                .as_deref()
                .or(request.repo.as_deref())
                .or(cwd.as_deref()),
            _ => None,
        };
        if source.is_some_and(|source| worktree_actions.blocks_creation(source)) {
            envelope.reply.send(Err(
                "A worktree action is already pending on this path".into()
            ));
            return;
        }
    }
    if let Some(effect) = exec
        .host
        .dispatch_with_caller(envelope, task.as_deref(), cwd.as_deref())
    {
        let effects = exec.execute_effect(effect, label).await;
        runs.drive(exec, effects, inputs, caller_uid.as_deref())
            .await;
    }
}

pub(super) async fn chat_state(exec: &mut AgentExecutor, state: ChatState) {
    if let Some(reading) = state.rate_limit_json.and_then(|json| {
        serde_json::from_str::<gitterm_core::chat::types::RateLimitReading>(&json).ok()
    }) {
        exec.workers.plan_limits.observe_claude_rate_limit(&reading);
    }
    if state.turn_ended {
        let result =
            read_settings(exec.host.desktop_root()).map(|settings| settings.delegations.auto_tell);
        match result {
            Ok(auto_tell) => report(exec.chat_turn_ended(&state.session_uid, auto_tell).await),
            Err(error) => report(Err(error)),
        }
    }
}
pub(super) fn read_settings(root: &Path) -> Result<DesktopSettings, String> {
    // After handoff D the agent's host settings snapshot is the source: no
    // file read per event (Stage 4, S8 and S9).
    if let Some(view) = gitterm_core::host_view::current(root) {
        return Ok((*view.settings).clone());
    }
    let path = root.join("settings.json");
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("read task settings: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(format!("read task settings: {e}")),
    }
}
pub(super) async fn deliver(exec: &mut AgentExecutor, inputs: &LaunchInputs) {
    match inputs.settings() {
        Ok(settings) => {
            report(exec.deliver_results(settings.delegations.auto_tell).await);
            close_final(exec, settings.delegations.auto_tell).await;
        }
        Err(error) => report(Err(error)),
    }
}
async fn close_final(exec: &mut AgentExecutor, auto_tell: bool) {
    match exec.final_workers_ready(auto_tell) {
        Ok(ready) => report(exec.close_final_workers(&ready).await),
        Err(error) => report(Err(error)),
    }
}
pub(super) async fn tick(exec: &mut AgentExecutor, inputs: &LaunchInputs, runs: &mut Runs) {
    report(exec.finish_guarded_stops().await);
    // Shell order: exits, limits, identities, expiry, watchdogs, closure, queue.
    if let Err(error) = exec.drain_worker_exits() {
        report(Err(error));
        return;
    }
    let sessions = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| inputs.home.join(".codex"))
        .join("sessions");
    exec.poll_worker_plan_limits(Some(sessions), Instant::now())
        .await;
    report(exec.persist_worker_identities());
    report(exec.expire_worker_limits_at(chrono::Utc::now()));
    report(
        exec.poll_task_watchdogs_at(&inputs.home, Instant::now(), chrono::Utc::now())
            .await,
    );
    match inputs.settings() {
        Ok(settings) => {
            close_final(exec, settings.delegations.auto_tell).await;
            if inputs.workers_available() {
                report(
                    exec.promote_worker_queue(&inputs.context(&settings, None, runs.jobs.len()))
                        .await,
                );
            }
        }
        Err(error) => report(Err(error)),
    }
    exec.start_queued_runs().await;
    let effects = exec.take_effects();
    runs.drive(exec, effects, inputs, None).await;
}

pub(super) async fn action(
    exec: &mut AgentExecutor,
    request: HostActionRequest,
    conversation: Option<TaskConversationFact>,
    inputs: &LaunchInputs,
    runs: &mut Runs,
) -> Result<ActionResult, String> {
    use super::protocol::v6::host_action_request::Action;
    match request.action.ok_or("HostAction requires an action")? {
        Action::ArchiveTask(action) => super::task_panel::archive(exec, action.task_id)?,
        Action::ArchiveFinishedTasks(_) => {
            return Err("Archive Finished requires the blocking task runner".into())
        }
        Action::CancelTaskQueue(action) => super::task_panel::cancel_queue(exec, action.task_id)?,
        Action::CleanupTaskWorktree(_)
        | Action::InspectTaskWorktree(_)
        | Action::PublishTask(_)
        | Action::ReleaseWorkerFolder(_) => {
            return Err("Worktree actions require the background runner".into())
        }
        Action::ResumeTaskWorker(action) => {
            if !inputs.workers_available() {
                return Err("Worker launch requires the agent task MCP".into());
            }
            let settings = inputs.settings()?;
            let resumed = exec
                .resume_worker(
                    &action.task_id,
                    action.conversation_id,
                    &inputs.context(&settings, None, runs.jobs.len()),
                    conversation.into_iter().collect(),
                )
                .await?;
            return serde_json::to_value(resumed)
                .map(ActionResult::Ready)
                .map_err(|error| error.to_string());
        }
        Action::SetRoutingPin(action) => {
            let pin = serde_json::from_str(&action.pin_json)
                .map_err(|e| format!("Read routing pin: {e}"))?;
            let saved = exec.set_worker_routing_pin(pin).await?;
            return serde_json::to_value(saved)
                .map(ActionResult::Ready)
                .map_err(|e| format!("Encode saved plan limits: {e}"));
        }
        Action::PrWatch(_) | Action::IndexOlderChats(_) | Action::SnapshotMaintenance(_) => {
            return Err("Host action must bypass the task executor queue".into());
        }
        Action::SendDelegation(action) => {
            exec.callers.caller(&action.session_uid)?;
            exec.send_delegation(
                &action.session_uid,
                &action.delegation_id,
                &action.finding_ids,
            )
            .await?;
        }
        Action::DismissDelegation(action) => {
            exec.callers.caller(&action.session_uid)?;
            let chats = exec.delivery_chats()?;
            let chat = chats
                .iter()
                .find(|chat| chat.session_uid == action.session_uid)
                .ok_or("delegation chat is closed")?;
            let dismissal = exec.host.dismiss_delegation(
                &chats,
                chat.tab_id,
                &action.delegation_id,
                &chrono::Utc::now().to_rfc3339(),
            )?;
            for id in dismissal.abort {
                if let Some(run) = runs.jobs.get(&id) {
                    if let Some(stop) = &run.stop {
                        stop.stop();
                    }
                }
            }
            dismissal.saved?;
        }
        Action::LaunchFromUi(action) => {
            if !inputs.workers_available() {
                return Err("Worker launch requires the agent task MCP".into());
            }
            let settings = inputs.settings()?;
            return exec
                .launch_worker(
                    &SessionLaunch {
                        task_id: action.task_id,
                        preset_name: action.preset_name,
                        origin: TaskLaunchOrigin::User,
                        user_model_choice: false,
                    },
                    &inputs.context(&settings, None, runs.jobs.len()),
                )
                .await
                .map(started_value)
                .map(ActionResult::Ready);
        }
        Action::CloseWorker(action) => {
            if !exec.workers.session_states().iter().any(|state| {
                state.target.task_id.as_deref() == Some(&action.task_id)
                    && state.target.task_session_id.as_deref() == Some(&action.task_session_id)
            }) {
                return Err("no owned worker session for this task".into());
            }
            if exec.terminals.uses_worker_guard() {
                return Ok(ActionResult::GuardStops(vec![
                    exec.request_guarded_stop(&action.task_session_id)?
                ]));
            }
            exec.stop_worker(&action.task_session_id).await?;
        }
        Action::StopTask(action) => {
            let settings = inputs.settings()?;
            let facts = exec.worker_launch_facts(&settings);
            let decision = exec
                .host
                .reduce_mutation(
                    TaskMutationCommand {
                        reply: None,
                        mutation: TaskMutation::Stop {
                            task_id: action.task_id.clone(),
                        },
                    },
                    &facts,
                )
                .action?;
            exec.host
                .services()
                .task_action(&decision, None)
                .map_err(|error| error.notice().to_string())?;
            let TaskMutationAction::StopTask { targets, .. } = decision else {
                return Err("task stop did not produce stop targets".into());
            };
            if targets.iter().any(|target| {
                target
                    .task_session_id
                    .as_deref()
                    .is_none_or(|id| exec.workers.worker_id(id).is_none())
            }) {
                return Err("task has app-owned sessions; close them in the app before stopping its workers".into());
            }
            if !targets.is_empty() && exec.terminals.uses_worker_guard() {
                let mut stops = Vec::with_capacity(targets.len());
                let mut errors = Vec::new();
                for target in targets {
                    match exec.request_guarded_stop(target.task_session_id.as_deref().unwrap()) {
                        Ok(stop) => stops.push(stop),
                        Err(error) => errors.push(error),
                    }
                }
                if !errors.is_empty() {
                    return Err(errors.join("; "));
                }
                return Ok(ActionResult::GuardStops(stops));
            }
            for target in targets {
                exec.stop_worker(target.task_session_id.as_deref().unwrap())
                    .await?;
            }
            exec.apply_worker_session_signal(
                &action.task_id,
                Some((TaskLifecycle::Stopped, None)),
            )?;
        }
    }
    Ok(ActionResult::Ready(json!({"ok":true})))
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn stage6_auto_tell_reads_host_settings() {
    let desktop = tempfile::tempdir().unwrap();
    let mut stored = DesktopSettings::default();
    stored.pr_watch.auto_tell = false;
    stored.delegations.auto_tell = true;
    std::fs::write(
        desktop.path().join("settings.json"),
        serde_json::to_vec(&stored).unwrap(),
    )
    .unwrap();
    stored.pr_watch.auto_tell = true;
    stored.delegations.auto_tell = false;
    gitterm_core::host_view::publish(
        desktop.path(),
        gitterm_core::host_view::HostView {
            settings: std::sync::Arc::new(stored),
            guidelines: Default::default(),
            profiles: None,
        },
    );
    let settings = read_settings(desktop.path()).unwrap();
    assert!(settings.pr_watch.auto_tell);
    assert!(!settings.delegations.auto_tell);
}
