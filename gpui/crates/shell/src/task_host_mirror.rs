//! The desktop presents the agent's tasks and browser controls.
use super::*;
use crate::local_agent::{Connection, Hello, LocalAgentLink};
use gitterm_core::remote::client::{
    HostAction, TaskControlRequest, TaskWorkerRow, WatchTasksEvent,
};

#[derive(Default)]
pub(super) struct Startup {
    pub ephemeral: bool,
    pub decision: Decision,
    pub agent_task_failure: Option<String>,
}
#[cfg_attr(test, derive(Default))]
pub(super) enum Decision {
    #[cfg(test)]
    #[default]
    Legacy,
    #[cfg(test)]
    Host(Option<Arc<HostLock>>),
    Mirror(Arc<dyn LocalAgentLink>),
    ReadOnly(String),
}
#[cfg(not(test))]
impl Default for Decision {
    fn default() -> Self {
        Self::ReadOnly("Agent task connection is unavailable".into())
    }
}
#[cfg(test)]
impl Startup {
    pub(super) fn decide(
        enabled: bool,
        ephemeral: bool,
        root: &Path,
        link: Arc<dyn LocalAgentLink>,
    ) -> Result<Self> {
        let mut agent_task_failure = None;
        let decision = if !enabled {
            Decision::Legacy
        } else {
            match link.handshake() {
                Ok(hello)
                    if hello.owns_tasks && hello.capabilities.iter().any(|c| c == "task_host") =>
                {
                    if hello.capabilities.iter().any(|c| c == "pr_watch") {
                        Decision::Mirror(link)
                    } else {
                        Decision::ReadOnly(
                            "Agent is missing PR watch support; update the agent".into(),
                        )
                    }
                }
                Ok(hello) => {
                    agent_task_failure = startup_failure(&hello.task_host_error);
                    Decision::fallback(root, "Agent is not hosting tasks")?
                }
                Err(error) => Decision::fallback(root, &format!("Agent unavailable: {error}"))?,
            }
        };
        Ok(Self {
            ephemeral,
            decision,
            agent_task_failure,
        })
    }
}
impl Decision {
    #[cfg(test)]
    pub(super) fn fallback(root: &Path, reason: &str) -> Result<Self> {
        Ok(
            match HostLock::try_acquire(root, gitterm_core::state_lock::TASK_LOCK_FILE)? {
                Some(lock) => Self::Host(Some(Arc::new(lock))),
                None => Self::ReadOnly(format!(
                    "Tasks are read-only: {reason}; another process holds the task lock"
                )),
            },
        )
    }
    pub(super) fn read_only(&self) -> bool {
        matches!(self, Self::Mirror(_) | Self::ReadOnly(_))
    }
    pub(super) fn notice(&self) -> Option<String> {
        if let Self::ReadOnly(error) = self {
            Some(error.clone())
        } else {
            None
        }
    }
    pub(super) fn take_lock(&mut self) -> Option<Arc<HostLock>> {
        #[cfg(test)]
        if let Self::Host(lock) = self {
            return lock.take();
        }
        None
    }
    pub(super) fn into_mirror(self) -> Option<Mirror> {
        if let Self::Mirror(link) = self {
            Some(Mirror {
                link,
                mcp_ready: false,
                link_generation: String::new(),
                workers: vec![],
                revision: None,
            })
        } else {
            None
        }
    }
}
pub(super) struct Mirror {
    pub(super) link: Arc<dyn LocalAgentLink>,
    pub mcp_ready: bool,
    pub link_generation: String,
    pub workers: Vec<TaskWorkerRow>,
    revision: Option<u64>,
}
struct PendingSnapshot {
    workers: WatchTasksEvent,
    store: Option<TaskStore>,
    recovered_notice: Option<String>,
}

pub(super) fn hello() -> Hello {
    Hello {
        task_mcp_url: String::new(),
        task_mcp_token: String::new(),
        browser_mcp_url: String::new(),
        browser_mcp_token: String::new(),
        app_pid: std::process::id(),
        app_version: SERVER_VERSION.into(),
    }
}
// Foreground wait: background/Tokio code owns only the std sender, never
// a waiter that could retain or wake a GPUI entity across the Send boundary.
pub(super) async fn receive<T>(
    receiver: std::sync::mpsc::Receiver<T>,
    executor: gpui::BackgroundExecutor,
) -> Result<T, String> {
    let mut poll = IngressPoll::default();
    loop {
        match receiver.try_recv() {
            Ok(value) => return Ok(value),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err("Agent task request worker stopped".into());
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                executor.timer(poll.empty_poll(false)).await
            }
        }
    }
}

pub(super) fn startup_failure(cause: &str) -> Option<String> {
    if cause == gitterm_core::remote::client::TASK_HANDOFF_WAITING_FOR_DESKTOP {
        return Some(cause.to_owned());
    }
    (!cause.is_empty()).then(|| format!("Agent task tools could not start: {cause}. Chats opened before this failure need a restart."))
}

fn disconnect_notice(cause: &str) -> String {
    format!(
        "Agent disconnected ({cause}). Task state is stale. Start or reconnect the GitTerm agent."
    )
}

pub(crate) const RECONNECT_AGENT: &str = "Start or reconnect the GitTerm agent.";

pub(crate) fn actions_offline(cx: &App) -> bool {
    cx.try_global::<GpuiTaskHost>().is_some_and(|host| {
        let host = host.0.read(cx);
        host.is_live() && (host.mirror.is_none() || host.is_shut_down() || !host.agent.linked())
    })
}

impl TaskHostOwner {
    pub(crate) fn pr_watch_link(&self) -> Option<Result<Arc<dyn LocalAgentLink>, String>> {
        self.task_read_only.then(|| {
            self.mirror.as_ref().map(|m| m.link.clone()).ok_or_else(|| {
                self.notice
                    .clone()
                    .unwrap_or("PR watch is read-only".into())
            })
        })
    }

    pub(crate) fn tasks_read_only(&self) -> bool {
        self.task_read_only
    }

    pub(super) fn task_connection(&self) -> Option<&TaskMcpConnection> {
        self.servers
            .as_ref()
            .filter(|s| s.task_available)?
            .task_mcp
            .as_ref()
    }
    pub(crate) fn mirror_link(&self) -> Result<Arc<dyn LocalAgentLink>, String> {
        if self.is_shut_down() || !self.agent.linked() {
            return Err(if self.is_live() {
                RECONNECT_AGENT.into()
            } else {
                "Agent task connection is unavailable".into()
            });
        }
        self.mirror
            .as_ref()
            .map(|mirror| mirror.link.clone())
            .ok_or_else(|| self.notice.clone().unwrap_or("Tasks are read-only".into()))
    }
    pub(super) fn mirror_action(
        &mut self,
        action: HostAction,
        cx: &mut Context<Self>,
    ) -> Result<Task<Result<(), String>>, String> {
        let link = self.mirror_link()?;
        let resume = matches!(action, HostAction::ResumeTaskWorker(_));
        let (send, result) = std::sync::mpsc::channel();
        cx.background_spawn(async move {
            let _ = send.send(link.host_action(action));
        })
        .detach();
        Ok(cx.spawn(async move |owner, cx| {
            let result = receive(result, cx.background_executor().clone())
                .await
                .and_then(|result| result);
            let result = result.and_then(|value| {
                if !resume {
                    return Ok(());
                }
                let resumed: gitterm_core::remote::client::ResumedTaskWorker =
                    serde_json::from_value(value)
                        .map_err(|error| format!("Decode resumed worker: {error}"))?;
                owner
                    .update(cx, |owner, cx| owner.attach_resumed_worker(resumed, cx))
                    .map_err(|error| error.to_string())?
            });
            if let Err(error) = &result {
                let _ = owner.update(cx, |owner, cx| owner.raise(error.clone(), cx));
            }
            result
        }))
    }

    fn attach_resumed_worker(
        &mut self,
        worker: gitterm_core::remote::client::ResumedTaskWorker,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let tab = serde_json::from_value(serde_json::json!({
            "dir": worker.worktree,
            "task_id": worker.task_id,
            "task_session_id": worker.task_session_id,
            "chat_session_id": worker.conversation_id,
        }))
        .map_err(|error| error.to_string())?;
        let launched = self.attach_mirror_worker_terminal(&tab, &worker.agent_session_id, cx)?;
        cx.emit(launched);
        Ok(())
    }

    pub(super) fn mirror_control(&mut self, envelope: TaskControlEnvelope, cx: &mut Context<Self>) {
        let link = match self.mirror_link() {
            Ok(link) => link,
            Err(error) => {
                envelope.reply.send(Err(error));
                return;
            }
        };
        let operation_json = match serde_json::to_string(&envelope.operation) {
            Ok(json) => json,
            Err(error) => {
                envelope.reply.send(Err(error.to_string()));
                return;
            }
        };
        let request = TaskControlRequest {
            caller: envelope.caller,
            operation_json,
        };
        let (send, result) = std::sync::mpsc::channel();
        cx.background_spawn(async move {
            let _ = send.send(link.task_control(request));
        })
        .detach();
        cx.spawn(async move |_, cx| {
            let result = receive(result, cx.background_executor().clone())
                .await
                .and_then(|result| result);
            envelope.reply.send(result);
        })
        .detach();
    }
    pub(super) fn start_mirror_poll(
        &mut self,
        first: Option<Connection>,
        cx: &mut Context<Self>,
    ) -> Option<Task<()>> {
        let link = self.mirror.as_ref()?.link.clone();
        let hello = hello();
        Some(cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
            let mut first = first;
            let mut backoff = Duration::from_secs(1);
            loop {
                let transport = link.clone();
                let greeting = hello.clone();
                let connection = if let Some(connection) = first.take() {
                    Ok(connection)
                } else {
                    cx.background_spawn(async move { transport.connect_mirror(greeting) })
                        .await
                };
                let connection = match connection {
                    Ok(connection) => connection,
                    Err(error) => {
                        let _ = owner.update(cx, |owner, cx| {
                            owner.raise(format!("Tasks are read-only: {error}"), cx);
                        });
                        cx.background_executor().timer(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue;
                    }
                };
                let Ok((generation, mut events)) =
                    owner.update(cx, |owner, cx| owner.agent_connected(connection, cx))
                else {
                    break;
                };
                let mut watch: Option<crate::local_agent::WorkerEvents> = None;
                let mut watch_error = None;
                let mut watch_retry = std::time::Instant::now();
                let mut poll = IngressPoll::default();
                let mut store_revision = None;
                let mut pending_snapshot = None;
                let ready_deadline = std::time::Instant::now() + Duration::from_secs(15);
                let cause = 'connection: loop {
                    let mut activity = false;
                    loop {
                        let event = match events.try_recv() {
                            Ok(event) => event,
                            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                                break 'connection "event stream closed without a terminal cause"
                                    .into();
                            }
                        };
                        if let crate::local_agent::Event::Disconnected { reason } = event {
                            break 'connection reason;
                        }
                        activity = true;
                        if owner
                            .update(cx, |owner, cx| owner.agent_event(generation, event, cx))
                            .is_err()
                        {
                            return;
                        }
                    }
                    let Ok(ready) = owner.update(cx, |owner, _| {
                        if owner.is_shut_down() {
                            return None;
                        }
                        Some(owner.agent.linked())
                    }) else {
                        return;
                    };
                    let Some(ready) = ready else {
                        return;
                    };
                    if ready {
                        backoff = Duration::from_secs(1);
                    }
                    if !ready && std::time::Instant::now() > ready_deadline {
                        break "not ready within 15 seconds".into();
                    }
                    if let Some(PendingSnapshot {
                        workers,
                        store,
                        recovered_notice,
                    }) = pending_snapshot.take()
                    {
                        // Drain the link's events before publishing a snapshot
                        // that was prepared while the foreground loop awaited.
                        if owner
                            .update(cx, |owner, cx| {
                                if generation == owner.agent.generation && owner.agent.connected() {
                                    if recovered_notice
                                        .as_ref()
                                        .is_some_and(|error| owner.notice.as_ref() == Some(error))
                                    {
                                        owner.notice = None;
                                        cx.notify();
                                    }
                                    let store_changed = store.is_some();
                                    if let Some(store) = store {
                                        owner.host.replace_store(Some(store));
                                    }
                                    owner.worker_snapshot(workers, store_changed, cx);
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                        activity = true;
                    } else if let Some(events) = watch.as_ref() {
                        match events.receiver.try_recv() {
                            Ok(Ok(snapshot)) => {
                                let recovered = watch_error.take();
                                let store = if !snapshot.store_path.is_empty()
                                    && store_revision != Some(snapshot.store_revision)
                                {
                                    let path = PathBuf::from(&snapshot.store_path);
                                    match cx
                                        .background_spawn(
                                            async move { TaskStore::load_read_only(path) },
                                        )
                                        .await
                                    {
                                        Ok(store) => {
                                            store_revision = Some(snapshot.store_revision);
                                            Some(store)
                                        }
                                        Err(error) => {
                                            let _ = owner.update(cx, |owner, cx| {
                                                owner.raise(error.to_string(), cx)
                                            });
                                            None
                                        }
                                    }
                                } else {
                                    None
                                };
                                pending_snapshot = Some(PendingSnapshot {
                                    workers: snapshot,
                                    store,
                                    recovered_notice: recovered,
                                });
                                continue 'connection;
                            }
                            Ok(Err(error)) => {
                                let _ = owner.update(cx, |owner, cx| {
                                    owner.clear_worker_snapshot();
                                    owner.raise(error, cx);
                                });
                                watch = None;
                                watch_retry = std::time::Instant::now() + Duration::from_secs(1);
                            }
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                watch = None;
                                let _ = owner.update(cx, |owner, cx| {
                                    owner.clear_worker_snapshot();
                                    cx.notify();
                                });
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => {}
                        }
                    } else if std::time::Instant::now() >= watch_retry {
                        let transport = link.clone();
                        watch = match cx
                            .background_spawn(async move { transport.watch_tasks() })
                            .await
                        {
                            Ok(watch) => Some(watch),
                            Err(error) => {
                                if watch_error.as_ref() != Some(&error) {
                                    let _ = owner
                                        .update(cx, |owner, cx| owner.raise(error.clone(), cx));
                                    watch_error = Some(error);
                                }
                                None
                            }
                        };
                        watch_retry = std::time::Instant::now() + Duration::from_secs(1);
                    }
                    if activity {
                        poll.activity();
                    }
                    cx.background_executor().timer(poll.empty_poll(false)).await;
                };
                drop(watch);
                if owner
                    .update(cx, |owner, cx| {
                        owner.agent_disconnected(cx);
                        owner.raise(disconnect_notice(&cause), cx);
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(backoff).await;
            }
        }))
    }
    pub(crate) fn chat_mcp_ready(&self) -> bool {
        self.mirror
            .as_ref()
            .is_none_or(|mirror| self.agent.linked() && mirror.mcp_ready)
    }

    pub(crate) fn mirrors_tasks(&self) -> bool {
        self.mirror.is_some()
    }

    pub(crate) fn mirror_worker(&self, session: &str) -> Option<TaskWorkerRow> {
        self.mirror
            .as_ref()?
            .workers
            .iter()
            .find(|worker| worker.task_session_id == session)
            .cloned()
    }

    /// This view attaches to the worker's PTY. The worker remains owned by
    /// the agent when this view closes.
    pub(super) fn open_mirror_worker_terminal(
        &mut self,
        tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        let worker = tab
            .task_session_id
            .as_deref()
            .and_then(|session| self.mirror_worker(session))
            .filter(|worker| Some(&worker.task_id) == tab.task_id.as_ref())
            .ok_or("Agent worker session is unavailable")?;
        self.attach_mirror_worker_terminal(tab, &worker.agent_session_id, cx)
    }

    fn attach_mirror_worker_terminal(
        &mut self,
        tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
        agent_session_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        if agent_session_id.is_empty() {
            return Err("Agent worker has no attachable terminal".into());
        }
        let terminal = crate::terminal_setup::remote_pty(
            gitterm_terminal::AgentTerminalSource::Attach {
                session_id: agent_session_id.to_owned(),
                stop_on_close: false,
            },
            self.agent.config()?.clone(),
            std::sync::Arc::new(crate::remote_client::AgentClient::for_app(cx)),
        );
        let cwd = PathBuf::from(&tab.dir);
        let mut launched = self.open_remote_terminal(tab, cwd, terminal, cx)?;
        launched.target.task_id = tab.task_id.clone();
        launched.target.task_session_id = tab.task_session_id.clone();
        launched.worker_attach = true;
        launched.title = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.get(tab.task_id.as_deref()?))
            .map_or_else(|| "Worker".into(), |task| task.title.clone());
        Ok(launched)
    }

    #[cfg(test)]
    pub(crate) fn test_worker_revision(&self) -> Option<u64> {
        self.mirror.as_ref()?.revision
    }

    #[cfg(test)]
    pub(crate) fn test_clear_worker_snapshot(&mut self) {
        self.clear_worker_snapshot();
    }

    pub(super) fn clear_worker_snapshot(&mut self) {
        if let Some(mirror) = &mut self.mirror {
            mirror.workers.clear();
            mirror.revision = None;
        }
    }
    pub(crate) fn mirror_worker_rows(&self) -> Option<&[TaskWorkerRow]> {
        self.mirror.as_ref().map(|mirror| mirror.workers.as_slice())
    }

    pub(super) fn worker_snapshot(
        &mut self,
        snapshot: WatchTasksEvent,
        store_changed: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(mirror) = &mut self.mirror else {
            return;
        };
        if mirror
            .revision
            .is_some_and(|revision| snapshot.revision <= revision)
        {
            if store_changed {
                cx.notify();
            }
            return;
        }
        let workers_changed = mirror.revision.is_none() || mirror.workers != snapshot.workers;
        mirror.revision = Some(snapshot.revision);
        if workers_changed {
            mirror.workers = snapshot.workers;
        }
        let mut mcp_ready_changed = false;
        if !snapshot.subsystems.is_empty() {
            let ready = ["task_mcp", "browser_mcp"].into_iter().all(|name| {
                snapshot
                    .subsystems
                    .iter()
                    .any(|status| status.name == name && status.ready)
            });
            mcp_ready_changed = mirror.mcp_ready != ready;
            mirror.mcp_ready = ready;
        }
        if workers_changed || store_changed || mcp_ready_changed {
            cx.notify();
        }
    }
    pub(super) fn mirror_disconnected(&mut self, _cx: &mut Context<Self>) {
        #[cfg(test)]
        if let Some(live) = _cx.try_global::<crate::pr_live::LivePrs>() {
            live.mirror_unavailable("Agent disconnected; PR state may be stale".into());
            _cx.refresh_windows();
        }
        self.clear_worker_snapshot();
        if let Some(mirror) = &mut self.mirror {
            mirror.mcp_ready = false;
            mirror.link_generation.clear();
        }
    }
}
