//! Opt-in task owner. The kernel lock outlives ingress and the worker barrier.
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};

use gitterm_core::{
    delegation_state::Caller,
    delegations::CallerTab,
    preview::service::ServiceContext,
    session,
    state_lock::{StateLock, TASK_LOCK_FILE},
    task_commands::runtime::command_channel,
    task_host::{exec::*, TaskHost},
    task_mcp::{TaskControlOperation, TaskControlSender, TaskMcpConnection},
    tasks::TaskStore,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tonic::Status;

use super::{
    claude_chats::DeliveryAdmission,
    local_host::LocalHost,
    protocol::v6::{HostActionRequest, TaskWorkerRow, WatchTasksEvent},
    sessions::SessionManager,
    worker_terminals::AgentWorkerTerminals,
};

pub(super) type AgentExecutor = Executor<AgentWorkerTerminals, WorkerResultSink>;
const CRASH_MARKER: &str = ".task-host-running";

#[derive(Debug)]
pub enum TaskHostStartError {
    Ownership(String),
    McpStartup(String),
}

impl From<String> for TaskHostStartError {
    fn from(error: String) -> Self {
        Self::Ownership(error)
    }
}

impl std::fmt::Display for TaskHostStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ownership(error) | Self::McpStartup(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for TaskHostStartError {}

pub struct AgentTaskHost {
    executor: Arc<tokio::sync::Mutex<AgentExecutor>>,
    prs: Arc<gitterm_core::work::pr_watch::LivePrs>,
    commands: TaskControlSender,
    actions: mpsc::UnboundedSender<super::task_executor::ActionRequest>,
    lock: Mutex<Option<Arc<StateLock>>>,
    marker: PathBuf,
    store_revision: AtomicU64,
    local: Weak<LocalHost>,
    runtime: Mutex<Vec<tokio::task::JoinHandle<Result<(), String>>>>,
    connection: Mutex<Option<TaskMcpConnection>>,
    snapshots: watch::Sender<WatchTasksEvent>,
    browser: super::browser_host::BrowserHost,
    stopped: tokio_util::sync::CancellationToken,
}

impl AgentTaskHost {
    /// Called only after the switch is read. Busy/live ownership is a refusal,
    /// never permission to reconcile a store somebody else may still write.
    pub fn start(
        root: &Path,
        agent_root: &Path,
        sessions: Arc<SessionManager>,
        local: &Arc<LocalHost>,
    ) -> Result<Option<Arc<Self>>, TaskHostStartError> {
        gitterm_core::state_lock::separate_agent_root(agent_root, root)
            .map_err(|e| e.to_string())?;
        let path = TaskStore::path_for_config_root(root);
        refuse_live_launches(&TaskStore::load(&path).map_err(|e| e.to_string())?)?;
        let Some(lock) = StateLock::try_acquire(root, TASK_LOCK_FILE).map_err(|e| e.to_string())?
        else {
            eprintln!("[agent] task ownership refused: task lock is busy");
            return Ok(None);
        };
        // Re-read under the lock before any backup/reconciliation write.
        refuse_live_launches(&TaskStore::load(&path).map_err(|e| e.to_string())?)?;
        std::fs::create_dir_all(agent_root)
            .map_err(|e| format!("create task agent directory: {e}"))?;
        let config =
            super::config::AgentConfigFile::load_from_path(&agent_root.join("config.json"))
                .map_err(TaskHostStartError::McpStartup)?
                .unwrap_or_default();
        let (task, browser) = config
            .mcp_addresses()
            .map_err(TaskHostStartError::McpStartup)?;
        #[cfg(test)]
        let binds = if config.task_mcp_bind_addr.is_none() && config.browser_mcp_bind_addr.is_none()
        {
            (
                gitterm_core::loopback::ListenerBind::LoopbackEphemeral,
                gitterm_core::loopback::ListenerBind::LoopbackEphemeral,
            )
        } else {
            (
                gitterm_core::loopback::ListenerBind::Addr(task),
                gitterm_core::loopback::ListenerBind::Addr(browser),
            )
        };
        #[cfg(not(test))]
        let binds = (
            gitterm_core::loopback::ListenerBind::Addr(task),
            gitterm_core::loopback::ListenerBind::Addr(browser),
        );
        let tokens = super::mcp_credentials::Tokens::load_or_create(agent_root)
            .map_err(TaskHostStartError::McpStartup)?;
        let bind = |kind, address: gitterm_core::loopback::ListenerBind| {
            address.bind().map_err(|e| {
                TaskHostStartError::McpStartup(format!("bind agent {kind} MCP {address:?}: {e}"))
            })
        };
        let task_listener = bind("task", binds.0)?;
        let browser_listener = bind("browser", binds.1)?;
        let services = ServiceContext::production(root, format!("agent-{}", std::process::id()))
            .map_err(|e| e.to_string())?;
        let (commands, mut input) = command_channel();
        let token = tokens.task;
        let (connection, mcp) = gitterm_core::task_mcp::prepare_listener(
            task_listener,
            token.clone(),
            commands.clone(),
            gitterm_browser::browser_control::html_preview_runner_in(&services),
            super::config::AGENT_VERSION,
        )
        .map_err(|e| TaskHostStartError::McpStartup(format!("prepare agent task MCP: {e}")))?;
        let services = Arc::new(services);
        let prepared_browser = gitterm_browser::browser_mcp::prepare_scoped_with_token(
            services.clone(),
            browser_listener,
            tokens.browser,
            super::config::AGENT_VERSION,
        )
        .map_err(|e| TaskHostStartError::McpStartup(format!("prepare agent browser MCP: {e}")))?;
        let marker = agent_root.join(CRASH_MARKER);
        if marker
            .try_exists()
            .map_err(|e| format!("inspect task crash marker: {e}"))?
        {
            eprintln!(
                "[agent] prior task host stopped uncleanly; reconciling without PID adoption"
            );
        }
        if path
            .try_exists()
            .map_err(|e| format!("inspect tasks backup source: {e}"))?
        {
            let backup = agent_root.join(format!(
                "tasks-{}-{}.json.bak",
                chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
                uuid::Uuid::new_v4()
            ));
            let bytes =
                std::fs::read(&path).map_err(|e| format!("read tasks backup source: {e}"))?;
            super::local_host::atomic_write(&backup, &bytes)?;
        }
        // Publish before restore: a failed restore must retain recovery evidence.
        super::local_host::atomic_write(&marker, b"agent task host running\n")?;
        let (store, _) = gitterm_core::task_host::load_task_store_for_startup(
            path,
            &chrono::Utc::now().to_rfc3339(),
        )
        .map_err(|e| e.to_string())?;
        let callers = Arc::new(AgentCallerFacts::new(Arc::downgrade(local), root.into()));
        let terminals = AgentWorkerTerminals::new(sessions);
        let mut executor = Executor::new(
            TaskHost::new(Some(store), services.as_ref().clone(), commands.clone()),
            terminals,
            WorkerResultSink(AgentDeliverySink(Arc::downgrade(local))),
            callers.clone(),
        );
        executor.initialize_workers()?;
        #[cfg(not(test))]
        let pr_client: gitterm_core::work::pr_watch::ClientFactory =
            Arc::new(|| Ok(Box::new(gitterm_core::work::pr_live::Gh::new()?)));
        #[cfg(test)]
        let pr_client: gitterm_core::work::pr_watch::ClientFactory =
            Arc::new(|| Err("PR client not supplied by test".into()));
        #[cfg(not(test))]
        let pr_home = dirs::home_dir();
        #[cfg(test)]
        let pr_home = None;
        let prs = gitterm_core::work::pr_watch::LivePrs::new(services.clone(), pr_home, pr_client);
        #[cfg(target_os = "macos")]
        let prs = if let Some(catalog) = local.workspace_catalog().cloned() {
            prs.with_catalog_source(move || {
                catalog
                    .snapshot()
                    .and_then(|snapshot| snapshot.task_workspaces.clone())
                    .map_err(|error| format!("workspace catalog unavailable: {error:?}"))
            })
        } else {
            prs
        };
        let prs = Arc::new(prs);
        executor.effects.prs = Some(prs.clone());
        let executor = Arc::new(tokio::sync::Mutex::new(executor));
        let browser = super::browser_host::BrowserHost::start(
            services,
            Arc::downgrade(&executor),
            callers.clone(),
            Arc::downgrade(local),
            prepared_browser,
        )?;
        let inputs =
            super::task_executor::LaunchInputs::new(root, &connection, &browser.connection)?;
        let (actions, mut action_rx) = mpsc::unbounded_channel();
        let (events, mut event_rx) = mpsc::unbounded_channel();
        local.install_task_events(Some(events));
        let (snapshots, _) = watch::channel(WatchTasksEvent {
            revision: 1,
            workers: Vec::new(),
            pr_watch_json: None,
        });
        let owner = Arc::new(Self {
            executor: executor.clone(),
            prs: prs.clone(),
            commands,
            actions,
            lock: Mutex::new(Some(Arc::new(lock))),
            marker,
            store_revision: AtomicU64::new(0),
            local: Arc::downgrade(local),
            runtime: Mutex::new(Vec::new()),
            connection: Mutex::new(Some(connection)),
            snapshots,
            browser,
            stopped: tokio_util::sync::CancellationToken::new(),
        });
        owner.publish(&owner.executor.try_lock().expect("new executor"));
        let weak = Arc::downgrade(&owner);
        let driver_lock = owner.lock.lock().unwrap().as_ref().unwrap().clone();
        let driver = tokio::spawn(async move {
            let lock = driver_lock;
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            let mut delivery = tokio::time::interval(delivery::DELIVERY_POLL);
            let mut runs = super::task_executor::Runs::default();
            loop {
                tokio::select! {
                    envelope = input.recv() => {
                        let Some(envelope) = envelope else { break };
                        let mut exec = executor.lock().await;
                        super::task_executor::dispatch(&mut exec, envelope, &inputs, &mut runs).await;
                    }
                    Some((action, reply)) = action_rx.recv() => {
                        let mut exec = executor.lock().await;
                        let result = super::task_executor::action(&mut exec, action, &inputs, &mut runs).await;
                        let _ = reply.send(result);
                    }
                    Some(state) = event_rx.recv() => {
                        let mut exec = executor.lock().await;
                        super::task_executor::chat_state(&mut exec, state).await;
                    }
                    Some(event) = runs.events.recv() => {
                        let mut exec = executor.lock().await;
                        runs.event(&mut exec, event, &inputs).await;
                    }
                    _ = tick.tick() => {
                        let mut exec = executor.lock().await;
                        super::task_executor::tick(&mut exec, &inputs, &mut runs).await;
                    }
                    _ = delivery.tick() => {
                        let mut exec = executor.lock().await;
                        super::task_executor::deliver(&mut exec, &inputs).await;
                    }
                }
                let exec = executor.lock().await;
                if let Some(owner) = weak.upgrade() {
                    owner.publish(&exec);
                } else {
                    break;
                }
            }
            // Also covers an owner dropped without the explicit clean barrier:
            // detached runtime drains accepted IO and reaps before unlocking.
            executor.lock().await.stop_effects();
            runs.shutdown().await;
            if let Err(error) = executor.lock().await.terminals.shutdown().await {
                eprintln!("[agent] task shutdown failed; retaining ownership: {error}");
                std::mem::forget(lock);
                return Err(error);
            }
            Ok(())
        });
        let mcp = tokio::spawn(async move {
            if let Err(error) = mcp.run().await {
                eprintln!("[agent] task MCP stopped: {error}");
            }
            Ok(())
        });
        let pr_local = Arc::downgrade(local);
        let pr_snapshots = owner.snapshots.clone();
        let pr_stopped = owner.stopped.clone();
        let pr_watch = tokio::spawn(async move {
            let result = super::pr_watch::run(prs, pr_local, pr_snapshots, pr_stopped).await;
            if let Err(error) = &result {
                eprintln!("[agent] PR input shutdown failed: {error}");
            }
            result
        });
        owner
            .runtime
            .lock()
            .unwrap()
            .extend([driver, mcp, pr_watch]);
        let url = owner
            .connection
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .endpoint()
            .to_owned();
        local.install_browser(Some((
            owner.browser.connection.endpoint().into(),
            owner.browser.connection.terminal_environment(None)[1]
                .1
                .clone(),
        )));
        local.install_tasks(Some(super::mcp_proxy::OwnedTasks {
            url,
            token,
            callers,
        }));
        Ok(Some(owner))
    }

    pub fn recordings_dir(&self) -> PathBuf {
        self.browser.recordings.clone()
    }

    pub async fn browser_ui(
        &self,
        request: gitterm_browser::browser_mcp::BrowserUiRequest,
    ) -> Result<gitterm_browser::browser_mcp::BrowserUiResponse, String> {
        if let gitterm_browser::browser_mcp::BrowserUiRequest::Snapshot {
            callers,
            link_generation,
            ..
        } = &request
        {
            self.local
                .upgrade()
                .ok_or("browser owner stopped")?
                .set_browser_callers(callers, link_generation)?;
        }
        self.browser.connection.desktop(request).await
    }

    pub fn owns_tasks(&self) -> bool {
        self.lock.lock().unwrap().is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn catalog_worker_identities(
        &self,
    ) -> std::collections::HashSet<crate::iced_retirement::OwnedWorker> {
        let executor = self.executor.lock().await;
        if !self.owns_tasks() {
            return Default::default();
        }
        executor
            .workers
            .launch_identities()
            .map(
                |(task_id, session_id, identity)| crate::iced_retirement::OwnedWorker {
                    task_id: task_id.to_owned(),
                    session_id: session_id.to_owned(),
                    pid: identity.pid,
                    birth: identity.birth.clone(),
                },
            )
            .collect()
    }

    /// Read under the same lock as launches and completions, never a stale UI snapshot.
    pub async fn task_activity(&self) -> u64 {
        let exec = self.executor.lock().await;
        if !self.owns_tasks() {
            return 0;
        }
        activity_count(
            exec.terminals
                .ids()
                .iter()
                .map(|id| exec.terminals.state(id)),
            exec.active_run_count(),
            exec.host
                .store()
                .iter()
                .flat_map(|store| store.delegations())
                .map(|d| &d.status),
        )
    }

    pub(super) async fn has_active_work(&self) -> bool {
        let exec = self.executor.lock().await;
        exec.active_run_count() > 0
            || live_workers(
                exec.terminals
                    .ids()
                    .iter()
                    .map(|id| exec.terminals.state(id)),
            ) > 0
    }

    pub async fn control(
        &self,
        caller: Option<String>,
        operation: TaskControlOperation,
    ) -> Result<Value, String> {
        self.commands.dispatch(operation, caller).await
    }

    #[allow(clippy::result_large_err)]
    pub fn watch(&self) -> tokio_stream::wrappers::ReceiverStream<Result<WatchTasksEvent, Status>> {
        let mut snapshots = self.snapshots.subscribe();
        let stopped = self.stopped.clone();
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            loop {
                let snapshot = snapshots.borrow_and_update().clone();
                if tx.send(Ok(snapshot)).await.is_err() {
                    break;
                }
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = stopped.cancelled() => break,
                    result = snapshots.changed() => if result.is_err() { break; },
                }
            }
        });
        tokio_stream::wrappers::ReceiverStream::new(rx)
    }

    pub async fn action(&self, request: HostActionRequest) -> Result<Value, String> {
        if let Some(super::protocol::v6::host_action_request::Action::PrWatch(action)) =
            &request.action
        {
            let command = serde_json::from_str(&action.command_json)
                .map_err(|e| format!("Read PR watch command: {e}"))?;
            let prs = self.prs.clone();
            return tokio::task::spawn_blocking(move || prs.command(command))
                .await
                .map_err(|e| format!("PR action worker: {e}"))?;
        }

        let (reply, result) = tokio::sync::oneshot::channel();
        self.actions
            .send((request, reply))
            .map_err(|_| "task host stopped")?;
        result.await.map_err(|_| "task host stopped")?
    }

    fn publish(&self, exec: &AgentExecutor) {
        let workers: Vec<_> = exec
            .host
            .store()
            .as_ref()
            .into_iter()
            .flat_map(|s| s.tasks())
            .flat_map(|task| {
                task.sessions.iter().map(|session| TaskWorkerRow {
                    task_id: task.task_id.clone(),
                    task_session_id: session.task_session_id.clone(),
                    workspace: task.workspace.name.clone(),
                    live: exec.workers.session_states().iter().any(|state| {
                        state.target.task_session_id.as_deref() == Some(&session.task_session_id)
                            && state.task_live
                    }),
                    needs_input: exec.workers.needs_input(&session.task_session_id),
                    agent_session_id: exec
                        .workers
                        .worker_id(&session.task_session_id)
                        .unwrap_or_default()
                        .into(),
                })
            })
            .collect();
        let revision = exec.host.store().as_ref().map_or(0, TaskStore::revision);
        let changed = self.store_revision.swap(revision, Ordering::Relaxed) != revision;
        self.snapshots.send_if_modified(|snapshot| {
            if snapshot.workers == workers && !changed {
                false
            } else {
                snapshot.revision += 1;
                snapshot.workers = workers;
                true
            }
        });
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        self.commands.close();
        self.stopped.cancel();
        if let Some(local) = self.local.upgrade() {
            local.install_tasks(None);
            local.install_task_events(None);
        }
        self.connection.lock().unwrap().take();
        let handles = std::mem::take(&mut *self.runtime.lock().unwrap());
        // Closed ingress drains the current operation; do not cancel blocking
        // preparation IO and release ownership while that IO is still writing.
        let mut runtime_errors = Vec::new();
        for handle in handles {
            if let Err(error) = handle
                .await
                .map_err(|e| format!("join task host runtime: {e}"))
                .and_then(|result| result)
            {
                runtime_errors.push(error);
            }
        }
        self.browser.shutdown().await?;
        if let Some(local) = self.local.upgrade() {
            local.install_browser(None);
        }
        let exec = self.executor.lock().await;
        exec.host.shutdown();
        exec.terminals.shutdown().await?;
        // Failure retains both marker and lock: never overlap a live worker.
        match std::fs::remove_file(&self.marker) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove clean task marker: {e}")),
        }
        self.lock.lock().unwrap().take();
        if runtime_errors.is_empty() {
            Ok(())
        } else {
            Err(runtime_errors.join("; "))
        }
    }
}

impl Drop for AgentTaskHost {
    fn drop(&mut self) {
        self.commands.close();
        self.stopped.cancel();
        if let Some(local) = self.local.upgrade() {
            local.install_tasks(None);
            local.install_browser(None);
            local.install_task_events(None);
        }
        // Dropping handles detaches the driver: close above makes it drain its
        // current operation and reap workers while retaining its lock clone.
        self.runtime.get_mut().unwrap().clear();
        // Unclean drop leaves the marker. Normal termination awaits shutdown.
    }
}

fn refuse_live_launches(store: &TaskStore) -> Result<(), String> {
    for task in store.tasks() {
        for session in &task.sessions {
            if let Some(identity) = &session.launch_identity {
                let live = launch_is_live(identity)?;
                if live {
                    return Err(format!(
                        "task ownership refused: live launch in task {}, session {}",
                        task.task_id, session.task_session_id
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn launch_is_live(identity: &gitterm_core::tasks::model::LaunchIdentity) -> Result<bool, String> {
    Ok(
        gitterm_core::worker_process::macos::recorded_launch_info(identity.pid)?
            .is_some_and(|process| process.start_us.to_string() == identity.birth),
    )
}
#[cfg(not(target_os = "macos"))]
fn launch_is_live(identity: &gitterm_core::tasks::model::LaunchIdentity) -> Result<bool, String> {
    Err(format!(
        "cannot inspect prior launch identity {} on this platform",
        identity.pid
    ))
}

pub(super) struct AgentDeliverySink(pub(super) Weak<LocalHost>);
fn status(result: super::protocol::v6::DeliveryResult) -> DeliveryStatus {
    match result.status.as_str() {
        "delivered" => DeliveryStatus::Delivered,
        "failed" => DeliveryStatus::Failed {
            detail: result.detail,
        },
        _ => DeliveryStatus::Held,
    }
}

impl AgentDeliverySink {
    fn chat_state_with(
        &self,
        uid: &str,
        admission: DeliveryAdmission,
    ) -> Result<Option<DeliveryChatState>, String> {
        let Some(local) = self.0.upgrade() else {
            return Ok(None);
        };
        if let Some(chat) = local.delivery_chat(uid) {
            return Ok(chat
                .delivery_activity(uid)
                .map(|activity| DeliveryChatState {
                    busy: !admission.allows(activity),
                }));
        }
        Ok(local
            .pane_chats()
            .iter()
            .find(|p| p.session_uid == uid)
            .map(|p| DeliveryChatState { busy: p.busy }))
    }
    fn deliver_with(
        &self,
        request: DeliveryRequest,
        admission: DeliveryAdmission,
    ) -> ExecFuture<'_, DeliveryStatus> {
        Box::pin(async move {
            if uuid::Uuid::parse_str(&request.id).is_err()
                || !session::valid_task_host_uid(&request.session_uid)
                || request.prompt.is_empty()
            {
                return Err("delivery requires UUID id, valid pane session_uid and prompt".into());
            }
            let Some(local) = self.0.upgrade() else {
                return Ok(DeliveryStatus::Held);
            };
            local.validate_delivery(&request)?;
            if let Some(receipt) = self.receipt(&request.id)? {
                return Ok(receipt);
            }
            if let Some(chat) = local.delivery_chat(&request.session_uid) {
                if chat.delivery_activity(&request.session_uid).is_none() {
                    return Ok(DeliveryStatus::Held);
                }
                local
                    .start_delivery(
                        super::protocol::v6::TaskHostDeliver {
                            id: request.id.clone(),
                            session_uid: request.session_uid,
                            prompt: request.prompt,
                        },
                        Some(chat),
                        admission,
                    )
                    .map_err(|e| format!("deliver to agent chat: {}", e.message()))?;
            } else {
                local.deliver_to_pane(&request)?;
            }
            Ok(local
                .delivery_receipt(&request.id)
                .map(status)
                .unwrap_or(DeliveryStatus::Held))
        })
    }
}

impl DeliverySink for AgentDeliverySink {
    fn chat_state(&self, uid: &str) -> Result<Option<DeliveryChatState>, String> {
        self.chat_state_with(uid, DeliveryAdmission::IdleOnly)
    }

    fn receipt(&self, id: &str) -> Result<Option<DeliveryStatus>, String> {
        Ok(self
            .0
            .upgrade()
            .and_then(|l| l.delivery_receipt(id))
            .filter(|r| r.status != "held")
            .map(status))
    }

    fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        self.deliver_with(request, DeliveryAdmission::IdleOnly)
    }
}

pub(super) struct WorkerResultSink(AgentDeliverySink);

impl DeliverySink for WorkerResultSink {
    fn chat_state(&self, uid: &str) -> Result<Option<DeliveryChatState>, String> {
        self.0.chat_state_with(uid, DeliveryAdmission::DuringTurn)
    }

    fn receipt(&self, id: &str) -> Result<Option<DeliveryStatus>, String> {
        self.0.receipt(id)
    }

    fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        self.0.deliver_with(request, DeliveryAdmission::DuringTurn)
    }
}

pub struct AgentCallerFacts {
    local: Weak<LocalHost>,
    root: PathBuf,
}
impl AgentCallerFacts {
    pub(super) fn new(local: Weak<LocalHost>, root: PathBuf) -> Self {
        Self { local, root }
    }
}
fn identity_hash(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}
impl CallerFacts for AgentCallerFacts {
    #[cfg(target_os = "macos")]
    fn workspace_document(
        &self,
    ) -> Option<Result<Arc<gitterm_core::workspace_config::WorkspacesFile>, String>> {
        let local = self.local.upgrade()?;
        let writer = local.workspace_catalog()?;
        Some(
            writer
                .snapshot()
                .and_then(|snapshot| snapshot.task_workspaces.clone())
                .map_err(|error| format!("workspace catalog unavailable: {error:?}")),
        )
    }

    fn caller(&self, uid: &str) -> Result<Caller, String> {
        let local = self.local.upgrade().ok_or("agent shutting down")?;
        if let Some(chat) = local
            .agent_chats()
            .into_iter()
            .find(|c| c.session_uid == uid)
        {
            #[cfg(target_os = "macos")]
            let catalog_rows = local
                .workspace_catalog()
                .map(|writer| {
                    writer
                        .snapshot()
                        .and_then(|snapshot| snapshot.phone_rows.clone())
                        .map_err(|error| format!("workspace catalog unavailable: {error:?}"))
                })
                .transpose()?;
            #[cfg(not(target_os = "macos"))]
            let catalog_rows = None;
            let workspaces = match catalog_rows {
                Some(rows) => rows,
                None => Arc::from(gitterm_core::remote::phone::agent_host::local_workspaces(
                    &self.root,
                )?),
            };
            #[cfg(target_os = "macos")]
            let workspace_uid = local.phone_workspace_uid(&chat.chat_id);
            #[cfg(not(target_os = "macos"))]
            let workspace_uid: Option<String> = None;
            let mut matches = workspaces.iter().filter(|workspace| {
                workspace.active
                    && workspace_uid.as_ref().map_or_else(
                        || workspace.name == chat.workspace,
                        |uid| workspace.workspace_uid.as_ref() == Some(uid),
                    )
            });
            let workspace = matches
                .next()
                .ok_or("calling workspace is closed or unknown")?;
            if matches.next().is_some() {
                return Err("calling workspace name is ambiguous".into());
            }
            let home = PathBuf::from(&workspace.dir);
            let repos: Vec<PathBuf> = workspace.repos.iter().map(PathBuf::from).collect();
            if !home.is_absolute()
                || repos.iter().any(|r| !r.is_absolute())
                || !Path::new(&chat.cwd).is_absolute()
            {
                return Err("caller workspace paths must be absolute".into());
            }
            return Ok(Caller {
                target: session::Target {
                    tab_id: identity_hash(&chat.chat_id) as usize,
                    session_uid: uid.into(),
                    task_id: None,
                    task_session_id: None,
                },
                workspace_uid: workspace.workspace_uid.as_ref().map_or_else(
                    || identity_hash((&workspace.name, &home, &repos)),
                    identity_hash,
                ),
                local_root: Some(home.clone()),
                tab: CallerTab {
                    session_uid: uid.into(),
                    chat_session_id: chat.claude_session_id,
                    workspace: workspace.name.clone(),
                    cwd: chat.cwd.into(),
                    remote: false,
                    home,
                    repos,
                },
            });
        }
        let pane = local
            .pane_chats()
            .into_iter()
            .find(|p| p.session_uid == uid)
            .ok_or("unknown/closed caller or app is not Ready")?;
        let target = pane.target.ok_or("pane caller facts are incomplete")?;
        if pane.remote
            || pane.workspace.is_empty()
            || !Path::new(&pane.cwd).is_absolute()
            || !Path::new(&pane.home).is_absolute()
            || pane.repos.iter().any(|p| !Path::new(p).is_absolute())
        {
            return Err("pane caller is remote or has incomplete roots".into());
        }
        Ok(Caller {
            target: session::Target {
                tab_id: usize::try_from(target.tab_id)
                    .map_err(|_| "pane target does not fit this platform")?,
                session_uid: uid.into(),
                task_id: target.task_id,
                task_session_id: target.task_session_id,
            },
            workspace_uid: target.workspace_uid,
            local_root: Some(pane.home.clone().into()),
            tab: CallerTab {
                session_uid: uid.into(),
                chat_session_id: pane.chat_session_id,
                workspace: pane.workspace,
                cwd: pane.cwd.into(),
                remote: false,
                home: pane.home.into(),
                repos: pane.repos.into_iter().map(PathBuf::from).collect(),
            },
        })
    }
    /// Task-session panes the app reports. Agent chats have no window and
    /// workers are not panes, so with no app linked this is empty.
    fn open_sessions(&self) -> Vec<gitterm_core::task_host::OpenSession> {
        let Some(local) = self.local.upgrade() else {
            return Vec::new();
        };
        local
            .pane_chats()
            .into_iter()
            .filter_map(|pane| {
                let task_session_id = pane.target.as_ref()?.task_session_id.clone()?;
                Some(gitterm_core::task_host::OpenSession {
                    session_id: Some(task_session_id),
                    label: pane.label,
                    workspace: pane.workspace,
                    is_active: pane.active,
                })
            })
            .collect()
    }
    fn chat_sessions(&self) -> Vec<session::State> {
        let Some(local) = self.local.upgrade() else {
            return Vec::new();
        };
        local
            .agent_chats()
            .into_iter()
            .map(|c| c.session_uid)
            .chain(local.pane_chats().into_iter().map(|p| p.session_uid))
            .filter_map(|uid| self.caller(&uid).ok())
            .map(|c| session::State {
                target: c.target,
                control: session::TurnControl::Harness,
                task_live: false,
                last_tab: false,
            })
            .collect()
    }
}

fn live_workers(states: impl Iterator<Item = Result<WorkerState, String>>) -> u64 {
    // Unknown lifecycle is not proof that a worker is safe to interrupt.
    states
        .filter(|state| !matches!(state, Ok(WorkerState::Exited { .. })))
        .count() as u64
}

fn activity_count<'a>(
    workers: impl Iterator<Item = Result<WorkerState, String>>,
    runs: usize,
    delegations: impl Iterator<Item = &'a gitterm_core::tasks::DelegationStatus>,
) -> u64 {
    live_workers(workers)
        + runs as u64
        + delegations.filter(|status| !status.is_final()).count() as u64
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn activity_counts_live_fake_workers_runs_and_non_terminal_delegations() {
        use gitterm_core::tasks::DelegationStatus::*;
        let states = [
            Ok(WorkerState::Running),
            Ok(WorkerState::Exited { code: Some(0) }),
        ];
        let delegations = [
            Requested,
            Running,
            Blocked,
            Interrupted,
            Completed,
            Cancelled,
            Failed {
                message: "fixture".into(),
            },
        ];
        assert_eq!(activity_count(states.into_iter(), 1, delegations.iter()), 6);
        assert_eq!(
            activity_count(std::iter::empty(), 0, [Completed, Cancelled].iter()),
            0
        );
        assert_eq!(
            activity_count(
                std::iter::once(Err("unknown lifecycle".into())),
                0,
                std::iter::empty()
            ),
            1
        );
    }

    #[tokio::test]
    async fn shutdown_reaps_owned_workers_before_unlocking() {
        check_shutdown_reaps_owned_workers(false).await;
    }

    #[tokio::test]
    async fn watcher_error_still_reaps_workers_and_removes_crash_marker() {
        check_shutdown_reaps_owned_workers(true).await;
    }

    async fn check_shutdown_reaps_owned_workers(watcher_error: bool) {
        let root = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let chats = super::super::claude_chats::ClaudeChatRegistry::new(Default::default());
        let local = LocalHost::new(&chats, agent.path(), "fixture".into()).unwrap();
        let owner = AgentTaskHost::start(
            root.path(),
            agent.path(),
            Arc::new(SessionManager::default()),
            &local,
        )
        .unwrap()
        .unwrap();
        let id = {
            let exec = owner.executor.lock().await;
            exec.terminals
                .spawn(
                    gitterm_core::task_host::command::TerminalCommand {
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), "exec sleep 60".into()],
                        env: [("PATH".into(), "/usr/bin:/bin".into())].into(),
                        cwd: root.path().into(),
                    },
                    "worker-session".into(),
                )
                .await
                .unwrap()
        };
        assert_eq!(owner.task_activity().await, 1);
        assert!(owner.has_active_work().await);
        let identity = owner
            .executor
            .lock()
            .await
            .terminals
            .child_identity(&id)
            .unwrap()
            .unwrap();
        if watcher_error {
            owner.runtime.lock().unwrap().push(tokio::spawn(async {
                Err("fixture watcher teardown timeout".to_owned())
            }));
            assert!(owner
                .shutdown()
                .await
                .unwrap_err()
                .contains("fixture watcher teardown timeout"));
        } else {
            owner.shutdown().await.unwrap();
        }
        assert!(
            !owner.marker.exists(),
            "watcher error must not skip clean shutdown"
        );
        assert_eq!(owner.task_activity().await, 0);
        assert!(!owner.has_active_work().await);
        assert!(matches!(
            owner.executor.lock().await.terminals.state(&id).unwrap(),
            WorkerState::Exited { .. }
        ));
        assert!(gitterm_core::worker_process::verify_identity(&identity).is_err());
        assert!(StateLock::try_acquire(root.path(), TASK_LOCK_FILE)
            .unwrap()
            .is_some());
    }
}

#[cfg(all(test, unix))]
#[path = "task_executor_tests.rs"]
mod runtime_tests;

#[cfg(test)]
#[path = "mcp_restart_tests.rs"]
mod mcp_restart_tests;
