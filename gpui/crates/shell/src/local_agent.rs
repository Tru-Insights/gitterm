//! Task-host link to the local agent. Preview has its own isolated agent.
#[path = "agent_lifecycle.rs"]
pub(crate) mod lifecycle;
use gitterm_core::{
    harness::claude::ClaudeSessionConfig,
    remote::{client::RemoteAgentBackend, config::RemoteAgentConfig},
};
use std::sync::Arc;
use tokio::sync::mpsc;

pub(crate) use gitterm_core::remote::task_host_link::{Command, Event, Hello};

pub(crate) const CHAT_ID: &str = "agent_chat_session_id";
pub(crate) const HOST_WORKSPACE_UID: &str = "agent_workspace_uid";
#[cfg(test)]
pub(crate) const TAB_FLAG: &str = "agent_local";

pub(crate) fn is_agent_tab(tab: &gitterm_core::workspace_config::WorkspaceTabConfig) -> bool {
    tab.extra
        .get(CHAT_ID)
        .and_then(serde_json::Value::as_str)
        .is_some()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Start {
    pub workspace: String,
    pub workspace_uid: Option<String>,
    pub session_uid: String,
    pub gitterm_tools: bool,
    pub persist: bool,
    pub allowed_tools: Vec<String>,
}
impl Start {
    pub(crate) fn new(
        workspace: String,
        session_uid: String,
        config: &ClaudeSessionConfig,
    ) -> Self {
        Self {
            workspace,
            workspace_uid: None,
            session_uid,
            gitterm_tools: true,
            persist: true,
            allowed_tools: config
                .mcp_servers
                .iter()
                .flat_map(|server| server.allowed_tools.clone())
                .collect(),
        }
    }
}
pub(crate) struct Connection {
    pub agent: RemoteAgentConfig,
    pub client: Arc<dyn crate::remote_client::RemoteClient>,
    pub commands: mpsc::UnboundedSender<Command>,
    pub events: mpsc::UnboundedReceiver<Event>,
}
/// A connection owns its event stream; dropping it unregisters the app.
/// The production implementation validates loopback before reading the token.
pub(crate) enum LinkError {
    OwnershipChanged,
    Other(String),
}
impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OwnershipChanged => f.write_str("Agent no longer owns tasks"),
            Self::Other(error) => f.write_str(error),
        }
    }
}
pub(crate) struct WorkerEvents {
    pub receiver: tokio::sync::mpsc::UnboundedReceiver<
        Result<gitterm_core::remote::client::WatchTasksEvent, String>,
    >,
}
pub(crate) trait LocalAgentLink: Send + Sync {
    fn watch_prs(
        &self,
        _after: Option<gitterm_core::remote::client::PrRevision>,
    ) -> Result<mpsc::Receiver<Result<gitterm_core::remote::client::WatchPrsEvent, String>>, String>
    {
        Err("Update the GitTerm agent to watch pull requests".into())
    }
    fn list_chat_facts(
        &self,
        _ids: Vec<gitterm_core::remote::client::ChatFactId>,
    ) -> Result<Vec<gitterm_core::remote::client::ChatFact>, String> {
        Err("Agent chat facts unavailable".into())
    }
    fn maintain_snapshots(
        &self,
        _action: gitterm_core::remote::protocol::v6::SnapshotMaintenanceAction,
        _cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), String> {
        Err("Agent snapshot maintenance unavailable".into())
    }
    fn plan_limits(&self) -> Result<gitterm_core::plan_limits::PlanLimitsFile, String> {
        Err("Agent plan limits unavailable".into())
    }
    fn phone_host(
        &self,
        _enabled: Option<bool>,
    ) -> Result<gitterm_core::remote::client::PhoneHostResponse, String> {
        Err("Agent phone host unavailable".into())
    }
    fn phone_call(
        &self,
        _request: gitterm_core::remote::phone_panel::PhoneRequest,
    ) -> crate::phone::PhoneReply {
        crate::phone::PhoneReply::List(Err("Agent phone calls unavailable".into()))
    }

    fn handshake(&self) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
        Err("Agent handshake unavailable".into())
    }
    fn connect_mirror(&self, hello: Hello) -> Result<Connection, LinkError> {
        self.connect(hello).map_err(LinkError::Other)
    }
    fn host_action(
        &self,
        _action: gitterm_core::remote::client::HostAction,
    ) -> Result<serde_json::Value, String> {
        Err("Agent task actions unavailable".into())
    }
    fn task_control(
        &self,
        _request: gitterm_core::remote::client::TaskControlRequest,
    ) -> Result<serde_json::Value, String> {
        Err("Agent task control unavailable".into())
    }
    fn browser_ui(
        &self,
        _request: gitterm_browser::browser_mcp::BrowserUiRequest,
    ) -> Result<gitterm_browser::browser_mcp::BrowserUiResponse, String> {
        Err("Agent browser controls unavailable".into())
    }
    fn watch_task_presence(
        &self,
        _scope: gitterm_core::remote::client::TaskWorkspaceScope,
    ) -> Result<WorkerEvents, String> {
        Err("Update the GitTerm agent for task worktree status".into())
    }

    fn watch_tasks(&self) -> Result<WorkerEvents, String> {
        Err("Agent task watch unavailable".into())
    }

    fn connect(&self, hello: Hello) -> Result<Connection, String>;
}

/// Available only while Hello's link is live. Used by NEW chats, never to
/// decide whether a saved agent tab should turn into a local harness.
#[derive(Clone, Default)]
pub(crate) struct Access(
    pub  Option<(
        crate::chat::remote::Binding,
        mpsc::WeakUnboundedSender<Command>,
    )>,
);
impl Access {
    pub(crate) fn linked(
        binding: crate::chat::remote::Binding,
        commands: &mpsc::UnboundedSender<Command>,
    ) -> Self {
        Self(Some((binding, commands.downgrade())))
    }
}
impl gpui::Global for Access {}

pub(crate) const LOCAL_AGENT_ID: &str = "gitterm-v6-local-agent";

/// Read only the agent's own configuration. Never send its token to a saved
/// remote, hostname, wildcard, or non-loopback address.
pub(crate) fn agent_under(home: &std::path::Path) -> Result<RemoteAgentConfig, String> {
    agent_from_config_dir(&home.join(".config/gitterm-v6-agent"))
}

pub(crate) fn agent_from_config_dir(root: &std::path::Path) -> Result<RemoteAgentConfig, String> {
    #[derive(serde::Deserialize)]
    struct Config {
        bind_addr: Option<String>,
    }
    let path = root.join("config.json");
    let addr = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Config>(&bytes)
            .map_err(|_| format!("Invalid local agent config {}", path.display()))?
            .bind_addr
            .unwrap_or_else(|| "127.0.0.1:8797".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "127.0.0.1:8797".into(),
        Err(error) => {
            return Err(format!(
                "Read local agent config {}: {error}",
                path.display()
            ));
        }
    };
    let addr: std::net::SocketAddr = addr
        .parse()
        .map_err(|_| "Local agent bind_addr must be a socket address")?;
    if addr.port() == 0 {
        return Err("Local agent link requires a nonzero port".into());
    }
    let addr = gitterm_core::remote::task_host_link::local_address(addr);
    Ok(RemoteAgentConfig {
        id: LOCAL_AGENT_ID.into(),
        name: "This Mac's agent".into(),
        endpoint: format!("http://{addr}"),
        auth: gitterm_core::remote::config::RemoteAgentAuthConfig::Token {
            token_ref: format!("file:{}", root.join("token").display()),
        },
        shell_command: None,
        session_commands: Default::default(),
    })
}

#[cfg(not(test))]
pub(crate) use owner_backend as local_backend;

pub(crate) fn owner_backend(
    agent: RemoteAgentConfig,
) -> Result<gitterm_core::remote::client::RemoteAgentBackend, String> {
    use gitterm_core::remote::{client::RemoteAgentBackend, config::RemoteAgentAuthConfig};
    let RemoteAgentAuthConfig::Token { token_ref } = &agent.auth;
    let root = token_ref
        .strip_prefix("file:")
        .map(std::path::Path::new)
        .filter(|path| agent.id == LOCAL_AGENT_ID && path.is_absolute() && path.ends_with("token"))
        .and_then(std::path::Path::parent)
        .ok_or("Local owner channel requires this Mac's agent configuration")?
        .to_path_buf();
    Ok(RemoteAgentBackend::local_owner(
        agent.into(),
        root,
        env!("CARGO_PKG_VERSION"),
    ))
}

#[cfg(test)]
pub(crate) fn local_backend(
    agent: RemoteAgentConfig,
) -> Result<gitterm_core::remote::client::RemoteAgentBackend, String> {
    Ok(crate::remote_client::fixture_backend(agent))
}

#[cfg(test)]
pub(crate) fn workspace_catalog_owner(
    mut agent: RemoteAgentConfig,
    agent_root: &std::path::Path,
    handshake: &gitterm_core::remote::client::RemoteAgentHandshake,
) -> Result<gitterm_core::remote::client::RemoteAgentBackend, String> {
    use gitterm_core::remote::{
        catalog::{CAPABILITY, OWNER_TOKEN_FILE},
        config::RemoteAgentAuthConfig,
    };

    let loopback = agent
        .endpoint
        .strip_prefix("http://")
        .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
        .is_some_and(|address| address.ip().is_loopback() && address.port() != 0);
    if !loopback || handshake.endpoint != agent.endpoint || handshake.remote_id != agent.id {
        return Err("The workspace catalog owner credential requires the local agent".into());
    }
    if !handshake.capabilities.iter().any(|c| c == CAPABILITY) {
        return Err("Update this Mac's GitTerm agent to move its workspaces".into());
    }
    let token = agent_root.join(OWNER_TOKEN_FILE);
    let path = token
        .to_str()
        .ok_or("The catalog owner token path must be UTF-8")?;
    agent.auth = RemoteAgentAuthConfig::Token {
        token_ref: format!("file:{path}"),
    };
    Ok(crate::remote_client::fixture_backend(agent))
}
/// P1 bundles the bridge beside the desktop executable. Development installs
/// use the per-user binary, never an arbitrary executable from PATH.
// Its only caller (`chat::preview_agent::bundled_agent`) is compiled out of tests.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn attach_binary(exe: &std::path::Path, home: &std::path::Path) -> std::path::PathBuf {
    exe.parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"))
        .map(|dir| dir.join("gitterm-v6-agent"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| home.join(".local/bin/gitterm-v6-agent"))
}

#[cfg(test)]
pub(crate) struct SystemLink;

#[cfg(not(test))]
pub(crate) use TransportLink as SystemLink;

/// Production transport, also used by explicit isolated headless probes.
pub(crate) struct TransportLink;

#[cfg(test)]
pub(crate) struct FixtureLink(pub RemoteAgentConfig);

#[cfg(test)]
impl LocalAgentLink for FixtureLink {
    fn connect(&self, mut hello: Hello) -> Result<Connection, String> {
        // The fixture may retain local test services, but the real agent accepts
        // only a desktop that leaves MCP ownership with the agent.
        hello.task_mcp_url.clear();
        hello.task_mcp_token.clear();
        hello.browser_mcp_url.clear();
        hello.browser_mcp_token.clear();
        connect_system(self.0.clone(), hello).map_err(|e| e.to_string())
    }
    fn maintain_snapshots(
        &self,
        action: gitterm_core::remote::protocol::v6::SnapshotMaintenanceAction,
        cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), String> {
        maintain_snapshots_at(local_backend(self.0.clone())?, action, cancelled)
    }
}

// Tests install their own link. The automatic connector must never read the
// user's agent credentials or supersede a fake connection's generation.
#[cfg(test)]
impl LocalAgentLink for SystemLink {
    fn connect(&self, _hello: Hello) -> Result<Connection, String> {
        Err("System agent link is disabled in tests; install a fake link".into())
    }
}
impl LocalAgentLink for TransportLink {
    fn watch_prs(
        &self,
        after: Option<gitterm_core::remote::client::PrRevision>,
    ) -> Result<mpsc::Receiver<Result<gitterm_core::remote::client::WatchPrsEvent, String>>, String>
    {
        let backend = system_backend()?;
        let (send, receive) = mpsc::channel(4);
        std::thread::Builder::new()
            .name("gitterm-pr-watch".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match result {
                    Ok(runtime) => runtime.block_on(async {
                        let result = async {
                            let mut stream =
                                tokio::time::timeout(REQUEST_TIMEOUT, backend.watch_prs(after))
                                    .await
                                    .map_err(|_| "Watch PRs timed out".to_string())?
                                    .map_err(|error| error.to_string())?;
                            loop {
                                let message = tokio::select! {
                                    _ = send.closed() => return Ok(()),
                                    message = stream.message() => message,
                                };
                                let event = message
                                    .map_err(|error| error.to_string())?
                                    .ok_or("Agent PR stream ended")?;
                                if send.send(Ok(event)).await.is_err() {
                                    return Ok(());
                                }
                            }
                        }
                        .await;
                        if let Err(error) = result {
                            _ = send.send(Err(error)).await;
                        }
                    }),
                    Err(error) => {
                        _ = send.blocking_send(Err(error.to_string()));
                    }
                }
            })
            .map_err(|error| format!("Start PR watch: {error}"))?;
        Ok(receive)
    }
    fn maintain_snapshots(
        &self,
        action: gitterm_core::remote::protocol::v6::SnapshotMaintenanceAction,
        cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), String> {
        maintain_snapshots_at(system_backend()?, action, cancelled)
    }
    fn list_chat_facts(
        &self,
        ids: Vec<gitterm_core::remote::client::ChatFactId>,
    ) -> Result<Vec<gitterm_core::remote::client::ChatFact>, String> {
        system_call(move |backend| {
            Box::pin(async move {
                let mut facts = Vec::new();
                for batch in ids.chunks(500) {
                    facts.extend(
                        backend
                            .list_chat_facts(batch.to_vec())
                            .await
                            .map_err(|error| error.to_string())?
                            .facts,
                    );
                }
                Ok(facts)
            })
        })
    }
    fn plan_limits(&self) -> Result<gitterm_core::plan_limits::PlanLimitsFile, String> {
        system_call(|backend| {
            Box::pin(async move {
                let response = backend
                    .get_plan_limits()
                    .await
                    .map_err(|error| error.to_string())?;
                serde_json::from_str(&response.file_json)
                    .map_err(|error| format!("Read agent plan limits: {error}"))
            })
        })
    }
    fn phone_host(
        &self,
        enabled: Option<bool>,
    ) -> Result<gitterm_core::remote::client::PhoneHostResponse, String> {
        system_call(move |backend| {
            Box::pin(async move { backend.phone_host(enabled).await.map_err(|e| e.to_string()) })
        })
    }
    fn phone_call(
        &self,
        request: gitterm_core::remote::phone_panel::PhoneRequest,
    ) -> crate::phone::PhoneReply {
        use crate::phone::PhoneReply;
        use gitterm_core::remote::phone_panel::PhoneRequest;
        match request {
            PhoneRequest::List => PhoneReply::List(system_call(|b| {
                Box::pin(async move { b.list_phones().await.map_err(|e| e.to_string()) })
            })),
            PhoneRequest::Create {
                device_name,
                scope,
                chat_start_grant,
            } => PhoneReply::Pair(system_call(move |b| {
                Box::pin(async move {
                    b.create_phone_pairing_with_grant(device_name, scope.into(), chat_start_grant)
                        .await
                        .map_err(|e| e.to_string())
                })
            })),
            PhoneRequest::Revoke { id } => PhoneReply::Revoke(system_call(move |b| {
                Box::pin(async move { b.revoke_phone(id).await.map_err(|e| e.to_string()) })
            })),
        }
    }
    fn handshake(&self) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
        system_call(|backend| {
            Box::pin(async move {
                backend
                    .handshake_from_local_desktop()
                    .await
                    .map_err(|e| e.to_string())
            })
        })
    }
    fn connect_mirror(&self, hello: Hello) -> Result<Connection, LinkError> {
        let handshake = self.handshake().map_err(LinkError::Other)?;
        if !handshake
            .capabilities
            .iter()
            .any(|cap| cap == gitterm_core::remote::client::AGENT_TASK_STORE_CAPABILITY)
        {
            return Err(LinkError::Other(
                "Update the GitTerm agent to use tasks".into(),
            ));
        }
        connect_system(system_agent().map_err(LinkError::Other)?, hello)
    }
    fn host_action(
        &self,
        action: gitterm_core::remote::client::HostAction,
    ) -> Result<serde_json::Value, String> {
        use gitterm_core::remote::client::HostAction;
        let timeout =
            (!matches!(action, HostAction::IndexOlderChats(_))).then_some(REQUEST_TIMEOUT);
        system_call_with_timeout(timeout, move |backend| {
            Box::pin(async move {
                let result = backend
                    .host_action(action)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::from_str(&result.result_json)
                    .map_err(|e| format!("Decode agent task action: {e}"))
            })
        })
    }
    fn task_control(
        &self,
        request: gitterm_core::remote::client::TaskControlRequest,
    ) -> Result<serde_json::Value, String> {
        task_control_at(system_backend()?, request)
    }
    fn browser_ui(
        &self,
        request: gitterm_browser::browser_mcp::BrowserUiRequest,
    ) -> Result<gitterm_browser::browser_mcp::BrowserUiResponse, String> {
        let request = serde_json::to_string(&request).map_err(|e| e.to_string())?;
        system_call(move |backend| {
            Box::pin(async move {
                let result = backend
                    .browser_ui(request)
                    .await
                    .map_err(|e| e.to_string())?;
                serde_json::from_str(&result)
                    .map_err(|e| format!("Decode agent browser controls: {e}"))
            })
        })
    }
    fn watch_tasks(&self) -> Result<WorkerEvents, String> {
        watch_agent_tasks(system_backend()?, None)
    }
    fn watch_task_presence(
        &self,
        scope: gitterm_core::remote::client::TaskWorkspaceScope,
    ) -> Result<WorkerEvents, String> {
        watch_agent_tasks(system_backend()?, Some(scope))
    }
    fn connect(&self, hello: Hello) -> Result<Connection, String> {
        connect_system(system_agent()?, hello).map_err(|e| e.to_string())
    }
}

pub(crate) struct PreviewTaskLink {
    pub(crate) agent: RemoteAgentConfig,
    pub(crate) backend: RemoteAgentBackend,
}

impl LocalAgentLink for PreviewTaskLink {
    fn connect(&self, hello: Hello) -> Result<Connection, String> {
        connect_agent(self.agent.clone(), self.backend.clone(), hello).map_err(|e| e.to_string())
    }

    fn task_control(
        &self,
        request: gitterm_core::remote::client::TaskControlRequest,
    ) -> Result<serde_json::Value, String> {
        task_control_at(self.backend.clone(), request)
    }

    fn watch_tasks(&self) -> Result<WorkerEvents, String> {
        watch_agent_tasks(self.backend.clone(), None)
    }
    fn watch_task_presence(
        &self,
        scope: gitterm_core::remote::client::TaskWorkspaceScope,
    ) -> Result<WorkerEvents, String> {
        watch_agent_tasks(self.backend.clone(), Some(scope))
    }
}

fn task_control_at(
    backend: gitterm_core::remote::client::RemoteAgentBackend,
    request: gitterm_core::remote::client::TaskControlRequest,
) -> Result<serde_json::Value, String> {
    agent_call(backend, Some(REQUEST_TIMEOUT), move |backend| {
        Box::pin(async move {
            let result = backend
                .task_control(request)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::from_str(&result.result_json)
                .map_err(|e| format!("Decode agent task control: {e}"))
        })
    })
}

fn watch_agent_tasks(
    backend: gitterm_core::remote::client::RemoteAgentBackend,
    presence: Option<gitterm_core::remote::client::TaskWorkspaceScope>,
) -> Result<WorkerEvents, String> {
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("gitterm-task-watch".into())
        .spawn(move || {
            let result = (|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                runtime.block_on(async {
                    let open = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        backend.watch_tasks_with_options(
                            gitterm_core::remote::client::WatchTasksRequest {
                                pr_deltas: true,
                                progress: presence.is_none(),
                                presence,
                            },
                        ),
                    );
                    let mut stream = tokio::select! {
                        () = send.closed() => return Ok(()),
                        result = open => result
                            .map_err(|_| "Watch tasks timed out".to_string())?
                            .map_err(|e| e.to_string())?,
                    };
                    loop {
                        let message = tokio::select! {
                            () = send.closed() => return Ok(()),
                            message = stream.message() => message,
                        };
                        match message {
                            Ok(Some(event)) => {
                                if send.send(Ok(event)).is_err() {
                                    return Ok(());
                                }
                            }
                            Ok(None) => return Err("Agent task watch ended".into()),
                            Err(error) => return Err(format!("Watch tasks: {error}")),
                        }
                    }
                })
            })();
            if let Err(error) = result {
                let _ = send.send(Err(error));
            }
        })
        .map_err(|e| format!("Start task watch: {e}"))?;
    Ok(WorkerEvents { receiver: receive })
}

pub(super) const AGENT_ROOT_ENV: &str = "GITTERM_V6_AGENT_CONFIG_DIR";

fn system_agent() -> Result<RemoteAgentConfig, String> {
    agent_from_config_dir(&system_agent_root()?)
}

fn system_agent_root() -> Result<std::path::PathBuf, String> {
    use gitterm_core::{config_paths, state_lock};
    let home = dirs::home_dir().ok_or("Local agent home is unavailable")?;
    let desktop = config_paths::desktop_config_dir().map_err(|e| e.to_string())?;
    let default_desktop = state_lock::resolve_root(&config_paths::default_config_dir(&home))
        .map_err(|e| e.to_string())?;
    let default_agent = state_lock::resolve_root(&home.join(".config/gitterm-v6-agent"))
        .map_err(|e| e.to_string())?;
    let agent =
        config_paths::resolve_dir_override(AGENT_ROOT_ENV, std::env::var_os(AGENT_ROOT_ENV))
            .unwrap_or_else(|| default_agent.clone());
    let agent = state_lock::separate_agent_root(&agent, desktop).map_err(|e| e.to_string())?;
    if desktop != default_desktop && agent == default_agent {
        return Err(format!(
            "An isolated desktop requires a separate {AGENT_ROOT_ENV}"
        ));
    }
    Ok(agent)
}

fn system_backend() -> Result<gitterm_core::remote::client::RemoteAgentBackend, String> {
    local_backend(system_agent()?)
}
// These synchronous transport methods run on background workers (startup is
// before publishing the UI). No GPUI handle enters a Tokio runtime.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
type SystemFuture<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send>>;

fn system_call<T: Send + 'static>(
    call: impl FnOnce(gitterm_core::remote::client::RemoteAgentBackend) -> SystemFuture<T>
    + Send
    + 'static,
) -> Result<T, String> {
    system_call_with_timeout(Some(REQUEST_TIMEOUT), call)
}

fn system_call_with_timeout<T: Send + 'static>(
    timeout: Option<std::time::Duration>,
    call: impl FnOnce(gitterm_core::remote::client::RemoteAgentBackend) -> SystemFuture<T>
    + Send
    + 'static,
) -> Result<T, String> {
    agent_call(system_backend()?, timeout, call)
}

fn maintain_snapshots_at(
    backend: gitterm_core::remote::client::RemoteAgentBackend,
    action: gitterm_core::remote::protocol::v6::SnapshotMaintenanceAction,
    mut cancelled: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    use gitterm_core::remote::client::HostAction;

    agent_call(backend, None, move |backend| {
        Box::pin(async move {
            if *cancelled.borrow() {
                return Ok(());
            }
            tokio::select! {
                _ = cancelled.changed() => Ok(()),
                result = backend.host_action(HostAction::SnapshotMaintenance(action)) => {
                    result.map(|_| ()).map_err(|error| error.to_string())
                }
            }
        })
    })
}

fn agent_call<T: Send + 'static>(
    backend: gitterm_core::remote::client::RemoteAgentBackend,
    timeout: Option<std::time::Duration>,
    call: impl FnOnce(gitterm_core::remote::client::RemoteAgentBackend) -> SystemFuture<T>
    + Send
    + 'static,
) -> Result<T, String> {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(async {
            let request = call(backend);
            match timeout {
                Some(timeout) => tokio::time::timeout(timeout, request)
                    .await
                    .map_err(|_| "Local agent request timed out".to_string())?,
                None => request.await,
            }
        })
    })
    .join()
    .map_err(|_| "Local agent request thread stopped".to_string())?
}

fn connect_system(agent: RemoteAgentConfig, hello: Hello) -> Result<Connection, LinkError> {
    let backend = local_backend(agent.clone()).map_err(LinkError::Other)?;
    connect_agent(agent, backend, hello)
}

fn connect_agent(
    agent: RemoteAgentConfig,
    backend: RemoteAgentBackend,
    hello: Hello,
) -> Result<Connection, LinkError> {
    let (started, result) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("gitterm-local-agent-link".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = started.send(Err(LinkError::Other(format!(
                        "Start local agent runtime: {error}"
                    ))));
                    return;
                }
            };
            runtime.block_on(async move {
                let connected = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    gitterm_core::remote::task_host_link::connect(&backend, hello),
                )
                .await;
                match connected {
                    Ok(Ok(link)) => {
                        let completed = link.completed;
                        if started
                            .send(Ok(Connection {
                                agent,
                                client: Arc::new(crate::remote_client::AgentClient::default()),
                                commands: link.commands,
                                events: link.events,
                            }))
                            .is_ok()
                        {
                            let _ = completed.await;
                        }
                    }
                    Ok(Err(error)) => {
                        let _ = started.send(Err(if error.is_failed_precondition() {
                            LinkError::OwnershipChanged
                        } else {
                            LinkError::Other(error.to_string())
                        }));
                    }
                    Err(_) => {
                        let _ = started
                            .send(Err(LinkError::Other("Local agent link timed out".into())));
                    }
                }
            });
        })
        .map_err(|error| LinkError::Other(format!("Start local agent thread: {error}")))?;
    result
        .recv()
        .map_err(|_| LinkError::Other("Local agent link stopped during startup".to_string()))?
}

pub(crate) fn ready_binding(cx: &gpui::App) -> Option<crate::chat::remote::Binding> {
    let (binding, commands) = cx.try_global::<Access>()?.0.as_ref()?;
    let commands = commands.upgrade()?;
    (!commands.is_closed()).then(|| binding.clone())
}

#[cfg(test)]
mod link_boundary_tests {
    use super::*;
    #[test]
    fn tru150_agent_token_only_targets_the_local_listener() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".config/gitterm-v6-agent");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(
            agent_under(home.path()).unwrap().endpoint,
            "http://127.0.0.1:8797"
        );
        for addr in ["example.org:8797", "127.0.0.1:0"] {
            std::fs::write(
                root.join("config.json"),
                serde_json::json!({"bind_addr": addr}).to_string(),
            )
            .unwrap();
            assert!(agent_under(home.path()).is_err(), "{addr}");
        }
        for bind in ["100.64.0.1:8797", "192.168.1.2:8797", "0.0.0.0:8797"] {
            std::fs::write(
                root.join("config.json"),
                serde_json::json!({"bind_addr":bind}).to_string(),
            )
            .unwrap();
            let agent = agent_under(home.path()).unwrap();
            assert_eq!(agent.endpoint, "http://127.0.0.1:8797", "{bind}");
            let gitterm_core::remote::config::RemoteAgentAuthConfig::Token { token_ref } =
                agent.auth;
            assert_eq!(token_ref, format!("file:{}", root.join("token").display()));
        }
        std::fs::write(root.join("config.json"), r#"{"bind_addr":"[::]:8797"}"#).unwrap();
        assert_eq!(
            agent_under(home.path()).unwrap().endpoint,
            "http://[::1]:8797"
        );
        std::fs::write(root.join("config.json"), r#"{"bind_addr":"[::1]:9000"}"#).unwrap();
        let agent = agent_under(home.path()).unwrap();
        assert_eq!(agent.endpoint, "http://[::1]:9000");
    }
    #[test]
    fn tru150_local_start_carries_the_same_allowed_tools() {
        use gitterm_core::harness::claude::ClaudeMcpServer;
        let config = ClaudeSessionConfig {
            cwd: "/fixture".into(),
            snapshot_facts_dir: None,
            model: None,
            permission_mode: "default".into(),
            effort: None,
            resume: None,
            wire_log_dir: None,
            chrome: false,
            guidelines_file: None,
            guidelines_content: None,
            mcp_servers: vec![ClaudeMcpServer {
                config: serde_json::json!({}),
                env: vec![],
                public_env: vec![],
                allowed_tools: vec![
                    "mcp__tasks__delegate_task".into(),
                    "mcp__browser__open".into(),
                ],
            }],
        };
        let start = Start::new("work".into(), "caller".into(), &config);
        assert!(start.gitterm_tools && start.persist);
        let wire = gitterm_core::harness::remote_chat::RemoteClaudeChatStart::from_local_config(
            &config,
            start.workspace,
            start.session_uid,
            start.persist,
            start.allowed_tools,
        )
        .unwrap();
        assert_eq!(wire.workspace, "work");
        assert_eq!(wire.session_uid, "caller");
        assert_eq!(wire.allowed_tools, config.mcp_servers[0].allowed_tools);
    }
}
