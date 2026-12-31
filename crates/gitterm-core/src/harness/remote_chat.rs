//! Remote Claude chat launch and supervision, independent of a frontend.
//! Persistent agents own their processes: explicit Shutdown stops a chat;
//! dropping or shutting down the local Session only detaches. Legacy agents
//! retain their stream-lifetime behavior.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::chat::runtime::Session;
use crate::chat::types::{AgentBackendConfig, HarnessCommand, HarnessEvent};
use crate::harness::claude::ClaudeSessionConfig;
use crate::remote::client::{
    ClaudeChatEventStream, ClaudeChatFrame, ClaudeChatFrameStream, ClaudeChatOpen,
    ClaudeChatOpened, RemoteAgentBackend, RemoteAgentClientConfig, RemoteAgentClientError,
    RemoteAgentHandshake,
};

/// Agents advertising this capability keep chats alive across connections.
pub const CLAUDE_CHAT_PERSISTENT_CAPABILITY: &str = "claude_chat_persistent";

pub const LOCAL_HOST_CAPABILITY: &str = "local_host";
pub const ACP_CHAT_CAPABILITY: &str = "acp_chat";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteAcpChatStart {
    pub workspace_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_tab_id: Option<String>,
    pub session_uid: String,
    pub cwd: String,
    pub resume: Option<String>,
    pub config: AgentBackendConfig,
}
pub const CLAUDE_DURABLE_OPEN_CAPABILITY: &str = "claude_durable_open";

// Durable-open responses carry these reasons verbatim for client recovery actions.
pub const ICED_PROBE_FAILED: &str = "Could not check whether the old GitTerm is running";
pub const ICED_RESUME_BLOCKED: &str = "Close the old GitTerm (Iced) to continue this chat here";
pub const UNCONFIRMED_LAUNCH: &str =
    "Claude launch identity was not confirmed; this session requires recovery";

/// The first message of a remote chat stream: the session config minus
/// what cannot cross machines. MCP servers point at this Mac's GitTerm and
/// the wire log is a local directory, so neither travels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteClaudeChatStart {
    /// A directory on the agent's machine.
    pub cwd: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace: String,
    /// Stable identity assigned by the owning host's workspace document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_uid: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_uid: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gitterm_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub persist: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub permission_mode: String,
    pub effort: Option<String>,
    pub resume: Option<String>,
    pub chrome: bool,
    /// Guideline text read by the desktop from its shared source file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guidelines: Option<String>,
}

impl RemoteClaudeChatStart {
    /// Local-only launch: the agent supplies its own MCP endpoints and credentials.
    pub fn from_local_config(
        config: &ClaudeSessionConfig,
        workspace: String,
        session_uid: String,
        persist: bool,
        allowed_tools: Vec<String>,
    ) -> Result<Self, String> {
        let mut without_mcp = config.clone();
        without_mcp.mcp_servers.clear();
        let mut start = Self::from_config(&without_mcp)?;
        start.workspace = workspace;
        start.session_uid = session_uid;
        start.gitterm_tools = true;
        start.persist = persist;
        start.allowed_tools = allowed_tools;
        Ok(start)
    }

    /// The remote start for a desktop config. A config carrying MCP servers
    /// is refused rather than started without them.
    pub fn from_config(config: &ClaudeSessionConfig) -> Result<Self, String> {
        if !config.mcp_servers.is_empty() {
            return Err(format!(
                "{} MCP server(s) cannot be attached to a chat on a remote machine",
                config.mcp_servers.len()
            ));
        }
        if let Some(dir) = &config.wire_log_dir {
            remote_log(&format!(
                "wire log {} is local-only; a remote chat does not keep one",
                dir.display()
            ));
        }
        let guidelines = config
            .guidelines_file
            .as_ref()
            .map(|path| {
                std::fs::read_to_string(path).map_err(|error| {
                    format!(
                        "read guidelines {} for remote chat: {error}",
                        path.display()
                    )
                })
            })
            .transpose()?;
        Ok(Self {
            cwd: config.cwd.to_string_lossy().into_owned(),
            workspace: String::new(),
            workspace_uid: None,
            session_uid: String::new(),
            gitterm_tools: false,
            persist: false,
            allowed_tools: Vec::new(),
            model: config.model.clone(),
            permission_mode: config.permission_mode.clone(),
            effort: config.effort.clone(),
            resume: config.resume.clone(),
            chrome: config.chrome,
            guidelines,
        })
    }

    /// The agent side's session config, run in `cwd` (the validated,
    /// canonical form of `self.cwd`).
    pub fn into_config(self, cwd: PathBuf) -> ClaudeSessionConfig {
        ClaudeSessionConfig {
            snapshot_facts_dir: None,
            cwd,
            model: self.model,
            permission_mode: self.permission_mode,
            effort: self.effort,
            resume: self.resume,
            wire_log_dir: None,
            mcp_servers: Vec::new(),
            chrome: self.chrome,
            guidelines_file: None,
            guidelines_content: self.guidelines,
        }
    }
}

/// Start `claude` on a remote machine through its GitTerm agent's
/// `ClaudeChat` stream, or attach to the chat already running there
/// for `config.resume`. Same handle as `spawn`: commands go out over
/// the stream and events come back on the channel.
///
/// On an agent that owns its chats ("claude_chat_persistent") the chat
/// outlives the connection: a lost connection is retried with backoff
/// (capped at 30 s) for as long as the handle lives, resuming after the
/// last event seen, and shows as `RemoteDisconnected` then
/// `RemoteReconnected` (with `history_gap` when events were missed).
/// Dropping the handle detaches and leaves the chat running; send
/// `Shutdown` first to stop it.
///
/// On an older agent the process lives as long as the stream: dropping
/// the handle stops it, and a lost connection arrives as `Error`
/// followed by `ProcessExited { code: None }`. Either way, failing to
/// reach the agent at all does too.
pub fn spawn_remote(
    backend: impl RemoteChatTransport,
    config: ClaudeSessionConfig,
) -> (Session, mpsc::UnboundedReceiver<HarnessEvent>) {
    remote(backend, config, None, None)
}

/// Attach to chat `chat_id`, which `ListClaudeChats` reported running
/// on an agent that owns its chats, without replay (the tab reads the
/// transcript). Never starts a process: a chat that has stopped since
/// arrives as `Error` then `ProcessExited { code: None }`, and the next
/// message starts one as usual. `config` is the tab's own, for the
/// start that follows such an exit. Otherwise as `spawn_remote`.
pub fn attach_remote(
    backend: impl RemoteChatTransport,
    config: ClaudeSessionConfig,
    chat_id: String,
) -> (Session, mpsc::UnboundedReceiver<HarnessEvent>) {
    remote(backend, config, Some(chat_id), None)
}

/// Start or attach a local agent chat, using the capability-gated local start.
/// The server independently enforces loopback plus its own token.
pub fn spawn_local(
    backend: impl RemoteChatTransport,
    config: ClaudeSessionConfig,
    start: RemoteClaudeChatStart,
    chat_id: Option<String>,
) -> (Session, mpsc::UnboundedReceiver<HarnessEvent>) {
    remote(backend, config, chat_id, Some(start))
}

/// A host-owned ACP session uses the same sequenced client as Claude.
pub fn spawn_acp(
    backend: RemoteAgentBackend,
    mut start: RemoteAcpChatStart,
    persist: impl FnOnce() -> Result<String, String> + Send + 'static,
    visible: tokio::sync::watch::Receiver<bool>,
) -> Result<(Session, mpsc::UnboundedReceiver<HarnessEvent>), String> {
    Ok(spawn_chat_link(
        "acp-agent-session",
        move |commands, events| async move {
            let start_json = match persist().and_then(|id| {
                start.catalog_tab_id = Some(id);
                serde_json::to_string(&start).map_err(|error| error.to_string())
            }) {
                Ok(json) => json,
                Err(error) => {
                    let _ = events.send(HarnessEvent::Error(format!(
                        "Save ACP tab identity: {error}"
                    )));
                    let _ = events.send(HarnessEvent::ProcessExited { code: None });
                    return;
                }
            };
            if commands.is_closed() && commands.is_empty() {
                return;
            }
            let machine = backend.config().name.clone();
            let remote = format!("{} ({})", machine, backend.config().endpoint);
            let error = match backend.handshake().await {
                Ok(handshake)
                    if handshake
                        .capabilities
                        .iter()
                        .any(|c| c == ACP_CHAT_CAPABILITY) =>
                {
                    return RemoteChatLink::new(
                        AcpTransport(backend),
                        machine,
                        remote,
                        start_json,
                        commands,
                        events,
                        None,
                    )
                    .with_visibility(visible)
                    .run()
                    .await;
                }
                Ok(_) => format!("{remote} does not support ACP chats. Update the GitTerm agent."),
                Err(error) => {
                    format!("Could not reach the GitTerm agent for ACP at {remote}: {error}")
                }
            };
            let _ = events.send(HarnessEvent::Error(error));
            let _ = events.send(HarnessEvent::ProcessExited { code: None });
        },
    ))
}

fn remote(
    backend: impl RemoteChatTransport,
    config: ClaudeSessionConfig,
    chat_id: Option<String>,
    local_start: Option<RemoteClaudeChatStart>,
) -> (Session, mpsc::UnboundedReceiver<HarnessEvent>) {
    spawn_chat_link("claude-remote-session", move |commands, events| {
        run_agent_session(backend, config, chat_id, local_start, commands, events)
    })
}

fn spawn_chat_link<F, Fut>(
    name: &'static str,
    run: F,
) -> (Session, mpsc::UnboundedReceiver<HarnessEvent>)
where
    F: FnOnce(mpsc::UnboundedReceiver<HarnessCommand>, mpsc::UnboundedSender<HarnessEvent>) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = ()>,
{
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let spawn_result = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ev_tx.send(HarnessEvent::Error(format!(
                        "could not start the agent chat client: {e}"
                    )));
                    let _ = ev_tx.send(HarnessEvent::ProcessExited { code: None });
                    return;
                }
            };
            rt.block_on(run(cmd_rx, ev_tx));
        });
    let remote_thread = match spawn_result {
        Ok(thread) => Some(thread),
        Err(e) => {
            remote_log(&format!("could not spawn remote session thread: {e}"));
            None
        }
    };
    // An older agent stops the process when the stream closes, which
    // dropping the handle does; a newer one keeps it running.
    (Session::from_remote_port(cmd_tx, remote_thread), ev_rx)
}

fn remote_log(msg: &str) {
    eprintln!("[remote-chat] {msg}");
}

/// First wait before reconnecting a remote chat; doubles per failure.
const RECONNECT_FIRST_DELAY: Duration = Duration::from_secs(1);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);
/// How long a dropped handle keeps reconnecting to deliver a `Shutdown`
/// the connection lost.
const SHUTDOWN_DELIVERY_WINDOW: Duration = Duration::from_secs(15);

/// Remote wire boundary. Frontends may substitute synthetic streams without a server.
#[allow(async_fn_in_trait)]
pub trait RemoteChatTransport: Send + 'static {
    fn config(&self) -> &RemoteAgentClientConfig;
    async fn handshake(&self) -> Result<RemoteAgentHandshake, RemoteAgentClientError>;
    async fn claude_chat_attach(
        &self,
        open: ClaudeChatOpen,
        commands: mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatFrameStream, RemoteAgentClientError>;
    async fn claude_chat(
        &self,
        start: String,
        commands: mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatEventStream, RemoteAgentClientError>;
    fn replays_initial_history(&self) -> bool {
        false
    }
    /// The first-open failure text, which names the provider.
    fn open_failure(&self) -> &'static str {
        "could not start Claude"
    }
}

impl RemoteChatTransport for RemoteAgentBackend {
    fn config(&self) -> &RemoteAgentClientConfig {
        RemoteAgentBackend::config(self)
    }
    async fn handshake(&self) -> Result<RemoteAgentHandshake, RemoteAgentClientError> {
        RemoteAgentBackend::handshake(self).await
    }
    async fn claude_chat_attach(
        &self,
        open: ClaudeChatOpen,
        commands: mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatFrameStream, RemoteAgentClientError> {
        RemoteAgentBackend::claude_chat_attach(self, open, commands).await
    }
    async fn claude_chat(
        &self,
        start: String,
        commands: mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatEventStream, RemoteAgentClientError> {
        RemoteAgentBackend::claude_chat(self, start, commands).await
    }
}

struct AcpTransport(RemoteAgentBackend);
impl RemoteChatTransport for AcpTransport {
    fn open_failure(&self) -> &'static str {
        "could not open chat"
    }
    fn config(&self) -> &RemoteAgentClientConfig {
        self.0.config()
    }
    async fn handshake(&self) -> Result<RemoteAgentHandshake, RemoteAgentClientError> {
        self.0.handshake().await
    }
    async fn claude_chat_attach(
        &self,
        open: ClaudeChatOpen,
        commands: mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatFrameStream, RemoteAgentClientError> {
        self.0.acp_chat_attach(open, commands).await
    }
    async fn claude_chat(
        &self,
        _start: String,
        _commands: mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatEventStream, RemoteAgentClientError> {
        Err(RemoteAgentClientError::new(
            "ACP requires a sequenced agent stream",
        ))
    }
    fn replays_initial_history(&self) -> bool {
        true
    }
}

/// Relay one remote chat: commands out as JSON, events back from JSON.
/// Picks the agent's protocol from its handshake. `chat_id`: attach to
/// that running chat instead of starting (or attaching by resume id).
async fn run_agent_session(
    backend: impl RemoteChatTransport,
    config: ClaudeSessionConfig,
    chat_id: Option<String>,
    local_start: Option<RemoteClaudeChatStart>,
    commands: mpsc::UnboundedReceiver<HarnessCommand>,
    events: mpsc::UnboundedSender<HarnessEvent>,
) {
    let local = local_start.is_some();
    let durable_open = local_start
        .as_ref()
        .is_some_and(|start| start.workspace_uid.is_some());
    let client = backend.config();
    let remote = format!("{} ({})", client.name, client.endpoint);
    let fail = |msg: String| {
        remote_log(&msg);
        let _ = events.send(if durable_open {
            HarnessEvent::RemoteChatOpenFailed { reason: msg }
        } else {
            HarnessEvent::Error(msg)
        });
        let _ = events.send(HarnessEvent::ProcessExited { code: None });
    };
    let start = match local_start
        .map(Ok)
        .unwrap_or_else(|| RemoteClaudeChatStart::from_config(&config))
    {
        Ok(start) => start,
        Err(e) => return fail(format!("could not start Claude on {remote}: {e}")),
    };
    let start_json = match serde_json::to_string(&start) {
        Ok(json) => json,
        Err(e) => return fail(format!("could not encode the start for {remote}: {e}")),
    };
    remote_log(&format!(
        "start on {remote}: cwd {} model {:?} mode {} resume {:?}",
        start.cwd, start.model, start.permission_mode, start.resume
    ));
    let machine = client.name.clone();
    let persistent = match backend.handshake().await {
        Ok(handshake) => {
            if start.workspace_uid.is_some()
                && !handshake
                    .capabilities
                    .iter()
                    .any(|c| c == CLAUDE_DURABLE_OPEN_CAPABILITY)
            {
                return fail(format!(
                    "{remote} needs an update to open registered Claude chats"
                ));
            }
            if local
                && !handshake
                    .capabilities
                    .iter()
                    .any(|c| c == LOCAL_HOST_CAPABILITY)
            {
                return fail(format!("{remote} does not support local_host"));
            }
            handshake
                .capabilities
                .iter()
                .any(|c| c == CLAUDE_CHAT_PERSISTENT_CAPABILITY)
        }
        Err(e) => return fail(format!("could not reach {remote}: {e}")),
    };
    if persistent {
        RemoteChatLink::new(
            backend, machine, remote, start_json, commands, events, chat_id,
        )
        .with_durable_open(durable_open)
        .run()
        .await;
    } else if let Some(chat_id) = chat_id {
        fail(format!(
            "cannot attach to chat {chat_id}: {remote} predates claude_chat_persistent"
        ));
    } else {
        remote_log(&format!(
            "{remote} predates claude_chat_persistent; the chat lives as long as this connection"
        ));
        run_legacy_remote_session(backend, remote, start_json, commands, events).await;
    }
}

/// How one attached stream of a persistent remote chat ended.
enum StreamEnd {
    /// The chat's process exited; its exit was forwarded.
    Exited,
    /// The handle was dropped and the agent closed the stream: detached.
    Detached,
    /// The tab stopped listening.
    UiGone,
    Hidden,
    /// The connection failed; reconnect.
    Lost(String),
}

/// A remote chat on an agent that owns its chats: attach, relay, and on a
/// lost connection reattach after the last seq seen, for as long as the
/// handle lives.
struct RemoteChatLink<B> {
    backend: B,
    /// The machine's display name, for the reconnect notice.
    machine: String,
    /// Name and endpoint, for logs.
    remote: String,
    start_json: String,
    commands: mpsc::UnboundedReceiver<HarnessCommand>,
    events: mpsc::UnboundedSender<HarnessEvent>,
    /// The chat: given when attaching to a listed one, otherwise known
    /// once the agent has answered the first start.
    chat_id: Option<String>,
    /// The agent has answered an attach on this link; later opens resume
    /// after `last_seq`.
    attached_once: bool,
    durable_open: bool,
    read_only_reason: Option<String>,
    /// The last sequenced event forwarded to the tab.
    last_seq: u64,
    runtime_generation: Option<String>,
    /// The current stream resumed without a gap: the tab already has every
    /// redelivered event except, possibly, a runtime request.
    replay_only: bool,
    /// Runtime requests forwarded and not yet resolved, so a redelivered
    /// one the tab is already showing is not shown twice.
    open_requests: std::collections::HashSet<String>,
    /// Commands not yet handed to a stream (sent while connecting).
    queued: VecDeque<HarnessCommand>,
    handle_dropped: bool,
    shutdown_requested: Option<HarnessCommand>,
    /// A `RemoteDisconnected` notice is showing.
    disconnected: bool,
    backoff: Duration,
    visibility: Option<tokio::sync::watch::Receiver<bool>>,
}

impl<B: RemoteChatTransport> RemoteChatLink<B> {
    fn new(
        backend: B,
        machine: String,
        remote: String,
        start_json: String,
        commands: mpsc::UnboundedReceiver<HarnessCommand>,
        events: mpsc::UnboundedSender<HarnessEvent>,
        chat_id: Option<String>,
    ) -> Self {
        Self {
            backend,
            machine,
            remote,
            start_json,
            commands,
            events,
            chat_id,
            attached_once: false,
            durable_open: false,
            read_only_reason: None,
            last_seq: 0,
            runtime_generation: None,
            replay_only: false,
            open_requests: Default::default(),
            queued: VecDeque::new(),
            handle_dropped: false,
            shutdown_requested: None,
            disconnected: false,
            backoff: RECONNECT_FIRST_DELAY,
            visibility: None,
        }
    }

    fn with_durable_open(mut self, durable_open: bool) -> Self {
        self.durable_open = durable_open;
        self
    }

    fn with_visibility(mut self, visible: tokio::sync::watch::Receiver<bool>) -> Self {
        self.visibility = Some(visible);
        self
    }

    async fn run(mut self) {
        let mut shutdown_deadline: Option<tokio::time::Instant> = None;
        loop {
            if !self.wait_until_visible().await {
                return;
            }
            if self.handle_dropped {
                if self.shutdown_requested.is_none() {
                    remote_log(&format!("{}: handle dropped; detached", self.remote));
                    return;
                }
                // The connection may have taken the Shutdown with it;
                // sending it again is harmless.
                let command = self.shutdown_requested.clone().expect("shutdown requested");
                if !self.queued.contains(&command) {
                    self.queued.push_back(command);
                }
                let deadline = *shutdown_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + SHUTDOWN_DELIVERY_WINDOW);
                if tokio::time::Instant::now() >= deadline {
                    remote_log(&format!(
                        "{}: could not deliver Shutdown within {}s; the chat keeps running there until its idle stop",
                        self.remote,
                        SHUTDOWN_DELIVERY_WINDOW.as_secs()
                    ));
                    return;
                }
            }
            let open = match (&self.chat_id, &self.runtime_generation) {
                (None, _) => ClaudeChatOpen::Start {
                    start_json: self.start_json.clone(),
                },
                (Some(chat_id), Some(generation)) => ClaudeChatOpen::AcpChat {
                    chat_id: chat_id.clone(),
                    after_seq: self.last_seq,
                    runtime_generation: generation.clone(),
                },
                (Some(chat_id), None) => ClaudeChatOpen::Chat {
                    chat_id: chat_id.clone(),
                    after_seq: self.attached_once.then_some(self.last_seq),
                },
            };
            let (out_tx, out_rx) = mpsc::unbounded_channel::<String>();
            let error = match self.backend.claude_chat_attach(open, out_rx).await {
                Ok(stream) => match self.relay(stream, out_tx).await {
                    StreamEnd::Exited | StreamEnd::Detached | StreamEnd::UiGone => return,
                    StreamEnd::Hidden => continue,
                    StreamEnd::Lost(error) => error,
                },
                Err(e) if e.is_not_found() => {
                    if self.durable_open && !self.attached_once && self.chat_id.is_some() {
                        while let Ok(command) = self.commands.try_recv() {
                            self.remember_shutdown(&command);
                            self.queued.push_back(command);
                        }
                        // Retry a send after an unconfirmed provider released its
                        // reservation. Attaching just to stop a chat must not launch it.
                        if self.shutdown_requested.is_none()
                            && self
                                .queued
                                .iter()
                                .any(|cmd| matches!(cmd, HarnessCommand::SendUserMessage(_)))
                        {
                            self.chat_id = None;
                            continue;
                        }
                    }
                    if self.handle_dropped {
                        remote_log(&format!("{}: the chat has already stopped", self.remote));
                        return;
                    }
                    let msg = format!(
                        "The chat on {} is no longer running (stopped there, or its agent restarted): {e}",
                        self.machine
                    );
                    remote_log(&msg);
                    let _ = self
                        .events
                        .send(if self.durable_open && !self.attached_once {
                            HarnessEvent::RemoteChatOpenFailed { reason: msg }
                        } else {
                            HarnessEvent::Error(msg)
                        });
                    let _ = self.events.send(HarnessEvent::ProcessExited { code: None });
                    return;
                }
                Err(e) => {
                    if !self.attached_once {
                        let msg =
                            format!("{} on {}: {e}", self.backend.open_failure(), self.remote);
                        remote_log(&msg);
                        let error = if let Some(reason) = e
                            .failed_precondition_message()
                            .filter(|_| self.durable_open)
                        {
                            HarnessEvent::RemoteChatRecoveryRequired {
                                reason: reason.into(),
                            }
                        } else if self.durable_open {
                            HarnessEvent::RemoteChatOpenFailed { reason: msg }
                        } else {
                            HarnessEvent::Error(msg)
                        };
                        let _ = self.events.send(error);
                        let _ = self.events.send(HarnessEvent::ProcessExited { code: None });
                        return;
                    }
                    e.to_string()
                }
            };
            if self.durable_open && !self.attached_once {
                let reason = format!("could not open Claude on {}: {error}", self.remote);
                remote_log(&reason);
                let _ = self
                    .events
                    .send(HarnessEvent::RemoteChatOpenFailed { reason });
                let _ = self.events.send(HarnessEvent::ProcessExited { code: None });
                return;
            }
            if self.handle_dropped && self.shutdown_requested.is_none() {
                remote_log(&format!(
                    "{}: connection lost ({error}) after the handle was dropped; detached",
                    self.remote
                ));
                return;
            }
            remote_log(&format!(
                "{}: connection lost ({error}); retrying in {}s",
                self.remote,
                self.backoff.as_secs()
            ));
            if !self.disconnected && !self.handle_dropped {
                self.disconnected = true;
                if self
                    .events
                    .send(HarnessEvent::RemoteDisconnected {
                        machine: self.machine.clone(),
                        error,
                    })
                    .is_err()
                {
                    return;
                }
            }
            if !self.wait_to_retry().await {
                return;
            }
            self.backoff = (self.backoff * 2).min(RECONNECT_MAX_DELAY);
        }
    }

    async fn wait_until_visible(&mut self) -> bool {
        let Some(visibility) = self.visibility.as_mut() else {
            return true;
        };
        if visibility.has_changed().is_err() {
            return false;
        }
        while !*visibility.borrow_and_update() {
            tokio::select! {
                changed = visibility.changed() => {
                    if changed.is_err() {
                        return false;
                    }
                }
                command = self.commands.recv() => {
                    match command {
                        Some(command) => self.queued.push_back(command),
                        None => return false,
                    }
                }
            }
        }
        true
    }

    fn remember_shutdown(&mut self, command: &HarnessCommand) {
        if matches!(command, HarnessCommand::CloseTab)
            || (self.shutdown_requested.is_none() && matches!(command, HarnessCommand::Shutdown))
        {
            self.shutdown_requested = Some(command.clone());
        }
    }

    /// Sleep out the backoff, queueing commands meanwhile. `false` when
    /// the handle was dropped with nothing left to deliver.
    async fn wait_to_retry(&mut self) -> bool {
        let wake = tokio::time::Instant::now() + self.backoff;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(wake) => return true,
                cmd = self.commands.recv(), if !self.handle_dropped => match cmd {
                    Some(cmd) => {
                        self.remember_shutdown(&cmd);
                        self.queued.push_back(cmd);
                    }
                    None => {
                        self.handle_dropped = true;
                        if self.shutdown_requested.is_none() {
                            remote_log(&format!(
                                "{}: handle dropped while reconnecting; detached",
                                self.remote
                            ));
                            return false;
                        }
                    }
                },
            }
        }
    }

    /// Hand one command to the stream. `false` when the stream is closed.
    fn send_command(
        &mut self,
        out_tx: &mpsc::UnboundedSender<String>,
        cmd: HarnessCommand,
    ) -> bool {
        if !matches!(cmd, HarnessCommand::Shutdown | HarnessCommand::CloseTab) {
            if let Some(reason) = &self.read_only_reason {
                if !self.backend.replays_initial_history() {
                    let _ = self.events.send(HarnessEvent::Error(reason.clone()));
                }
                return true;
            }
        }
        self.remember_shutdown(&cmd);
        match serde_json::to_string(&cmd) {
            Ok(json) => {
                if out_tx.send(json).is_err() {
                    // Kept for the next stream.
                    self.queued.push_front(cmd);
                    return false;
                }
                true
            }
            Err(e) => {
                let msg = format!("could not encode {cmd:?} for {}: {e}", self.remote);
                remote_log(&msg);
                let _ = self.events.send(HarnessEvent::Error(msg));
                true
            }
        }
    }

    /// Relay one attached stream until it ends.
    async fn relay(
        &mut self,
        mut stream: ClaudeChatFrameStream,
        out_tx: mpsc::UnboundedSender<String>,
    ) -> StreamEnd {
        use tokio_stream::StreamExt as _;

        let mut out_tx = Some(out_tx);
        let mut opened = false;
        let mut checkout_head = 0;
        let mut exited = false;
        loop {
            tokio::select! {
                cmd = self.commands.recv(), if !self.handle_dropped => match cmd {
                    Some(cmd) => match out_tx.as_ref().filter(|_| opened) {
                        Some(tx) => {
                            let tx = tx.clone();
                            self.send_command(&tx, cmd);
                        }
                        None => {
                            self.remember_shutdown(&cmd);
                            self.queued.push_back(cmd);
                        }
                    },
                    None => {
                        // Handle dropped: closing our half detaches (after
                        // anything queued, such as a Shutdown, goes out).
                        self.handle_dropped = true;
                        if opened {
                            out_tx = None;
                        }
                    }
                },
                item = stream.next() => match item {
                    Some(Ok(ClaudeChatFrame::Opened(info))) => {
                        if opened {
                            remote_log(&format!("{}: a second opened message was ignored", self.remote));
                            continue;
                        }
                        opened = true;
                        checkout_head = info.head_seq;
                        if !self.on_opened(info) {
                            return StreamEnd::UiGone;
                        }
                        if let Some(tx) = out_tx.clone() {
                            while let Some(cmd) = self.queued.pop_front() {
                                if !self.send_command(&tx, cmd) {
                                    break;
                                }
                            }
                        }
                        if self.handle_dropped {
                            out_tx = None;
                        }
                    }
                    Some(Ok(ClaudeChatFrame::Checkout { context, seq })) => {
                        if seq.is_none_or(|seq| seq > checkout_head)
                            && self.events.send(HarnessEvent::CheckoutContext(context)).is_err()
                        {
                            return StreamEnd::UiGone;
                        }
                    }
                    Some(Ok(ClaudeChatFrame::Event { json, seq, redelivered })) => {
                        match self.on_event(&json, seq, redelivered) {
                            Ok(true) => exited = true,
                            Ok(false) => {}
                            Err(()) => return StreamEnd::UiGone,
                        }
                    }
                    Some(Err(e)) => {
                        if exited {
                            return StreamEnd::Exited;
                        }
                        return StreamEnd::Lost(e.to_string());
                    }
                    None => {
                        if exited {
                            return StreamEnd::Exited;
                        }
                        if self.handle_dropped && opened {
                            remote_log(&format!("{}: detached", self.remote));
                            return StreamEnd::Detached;
                        }
                        return StreamEnd::Lost(format!("{} ended the chat stream", self.remote));
                    }
                },
                _ = wait_until_hidden(&mut self.visibility) => return StreamEnd::Hidden,
            }
        }
    }

    /// Take in the agent's answer to an attach. `false` when the tab
    /// stopped listening.
    fn on_opened(&mut self, info: ClaudeChatOpened) -> bool {
        let first = !self.attached_once;
        self.attached_once = true;
        remote_log(&format!(
            "{}: {} chat {} (session {:?}, head seq {}, gap {})",
            self.remote,
            match (first, info.attached) {
                (true, true) => "attached to running",
                (true, false) => "started",
                (false, _) => "reattached to",
            },
            info.chat_id,
            info.claude_session_id,
            info.head_seq,
            info.gap
        ));
        let restarted = !first && self.runtime_generation != info.runtime_generation;
        self.runtime_generation = info.runtime_generation;
        let recovery_changed = self.read_only_reason != info.read_only_reason;
        if !self.backend.replays_initial_history()
            && ((first && self.durable_open)
                || (recovery_changed && info.read_only_reason.is_none()))
            && self
                .events
                .send(HarnessEvent::RemoteChatRegistered {
                    chat_id: info.chat_id.clone(),
                })
                .is_err()
        {
            return false;
        }
        if recovery_changed {
            self.read_only_reason = info.read_only_reason;
            // ACP history streams also send ReadOnly for older clients.
            if !self.backend.replays_initial_history()
                && self.read_only_reason.as_ref().is_some_and(|reason| {
                    self.events
                        .send(HarnessEvent::RemoteChatRecoveryRequired {
                            reason: reason.clone(),
                        })
                        .is_err()
                })
            {
                return false;
            }
        }
        self.chat_id = Some(info.chat_id);
        self.backoff = RECONNECT_FIRST_DELAY;
        if !first && (restarted || info.gap) && self.backend.replays_initial_history() {
            self.queued
                .retain(|command| !matches!(command, HarnessCommand::Answer { .. }));
            for request_id in self.open_requests.drain() {
                if self
                    .events
                    .send(HarnessEvent::RuntimeRequestResolved { request_id })
                    .is_err()
                {
                    return false;
                }
            }
        }
        // From the head on, unless the agent is replaying what we missed.
        self.replay_only = !first && !restarted && !info.gap;
        if !self.replay_only {
            self.last_seq =
                if (first || restarted) && !info.gap && self.backend.replays_initial_history() {
                    0
                } else {
                    info.head_seq
                };
            self.open_requests.clear();
        }
        let history_gap = restarted || info.gap;
        if first {
            return true;
        }
        if !std::mem::take(&mut self.disconnected) && !history_gap {
            return !self.events.is_closed();
        }
        self.events
            .send(HarnessEvent::RemoteReconnected {
                machine: self.machine.clone(),
                history_gap,
            })
            .is_ok()
    }

    /// Forward one event to the tab unless it already has it. `Ok(true)`
    /// for the chat's exit; `Err` when the tab stopped listening.
    fn on_event(&mut self, json: &str, seq: u64, redelivered: bool) -> Result<bool, ()> {
        let ev = match serde_json::from_str::<HarnessEvent>(json) {
            Ok(ev) => ev,
            Err(e) => {
                let msg = format!(
                    "undecodable event from {}: {e}: {}",
                    self.remote,
                    trim_for_log(json, 200)
                );
                remote_log(&msg);
                return self
                    .events
                    .send(HarnessEvent::Error(msg))
                    .map(|_| false)
                    .map_err(|_| ());
            }
        };
        if redelivered {
            let showing = match &ev {
                HarnessEvent::RuntimeRequest { request_id, .. } => {
                    self.open_requests.contains(request_id)
                }
                // Ready, mode, model, effort and the turn start are
                // already on a tab that missed nothing.
                _ => self.replay_only,
            };
            if showing {
                return Ok(false);
            }
        } else if seq != 0 {
            if seq <= self.last_seq {
                return Ok(false);
            }
            if seq != self.last_seq + 1 {
                remote_log(&format!(
                    "{}: event seq {seq} after {}; events in between were not received",
                    self.remote, self.last_seq
                ));
            }
            self.last_seq = seq;
        }
        let exited = matches!(ev, HarnessEvent::ProcessExited { .. });
        match &ev {
            HarnessEvent::RuntimeRequest { request_id, .. } => {
                self.open_requests.insert(request_id.clone());
            }
            HarnessEvent::RuntimeRequestResolved { request_id } => {
                self.open_requests.remove(request_id);
            }
            HarnessEvent::TurnCompleted { .. } | HarnessEvent::ProcessExited { .. } => {
                self.open_requests.clear();
            }
            _ => {}
        }
        self.events.send(ev).map(|_| exited).map_err(|_| ())
    }
}

async fn wait_until_hidden(visibility: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    let Some(visibility) = visibility else {
        return std::future::pending().await;
    };
    while *visibility.borrow_and_update() {
        if visibility.changed().await.is_err() {
            return;
        }
    }
}

/// Relay a remote chat on an agent from before "claude_chat_persistent":
/// the process lives as long as this stream.
async fn run_legacy_remote_session(
    backend: impl RemoteChatTransport,
    remote: String,
    start_json: String,
    mut commands: mpsc::UnboundedReceiver<HarnessCommand>,
    events: mpsc::UnboundedSender<HarnessEvent>,
) {
    use tokio_stream::StreamExt as _;

    let fail = |msg: String| {
        remote_log(&msg);
        let _ = events.send(HarnessEvent::Error(msg));
        let _ = events.send(HarnessEvent::ProcessExited { code: None });
    };
    let (out_tx, out_rx) = mpsc::unbounded_channel::<String>();
    let mut stream = match backend.claude_chat(start_json, out_rx).await {
        Ok(stream) => stream,
        Err(e) => return fail(format!("could not start Claude on {remote}: {e}")),
    };

    let mut out_tx = Some(out_tx);
    let mut exited = false;
    loop {
        tokio::select! {
            cmd = commands.recv(), if out_tx.is_some() => {
                let Some(cmd) = cmd else {
                    // Handle dropped: closing our half ends the stream, and
                    // the agent shuts its process down.
                    out_tx = None;
                    continue;
                };
                let sent = match serde_json::to_string(&cmd) {
                    Ok(json) => out_tx.as_ref().is_some_and(|tx| tx.send(json).is_ok()),
                    Err(e) => {
                        let msg = format!("could not encode {cmd:?} for {remote}: {e}");
                        remote_log(&msg);
                        let _ = events.send(HarnessEvent::Error(msg));
                        continue;
                    }
                };
                if !sent {
                    let msg = format!("the chat stream to {remote} is closed; {cmd:?} was not sent");
                    remote_log(&msg);
                    let _ = events.send(HarnessEvent::Error(msg));
                }
            }
            item = stream.next() => match item {
                Some(Ok(json)) => match serde_json::from_str::<HarnessEvent>(&json) {
                    Ok(ev) => {
                        exited |= matches!(ev, HarnessEvent::ProcessExited { .. });
                        if events.send(ev).is_err() {
                            // The tab is gone; dropping the stream cancels
                            // the call and the agent stops its process.
                            break;
                        }
                    }
                    Err(e) => {
                        let msg = format!(
                            "undecodable event from {remote}: {e}: {}",
                            trim_for_log(&json, 200)
                        );
                        remote_log(&msg);
                        let _ = events.send(HarnessEvent::Error(msg));
                    }
                },
                Some(Err(e)) => {
                    let msg = format!("lost the connection to {remote}: {e}");
                    remote_log(&msg);
                    let _ = events.send(HarnessEvent::Error(msg));
                    break;
                }
                None => {
                    if !exited {
                        let msg = format!("{remote} ended the chat stream before Claude exited");
                        remote_log(&msg);
                        let _ = events.send(HarnessEvent::Error(msg));
                    }
                    break;
                }
            }
        }
    }
    if !exited {
        let _ = events.send(HarnessEvent::ProcessExited { code: None });
    }
}

fn trim_for_log(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
#[path = "remote_chat_tests.rs"]
mod remote_chat_tests;

#[cfg(test)]
mod local_contract_tests {
    use super::*;

    #[test]
    fn old_start_defaults_and_local_mcp_boundary() {
        let old = r#"{"cwd":"/tmp","model":null,"permission_mode":"default","effort":null,"resume":null,"chrome":false}"#;
        let start: RemoteClaudeChatStart = serde_json::from_str(old).unwrap();
        assert!(!start.gitterm_tools && !start.persist);
        assert!(start.workspace.is_empty() && start.session_uid.is_empty());
        let mut config = start.into_config(PathBuf::from("/tmp"));
        config.mcp_servers.push(crate::harness::claude::ClaudeMcpServer {
            config: serde_json::json!({"mcpServers": {"local": {"url": "http://127.0.0.1:1/mcp"}}}),
            allowed_tools: vec![], env: vec![], public_env: vec![],
        });
        assert!(RemoteClaudeChatStart::from_config(&config).is_err());
        let local = RemoteClaudeChatStart::from_local_config(
            &config,
            "work".into(),
            "uid".into(),
            true,
            vec!["tool".into()],
        )
        .unwrap();
        assert!(local.gitterm_tools && local.persist);
        assert_eq!(local.allowed_tools, ["tool"]);
        assert!(!serde_json::to_string(&local).unwrap().contains("127.0.0.1"));
    }
}
