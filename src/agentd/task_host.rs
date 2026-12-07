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
    task_commands::{runtime::command_channel, TaskProjection},
    task_host::{exec::*, HostEffect, TaskHost},
    task_mcp::{TaskControlOperation, TaskControlSender, TaskMcpConnection},
    tasks::TaskStore,
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tonic::Status;

use super::{
    local_host::LocalHost,
    protocol::v6::{HostActionRequest, TaskWorkerRow, WatchTasksEvent},
    sessions::SessionManager,
    worker_terminals::AgentWorkerTerminals,
};

type AgentExecutor = Executor<AgentWorkerTerminals, AgentDeliverySink>;
const CRASH_MARKER: &str = ".task-host-running";

pub struct AgentTaskHost {
    executor: Arc<tokio::sync::Mutex<AgentExecutor>>,
    commands: TaskControlSender,
    lock: Mutex<Option<Arc<StateLock>>>,
    marker: PathBuf,
    store_revision: AtomicU64,
    local: Weak<LocalHost>,
    runtime: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    connection: Mutex<Option<TaskMcpConnection>>,
    snapshots: watch::Sender<WatchTasksEvent>,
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
    ) -> Result<Option<Arc<Self>>, String> {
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
        let services = ServiceContext::production(root, format!("agent-{}", std::process::id()))
            .map_err(|e| e.to_string())?;
        let token = services.task_mcp().token().to_owned();
        let (commands, mut input) = command_channel();
        let callers = Arc::new(AgentCallerFacts::new(Arc::downgrade(local), root.into()));
        let terminals = AgentWorkerTerminals::new(sessions);
        let mut exits = terminals.take_exit_events()?;
        let executor = Arc::new(tokio::sync::Mutex::new(Executor::new(
            TaskHost::new(Some(store), services, commands.clone()),
            terminals,
            AgentDeliverySink(Arc::downgrade(local)),
            callers.clone(),
        )));
        let (connection, mcp) = gitterm_core::task_mcp::prepare_on(
            gitterm_core::loopback::ListenerBind::LoopbackEphemeral,
            token.clone(),
            commands.clone(),
            Arc::new(|_| Box::pin(async { Err("HTML preview requires the desktop".into()) })),
            super::config::AGENT_VERSION,
        )
        .map_err(|e| format!("start agent task MCP: {e}"))?;
        let (snapshots, _) = watch::channel(WatchTasksEvent {
            revision: 1,
            workers: Vec::new(),
        });
        let owner = Arc::new(Self {
            executor: executor.clone(),
            commands,
            lock: Mutex::new(Some(Arc::new(lock))),
            marker,
            store_revision: AtomicU64::new(0),
            local: Arc::downgrade(local),
            runtime: Mutex::new(Vec::new()),
            connection: Mutex::new(Some(connection)),
            snapshots,
            stopped: tokio_util::sync::CancellationToken::new(),
        });
        owner.publish(&owner.executor.try_lock().expect("new executor"));
        let weak = Arc::downgrade(&owner);
        let driver_lock = owner.lock.lock().unwrap().as_ref().unwrap().clone();
        let driver = tokio::spawn(async move {
            let lock = driver_lock;
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            let mut awake = None;
            loop {
                tokio::select! {
                    envelope = input.recv() => {
                        let Some(envelope) = envelope else { break };
                        let mut exec = executor.lock().await;
                        // S1 integration: replace drive_effect with the executor's
                        // effect/delegate/run driver once that slice lands.
                        let facts = envelope.caller.as_deref().map(|uid| exec.callers.caller(uid)).transpose();
                        match facts {
                            Err(error) => envelope.reply.send(Err(error)),
                            Ok(caller) => {
                                if let Some(caller) = &envelope.caller { exec.host.issue_caller(caller); }
                                if let Some(effect) = exec.host.dispatch_with_caller(envelope,
                                    caller.as_ref().and_then(|c| c.target.task_id.as_deref()), caller.as_ref().map(|c| c.tab.cwd.as_path())) {
                                    drive_effect(&mut exec, effect).await;
                                }
                            }
                        }
                    }
                    event = exits.recv() => {
                        let Some(_event) = event else { break };
                        // S2 integration: feed WorkerExit to the executor before
                        // publishing its resulting durable/live snapshot.
                    }
                    _ = tick.tick() => {
                        // S2/S3 integration: launch/watchdog and delivery ticks.
                    }
                }
                let exec = executor.lock().await;
                let running = exec
                    .terminals
                    .ids()
                    .iter()
                    .any(|id| exec.terminals.state(id) == Ok(WorkerState::Running));
                if running && awake.is_none() {
                    awake = KeepAwake::start();
                }
                if !running {
                    awake = None;
                }
                if let Some(owner) = weak.upgrade() {
                    owner.publish(&exec);
                } else {
                    break;
                }
            }
            // Also covers an owner dropped without the explicit clean barrier:
            // detached runtime drains accepted IO and reaps before unlocking.
            if let Err(error) = executor.lock().await.terminals.shutdown().await {
                eprintln!("[agent] task shutdown failed; retaining ownership: {error}");
                std::mem::forget(lock);
            }
        });
        let mcp = tokio::spawn(async move {
            if let Err(error) = mcp.run().await {
                eprintln!("[agent] task MCP stopped: {error}");
            }
        });
        owner.runtime.lock().unwrap().extend([driver, mcp]);
        let url = owner
            .connection
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .endpoint()
            .to_owned();
        local.install_tasks(Some(super::mcp_proxy::OwnedTasks {
            url,
            token,
            callers,
        }));
        Ok(Some(owner))
    }

    pub fn owns_tasks(&self) -> bool {
        self.lock.lock().unwrap().is_some()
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
        use super::protocol::v6::host_action_request::Action;
        let action = request.action.ok_or("HostAction requires an action")?;
        let exec = self.executor.lock().await;
        match &action {
            Action::SendDelegation(a) => {
                exec.callers.caller(&a.session_uid)?;
            }
            Action::DismissDelegation(a) => {
                exec.callers.caller(&a.session_uid)?;
            }
            _ => {}
        }
        // S2 owns stop/close/launch; S3 owns send/dismiss. No fabricated success
        // or alternate mutation path while those executor methods are absent.
        Err("HostAction awaits the S2/S3 executor drivers".into())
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
                    live: false,
                    needs_input: false,
                    agent_session_id: String::new(),
                })
            })
            .collect();
        // Until S2 lands, no persisted launch is reported as a live/adopted PTY.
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
        }
        self.connection.lock().unwrap().take();
        let handles = std::mem::take(&mut *self.runtime.lock().unwrap());
        // Closed ingress drains the current operation; do not cancel blocking
        // preparation IO and release ownership while that IO is still writing.
        for handle in handles {
            handle
                .await
                .map_err(|e| format!("join task host runtime: {e}"))?;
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
        Ok(())
    }
}

impl Drop for AgentTaskHost {
    fn drop(&mut self) {
        self.commands.close();
        self.stopped.cancel();
        if let Some(local) = self.local.upgrade() {
            local.install_tasks(None);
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
impl DeliverySink for AgentDeliverySink {
    fn chat_state(&self, uid: &str) -> Result<Option<DeliveryChatState>, String> {
        let Some(local) = self.0.upgrade() else {
            return Ok(None);
        };
        if let Some(chat) = local
            .agent_chats()
            .into_iter()
            .find(|c| c.session_uid == uid)
        {
            return Ok(Some(DeliveryChatState {
                busy: chat.activity != super::claude_chats::ChatActivity::Idle,
            }));
        }
        Ok(local
            .pane_chats()
            .iter()
            .find(|p| p.session_uid == uid)
            .map(|p| DeliveryChatState { busy: p.busy }))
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
        Box::pin(async move {
            if uuid::Uuid::parse_str(&request.id).is_err()
                || uuid::Uuid::parse_str(&request.session_uid).is_err()
                || request.prompt.is_empty()
            {
                return Err("delivery requires UUID id/session_uid and prompt".into());
            }
            let Some(local) = self.0.upgrade() else {
                return Ok(DeliveryStatus::Held);
            };
            local.validate_delivery(&request)?;
            if let Some(receipt) = self.receipt(&request.id)? {
                return Ok(receipt);
            }
            if local
                .agent_chats()
                .iter()
                .any(|c| c.session_uid == request.session_uid)
            {
                local
                    .deliver(super::protocol::v6::TaskHostDeliver {
                        id: request.id.clone(),
                        session_uid: request.session_uid,
                        prompt: request.prompt,
                    })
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
    fn caller(&self, uid: &str) -> Result<Caller, String> {
        let local = self.local.upgrade().ok_or("agent shutting down")?;
        if let Some(chat) = local
            .agent_chats()
            .into_iter()
            .find(|c| c.session_uid == uid)
        {
            // Read the current workspace's roots on every call. Saved chat IDs
            // alone never widen the set of allowed delegation directories.
            let path = self.root.join("workspaces.json");
            let file: gitterm_core::workspace_config::WorkspacesFile<String> =
                serde_json::from_slice(
                    &std::fs::read(&path).map_err(|e| format!("read caller workspaces: {e}"))?,
                )
                .map_err(|e| format!("parse caller workspaces: {e}"))?;
            let mut matches = file.workspaces.into_iter().filter(|w| {
                w.active
                    && w.name == chat.workspace
                    && w.remote_session.is_none()
                    && matches!(
                        w.location,
                        None | Some(
                            gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. }
                        )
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
                workspace_uid: identity_hash((&workspace.name, &home, &repos)),
                local_root: Some(home.clone()),
                tab: CallerTab {
                    session_uid: uid.into(),
                    chat_session_id: chat.claude_session_id,
                    workspace: chat.workspace,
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

async fn drive_effect(exec: &mut AgentExecutor, effect: HostEffect) {
    match effect {
        HostEffect::Read { reply, effect } => reply.send((|| {
            let value = |task: &gitterm_core::tasks::TaskRecord| gitterm_core::task_host::task_control_value(task, &[]);
            match effect.projection? {
                TaskProjection::List(tasks) => Ok(json!({"tasks": tasks.iter().map(value).collect::<Result<Vec<_>, _>>()?, "available_presets": []})),
                TaskProjection::Get(task) => value(&task),
            }
        })()),
        HostEffect::Create { reply, caller, request } => {
            reply.send(create(exec, caller.as_deref(), request).await);
        }
        HostEffect::DelegationRecord { reply, record, .. } => reply.send(Ok(record)),
        HostEffect::PlanLimits { reply } => reply.send(Err("Plan limits awaits the S1 executor driver".into())),
        HostEffect::HtmlRender { reply, .. } => reply.send(Err("HTML rendering requires the desktop".into())),
        HostEffect::LaunchSession { reply, .. } | HostEffect::TurnEnded { reply, .. } => reply.send(Err("Worker lifecycle awaits the S2 executor driver".into())),
        HostEffect::UpdateHandoff { reply, .. } | HostEffect::DelegateTask { reply, .. }
        | HostEffect::RequestReview { reply, .. } | HostEffect::RequestConsult { reply, .. }
        | HostEffect::MergePlanSet { reply, .. } | HostEffect::MergePlanGet { reply, .. } => reply.send(Err("Task effect awaits the S1 executor driver".into())),
    }
}

/// Transitional create/read ingress until S1's effect driver is integrated.
/// Use the same core reducer, metadata resolver, preparing write and completion
/// as the shell; never claim a task exists before the store write succeeds.
async fn create(
    exec: &mut AgentExecutor,
    caller: Option<&str>,
    request: gitterm_core::task_mcp::CreateTaskRequest,
) -> Result<Value, String> {
    use gitterm_core::{task_commands::*, tasks::*};
    exec.host.require_issued_caller(caller, "task_create")?;
    let uid = caller.ok_or("task_create requires a caller")?;
    let captured = exec.callers.caller(uid)?;
    let input = TaskCreate {
        title: request.title,
        objective: request.objective,
        repository_path: request.repository_path,
        workspace_name: request.workspace_name,
        issue_key: request.issue_key,
        base_reference: request.base_reference,
        stopping_boundary: gitterm_core::task_host::stopping_boundary_from_control(
            request.stopping_boundary,
        ),
        origin: TaskCreateOrigin::Control,
    };
    let TaskMutationAction::PrepareTask(input) = exec
        .host
        .reduce_mutation(
            TaskMutationCommand {
                reply: None,
                mutation: TaskMutation::Create(input),
            },
            &Default::default(),
        )
        .action?
    else {
        return Err("task_create reducer did not prepare".into());
    };
    let assembled =
        gitterm_core::task_host::assemble_task_create(exec.host.store().as_ref(), input, |_| {
            gitterm_core::task_host::saved_task_worktree_root(exec.host.services().state_root())
        })?;
    let request = assembled.request.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        gitterm_core::task_worktree::resolve_task_preparation_blocking(&request)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("resolve task preparation: {e}"))??;
    if exec.callers.caller(uid)? != captured {
        return Err("task_create caller changed during preparation".into());
    }
    let timestamp = chrono::Utc::now().to_rfc3339();
    let mut record = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: assembled.task_id.clone(),
            title: assembled.title,
            objective: assembled.objective,
            workspace: WorkspaceIdentity {
                name: assembled.workspace_name,
                location: WorkspaceLocationIdentity::Local {
                    directory: resolved.repository.top_level,
                },
            },
            repository: resolved.repository.identity,
            issue: assembled.issue_key.map(|key| IssueReference {
                provider: IssueProvider::Linear,
                key,
                url: None,
            }),
            base: resolved.base,
            branch: resolved.proposal.branch,
            executor: ExecutorTarget::Local,
            harness: None,
            stopping_boundary: assembled.stopping_boundary,
        },
        timestamp.clone(),
    );
    record.created_by = Some(TaskCreator {
        kind: TaskCreatorKind::Coordinator,
        session_id: caller.map(str::to_owned),
        harness_label: None,
        created_at: timestamp.clone(),
    });
    record.lifecycle = TaskLifecycle::Preparing;
    record.worktree.state = TaskWorktreeState::Preparing;
    exec.host
        .store_mut()
        .as_mut()
        .ok_or("task store unavailable")?
        .insert(record)
        .map_err(|e| e.to_string())?;
    let request = assembled.request;
    let prepared = tokio::task::spawn_blocking(move || {
        gitterm_core::task_worktree::prepare_task_worktree_blocking(&request)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("prepare task worktree: {e}"))?;
    let store = exec
        .host
        .store_mut()
        .as_mut()
        .ok_or("task store unavailable")?;
    match prepared {
        Ok(prepared) => store
            .complete_worktree_preparation(
                &assembled.task_id,
                prepared.into(),
                &chrono::Utc::now().to_rfc3339(),
            )
            .map_err(|e| e.to_string())?,
        Err(error) => {
            store
                .fail_worktree_preparation(
                    &assembled.task_id,
                    error.clone(),
                    Some(resolved.proposal.path),
                    &timestamp,
                )
                .map_err(|e| e.to_string())?;
            return Err(error);
        }
    }
    gitterm_core::task_host::task_control_value(
        store
            .get(&assembled.task_id)
            .ok_or("created task disappeared")?,
        &[],
    )
}

struct KeepAwake(std::process::Child);
impl KeepAwake {
    fn start() -> Option<Self> {
        if cfg!(test) || !cfg!(target_os = "macos") {
            return None;
        }
        match std::process::Command::new("/usr/bin/caffeinate")
            .args(["-s", "-w", &std::process::id().to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => Some(Self(child)),
            Err(error) => {
                eprintln!("[agent] keep awake on AC power: {error}");
                None
            }
        }
    }
}
impl Drop for KeepAwake {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn shutdown_reaps_owned_workers_before_unlocking() {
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
        let identity = owner
            .executor
            .lock()
            .await
            .terminals
            .child_identity(&id)
            .unwrap()
            .unwrap();
        owner.shutdown().await.unwrap();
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
