//! The desktop presents the agent's tasks and browser controls.
use super::*;
#[cfg(test)]
use crate::local_agent::LinkError;
use crate::local_agent::{Connection, Hello, LocalAgentLink};
use gitterm_core::remote::{
    client::{HostAction, TaskControlRequest, TaskWorkerRow, WatchTasksEvent},
    task_host_link::{Command, PaneChat, PaneChats, PaneDeliveryResult},
};
use std::{collections::HashMap, time::Instant};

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
                mcp: None,
                browser: None,
                link_generation: String::new(),
                workers: vec![],
                revision: None,
                pr_json: None,
                last_pr_refresh: None,
                panes: None,
                metadata: HashMap::new(),
            })
        } else {
            None
        }
    }
}
pub(super) struct Mirror {
    pub(super) link: Arc<dyn LocalAgentLink>,
    pub mcp: Option<TaskMcpConnection>,
    pub browser: Option<BrowserMcpEndpoint>,
    pub link_generation: String,
    pub workers: Vec<TaskWorkerRow>,
    revision: Option<u64>,
    pr_json: Option<Arc<String>>,
    last_pr_refresh: Option<Instant>,
    panes: Option<PaneChats>,
    metadata: HashMap<String, (String, bool)>,
}
struct PendingSnapshot {
    workers: WatchTasksEvent,
    store: Option<TaskStore>,
    pr: Result<Option<crate::pr_live::PreparedSnapshot>, String>,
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
    format!("Agent disconnected ({cause}); tasks are read-only until it reconnects")
}

impl TaskHostOwner {
    #[cfg(test)]
    pub(crate) fn test_restart_pane_recipient(&mut self) {
        let link = self.mirror.as_ref().expect("mirror recipient").link.clone();
        self.mirror = Decision::Mirror(link).into_mirror();
    }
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
        if self.task_read_only {
            self.mirror
                .as_ref()
                .and_then(|mirror| self.agent.linked().then_some(mirror.mcp.as_ref()).flatten())
        } else {
            self.servers
                .as_ref()
                .filter(|s| s.task_available)?
                .task_mcp
                .as_ref()
        }
    }
    pub(crate) fn mirror_link(&self) -> Result<Arc<dyn LocalAgentLink>, String> {
        if self.is_shut_down() || !self.agent.linked() {
            return Err("Agent task connection is unavailable".into());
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
                        #[cfg(test)]
                        let changed = matches!(error, LinkError::OwnershipChanged);
                        let _ = owner.update(cx, |owner, cx| {
                            owner.raise(format!("Tasks are read-only: {error}"), cx);
                        });
                        #[cfg(test)]
                        if changed {
                            let transport = link.clone();
                            let _ = owner.update(cx, |owner, cx| {
                                owner.mirror_ownership_changed(transport, cx)
                            });
                            break;
                        }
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
                    let Ok(ready) = owner.update(cx, |owner, cx| {
                        if owner.is_shut_down() {
                            return None;
                        }
                        owner.publish_pane_chats(cx);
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
                        pr,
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
                                    owner.worker_snapshot(workers, store_changed, pr, cx);
                                }
                            })
                            .is_err()
                        {
                            return;
                        }
                        activity = true;
                    } else if let Some(events) = watch.as_ref() {
                        match events.receiver.try_recv() {
                            Ok(Ok(mut snapshot)) => {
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
                                let pr = if let Some(json) = snapshot.pr_watch_json.take() {
                                    let Ok((live, previous)) = owner.update(cx, |owner, cx| {
                                        (
                                            cx.try_global::<crate::pr_live::LivePrs>().cloned(),
                                            owner
                                                .mirror
                                                .as_ref()
                                                .and_then(|mirror| mirror.pr_json.clone()),
                                        )
                                    }) else {
                                        return;
                                    };
                                    if let Some(live) = live {
                                        cx.background_spawn(async move {
                                            live.prepare_snapshot(
                                                json,
                                                previous.as_deref().map(String::as_str),
                                            )
                                        })
                                        .await
                                    } else {
                                        Ok(None)
                                    }
                                } else {
                                    Ok(None)
                                };
                                pending_snapshot = Some(PendingSnapshot {
                                    workers: snapshot,
                                    store,
                                    pr,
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
    #[cfg(test)]
    fn mirror_ownership_changed(&mut self, link: Arc<dyn LocalAgentLink>, cx: &mut Context<Self>) {
        self.agent_disconnected(cx);
        self.mirror = None;
        let result = self.resume_task_host(cx);
        match result {
            Ok(()) => self._agent_link = self.start_agent_link(link, cx),
            Err(error) => self.raise(format!("Tasks are read-only: {error:#}"), cx),
        }
    }
    /// A rejected reconnect revokes mirror authority. Hosting is possible only
    /// after acquiring the same task lock as a fresh startup, never from PID data.
    #[cfg(test)]
    fn resume_task_host(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let lock = HostLock::try_acquire(
            self.process_root(),
            gitterm_core::state_lock::TASK_LOCK_FILE,
        )?
        .context("another process holds the task lock")?;
        let services = self.host.services().clone();
        let html = gitterm_browser::browser_control::html_preview_runner_in(&services);
        let sender = self.host.command_sender();
        let (connection, server) = if self.ephemeral_listeners {
            gitterm_core::task_mcp::prepare_on(
                ListenerBind::LoopbackEphemeral,
                services.task_mcp().token().to_owned(),
                sender,
                html,
                SERVER_VERSION,
            )
        } else {
            gitterm_core::task_mcp::prepare(
                services.task_mcp().instance_id(),
                sender,
                html,
                SERVER_VERSION,
            )
        }
        .context("bind task MCP after ownership changed")?;
        // The task lock is held before startup reconciliation can save anything.
        let store = direct_store_at(lock.root())?;
        self.host.replace_store(Some(store));
        launch::restore_task_launch_queue(&mut self.host, &self.iced_config)?;
        self.agent = agent::AgentHost::recover(&self.host)?;
        let servers = self.servers.as_mut().context(SHUT_DOWN)?;
        let (send, receive) = std::sync::mpsc::channel();
        servers.jobs.push(servers.runtime.spawn(async move {
            let result = server.run().await.map_err(|error| error.to_string());
            let _ = send.send(result);
        }));
        servers.task_mcp = Some(connection);
        servers.task_available = true;
        self.server_events
            .push(cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                let mut poll = IngressPoll::default();
                loop {
                    match receive.try_recv() {
                        Ok(result) => {
                            let _ = owner
                                .update(cx, |owner, cx| owner.server_stopped(false, result, cx));
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            let _ = owner.update(cx, |owner, cx| {
                                owner.server_stopped(
                                    false,
                                    Err("Task MCP worker stopped".into()),
                                    cx,
                                )
                            });
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            cx.background_executor().timer(poll.empty_poll(false)).await
                        }
                    }
                }
            }));
        self.task_lock = Some(Arc::new(lock));
        self.resume_browser_host(cx)?;
        self.task_read_only = false;
        if let Some(prs) = cx
            .try_global::<crate::pr_live::LivePrs>()
            .filter(|p| p.is_mirror())
            .cloned()
        {
            crate::pr_live::LivePrs::install(
                Arc::new(self.host.services().clone()),
                prs.auto_tell,
                None,
                cx,
            );
        }
        self.own_tasks = self
            .host
            .store()
            .as_ref()
            .map(|store| {
                store
                    .tasks()
                    .iter()
                    .map(|task| task.task_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.plan_limits = Some(gitterm_core::limits::PlanLimitsState::load(
            &self.iced_config,
        ));
        self._reseed = None;
        self.notice = self.agent_task_failure.clone();
        self.start_task_ticks(cx);
        cx.notify();
        Ok(())
    }
    /// Re-enter local browser ownership only after the task lock is acquired.
    #[cfg(test)]
    fn resume_browser_host(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let services = Arc::new(self.host.services().clone());
        let servers = self.servers.as_mut().context(SHUT_DOWN)?;
        if servers.browser.is_some() {
            return Ok(());
        }
        let (send, receive) = std::sync::mpsc::channel();
        let (connection, server) = {
            let _entered = servers.runtime.enter();
            if self.ephemeral_listeners {
                gitterm_browser::browser_mcp::prepare_scoped(
                    services,
                    ListenerBind::LoopbackEphemeral,
                    SERVER_VERSION,
                )
            } else {
                gitterm_browser::browser_mcp::prepare_production_scoped(services, SERVER_VERSION)
            }
        }
        .context("bind browser MCP after ownership changed")?;
        let server = server.with_caller_admission(Arc::new(move |uid, expected| {
            let send = send.clone();
            Box::pin(async move {
                let (reply, result) = tokio::sync::oneshot::channel();
                send.send((uid, expected, reply))
                    .map_err(|_| "Browser caller admission closed".to_string())?;
                result
                    .await
                    .map_err(|_| "Browser caller admission stopped".to_string())?
            })
        }));
        let (stopped, result) = std::sync::mpsc::channel();
        servers.jobs.push(servers.runtime.spawn(async move {
            let _ = stopped.send(server.run().await);
        }));
        servers.browser = Some(connection);
        servers.browser_available = true;
        self._browser_admission = cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
            let mut poll = IngressPoll::default();
            loop {
                match receive.try_recv() {
                    Ok((uid, expected, reply)) => {
                        poll.activity();
                        let admission = owner
                            .update(cx, |owner, cx| owner.caller_admission(&uid, expected, cx))
                            .unwrap_or_else(|_| Err("Browser caller owner stopped".into()));
                        let _ = reply.send(admission);
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor().timer(poll.empty_poll(false)).await
                    }
                }
            }
        });
        self.server_events
            .push(cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                let mut poll = IngressPoll::default();
                loop {
                    match result.try_recv() {
                        Ok(result) => {
                            let _ = owner
                                .update(cx, |owner, cx| owner.server_stopped(true, result, cx));
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            cx.background_executor().timer(poll.empty_poll(false)).await
                        }
                    }
                }
            }));
        Ok(())
    }

    pub(crate) fn chat_mcp_ready(&self) -> bool {
        self.mirror.as_ref().is_none_or(|mirror| {
            self.agent.linked() && mirror.mcp.is_some() && mirror.browser.is_some()
        })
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

    #[cfg(test)]
    pub(crate) fn test_expire_pr_refresh(&mut self) {
        self.mirror.as_mut().unwrap().last_pr_refresh =
            Some(Instant::now() - Duration::from_secs(60));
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
        pr: Result<Option<crate::pr_live::PreparedSnapshot>, String>,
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
        let mut pr_changed = false;
        match pr {
            Ok(Some(prepared)) => {
                if let Some(live) = cx.try_global::<crate::pr_live::LivePrs>() {
                    let rendered_changed = prepared.rendered_changed;
                    let now = Instant::now();
                    let refresh = rendered_changed
                        || (prepared.timestamp_changed
                            && mirror.last_pr_refresh.is_none_or(|last| {
                                now.duration_since(last) >= Duration::from_secs(60)
                            }));
                    match live.accept_snapshot(prepared) {
                        Ok(json) => {
                            mirror.pr_json = Some(Arc::new(json));
                            pr_changed = rendered_changed;
                            if refresh {
                                mirror.last_pr_refresh = Some(now);
                                #[cfg(test)]
                                crate::roster_sync_tests::PR_REFRESHES
                                    .set(crate::roster_sync_tests::PR_REFRESHES.get() + 1);
                                cx.refresh_windows();
                            }
                        }
                        Err(error) => self.raise(error, cx),
                    }
                }
            }
            Ok(None) => {}
            Err(error) => self.raise(error, cx),
        }
        if workers_changed || store_changed || pr_changed {
            cx.notify();
        }
    }
    pub(super) fn mirror_disconnected(&mut self, cx: &mut Context<Self>) {
        if let Some(live) = cx
            .try_global::<crate::pr_live::LivePrs>()
            .filter(|p| p.is_mirror())
        {
            live.mirror_unavailable("Agent disconnected; PR state may be stale".into());
            cx.refresh_windows();
        }
        self.clear_worker_snapshot();
        if let Some(mirror) = &mut self.mirror {
            mirror.mcp = None;
            mirror.browser = None;
            mirror.pr_json = None;
            mirror.last_pr_refresh = None;
            mirror.link_generation.clear();
            mirror.panes = None;
        }
    }
    pub(crate) fn set_pane_chat_metadata(&mut self, panes: Vec<(String, String, bool)>, cx: &App) {
        if let Some(mirror) = &mut self.mirror {
            mirror.metadata = panes
                .into_iter()
                .map(|(uid, label, active)| (uid, (label, active)))
                .collect();
            self.publish_pane_chats(cx);
        }
    }
    pub(super) fn publish_pane_chats(&mut self, cx: &App) {
        if self.mirror.is_none() || !self.agent.linked() {
            return;
        }
        let snapshot = self.pane_chat_snapshot(cx);
        if self
            .mirror
            .as_ref()
            .is_some_and(|mirror| mirror.panes.as_ref() == Some(&snapshot))
        {
            return;
        }
        if self.agent.send(Command::PaneChats(snapshot.clone())) {
            self.mirror.as_mut().unwrap().panes = Some(snapshot);
        }
    }
    pub(super) fn pane_chat_snapshot(&self, cx: &App) -> PaneChats {
        let Some(source) = cx.try_global::<crate::work_sidebar::IcedWorkSource>() else {
            return PaneChats { chats: vec![] };
        };
        let Some(owner) = source.owner.upgrade() else {
            return PaneChats { chats: vec![] };
        };
        let owner = owner.read(cx);
        let mut chats: Vec<_> = owner
            .chats
            .values()
            .filter_map(|pane| {
                let pane = pane.read(cx);
                if pane.is_agent_local() || pane.host_delivery_closing() {
                    return None;
                }
                let (workspace, session) = pane.tab_context()?;
                let workspace_config = owner.iced_workspace(workspace)?;
                let target = pane.target();
                let cwd = pane.cwd().to_path_buf();
                let home = PathBuf::from(workspace_config.home_dir());
                let metadata = self
                    .mirror
                    .as_ref()
                    .and_then(|mirror| mirror.metadata.get(&target.session_uid));
                let label = metadata.map(|(label, _)| label.clone()).unwrap_or_else(|| {
                    self.folder_labels
                        .get(&cwd)
                        .and_then(|label| label.clone())
                        .unwrap_or_else(|| {
                            cwd.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| workspace_config.name.clone())
                        })
                });
                Some(PaneChat {
                    session_uid: target.session_uid.clone(),
                    busy: pane.is_working(),
                    chat_session_id: pane.chat_session_id(),
                    workspace: workspace_config.name.clone(),
                    cwd,
                    home: home.clone(),
                    repos: workspace_config.repos.iter().map(PathBuf::from).collect(),
                    remote: pane.is_remote()
                        || workspace_config.is_legacy_remote()
                        || crate::workspace_config::workspace_remote_id(workspace_config).is_some(),
                    target: Some(target),
                    workspace_uid: crate::layout::stable_path_hash(&home),
                    label,
                    active: metadata.map_or_else(
                        || {
                            owner.model.active() == Some(workspace)
                                && owner.model.active_sessions.get(&workspace) == Some(&session)
                        },
                        |(_, active)| *active,
                    ),
                })
            })
            .collect();
        chats.sort_by(|a, b| a.session_uid.cmp(&b.session_uid));
        PaneChats { chats }
    }
    pub(super) fn deliver_to_pane(
        &mut self,
        delivery: gitterm_core::remote::task_host_link::DeliverToPane,
        cx: &mut Context<Self>,
    ) {
        if self.mirror.is_none() || !self.agent.linked() {
            return;
        }
        // Read the recipient ledger on every request, including after app restart.
        // Corruption or an unreadable ledger fails closed before any submission.
        let receipt_path = self.iced_config.join("pane-deliveries.json");
        let loaded = match std::fs::read(&receipt_path) {
            Ok(bytes) => serde_json::from_slice::<HashMap<String, PaneDeliveryResult>>(&bytes)
                .map_err(|e| format!("Read pane delivery receipts: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(e) => Err(format!("Read pane delivery receipts: {e}")),
        };
        let mut receipts = match loaded {
            Ok(receipts) => receipts,
            Err(error) => {
                self.agent
                    .send(Command::PaneDeliveryResult(PaneDeliveryResult {
                        id: delivery.id,
                        status: "held".into(),
                        detail: error,
                    }));
                return;
            }
        };
        if let Some(result) = receipts.get(&delivery.id) {
            self.agent.send(Command::PaneDeliveryResult(result.clone()));
            return;
        }
        let pane = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| source.owner.upgrade())
            .and_then(|owner| {
                owner
                    .read(cx)
                    .chats
                    .values()
                    .find(|pane| pane.read(cx).target().session_uid == delivery.session_uid)
                    .cloned()
            });
        let mut terminal = false;
        let (status, detail) = match pane {
            None => ("held", "Pane is not open".into()),
            Some(pane) if pane.read(cx).is_working() || pane.read(cx).host_delivery_closing() => {
                ("held", "Pane is busy or closing".into())
            }
            Some(pane) if pane.read(cx).is_agent_local() || pane.read(cx).is_remote() => {
                terminal = true;
                (
                    "failed",
                    "Delivery target is not an app-owned local pane".into(),
                )
            }
            Some(pane) => {
                use gitterm_gpui_chat::adapter::ReceiptState;
                // Reserve durably before the harness can accept the prompt. If the
                // app exits mid-submit, retries retain this uncertain receipt.
                let reserved = PaneDeliveryResult {
                    id: delivery.id.clone(),
                    status: "held".into(),
                    detail: "Pane submission outcome is unknown".into(),
                };
                receipts.insert(delivery.id.clone(), reserved);
                if let Err(error) = save_pane_receipts(&receipt_path, &receipts) {
                    self.agent
                        .send(Command::PaneDeliveryResult(PaneDeliveryResult {
                            id: delivery.id,
                            status: "held".into(),
                            detail: error,
                        }));
                    return;
                }
                let receipt = pane.update(cx, |pane, cx| {
                    pane.submit_prompt_from_host(delivery.prompt, self, cx)
                });
                match receipt.state {
                    ReceiptState::ChannelAccepted
                    | ReceiptState::Written
                    | ReceiptState::Resolved => {
                        terminal = true;
                        ("delivered", String::new())
                    }
                    ReceiptState::Rejected(error) => {
                        terminal = true;
                        ("failed", error)
                    }
                    // Unknown submission is retained too, so retries cannot duplicate it.
                    state => {
                        terminal = true;
                        ("held", state.label())
                    }
                }
            }
        };
        let result = PaneDeliveryResult {
            id: delivery.id,
            status: status.into(),
            detail,
        };
        if terminal {
            receipts.insert(result.id.clone(), result.clone());
            if let Err(error) = save_pane_receipts(&receipt_path, &receipts) {
                self.agent
                    .send(Command::PaneDeliveryResult(PaneDeliveryResult {
                        id: result.id,
                        status: "held".into(),
                        detail: error,
                    }));
                return;
            }
        }
        self.agent.send(Command::PaneDeliveryResult(result));
        self.publish_pane_chats(cx);
    }
}

fn save_pane_receipts(
    path: &Path,
    receipts: &HashMap<String, PaneDeliveryResult>,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(receipts)
        .map_err(|e| format!("Encode pane delivery receipts: {e}"))?;
    gitterm_core::merge_plan::write_atomically(path, &bytes)
}
