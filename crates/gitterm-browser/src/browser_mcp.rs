//! Authenticated loopback MCP exposure for the GitTerm-owned browser controller.

use crate::agent_browser::{
    BrowserDiff, BrowserDiffMode, BrowserNetworkCaptureAction, BrowserViewportRequest,
};
#[cfg(any(feature = "agent-host", test))]
use crate::browser_control::DefaultTarget;
use crate::browser_control::{
    BrowserCaptureMode, BrowserControlError, BrowserControlService, BrowserKey,
    BrowserLaunchOptions, BrowserLocator, BrowserNodeSelector, BrowserOperation, BrowserSnapshot,
    BrowserViewport, BrowserWaitCondition,
};
use crate::browser_engine::{BrowserEngine, BrowserEngineKind};
use axum::{
    body::Body,
    extract::State,
    http::{header, request::Parts, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use base64::Engine;
use gitterm_core::harness::acp::AcpMcpServer;
use gitterm_core::harness::claude::ClaudeMcpServer;
#[cfg(any(feature = "agent-host", test))]
use gitterm_core::loopback::ListenerBind;
use gitterm_core::preview::service::{BrowserAccess, Denied, ServiceContext};
use gitterm_core::task_commands::mcp_protocol::{
    caller_endpoint, caller_from_query, TASK_MCP_CALLER_QUERY,
};
use rmcp::{
    handler::server::{
        router::tool::ToolRouter,
        tool::{Extension, ToolCallContext},
        wrapper::Parameters,
    },
    model::{
        CallToolRequestParams, CallToolResult, ContentBlock, Implementation, ServerCapabilities,
        ServerInfo,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::{
        streamable_http_server::{
            session::local::LocalSessionManager, tower::StreamableHttpService,
        },
        StreamableHttpServerConfig,
    },
    ErrorData, RoleServer, ServerHandler,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
#[cfg(any(feature = "agent-host", test))]
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
#[cfg(any(feature = "agent-host", test))]
use uuid::Uuid;

pub use gitterm_core::task_commands::mcp_protocol::{BROWSER_MCP_TOKEN_ENV, BROWSER_MCP_URL_ENV};
#[cfg(any(feature = "agent-host", test))]
const BROWSER_MCP_BASE_PORT: u16 = 34_030;
#[cfg(any(feature = "agent-host", test))]
const BROWSER_MCP_PORTS_PER_INSTANCE: u16 = 10;
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 10_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 60_000;

/// What each browser tool does, for a host's [`ServiceContext`] gate. Every
/// tool either engine routes is listed (`every_routed_tool_has_one_access`);
/// the Read rows are exactly the tools annotated read-only, which are also
/// the ones Claude pre-approves.
pub const BROWSER_TOOL_ACCESS: [(&str, BrowserAccess); 28] = [
    ("browser_status", BrowserAccess::Read),
    ("browser_targets", BrowserAccess::Read),
    ("browser_snapshot", BrowserAccess::Read),
    ("browser_capture", BrowserAccess::Read),
    ("browser_wait_for", BrowserAccess::Read),
    ("browser_console", BrowserAccess::Read),
    ("browser_network", BrowserAccess::Read),
    ("browser_target_diagnostics", BrowserAccess::Read),
    ("browser_dom_outline", BrowserAccess::Read),
    ("browser_node_inspect", BrowserAccess::Read),
    ("browser_snapshot_refs", BrowserAccess::Read),
    ("browser_diff", BrowserAccess::Read),
    ("browser_open", BrowserAccess::Launch),
    ("browser_target_open", BrowserAccess::Launch),
    ("browser_target_focus", BrowserAccess::Interact),
    ("browser_target_close", BrowserAccess::Interact),
    ("browser_record_start", BrowserAccess::Interact),
    ("browser_record_stop", BrowserAccess::Interact),
    ("browser_navigate", BrowserAccess::Interact),
    ("browser_click", BrowserAccess::Interact),
    ("browser_type", BrowserAccess::Interact),
    ("browser_press", BrowserAccess::Interact),
    ("browser_scroll", BrowserAccess::Interact),
    ("browser_resize", BrowserAccess::Interact),
    ("browser_reload", BrowserAccess::Interact),
    ("browser_disconnect", BrowserAccess::Interact),
    ("browser_viewport", BrowserAccess::Interact),
    ("browser_network_capture", BrowserAccess::Scratch),
];

/// The access of `tool`. A name outside the table counts as Interact, so a
/// gating context refuses it rather than letting it through unclassified.
pub fn browser_tool_access(tool: &str) -> BrowserAccess {
    BROWSER_TOOL_ACCESS
        .iter()
        .find(|(name, _)| *name == tool)
        .map_or(BrowserAccess::Interact, |(_, access)| *access)
}

/// Tool admission and completion share one mutex so shutdown cannot miss a
/// request that passed admission but has not reached the engine yet.
#[derive(Default)]
struct Requests {
    state: std::sync::Mutex<(bool, usize)>,
    changed: tokio::sync::Notify,
    ui_cancelled: CancellationToken,
}
impl Requests {
    fn enter(self: &Arc<Self>) -> Option<RequestGuard> {
        let mut state = self.state.lock().unwrap();
        if state.0 {
            return None;
        }
        state.1 += 1;
        Some(RequestGuard(self.clone()))
    }
    fn close(&self) {
        self.state.lock().unwrap().0 = true;
        self.ui_cancelled.cancel();
    }
    async fn drain(&self) {
        loop {
            let changed = self.changed.notified();
            if self.state.lock().unwrap().1 == 0 {
                return;
            }
            changed.await;
        }
    }
}
struct RequestGuard(Arc<Requests>);
impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().1 -= 1;
        self.0.changed.notify_one();
    }
}

async fn shutdown_phase<T>(
    label: &str,
    timeout: Duration,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let result = tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| format!("shutdown phase {label}: timeout after {timeout:?}"))
        .and_then(|result| result.map_err(|error| format!("shutdown phase {label}: {error}")));
    if let Err(error) = &result {
        eprintln!("{error}");
    }
    result
}

async fn shutdown_browser(
    requests: &Requests,
    timeout: Duration,
    sessions: impl Future<Output = Result<(), String>>,
    disconnect: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    requests.close();
    let drained = shutdown_phase("browser-mcp-requests", timeout, async {
        requests.drain().await;
        Ok(())
    })
    .await;
    let sessions = shutdown_phase("browser-engine-sessions", timeout, sessions).await;
    // Cleanup must run even when an earlier phase failed. The controller bounds
    // its CDP/profile waits; a shorter outer timeout would abandon that cleanup.
    let disconnected = disconnect
        .await
        .map_err(|error| format!("shutdown phase browser-disconnect-profile: {error}"));
    let errors: Vec<_> = [drained, sessions, disconnected]
        .into_iter()
        .filter_map(Result::err)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// UI operations share MCP admission, and quit cancels them before draining
/// requests and releasing the profile. This grants no new browser identity.
#[derive(Clone)]
pub struct BrowserUiAdmission(Arc<Requests>);
impl BrowserUiAdmission {
    pub async fn run<T>(&self, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        let _request = self
            .0
            .enter()
            .ok_or_else(|| "GitTerm's browser has shut down".to_string())?;
        tokio::select! {
            biased;
            _ = self.0.ui_cancelled.cancelled() => Err("GitTerm's browser has shut down".into()),
            result = work => result,
        }
    }
}

/// Connection data retained by the app and inherited by local terminals.
///
/// The token is intentionally never serialized or included in `Debug` output.
pub struct BrowserMcpConnection {
    descriptor: BrowserMcpEndpoint,
    services: Option<Arc<ServiceContext>>,
    cancellation: CancellationToken,
    browser: BrowserControlService,
    engine: BrowserEngine,
    requests: Arc<Requests>,
}

/// A remote owner's descriptor: no listener, controller, or shutdown authority.
#[derive(Clone)]
pub struct BrowserMcpEndpoint {
    endpoint: String,
    token: String,
}
impl BrowserMcpEndpoint {
    pub fn from_local_owner(endpoint: String, token: String) -> Result<Self, String> {
        // Both local MCP owners require the same loopback /mcp URL contract.
        gitterm_core::task_mcp::TaskMcpConnection::from_local_owner(
            endpoint.clone(),
            token.clone(),
        )?;
        Ok(Self { endpoint, token })
    }
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The browser MCP variables for one terminal. Like the task server's,
    /// the URL carries the tab's caller identity (`?caller=<session_uid>`,
    /// TRU-176): browser targets belong to the chat that opened them, and a
    /// call without a caller is refused. The token is the same for every
    /// tab and lives only in the environment.
    pub fn terminal_environment(&self, caller: Option<&str>) -> [(String, String); 2] {
        [
            (
                BROWSER_MCP_URL_ENV.to_string(),
                caller_endpoint(&self.endpoint, caller),
            ),
            (BROWSER_MCP_TOKEN_ENV.to_string(), self.token.clone()),
        ]
    }

    /// Per-run Codex overrides avoid modifying global or project config files.
    pub fn codex_config_overrides(&self) -> [String; 4] {
        codex_config_overrides(&self.endpoint)
    }

    /// The browser server for a natively spawned Claude session (chat
    /// tabs): the same config and read-only pre-approvals
    /// `configure_claude_command` injects into terminal launches, with the
    /// token carried in the child environment. `caller` is the chat tab's
    /// `session_uid`.
    pub fn claude_mcp_server(&self, caller: Option<&str>) -> ClaudeMcpServer {
        ClaudeMcpServer {
            config: claude_mcp_config(&caller_endpoint(&self.endpoint, caller)),
            allowed_tools: claude_allowed_tools(),
            env: self.terminal_environment(caller).into(),
            // The caller URL is in `config` too; the token is not.
            public_env: vec![BROWSER_MCP_URL_ENV.to_string()],
        }
    }

    /// The browser server for an ACP chat (Antigravity, OpenCode; TRU-153),
    /// with its bearer header carried literally in `session/new`.
    pub fn acp_mcp_server(&self, caller: Option<&str>) -> AcpMcpServer {
        AcpMcpServer {
            name: "gitterm_browser".to_string(),
            url: caller_endpoint(&self.endpoint, caller),
            headers: vec![(
                "Authorization".to_string(),
                format!("Bearer {}", self.token),
            )],
        }
    }
}
impl std::ops::Deref for BrowserMcpConnection {
    type Target = BrowserMcpEndpoint;
    fn deref(&self) -> &Self::Target {
        &self.descriptor
    }
}

/// Operator-only controls carried over the authenticated local agent RPC,
/// never the MCP bearer shared with chats. Labels do not revoke target owners:
/// closing a window must leave agent chats and workers alive.
#[derive(Serialize, Deserialize)]
pub enum BrowserUiRequest {
    Snapshot {
        labels: std::collections::HashMap<String, String>,
        callers: Vec<String>,
        /// Originating owning-agent link, as supplied in TaskMcp.
        link_generation: String,
    },
    Open,
    Focus,
    Disconnect,
}
#[derive(Serialize, Deserialize)]
pub struct BrowserUiResponse {
    pub status: Option<crate::browser_control::BrowserStatus>,
    pub telemetry: crate::browser_control::BrowserTelemetrySnapshot,
}

impl BrowserMcpConnection {
    pub async fn desktop(&self, request: BrowserUiRequest) -> Result<BrowserUiResponse, String> {
        self.ui_admission()
            .run(async {
                let (tool, access) = match &request {
                    BrowserUiRequest::Snapshot { .. } => ("browser_status", BrowserAccess::Read),
                    BrowserUiRequest::Open => ("browser_open", BrowserAccess::Launch),
                    BrowserUiRequest::Focus => ("browser_target_focus", BrowserAccess::Interact),
                    BrowserUiRequest::Disconnect => ("browser_disconnect", BrowserAccess::Interact),
                };
                if let Some(services) = &self.services {
                    services
                        .browser(tool, access)
                        .map_err(|e| e.notice().to_string())?;
                }
                match request {
                    BrowserUiRequest::Snapshot { labels, .. } => self
                        .browser
                        .set_owner_labels(labels)
                        .await
                        .map_err(|e| e.to_string())?,
                    BrowserUiRequest::Open => {
                        self.browser
                            .launch(BrowserLaunchOptions::default())
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    BrowserUiRequest::Focus => {
                        self.browser.focus().await.map_err(|e| e.to_string())?
                    }
                    BrowserUiRequest::Disconnect => {
                        self.browser.disconnect().await.map_err(|e| e.to_string())?
                    }
                }
                Ok(BrowserUiResponse {
                    status: Some(self.browser.status().await.map_err(|e| e.to_string())?),
                    telemetry: self.browser.telemetry().await,
                })
            })
            .await
    }

    /// Close admission, drain accepted tools, stop engine sessions, then release
    /// Chrome and its profile. Only explicit app shutdown uses this path.
    pub async fn shutdown(&self) -> Result<(), String> {
        self.requests.close();
        shutdown_browser(
            &self.requests,
            Duration::from_secs(5),
            async {
                self.cancellation.cancel();
                self.engine
                    .shutdown_sessions()
                    .await
                    .map_err(|error| error.to_string())
            },
            async {
                self.browser
                    .disconnect_gracefully()
                    .await
                    .map_err(|error| error.to_string())
            },
        )
        .await
    }

    pub fn ui_admission(&self) -> BrowserUiAdmission {
        BrowserUiAdmission(self.requests.clone())
    }

    /// Shared browser access for GitTerm UI controls.
    ///
    /// MCP tools and the UI clone this same service, whose controller mutex
    /// serializes complete browser operations.
    pub fn browser(&self) -> BrowserControlService {
        self.browser.clone()
    }

    /// The engine behind the browser tools (TRU-177), for the UI's own
    /// calls that must reach it too, such as releasing closed chats.
    pub fn engine(&self) -> BrowserEngine {
        self.engine.clone()
    }
}

/// Add ephemeral MCP configuration immediately after the Codex executable so
/// subcommands such as `codex resume` continue to parse correctly.
pub fn configure_codex_command(command: &str, endpoint: &str) -> String {
    let trimmed = command.trim();
    let executable_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let executable = &trimmed[..executable_end];
    let executable_name = executable.rsplit(['/', '\\']).next().unwrap_or(executable);
    if executable_name != "codex" || trimmed.contains("mcp_servers.gitterm_browser.url=") {
        return command.to_string();
    }

    let mut configured = executable.to_string();
    for value in codex_config_overrides(endpoint) {
        configured.push_str(" --config ");
        if value.contains(['?', '&', '*', '[']) {
            // A per-tab URL carries `?caller=…`; unquoted, zsh treats `?`
            // as a glob and aborts the launch with "no matches found".
            configured.push('\'');
            configured.push_str(&value);
            configured.push('\'');
        } else {
            configured.push_str(&value);
        }
    }
    configured.push_str(&trimmed[executable_end..]);
    configured
}

/// Attach the browser MCP server to whichever harness this launch command
/// starts. pi attaches through its `gitterm-mcp` extension (see
/// `pi-extensions/`); other commands pass through unchanged.
pub fn configure_browser_command(command: &str, endpoint: &str) -> String {
    let trimmed = command.trim();
    let executable = &trimmed[..trimmed.find(char::is_whitespace).unwrap_or(trimmed.len())];
    match executable.rsplit(['/', '\\']).next().unwrap_or(executable) {
        "codex" => configure_codex_command(command, endpoint),
        "claude" => configure_claude_command(command, endpoint),
        _ => command.to_string(),
    }
}

/// The browser tools Claude may call without a permission prompt: exactly the
/// inspection tools the server annotates `read_only_hint = true`. Mutating
/// tools (navigate, click, type, …) still prompt, mirroring Codex's
/// `default_tools_approval_mode=writes`. Kept in sync with both engines' tool
/// routers by `claude_allowed_tools_match_the_read_only_annotations`; the
/// agent-browser-only names are harmless when the gitterm engine runs.
const CLAUDE_ALLOWED_READ_TOOLS: [&str; 12] = [
    "browser_status",
    "browser_targets",
    "browser_snapshot",
    "browser_capture",
    "browser_wait_for",
    "browser_console",
    "browser_network",
    "browser_target_diagnostics",
    "browser_dom_outline",
    "browser_node_inspect",
    "browser_snapshot_refs",
    "browser_diff",
];

/// Claude Code: a second `--mcp-config='{…}'` alongside the task server's
/// (Claude merges repeated flags). Same rules as
/// `task_mcp::configure_claude_command`: the `=` form because both options
/// are variadic, and the bearer header expanded by Claude from the terminal
/// environment so the token never appears on the command line.
pub fn configure_claude_command(command: &str, endpoint: &str) -> String {
    let trimmed = command.trim();
    let executable_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let executable = &trimmed[..executable_end];
    let executable_name = executable.rsplit(['/', '\\']).next().unwrap_or(executable);
    if executable_name != "claude" || command.contains("\"gitterm_browser\"") {
        return command.to_string();
    }
    let config = claude_mcp_config(endpoint).to_string();
    if config.contains('\'') {
        // Embedded single-quoted; GitTerm never produces such an endpoint.
        return command.to_string();
    }
    let allowed = claude_allowed_tools().join(",");
    format!(
        "{executable} --mcp-config='{config}' --allowedTools={allowed}{rest}",
        rest = &trimmed[executable_end..]
    )
}

fn claude_mcp_config(endpoint: &str) -> serde_json::Value {
    serde_json::json!({
        "mcpServers": {
            "gitterm_browser": {
                "type": "http",
                "url": endpoint,
                "headers": {
                    "Authorization": format!("Bearer ${{{BROWSER_MCP_TOKEN_ENV}}}"),
                },
            },
        },
    })
}

fn claude_allowed_tools() -> Vec<String> {
    CLAUDE_ALLOWED_READ_TOOLS
        .map(|tool| format!("mcp__gitterm_browser__{tool}"))
        .to_vec()
}

/// Define a session-local zsh wrapper so Codex launched manually from a
/// GitTerm terminal receives the same ephemeral MCP configuration as a preset.
/// The bearer token itself remains only in the inherited environment.
pub fn codex_zsh_integration() -> String {
    format!(
        r#"if [[ -n "${{{url_env}:-}}" && -n "${{{token_env}:-}}" ]]; then
    codex() {{
        local arg
        for arg in "$@"; do
            if [[ "$arg" == mcp_servers.gitterm_browser.url=* ]]; then
                command codex "$@"
                return
            fi
        done
        command codex \
            --config "mcp_servers.gitterm_browser.url=${{{url_env}}}" \
            --config "mcp_servers.gitterm_browser.bearer_token_env_var={token_env}" \
            --config "mcp_servers.gitterm_browser.default_tools_approval_mode=writes" \
            --config "mcp_servers.gitterm_browser.tool_timeout_sec=60" \
            "$@"
    }}
fi"#,
        url_env = BROWSER_MCP_URL_ENV,
        token_env = BROWSER_MCP_TOKEN_ENV,
    )
}

fn codex_config_overrides(endpoint: &str) -> [String; 4] {
    [
        format!("mcp_servers.gitterm_browser.url={endpoint}"),
        format!("mcp_servers.gitterm_browser.bearer_token_env_var={BROWSER_MCP_TOKEN_ENV}"),
        "mcp_servers.gitterm_browser.default_tools_approval_mode=writes".to_string(),
        "mcp_servers.gitterm_browser.tool_timeout_sec=60".to_string(),
    ]
}

impl Drop for BrowserMcpConnection {
    fn drop(&mut self) {
        self.requests.close();
        self.cancellation.cancel();
    }
}

/// Host-owned caller provenance check. `None` requests a generation grant;
/// `Some(generation)` must validate that same grant, refusing dropped or
/// replaced links even if the caller has since registered again. The host
/// also decides which local panes/terminals and no-link callers are allowed.
/// Errors are returned to the caller and must not contain credentials.
pub type BrowserCallerAdmission = Arc<
    dyn Fn(String, Option<u64>) -> Pin<Box<dyn Future<Output = Result<u64, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct BrowserCallerGrant(u64);

pub struct BrowserMcpServer {
    listener: gitterm_core::loopback::ListenerReservation,
    requests: Arc<Requests>,
    token: String,
    cancellation: CancellationToken,
    engine: BrowserEngine,
    /// The gate every tool call passes in dispatch; `None` (Iced) allows
    /// every call, as before the gate existed.
    services: Option<Arc<ServiceContext>>,
    caller_admission: Option<BrowserCallerAdmission>,
    /// The host app's version, reported as the MCP server version.
    version: &'static str,
}

/// Reserve an endpoint from the V6-only loopback range synchronously so
/// terminal environments can be constructed before Iced starts polling
/// asynchronous startup tasks.
#[cfg(any(feature = "agent-host", test))]
pub fn prepare(
    v6_global_config_dir: impl AsRef<Path>,
    instance_id: &str,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    let listener = bind_v6_loopback_listener(instance_id)?;
    prepare_listener(v6_global_config_dir.as_ref(), listener, version)
}

/// The browser server for a host's [`ServiceContext`] (the GPUI preview),
/// on a bind the host chose (an OS-assigned loopback port) instead of the V6
/// band, with its own bearer token. Its config dir is
/// the browser root supplied by the host,
/// and every tool call is checked against
/// `services` in the server's dispatch, so a client that ignores
/// `--allowedTools` is refused too. A preview context always runs the
/// GitTerm engine: the agent-browser engine starts its own binary and writes
/// its state dir even for reads. Its reads never open a default tab
/// ([`DefaultTarget::Never`]): `browser_status` may adopt a Chrome already
/// running on the preview profile, and a read must not change that Chrome.
#[cfg(any(feature = "agent-host", test))]
pub fn prepare_scoped(
    services: Arc<ServiceContext>,
    browser_root: &Path,
    bind: ListenerBind,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    prepare_scoped_listener(services, browser_root, bind.bind()?, version)
}

/// GPUI Live shares its admitted service context and the production V6 bind.
#[cfg(any(feature = "agent-host", test))]
pub fn prepare_production_scoped(
    services: Arc<ServiceContext>,
    browser_root: &Path,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    let listener = bind_v6_loopback_listener(services.task_mcp().instance_id())?;
    prepare_scoped_listener(services, browser_root, listener, version)
}

#[cfg(any(feature = "agent-host", test))]
fn prepare_scoped_listener(
    services: Arc<ServiceContext>,
    browser_root: &Path,
    listener: std::net::TcpListener,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    prepare_scoped_with_token(services, browser_root, listener, fresh_token(), version)
}

/// A host-reserved loopback listener and persisted bearer, used by the agent.
#[cfg(any(feature = "agent-host", test))]
pub fn prepare_scoped_with_token(
    services: Arc<ServiceContext>,
    browser_root: &Path,
    listener: std::net::TcpListener,
    token: String,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    prepare_scoped_reserved(
        services,
        browser_root,
        gitterm_core::loopback::ListenerReservation::bound(listener)?,
        token,
        version,
    )
}

#[cfg(any(feature = "agent-host", test))]
pub fn prepare_scoped_reserved(
    services: Arc<ServiceContext>,
    browser_root: &Path,
    listener: gitterm_core::loopback::ListenerReservation,
    token: String,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    if token.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "browser MCP requires a bearer token",
        ));
    }
    let default_target = if services.browser_read_only() {
        DefaultTarget::Never
    } else {
        DefaultTarget::OpenOnFirstUse
    };
    let browser = BrowserControlService::with_profile_dir(
        services.browser_profile_dir_at(browser_root)?,
        default_target,
    );
    let engine = if services.browser_read_only() {
        BrowserEngine::GitTerm(browser.clone())
    } else {
        BrowserEngine::from_shared_config(browser_root, browser.clone())
    };
    serve_reserved(listener, browser, engine, Some(services), token, version)
}

#[cfg(any(feature = "agent-host", test))]
fn prepare_listener(
    shared_config_dir: &Path,
    listener: std::net::TcpListener,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    let browser = BrowserControlService::new(shared_config_dir);
    // The engine choice is the shared config's browser.json (TRU-177),
    // read once: the tool list an agent sees depends on it.
    let engine = BrowserEngine::from_shared_config(shared_config_dir, browser.clone());
    serve_on(listener, browser, engine, None, version)
}

#[cfg(any(feature = "agent-host", test))]
fn serve_on(
    listener: std::net::TcpListener,
    browser: BrowserControlService,
    engine: BrowserEngine,
    services: Option<Arc<ServiceContext>>,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    serve_on_with_token(listener, browser, engine, services, fresh_token(), version)
}

#[cfg(any(feature = "agent-host", test))]
fn fresh_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[cfg(any(feature = "agent-host", test))]
fn serve_on_with_token(
    listener: std::net::TcpListener,
    browser: BrowserControlService,
    engine: BrowserEngine,
    services: Option<Arc<ServiceContext>>,
    token: String,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    serve_reserved(
        gitterm_core::loopback::ListenerReservation::bound(listener)?,
        browser,
        engine,
        services,
        token,
        version,
    )
}

#[cfg(any(feature = "agent-host", test))]
fn serve_reserved(
    listener: gitterm_core::loopback::ListenerReservation,
    browser: BrowserControlService,
    engine: BrowserEngine,
    services: Option<Arc<ServiceContext>>,
    token: String,
    version: &'static str,
) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
    let address = listener.address();
    let endpoint = format!("http://{address}/mcp");
    let cancellation = CancellationToken::new();
    let requests = Arc::new(Requests::default());
    eprintln!("GitTerm V6 browser engine: {}", engine.describe());
    Ok((
        BrowserMcpConnection {
            descriptor: BrowserMcpEndpoint {
                endpoint,
                token: token.clone(),
            },
            services: services.clone(),
            cancellation: cancellation.clone(),
            browser,
            engine: engine.clone(),
            requests: requests.clone(),
        },
        BrowserMcpServer {
            listener,
            requests,
            token,
            cancellation,
            engine,
            services,
            caller_admission: None,
            version,
        },
    ))
}

#[cfg(any(feature = "agent-host", test))]
fn browser_mcp_port_range(instance_id: &str) -> std::ops::Range<u16> {
    let instance_slot = instance_id.parse::<u32>().unwrap_or(0).rem_euclid(100) as u16;
    let start = BROWSER_MCP_BASE_PORT + (instance_slot * BROWSER_MCP_PORTS_PER_INSTANCE);
    start..(start + BROWSER_MCP_PORTS_PER_INSTANCE)
}

#[cfg(any(feature = "agent-host", test))]
fn bind_v6_loopback_listener(instance_id: &str) -> io::Result<std::net::TcpListener> {
    let mut last_error = None;
    for port in browser_mcp_port_range(instance_id) {
        match std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => return Ok(listener),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "GitTerm V6 browser MCP port range is empty",
        )
    }))
}

impl BrowserMcpServer {
    /// Install the host's provenance authority for every browser tool call.
    /// Without a hook, existing caller and service-context behavior is kept.
    pub fn with_caller_admission(mut self, admission: BrowserCallerAdmission) -> Self {
        self.caller_admission = Some(admission);
        self
    }

    pub async fn run(self) -> Result<(), String> {
        self.run_when_ready(|| {}).await
    }

    pub async fn run_when_ready(self, ready: impl FnOnce()) -> Result<(), String> {
        let Some(listener) = self
            .listener
            .activate(&self.cancellation)
            .await
            .map_err(|error| {
                format!("failed to activate the GitTerm V6 browser MCP listener: {error}")
            })?
        else {
            return Ok(());
        };
        ready();
        let mut tools = BrowserMcpTools::new(self.engine, self.version);
        tools.services = self.services;
        tools.caller_admission = self.caller_admission;
        tools.requests = self.requests;
        let mcp_service: StreamableHttpService<BrowserMcpTools, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok::<_, std::io::Error>(tools.clone()),
                LocalSessionManager::default().into(),
                StreamableHttpServerConfig::default()
                    .with_json_response(true)
                    .with_cancellation_token(self.cancellation.child_token()),
            );
        let auth = Arc::new(BearerAuth { token: self.token });
        let app = Router::new()
            .nest_service("/mcp", mcp_service)
            .layer(middleware::from_fn_with_state(auth, authenticate));
        let shutdown = self.cancellation.cancelled_owned();
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
            .map_err(|error| format!("GitTerm V6 browser MCP server stopped: {error}"))
    }
}

struct BearerAuth {
    token: String,
}

async fn authenticate(
    State(auth): State<Arc<BearerAuth>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let authorized = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| token.as_bytes() == auth.token.as_bytes());
    if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "Unauthorized",
        )
            .into_response()
    }
}

#[derive(Clone)]
struct BrowserMcpTools {
    requests: Arc<Requests>,
    engine: BrowserEngine,
    version: &'static str,
    agent_operation_lock: Arc<Mutex<()>>,
    /// Checked in [`ServerHandler::call_tool`] before any tool runs.
    services: Option<Arc<ServiceContext>>,
    caller_admission: Option<BrowserCallerAdmission>,
    /// The tools this engine offers: the common set, plus the
    /// agent-browser-only tools when that engine runs (TRU-177).
    tool_router: ToolRouter<Self>,
}

impl BrowserMcpTools {
    fn new(engine: BrowserEngine, version: &'static str) -> Self {
        let tool_router = match engine.kind() {
            Some(BrowserEngineKind::AgentBrowser) => {
                Self::tool_router() + Self::agent_browser_tool_router()
            }
            Some(BrowserEngineKind::Gitterm) | None => Self::tool_router(),
        };
        Self {
            engine,
            version,
            agent_operation_lock: Arc::new(Mutex::new(())),
            requests: Arc::new(Requests::default()),
            services: None,
            caller_admission: None,
            tool_router,
        }
    }

    /// The dispatch gate: `services` classifies `tool` by its table row.
    /// Without a context (Iced) every call passes, as before the gate.
    fn gate(&self, tool: &str) -> Result<(), Denied> {
        match &self.services {
            Some(services) => services.browser(tool, browser_tool_access(tool)),
            None => Ok(()),
        }
    }

    async fn admit_caller(&self, parts: &mut Parts) -> Result<(), String> {
        if let Some(admission) = &self.caller_admission {
            let caller =
                caller_from_query(parts.uri.query()).ok_or_else(missing_browser_caller_error)?;
            let generation = admission(caller, None).await?;
            parts.extensions.insert(BrowserCallerGrant(generation));
        }
        Ok(())
    }

    /// Run one browser operation for the chat named on the HTTP request's
    /// URL (rmcp injects the request `Parts` into every call). Operations
    /// stay serialised across every caller; a call without a caller is
    /// refused before it reaches the browser.
    async fn run_agent_operation<T, Run, Operation>(
        &self,
        operation: BrowserOperation,
        parts: &Parts,
        run: Run,
    ) -> crate::browser_control::Result<T>
    where
        Run: FnOnce(BrowserEngine, String) -> Operation,
        Operation: Future<Output = crate::browser_control::Result<T>>,
    {
        let Some(caller) = caller_from_query(parts.uri.query()) else {
            return Err(BrowserControlError::new(missing_browser_caller_error()));
        };
        let _serial_operation = self.agent_operation_lock.lock().await;
        if let Some(admission) = &self.caller_admission {
            let grant = parts
                .extensions
                .get::<BrowserCallerGrant>()
                .ok_or_else(|| {
                    BrowserControlError::new("browser caller has no provenance grant")
                })?;
            let generation = admission(caller.clone(), Some(grant.0))
                .await
                .map_err(BrowserControlError::new)?;
            if generation != grant.0 {
                return Err(BrowserControlError::new(
                    "browser caller generation changed",
                ));
            }
        }
        let service = self.engine.service();
        let activity_id = service.begin_agent_operation(operation).await;
        let result = run(self.engine.clone(), caller).await;
        let error = result.as_ref().err().map(ToString::to_string);
        service.finish_agent_operation(activity_id, error).await;
        result
    }
}

/// Why a browser tool refused a call that named no calling chat (TRU-176).
pub fn missing_browser_caller_error() -> String {
    format!(
        "GitTerm's browser tools need the calling GitTerm tab's identity, and this call has none. \
         Browser targets belong to the chat that opened them, so call them through the browser \
         MCP URL GitTerm gave that tab (it ends in ?{TASK_MCP_CALLER_QUERY}=<session id>)."
    )
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NavigateRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// An absolute HTTP or HTTPS URL.
    url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LocatorRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// A strict semantic or CSS locator that must match exactly one visible element.
    locator: BrowserLocator,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TypeRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// A strict locator for one editable visible element.
    locator: BrowserLocator,
    /// Replacement text to enter.
    text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PressRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    key: BrowserKey,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScrollRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    #[serde(default)]
    delta_x: f64,
    delta_y: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ResizeRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    viewport: BrowserViewport,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReloadRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    #[serde(default)]
    ignore_cache: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    condition: BrowserWaitCondition,
    /// Maximum wait in milliseconds. Defaults to 10000 and is capped at 60000.
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OpenTargetRequest {
    /// Stable lowercase name such as `design`, `implementation`, or `before`.
    name: String,
    /// Initial absolute HTTP or HTTPS URL.
    url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TargetRequest {
    target: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CaptureRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// Short evidence purpose shared across captures that should be compared.
    label: String,
    /// Capture the complete document instead of only the current viewport.
    #[serde(default)]
    full_page: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecordStartRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// Short purpose of the recording (1 to 80 characters).
    label: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecordStopRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DomOutlineRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NodeInspectRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// A document-scoped node reference from browser_dom_outline or a strict locator.
    selector: BrowserNodeSelector,
}

#[tool_router]
impl BrowserMcpTools {
    #[tool(
        description = "Report the GitTerm-owned browser process and this chat's active target.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn browser_status(&self, Extension(parts): Extension<Parts>) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Status,
                &parts,
                |browser, caller| async move { browser.status_for(&caller).await },
            )
            .await,
        )
    }

    #[tool(
        description = "Open the visible Chrome instance using GitTerm V6's isolated browser profile. Use these tools, not Claude in Chrome, to open and test pages.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_open(&self, Extension(parts): Extension<Parts>) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Open,
                &parts,
                |browser, caller| async move {
                    browser.launch(BrowserLaunchOptions::default()).await?;
                    browser.status_for(&caller).await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "List the named page targets this chat opened, including its active target. Other chats' targets and the user's own tabs are not listed and cannot be used.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn browser_targets(&self, Extension(parts): Extension<Parts>) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Targets,
                &parts,
                |browser, caller| async move { browser.targets(&caller).await },
            )
            .await,
        )
    }

    #[tool(
        description = "Open and name an independent page target, owned by this chat, for source/target, before/after, or other comparison workflows.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_target_open(
        &self,
        Parameters(request): Parameters<OpenTargetRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::TargetOpen,
                &parts,
                |browser, caller| async move {
                    browser
                        .open_target(&caller, &request.name, &request.url)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Focus one of this chat's named page targets and make it the default for this chat's calls that omit target.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn browser_target_focus(
        &self,
        Parameters(request): Parameters<TargetRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(BrowserOperation::TargetFocus, &parts, |browser, caller| async move {
                browser.focus_target(&caller, &request.target).await
            })
            .await,
        )
    }

    #[tool(
        description = "Close one of this chat's named page targets without disconnecting the remaining GitTerm browser targets.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_target_close(
        &self,
        Parameters(request): Parameters<TargetRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(BrowserOperation::TargetClose, &parts, |browser, caller| async move {
                browser.close_target(&caller, &request.target).await
            })
            .await,
        )
    }

    #[tool(
        description = "Navigate the controlled browser to an absolute HTTP or HTTPS URL. Use this, not Claude in Chrome, to open a page for testing.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_navigate(
        &self,
        Parameters(request): Parameters<NavigateRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Navigate,
                &parts,
                |browser, caller| async move {
                    browser
                        .navigate_in(&caller, request.target.as_deref(), &request.url)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Capture a PNG screenshot plus structured URL, title, page text, interactive elements, viewport, console errors, and failed requests.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_snapshot(&self, Extension(parts): Extension<Parts>) -> CallToolResult {
        match self
            .run_agent_operation(
                BrowserOperation::Snapshot,
                &parts,
                |browser, caller| async move { browser.snapshot(&caller).await },
            )
            .await
        {
            Ok(snapshot) => snapshot_result(snapshot),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Capture labeled viewport or full-page evidence for a named target and retain it in GitTerm's bounded memory-only comparison set.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_capture(
        &self,
        Parameters(request): Parameters<CaptureRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        let capture_mode = if request.full_page {
            BrowserCaptureMode::FullPage
        } else {
            BrowserCaptureMode::Viewport
        };
        match self
            .run_agent_operation(
                BrowserOperation::Snapshot,
                &parts,
                |browser, caller| async move {
                    browser
                        .capture(
                            &caller,
                            request.target.as_deref(),
                            &request.label,
                            capture_mode,
                        )
                        .await
                },
            )
            .await
        {
            Ok(snapshot) => snapshot_result(snapshot),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Start recording this chat's target as a video labeled with its test purpose. One recording per target; starting twice is an error. Automatically stops and saves after 10 minutes, when the target closes, or when this chat's browser session ends.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_record_start(
        &self,
        Parameters(request): Parameters<RecordStartRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        match self
            .run_agent_operation(
                BrowserOperation::RecordStart,
                &parts,
                |browser, caller| async move {
                    browser
                        .record_start(&caller, request.target.as_deref(), &request.label)
                        .await
                },
            )
            .await
        {
            Ok(()) => {
                CallToolResult::success(vec![ContentBlock::text("{\"recording_started\":true}")])
            }
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Stop this chat's target recording and save an iPhone-compatible H.264 MP4. Returns exactly {recording:{id,label,duration_ms,path}} as JSON text. Errors if nothing is recording; if ffmpeg is missing, keeps the frames directory and reports its path. Recordings also auto-stop and save after 10 minutes, on target close, or when this chat's browser session ends.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_record_stop(
        &self,
        Parameters(request): Parameters<RecordStopRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        match self
            .run_agent_operation(
                BrowserOperation::RecordStop,
                &parts,
                |browser, caller| async move {
                    browser
                        .record_stop(&caller, request.target.as_deref())
                        .await
                },
            )
            .await
        {
            Ok(recording) => recording_result(recording),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Click exactly one visible element resolved by a strict locator.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_click(
        &self,
        Parameters(request): Parameters<LocatorRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Click,
                &parts,
                |browser, caller| async move {
                    browser
                        .click_in(&caller, request.target.as_deref(), &request.locator)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Replace the contents of exactly one editable visible element.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_type(
        &self,
        Parameters(request): Parameters<TypeRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Type,
                &parts,
                |browser, caller| async move {
                    browser
                        .type_text_in(
                            &caller,
                            request.target.as_deref(),
                            &request.locator,
                            &request.text,
                        )
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Press one supported non-text key in the controlled page.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_press(
        &self,
        Parameters(request): Parameters<PressRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Press,
                &parts,
                |browser, caller| async move {
                    browser
                        .press_in(&caller, request.target.as_deref(), request.key)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Scroll the controlled page by bounded horizontal and vertical wheel deltas.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_scroll(
        &self,
        Parameters(request): Parameters<ScrollRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Scroll,
                &parts,
                |browser, caller| async move {
                    browser
                        .scroll_in(
                            &caller,
                            request.target.as_deref(),
                            request.delta_x,
                            request.delta_y,
                        )
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Apply bounded desktop or mobile viewport metrics to the controlled page.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_resize(
        &self,
        Parameters(request): Parameters<ResizeRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Resize,
                &parts,
                |browser, caller| async move {
                    browser
                        .resize_in(&caller, request.target.as_deref(), request.viewport)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Reload the controlled page and wait for its new document to finish loading.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_reload(
        &self,
        Parameters(request): Parameters<ReloadRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Reload,
                &parts,
                |browser, caller| async move {
                    browser
                        .reload_in(&caller, request.target.as_deref(), request.ignore_cache)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Wait deterministically for one locator, visible text, URL, or document loading state.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_wait_for(
        &self,
        Parameters(request): Parameters<WaitRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        let timeout_ms = request.timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
        if timeout_ms == 0 || timeout_ms > MAX_WAIT_TIMEOUT_MS {
            return tool_error(format!(
                "browser wait timeout_ms must be between 1 and {MAX_WAIT_TIMEOUT_MS}"
            ));
        }
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Wait,
                &parts,
                |browser, caller| async move {
                    browser
                        .wait_for_in(
                            &caller,
                            request.target.as_deref(),
                            &request.condition,
                            Duration::from_millis(timeout_ms),
                        )
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Return recent bounded browser console errors and uncaught exceptions.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_console(&self, Extension(parts): Extension<Parts>) -> CallToolResult {
        match self
            .run_agent_operation(
                BrowserOperation::Console,
                &parts,
                |browser, caller| async move { browser.diagnostics_in(&caller, None).await },
            )
            .await
        {
            Ok(diagnostics) => structured_value(diagnostics.console_errors),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Return recent bounded failed browser requests with sanitized URLs.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_network(&self, Extension(parts): Extension<Parts>) -> CallToolResult {
        match self
            .run_agent_operation(
                BrowserOperation::Network,
                &parts,
                |browser, caller| async move { browser.diagnostics_in(&caller, None).await },
            )
            .await
        {
            Ok(diagnostics) => structured_value(diagnostics.failed_requests),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Return isolated recent console errors and failed requests for one named browser target.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_target_diagnostics(
        &self,
        Parameters(request): Parameters<TargetRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Console,
                &parts,
                |browser, caller| async move {
                    browser.diagnostics_in(&caller, Some(&request.target)).await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Return a bounded structural outline of meaningful visible DOM nodes for one named target, with document-scoped node references, hierarchy, bounds, and accessibility state.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_dom_outline(
        &self,
        Parameters(request): Parameters<DomOutlineRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Dom,
                &parts,
                |browser, caller| async move {
                    browser
                        .dom_outline_in(&caller, request.target.as_deref())
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Inspect one DOM node by a document-scoped node reference or strict locator, returning bounded layout, computed styles, attributes, accessibility identity, and outerHTML.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_node_inspect(
        &self,
        Parameters(request): Parameters<NodeInspectRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Styles,
                &parts,
                |browser, caller| async move {
                    browser
                        .node_details_in(&caller, request.target.as_deref(), &request.selector)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Disconnect this chat from the GitTerm browser: close this chat's own page targets and drop their sessions. Chrome keeps running, and other chats' targets and the user's own tabs stay open; only the user can stop the browser, from GitTerm.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_disconnect(&self, Extension(parts): Extension<Parts>) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Disconnect,
                &parts,
                |browser, caller| async move { browser.disconnect_owner(&caller).await },
            )
            .await,
        )
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SnapshotRefsRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// Also keep this page state as evidence under this label (a viewport
    /// capture, as browser_capture would), so browser_diff can use it as a
    /// baseline. Omit to just read the refs.
    label: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DiffRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// Label of this chat's evidence (browser_capture, or browser_snapshot_refs with a label) to compare against.
    baseline_label: String,
    /// The target that evidence was captured on. Defaults to `target`.
    baseline_target: Option<String>,
    mode: BrowserDiffMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NetworkCaptureRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    action: BrowserNetworkCaptureAction,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ViewportRequest {
    /// One of this chat's named browser targets. Omit to use its active target.
    target: Option<String>,
    /// Device preset such as "iPhone 15" or "Pixel 9"; or give width and height.
    device: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    device_scale_factor: Option<f64>,
}

/// Tools only the agent-browser engine offers (TRU-177). With the gitterm
/// engine they are not in the tool list at all.
#[tool_router(router = agent_browser_tool_router)]
impl BrowserMcpTools {
    #[tool(
        description = "Interactive accessibility tree with refs (e3) for click and type ref locators. Capped; says when cut. With a label, also stores the page state (viewport screenshot and accessibility text) as evidence under it, so browser_diff can use it as a baseline.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_snapshot_refs(
        &self,
        Parameters(request): Parameters<SnapshotRefsRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Snapshot,
                &parts,
                |browser, caller| async move {
                    browser
                        .snapshot_refs_in(
                            &caller,
                            request.target.as_deref(),
                            request.label.as_deref(),
                        )
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Diff the page against this chat's labelled evidence (from browser_capture or a labelled browser_snapshot_refs), as accessibility-tree text or pixels. A pixel diff also lists up to 10 changed regions as {x, y, width, height} boxes in page CSS pixels, largest first, plus the totals and a diff image.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_diff(
        &self,
        Parameters(request): Parameters<DiffRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        match self
            .run_agent_operation(
                BrowserOperation::Snapshot,
                &parts,
                |browser, caller| async move {
                    browser
                        .diff_in(
                            &caller,
                            request.target.as_deref(),
                            &request.baseline_label,
                            request.baseline_target.as_deref(),
                            request.mode,
                        )
                        .await
                },
            )
            .await
        {
            Ok(diff) => diff_result(diff),
            Err(error) => tool_error(error),
        }
    }

    #[tool(
        description = "Start or stop recording a target's requests; stop returns method, URL, status, type and timing per request.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn browser_network_capture(
        &self,
        Parameters(request): Parameters<NetworkCaptureRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Network,
                &parts,
                |browser, caller| async move {
                    browser
                        .network_capture_in(&caller, request.target.as_deref(), request.action)
                        .await
                },
            )
            .await,
        )
    }

    #[tool(
        description = "Emulate a device preset or set the viewport size of a target.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn browser_viewport(
        &self,
        Parameters(request): Parameters<ViewportRequest>,
        Extension(parts): Extension<Parts>,
    ) -> CallToolResult {
        let viewport = BrowserViewportRequest {
            device: request.device,
            width: request.width,
            height: request.height,
            device_scale_factor: request.device_scale_factor,
        };
        structured_browser_result(
            self.run_agent_operation(
                BrowserOperation::Resize,
                &parts,
                |browser, caller| async move {
                    browser
                        .viewport_in(&caller, request.target.as_deref(), &viewport)
                        .await
                },
            )
            .await,
        )
    }
}

/// What every agent attached to the browser server is told (TRU-181:
/// these tools, not Claude in Chrome, open and test pages).
const SERVER_INSTRUCTIONS: &str = "These are the GitTerm browser tools, the browser for opening and testing pages. Use them whenever you open, test or inspect a web page, even when Claude in Chrome or another browser tool is also available; use another browser only when the user asks for it by name. When the user asks for the GitTerm or managed browser, use this server instead of Codex's bundled iab browser. Control only the visible Chrome window owned by GitTerm V6. Call browser_open before page operations. Page targets belong to the chat that opened them: names are private to this chat, a call that omits target uses this chat's active target (opening its default target on first use), and other chats' targets and the user's own tabs are out of reach. Use arbitrary named targets for source/target or before/after comparisons and pass target explicitly when more than one is open. Use the same evidence label across captures that should be compared. Use browser_dom_outline for bounded page structure, then browser_node_inspect with its document-scoped node_ref for layout and computed styles; node references become stale after navigation. Prefer semantic role or text locators; CSS is an explicit fallback. Browser actions are serialized. Screenshot evidence is bounded and memory-only; video recordings are saved under the shared config recordings directory. Never use these tools for passwords, cookies, authentication secrets, or unrestricted browser storage.";

#[tool_handler(router = self.tool_router)]
impl ServerHandler for BrowserMcpTools {
    /// The macro's router call, behind the gate: a refused call is answered
    /// with the notice before its arguments are parsed or the browser is
    /// reached.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(_request) = self.requests.enter() else {
            return Ok(tool_error("browser MCP is shutting down"));
        };
        if let Err(denied) = self.gate(&request.name) {
            return Ok(tool_error(denied));
        }
        if self.caller_admission.is_some() {
            let Some(parts) = context.extensions.get_mut::<Parts>() else {
                return Ok(tool_error(missing_browser_caller_error()));
            };
            if let Err(error) = self.admit_caller(parts).await {
                return Ok(tool_error(error));
            }
        }
        self.tool_router
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("gitterm-v6-browser", self.version))
            .with_instructions(SERVER_INSTRUCTIONS)
    }
}

fn recording_result(recording: crate::browser_recording::Recording) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(
        recording.result_json().to_string(),
    )])
}

fn structured_browser_result<T: Serialize>(
    result: crate::browser_control::Result<T>,
) -> CallToolResult {
    match result {
        Ok(value) => structured_value(value),
        Err(error) => tool_error(error),
    }
}

fn snapshot_result(snapshot: BrowserSnapshot) -> CallToolResult {
    let structured = match serialize_structured_content(&snapshot) {
        Ok(value) => value,
        Err(error) => {
            return tool_error(format!(
                "failed to serialize browser snapshot state: {error}"
            ));
        }
    };
    let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());
    let image = base64::engine::general_purpose::STANDARD.encode(&snapshot.screenshot_png);
    let mut result = CallToolResult::success(vec![
        ContentBlock::text(text),
        ContentBlock::image(image, "image/png"),
    ]);
    result.structured_content = Some(structured);
    result
}

fn diff_result(diff: BrowserDiff) -> CallToolResult {
    let structured = match serialize_structured_content(&diff) {
        Ok(value) => value,
        Err(error) => {
            return tool_error(format!("failed to serialize browser diff: {error}"));
        }
    };
    let text = serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());
    let mut content = vec![ContentBlock::text(text)];
    if let Some(png) = &diff.diff_png {
        content.push(ContentBlock::image(
            base64::engine::general_purpose::STANDARD.encode(png),
            "image/png",
        ));
    }
    let mut result = CallToolResult::success(content);
    result.structured_content = Some(structured);
    result
}

fn structured_value<T: Serialize>(value: T) -> CallToolResult {
    match serialize_structured_content(value) {
        Ok(value) => CallToolResult::structured(value),
        Err(error) => tool_error(format!("failed to serialize browser tool result: {error}")),
    }
}

fn serialize_structured_content<T: Serialize>(value: T) -> serde_json::Result<serde_json::Value> {
    let value = serde_json::to_value(value)?;
    Ok(match value {
        serde_json::Value::Object(_) => value,
        value => serde_json::json!({ "result": value }),
    })
}

fn tool_error(error: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error.to_string())])
}

#[cfg(test)]
mod tests {
    fn prepare_fixture_scoped(
        services: Arc<ServiceContext>,
        bind: ListenerBind,
        version: &'static str,
    ) -> std::io::Result<(BrowserMcpConnection, BrowserMcpServer)> {
        let browser_root = services.state_root().to_path_buf();
        prepare_scoped(services, &browser_root, bind, version)
    }

    use super::*;
    use rmcp::{
        transport::{
            streamable_http_client::StreamableHttpClientTransportConfig,
            StreamableHttpClientTransport,
        },
        ServiceExt,
    };
    use tempfile::tempdir;

    const TEST_VERSION: &str = "9.9.9-test";

    fn successful_structured_content<T: Serialize>(value: T) -> serde_json::Value {
        let result = structured_value(value);
        assert_eq!(result.is_error, Some(false));
        result
            .structured_content
            .expect("successful result must include structured content")
    }

    #[tokio::test]
    async fn shutdown_drains_accepted_requests_before_sessions_and_profile() {
        let requests = Arc::new(Requests::default());
        let accepted = requests.enter().unwrap();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let session_events = events.clone();
        let profile_events = events.clone();
        let shutdown_requests = requests.clone();
        let shutdown = tokio::spawn(async move {
            shutdown_browser(
                &shutdown_requests,
                Duration::from_secs(2),
                async move {
                    session_events.lock().unwrap().push("sessions");
                    Ok(())
                },
                async move {
                    profile_events.lock().unwrap().push("disconnect-profile");
                    Ok(())
                },
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(
            requests.enter().is_none(),
            "admission must close before waiting"
        );
        assert!(events.lock().unwrap().is_empty());
        events.lock().unwrap().push("request-completed");
        drop(accepted);
        shutdown.await.unwrap().unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            ["request-completed", "sessions", "disconnect-profile"]
        );
        // Failures are reported, but must never bypass profile cleanup.
        let requests = Arc::new(Requests::default());
        let _accepted = requests.enter().unwrap();
        events.lock().unwrap().clear();
        let error = shutdown_browser(
            &requests,
            Duration::from_millis(10),
            async { Err("fixture session failure".into()) },
            async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                events.lock().unwrap().push("disconnect-profile");
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("browser-mcp-requests") && error.contains("timeout"),
            "{error}"
        );
        assert!(error.contains("fixture session failure"), "{error}");
        assert_eq!(*events.lock().unwrap(), ["disconnect-profile"]);
    }

    #[test]
    fn structured_content_preserves_objects() {
        let value = serde_json::json!({ "status": "ready" });
        assert_eq!(successful_structured_content(&value), value);
    }

    #[test]
    fn structured_content_wraps_arrays() {
        let value = serde_json::json!(["source", "target"]);
        assert_eq!(
            successful_structured_content(&value),
            serde_json::json!({ "result": value })
        );
    }

    #[test]
    fn structured_content_wraps_scalars() {
        assert_eq!(
            successful_structured_content(true),
            serde_json::json!({ "result": true })
        );
    }

    #[test]
    fn structured_content_wraps_unit_as_null() {
        assert_eq!(
            successful_structured_content(()),
            serde_json::json!({ "result": null })
        );
    }

    #[test]
    fn server_info_reports_the_host_version_passed_in() {
        let temp = tempdir().unwrap();
        let tools = BrowserMcpTools::new(
            BrowserEngine::GitTerm(BrowserControlService::new(temp.path())),
            TEST_VERSION,
        );
        let info = tools.get_info();
        assert_eq!(info.server_info.name, "gitterm-v6-browser");
        assert_eq!(info.server_info.version, TEST_VERSION);
    }

    fn endpoint_port(endpoint: &str) -> u16 {
        endpoint
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches("/mcp")
            .parse()
            .unwrap()
    }

    /// A preview host's task MCP, browser MCP and log server all listen on
    /// OS-assigned 127.0.0.1 ports, none inside a V6 production band.
    #[tokio::test]
    async fn preview_bind_outside_v6_bands() {
        use gitterm_core::loopback::V6_PORT_BANDS;
        use gitterm_core::preview::{service::ServiceContext, Preview, ProtectedRoots};

        let dir = tempdir().unwrap();
        let protected = ProtectedRoots::new(&dir.path().join("host"), []).unwrap();
        let preview = Arc::new(Preview::validate(&dir.path().join("preview"), protected).unwrap());
        let services = Arc::new(ServiceContext::preview(preview).unwrap());

        let (commands, _requests) = gitterm_core::task_commands::runtime::command_channel();
        let refused: gitterm_core::task_mcp::HtmlPreviewRunner =
            Arc::new(|_| Box::pin(async { Err("not wired in this test".to_string()) }));
        let (task, _task_server) = gitterm_core::task_mcp::prepare_on(
            ListenerBind::LoopbackEphemeral,
            services.task_mcp().token().to_string(),
            commands,
            refused,
            TEST_VERSION,
        )
        .unwrap();
        let (browser, browser_server) = prepare_fixture_scoped(
            services.clone(),
            ListenerBind::LoopbackEphemeral,
            TEST_VERSION,
        )
        .unwrap();
        // The browser keeps its own token, not the task namespace's.
        assert_eq!(browser.token.len(), 64);
        assert_eq!(browser_server.token, browser.token);
        assert_ne!(browser.token, services.task_mcp().token());

        let log = gitterm_core::log_server::ServerState::new();
        let log_task = tokio::spawn(gitterm_core::log_server::start_server_on(
            log.clone(),
            ListenerBind::LoopbackEphemeral,
        ));
        let log_url = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(url) = log.base_url() {
                    break url;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("log server never bound");
        let log_port: u16 = log_url
            .trim_start_matches("http://localhost:")
            .parse()
            .unwrap();

        for (name, port) in [
            ("task MCP", endpoint_port(task.endpoint())),
            ("browser MCP", endpoint_port(browser.endpoint())),
            ("log server", log_port),
        ] {
            assert!(!V6_PORT_BANDS.contains(&port), "{name} bound {port}");
        }
        assert_eq!(
            browser_server.listener.address().ip(),
            std::net::Ipv4Addr::LOCALHOST
        );

        log.shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(5), log_task)
            .await
            .expect("log server did not shut down")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn connection_uses_v6_loopback_range_and_memory_only_token_environment() {
        let temp = tempdir().unwrap();
        let (connection, _server) = prepare(temp.path(), "connection-test", TEST_VERSION).unwrap();
        assert!(connection.endpoint().starts_with("http://127.0.0.1:"));
        assert!(connection.endpoint().ends_with("/mcp"));
        let port = connection
            .endpoint()
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches("/mcp")
            .parse::<u16>()
            .unwrap();
        assert!((BROWSER_MCP_BASE_PORT..35_030).contains(&port));
        assert!(!(24_030..25_030).contains(&port));
        let caller = "7d1c2a4e-0b3f-4e8a-9c55-2f1e6d7a8b90";
        let caller_url = format!("{}?caller={caller}", connection.endpoint());
        let environment = connection.terminal_environment(Some(caller));
        assert_eq!(environment[0].0, BROWSER_MCP_URL_ENV);
        assert_eq!(environment[0].1, caller_url);
        assert_eq!(environment[1].0, BROWSER_MCP_TOKEN_ENV);
        assert_eq!(environment[1].1.len(), 64);
        assert!(!connection
            .codex_config_overrides()
            .iter()
            .any(|value| value.contains(&environment[1].1)));
        // Bottom-panel terminals name no caller: the bare endpoint.
        assert_eq!(
            connection.terminal_environment(None)[0].1,
            connection.endpoint()
        );

        // Chat tabs get the terminal launch's config and pre-approvals, with
        // the caller on the URL and the token only in the child environment.
        let server = connection.claude_mcp_server(Some(caller));
        let config = server.config.to_string();
        assert!(config.contains("\"gitterm_browser\""));
        assert!(config.contains(&caller_url));
        assert!(!config.contains(&environment[1].1));
        let terminal = configure_claude_command("claude", &caller_url);
        assert!(terminal.contains(&format!("--mcp-config='{config}'")));
        assert!(terminal.contains(&format!(
            "--allowedTools={}",
            server.allowed_tools.join(",")
        )));
        assert_eq!(server.env, environment.to_vec());
        let acp = connection.acp_mcp_server(Some(caller));
        assert_eq!(acp.url, caller_url);

        // Codex gets the per-tab URL quoted, or zsh would glob the `?`.
        let codex = configure_codex_command("codex", &caller_url);
        assert!(
            codex.contains(&format!("'mcp_servers.gitterm_browser.url={caller_url}'")),
            "{codex}"
        );
    }

    /// A preview chat launched with the real task and browser descriptors:
    /// both caller URLs (public) reach argv, neither token does, and a token
    /// that leaks into any server's config is refused without being echoed.
    #[test]
    fn preview_tools_accepts_the_real_task_and_browser_descriptors() {
        use gitterm_core::harness::claude::{ClaudeSessionConfig, LaunchFlags};
        use gitterm_core::task_mcp;

        let temp = tempdir().unwrap();
        let (mut browser, _browser_server) =
            prepare(temp.path(), "preview-descriptors", TEST_VERSION).unwrap();
        browser.descriptor.token = "fake-browser-token-0123456789abcdef".into();
        let (commands, _requests) = gitterm_core::task_commands::runtime::command_channel();
        let refused: task_mcp::HtmlPreviewRunner =
            std::sync::Arc::new(|_| Box::pin(async { Err("not wired in this test".into()) }));
        let (tasks, _task_server) =
            task_mcp::prepare("preview-descriptors", commands, refused, TEST_VERSION).unwrap();
        let caller = "7d1c2a4e-0b3f-4e8a-9c55-2f1e6d7a8b90";
        let servers = vec![
            tasks.claude_mcp_server(Some(caller)),
            browser.claude_mcp_server(Some(caller)),
        ];
        let tokens: Vec<String> = [
            tasks.terminal_environment(Some(caller)),
            browser.terminal_environment(Some(caller)),
        ]
        .iter()
        .map(|environment| environment[1].1.clone())
        .collect();
        let mut config = ClaudeSessionConfig {
            cwd: temp.path().to_path_buf(),
            snapshot_facts_dir: None,
            model: None,
            permission_mode: "default".into(),
            effort: None,
            resume: None,
            wire_log_dir: None,
            mcp_servers: servers.clone(),
            chrome: false,
            guidelines_file: None,
            guidelines_content: None,
        };
        let args = LaunchFlags::PreviewTools.args(&config).unwrap();
        for server in &servers {
            let url = &server.env[0].1;
            assert!(url.contains(caller), "{url}");
            assert!(args.iter().any(|arg| arg.contains(url.as_str())));
        }
        for token in &tokens {
            assert!(args.iter().all(|arg| !arg.contains(token.as_str())));
        }

        // Either token, written literally into the other server's config.
        for (target, token) in [(0, &tokens[1]), (1, &tokens[0])] {
            let mut leaked = servers.clone();
            let name = if target == 0 {
                "gitterm_tasks"
            } else {
                "gitterm_browser"
            };
            leaked[target].config["mcpServers"][name]["headers"]["Authorization"] =
                serde_json::json!(format!("Bearer {token}"));
            config.mcp_servers = leaked;
            let error = LaunchFlags::PreviewTools.args(&config).unwrap_err();
            assert!(error.contains("appears literally"), "{error}");
            assert!(!error.contains(token.as_str()), "token echoed in the error");
        }
    }

    fn request_parts(uri: &str) -> Parts {
        Request::builder().uri(uri).body(()).unwrap().into_parts().0
    }

    fn error_text(result: &CallToolResult) -> String {
        assert_eq!(result.is_error, Some(true), "expected a tool error");
        result
            .content
            .iter()
            .filter_map(|content| content.as_text().map(|text| text.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn provenance_hook(generation: Arc<std::sync::atomic::AtomicU64>) -> BrowserCallerAdmission {
        Arc::new(move |caller, expected| {
            let current = generation.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if caller != "chat-a" || current == 0 || expected.is_some_and(|g| g != current) {
                    Err("browser caller fenced".into())
                } else {
                    Ok(current)
                }
            })
        })
    }

    #[tokio::test]
    async fn provenance_missing_caller_and_missing_grant_fail_closed() {
        let temp = tempdir().unwrap();
        let browser = BrowserControlService::new(temp.path());
        let mut tools = BrowserMcpTools::new(BrowserEngine::GitTerm(browser.clone()), TEST_VERSION);
        tools.caller_admission = Some(provenance_hook(Arc::new(
            std::sync::atomic::AtomicU64::new(1),
        )));
        for uri in ["/mcp", "/mcp?caller=", "/mcp?other=1"] {
            assert_eq!(
                tools.admit_caller(&mut request_parts(uri)).await,
                Err(missing_browser_caller_error())
            );
        }
        let result = tools
            .browser_status(Extension(request_parts("/mcp?caller=chat-a")))
            .await;
        assert_eq!(
            error_text(&result),
            "browser caller has no provenance grant"
        );
        assert!(browser.telemetry().await.last_agent_operation.is_none());
    }

    #[tokio::test]
    async fn provenance_queued_operation_refuses_dropped_or_replaced_generation() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        for replacement in [0, 2] {
            let temp = tempdir().unwrap();
            let browser = BrowserControlService::new(temp.path());
            let mut tools =
                BrowserMcpTools::new(BrowserEngine::GitTerm(browser.clone()), TEST_VERSION);
            let generation = Arc::new(AtomicU64::new(1));
            tools.caller_admission = Some(provenance_hook(generation.clone()));
            let mut parts = request_parts("/mcp?caller=chat-a");
            tools.admit_caller(&mut parts).await.unwrap();
            let lock = tools.agent_operation_lock.lock().await;
            let ran = AtomicBool::new(false);
            let operation =
                tools.run_agent_operation(BrowserOperation::Status, &parts, |_, _| async {
                    ran.store(true, Ordering::SeqCst);
                    Ok(())
                });
            tokio::pin!(operation);
            // Poll while the lock is held: the already admitted call queues.
            tokio::select! {
                biased;
                _ = &mut operation => panic!("operation bypassed serialization"),
                _ = std::future::ready(()) => {}
            }
            generation.store(replacement, Ordering::SeqCst);
            drop(lock);
            assert_eq!(
                operation.await.unwrap_err().to_string(),
                "browser caller fenced"
            );
            assert!(!ran.load(Ordering::SeqCst));
            assert!(browser.telemetry().await.last_agent_operation.is_none());
        }
    }

    #[tokio::test]
    async fn provenance_every_tool_and_existing_mcp_session_are_guarded() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let temp = tempdir().unwrap();
        let browser = BrowserControlService::new(temp.path());
        let (connection, server) = serve_on(
            ListenerBind::LoopbackEphemeral.bind().unwrap(),
            browser.clone(),
            BrowserEngine::GitTerm(browser),
            None,
            TEST_VERSION,
        )
        .unwrap();
        let generation = Arc::new(AtomicU64::new(0));
        let server = server.with_caller_admission(provenance_hook(generation.clone()));
        let (client, server_task) = serve_and_connect(&connection, server, "chat-a").await;
        // Refusal precedes routing and argument parsing, including engine-only
        // tools and tools such as status/open/disconnect.
        for (tool, _) in BROWSER_TOOL_ACCESS {
            let result = call(&client, tool, serde_json::json!({})).await;
            assert_eq!(error_text(&result), "browser caller fenced", "{tool}");
        }
        assert!(connection
            .browser()
            .telemetry()
            .await
            .last_agent_operation
            .is_none());
        generation.store(1, Ordering::SeqCst);
        let status = call(&client, "browser_status", serde_json::json!({})).await;
        assert_eq!(status.is_error, Some(false), "{status:?}");
        generation.store(0, Ordering::SeqCst);
        let status = call(&client, "browser_status", serde_json::json!({})).await;
        assert_eq!(error_text(&status), "browser caller fenced");
        // A new link can admit new calls on the same MCP session.
        generation.store(2, Ordering::SeqCst);
        let status = call(&client, "browser_status", serde_json::json!({})).await;
        assert_eq!(status.is_error, Some(false), "{status:?}");
        client.cancel().await.unwrap();
        drop(connection);
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_call_without_a_caller_is_refused_before_the_browser() {
        let temp = tempdir().unwrap();
        let browser = BrowserControlService::new(temp.path());
        let tools = BrowserMcpTools::new(BrowserEngine::GitTerm(browser.clone()), TEST_VERSION);
        for uri in ["/mcp", "/mcp?caller=", "/mcp?other=1"] {
            let result = tools.browser_targets(Extension(request_parts(uri))).await;
            assert_eq!(error_text(&result), missing_browser_caller_error(), "{uri}");
            let start = tools
                .browser_record_start(
                    Parameters(RecordStartRequest {
                        label: "test".into(),
                        target: None,
                    }),
                    Extension(request_parts(uri)),
                )
                .await;
            let stop = tools
                .browser_record_stop(
                    Parameters(RecordStopRequest { target: None }),
                    Extension(request_parts(uri)),
                )
                .await;
            assert_eq!(error_text(&start), missing_browser_caller_error());
            assert_eq!(error_text(&stop), missing_browser_caller_error());
        }
        // Refused before it began: no agent activity was recorded.
        let telemetry = browser.telemetry().await;
        assert!(telemetry.last_agent_operation.is_none());
        assert!(telemetry.active_agent_operation.is_none());
    }

    #[tokio::test]
    async fn one_callers_disconnect_leaves_chrome_other_chats_and_the_users_tabs() {
        let devtools = crate::browser_control::test_support::FakeDevTools::start(&[
            "tab-a", "tab-b", "tab-user",
        ])
        .await;
        let temp = tempdir().unwrap();
        let browser = BrowserControlService::new(temp.path());
        browser.attach_test_devtools(devtools.port).await;
        browser
            .insert_test_target("chat-a", "primary", "tab-a")
            .await;
        browser
            .insert_test_target("chat-b", "primary", "tab-b")
            .await;
        let tools = BrowserMcpTools::new(BrowserEngine::GitTerm(browser), TEST_VERSION);
        let chat_a = || Extension(request_parts("/mcp?caller=chat-a"));
        let chat_b = || Extension(request_parts("/mcp?caller=chat-b"));

        let result = tools.browser_disconnect(chat_a()).await;
        assert_eq!(result.is_error, Some(false));
        let outcome = result.structured_content.unwrap();
        assert_eq!(outcome["closed_targets"], serde_json::json!(["primary"]));
        assert_eq!(outcome["browser_running"], true);
        assert_eq!(
            *devtools.calls.lock().unwrap(),
            vec!["Target.closeTarget:tab-a".to_string()]
        );
        assert_eq!(
            *devtools.pages.lock().unwrap(),
            vec!["tab-b".to_string(), "tab-user".to_string()]
        );

        // chat-b still has its target; the user's tab is nobody's.
        let listed = tools.browser_targets(chat_b()).await;
        assert_eq!(listed.is_error, Some(false));
        let listed = listed.structured_content.unwrap();
        let listed = listed["result"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["targetId"], "tab-b");
        assert_eq!(listed[0]["active"], true);
    }

    #[tokio::test]
    async fn two_callers_cannot_reach_each_others_targets() {
        let temp = tempdir().unwrap();
        let browser = BrowserControlService::new(temp.path());
        browser
            .insert_test_target("chat-a", "design", "tab-1")
            .await;
        let tools = BrowserMcpTools::new(BrowserEngine::GitTerm(browser), TEST_VERSION);
        let chat_a = || Extension(request_parts("/mcp?caller=chat-a"));
        let chat_b = || Extension(request_parts("/mcp?caller=chat-b"));
        let design = || {
            Parameters(TargetRequest {
                target: "design".to_string(),
            })
        };
        let not_found = "browser target 'design' does not exist";

        let start = tools
            .browser_record_start(
                Parameters(RecordStartRequest {
                    label: "test".into(),
                    target: Some("design".into()),
                }),
                chat_b(),
            )
            .await;
        assert!(error_text(&start).starts_with(not_found));
        let stop = tools
            .browser_record_stop(
                Parameters(RecordStopRequest {
                    target: Some("design".into()),
                }),
                chat_b(),
            )
            .await;
        assert!(error_text(&stop).contains("no recording"));

        // chat-b names chat-a's target: not found, as if it did not exist.
        for result in [
            tools.browser_target_close(design(), chat_b()).await,
            tools.browser_target_focus(design(), chat_b()).await,
            tools.browser_target_diagnostics(design(), chat_b()).await,
            tools
                .browser_navigate(
                    Parameters(NavigateRequest {
                        target: Some("design".to_string()),
                        url: "https://example.com/".to_string(),
                    }),
                    chat_b(),
                )
                .await,
        ] {
            let error = error_text(&result);
            assert!(error.starts_with(not_found), "{error}");
        }

        // chat-a reaches its own target; only the stopped browser fails it.
        let error = error_text(&tools.browser_target_close(design(), chat_a()).await);
        assert!(error.contains("browser is not running"), "{error}");

        // Each caller's status reports only its own active target.
        let status_a = tools.browser_status(chat_a()).await;
        assert_eq!(status_a.is_error, Some(false));
        let status_b = tools.browser_status(chat_b()).await;
        let status_b = status_b.structured_content.unwrap();
        assert_eq!(status_b["active_target"], serde_json::Value::Null);
        assert_eq!(status_b["target_id"], serde_json::Value::Null);
    }

    #[test]
    fn recording_tools_pin_schemas_descriptions_and_single_json_text_result() {
        let routes = BrowserMcpTools::tool_router();
        let start = routes.get("browser_record_start").unwrap();
        let stop = routes.get("browser_record_stop").unwrap();
        assert_eq!(start.input_schema["required"], serde_json::json!(["label"]));
        assert!(stop
            .input_schema
            .get("required")
            .is_none_or(|required| required.as_array().is_some_and(|r| r.is_empty())));
        for tool in [start, stop] {
            let properties = tool.input_schema["properties"].as_object().unwrap();
            assert!(properties.contains_key("target"));
            let description = tool.description.as_ref().unwrap();
            assert!(description.contains("10 minutes"));
            assert!(description.contains("session ends"));
        }
        let recording = crate::browser_recording::Recording {
            id: "0123456789abcdef".into(),
            label: "checkout".into(),
            duration_ms: 1234,
            path: std::path::PathBuf::from("/isolated/recordings/0123456789abcdef.mp4"),
        };
        let result = recording_result(recording);
        assert_eq!(result.content.len(), 1);
        assert_eq!(result.is_error, Some(false));
        assert!(result.structured_content.is_none());
        let text = &result.content[0].as_text().unwrap().text;
        let json: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"recording":{"id":"0123456789abcdef","label":"checkout","duration_ms":1234,"path":"/isolated/recordings/0123456789abcdef.mp4"}})
        );
    }

    #[test]
    fn tool_surface_marks_inspection_tools_read_only() {
        let temp = tempdir().unwrap();
        let _tools = BrowserMcpTools::new(
            BrowserEngine::GitTerm(BrowserControlService::new(temp.path())),
            TEST_VERSION,
        );
        let routes = BrowserMcpTools::tool_router();
        let listed = routes.list_all();
        let find = |name: &str| routes.get(name).unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(listed.len(), 24);
        for name in [
            "browser_status",
            "browser_targets",
            "browser_snapshot",
            "browser_capture",
            "browser_wait_for",
            "browser_console",
            "browser_network",
            "browser_target_diagnostics",
            "browser_dom_outline",
            "browser_node_inspect",
        ] {
            assert_eq!(
                find(name)
                    .annotations
                    .as_ref()
                    .and_then(|value| value.read_only_hint),
                Some(true),
                "{name} must be read-only"
            );
        }
        for name in [
            "browser_open",
            "browser_target_open",
            "browser_target_focus",
            "browser_target_close",
            "browser_navigate",
            "browser_click",
            "browser_type",
            "browser_press",
            "browser_scroll",
            "browser_resize",
            "browser_reload",
            "browser_disconnect",
            "browser_record_start",
            "browser_record_stop",
        ] {
            assert_eq!(
                find(name)
                    .annotations
                    .as_ref()
                    .and_then(|value| value.read_only_hint),
                Some(false),
                "{name} must be mutating"
            );
        }
    }

    #[test]
    fn only_the_agent_browser_engine_lists_its_tools_and_the_list_stays_small() {
        let temp = tempdir().unwrap();
        let listed = |engine: BrowserEngine| {
            let mut tools = BrowserMcpTools::new(engine, TEST_VERSION)
                .tool_router
                .list_all();
            tools.sort_by(|left, right| left.name.cmp(&right.name));
            tools
        };
        let gitterm = listed(BrowserEngine::GitTerm(BrowserControlService::new(
            temp.path(),
        )));
        let agent_browser = listed(BrowserEngine::from_config(
            temp.path(),
            &crate::browser_engine::BrowserEngineConfig {
                engine: BrowserEngineKind::AgentBrowser,
                agent_browser_path: Some(temp.path().join("agent-browser")),
            },
            BrowserControlService::new(temp.path()),
        ));
        let extras = [
            "browser_snapshot_refs",
            "browser_diff",
            "browser_network_capture",
            "browser_viewport",
        ];
        assert_eq!(gitterm.len(), 24);
        assert_eq!(agent_browser.len(), 28);
        assert!(!gitterm
            .iter()
            .any(|tool| extras.contains(&tool.name.as_ref())));
        // The common tools are byte-identical under both engines.
        let common: Vec<_> = agent_browser
            .iter()
            .filter(|tool| !extras.contains(&tool.name.as_ref()))
            .cloned()
            .collect();
        assert_eq!(
            serde_json::to_string(&common).unwrap(),
            serde_json::to_string(&gitterm).unwrap()
        );
        let gitterm_bytes = serde_json::to_vec(&gitterm).unwrap().len();
        let agent_browser_bytes = serde_json::to_vec(&agent_browser).unwrap().len();
        eprintln!(
            "browser tool list: gitterm engine {gitterm_bytes} bytes, agent-browser engine {agent_browser_bytes} bytes"
        );
        assert!(agent_browser_bytes < 40_000, "{agent_browser_bytes}");
    }

    #[test]
    fn codex_commands_receive_ephemeral_config_without_touching_other_agents() {
        let endpoint = "http://127.0.0.1:45678/mcp";
        let configured = configure_codex_command("codex resume --last", endpoint);
        assert!(configured.starts_with("codex --config "));
        assert!(configured.ends_with(" resume --last"));
        assert!(configured.contains(endpoint));
        assert!(configured.contains(BROWSER_MCP_TOKEN_ENV));
        assert_eq!(configure_codex_command("claude", endpoint), "claude");
        assert_eq!(configure_codex_command("pi", endpoint), "pi");
    }

    #[test]
    fn claude_commands_receive_browser_config_with_read_only_tools_pre_approved() {
        let endpoint = "http://127.0.0.1:45678/mcp";
        let configured =
            configure_claude_command("claude --resume abc \"$(cat '/b.md')\"", endpoint);
        assert!(
            configured.starts_with("claude --mcp-config='{"),
            "{configured}"
        );
        assert!(
            configured.ends_with(" --resume abc \"$(cat '/b.md')\""),
            "{configured}"
        );
        assert!(configured.contains("\"url\":\"http://127.0.0.1:45678/mcp\""));
        assert!(configured.contains("\"Authorization\":\"Bearer ${GITTERM_V6_BROWSER_MCP_TOKEN}\""));
        assert!(configured.contains("--allowedTools=mcp__gitterm_browser__browser_status,"));
        assert!(configured.contains("mcp__gitterm_browser__browser_node_inspect"));
        assert!(!configured.contains("mcp__gitterm_browser__browser_click"));
        assert!(!configured.contains("--allowedTools=mcp__gitterm_browser \""));
        assert_eq!(configure_claude_command(&configured, endpoint), configured);
        assert_eq!(configure_claude_command("codex", endpoint), "codex");
        assert_eq!(configure_claude_command("pi", endpoint), "pi");
    }

    #[test]
    fn claude_allowed_tools_match_the_read_only_annotations() {
        let routes = BrowserMcpTools::tool_router() + BrowserMcpTools::agent_browser_tool_router();
        let mut annotated: Vec<String> = routes
            .list_all()
            .into_iter()
            .filter(|tool| {
                tool.annotations
                    .as_ref()
                    .and_then(|value| value.read_only_hint)
                    == Some(true)
            })
            .map(|tool| tool.name.to_string())
            .collect();
        annotated.sort();
        let mut allowed: Vec<String> = CLAUDE_ALLOWED_READ_TOOLS
            .iter()
            .map(|tool| tool.to_string())
            .collect();
        allowed.sort();
        assert_eq!(allowed, annotated);
    }

    #[test]
    fn agents_are_told_to_open_and_test_pages_here_over_claude_in_chrome() {
        assert!(SERVER_INSTRUCTIONS.contains("opening and testing pages"));
        assert!(SERVER_INSTRUCTIONS.contains("even when Claude in Chrome"));
        let routes = BrowserMcpTools::tool_router();
        for name in ["browser_open", "browser_navigate"] {
            let tool = routes
                .list_all()
                .into_iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("{name} is listed"));
            let description = tool.description.as_deref().unwrap_or_default();
            assert!(
                description.contains("not Claude in Chrome"),
                "{name}: {description}"
            );
        }
    }

    #[test]
    fn browser_command_configuration_dispatches_on_the_executable() {
        let endpoint = "http://127.0.0.1:45678/mcp";
        assert_eq!(
            configure_browser_command("codex resume --last", endpoint),
            configure_codex_command("codex resume --last", endpoint)
        );
        assert_eq!(
            configure_browser_command("claude", endpoint),
            configure_claude_command("claude", endpoint)
        );
        assert_eq!(
            configure_browser_command("pi --model x", endpoint),
            "pi --model x"
        );
        assert_eq!(configure_browser_command("", endpoint), "");
    }

    #[test]
    fn manual_codex_zsh_launches_receive_ephemeral_browser_config() {
        let integration = codex_zsh_integration();
        assert!(integration.contains("codex()"));
        assert!(integration.contains(BROWSER_MCP_URL_ENV));
        assert!(integration.contains(BROWSER_MCP_TOKEN_ENV));
        assert!(integration.contains("mcp_servers.gitterm_browser.url="));
        assert!(integration.contains("command codex"));
        assert!(!integration.contains("Bearer "));
    }

    #[tokio::test]
    async fn mcp_tools_publish_agent_operation_activity() {
        let temp = tempdir().unwrap();
        let browser = BrowserControlService::new(temp.path());
        let tools = BrowserMcpTools::new(BrowserEngine::GitTerm(browser.clone()), TEST_VERSION);

        let result = tools
            .browser_status(Extension(request_parts("/mcp?caller=chat-a")))
            .await;
        assert!(!result.is_error.unwrap_or(false));
        let telemetry = browser.telemetry().await;
        assert!(telemetry.active_agent_operation.is_none());
        let outcome = telemetry.last_agent_operation.unwrap();
        assert_eq!(outcome.operation, BrowserOperation::Status);
        assert!(outcome.error.is_none());
    }

    #[tokio::test]
    async fn endpoint_requires_bearer_token_and_serves_the_tool_contract() {
        let temp = tempdir().unwrap();
        let (connection, server) = prepare(temp.path(), "endpoint-test", TEST_VERSION).unwrap();
        let endpoint = connection.endpoint().to_string();
        let token = connection.token.clone();
        let server_task = tokio::spawn(server.run());

        let unauthorized = tokio::time::timeout(
            Duration::from_secs(5),
            ().serve(StreamableHttpClientTransport::from_uri(endpoint.clone())),
        )
        .await
        .expect("unauthorized MCP initialization timed out");
        assert!(unauthorized.is_err());

        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(token),
        );
        let client = tokio::time::timeout(Duration::from_secs(5), ().serve(transport))
            .await
            .expect("authorized MCP initialization timed out")
            .expect("authorized MCP initialization failed");
        let tools = client.list_tools(Default::default()).await.unwrap();
        assert_eq!(tools.tools.len(), 24);
        assert!(tools
            .tools
            .iter()
            .any(|tool| tool.name == "browser_snapshot"));
        assert!(tools
            .tools
            .iter()
            .any(|tool| tool.name == "browser_target_open"));
        assert!(tools
            .tools
            .iter()
            .any(|tool| tool.name == "browser_capture"));
        assert!(tools
            .tools
            .iter()
            .any(|tool| tool.name == "browser_dom_outline"));
        assert!(tools
            .tools
            .iter()
            .any(|tool| tool.name == "browser_node_inspect"));
        client.cancel().await.unwrap();

        drop(connection);
        tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("browser MCP server did not shut down")
            .expect("browser MCP task panicked")
            .expect("browser MCP server returned an error");
    }

    // ----- H5b B7: the preview gate ---------------------------------------

    fn preview_services(dir: &Path) -> Arc<ServiceContext> {
        use gitterm_core::preview::{Preview, ProtectedRoots};
        let protected = ProtectedRoots::new(&dir.join("host"), []).unwrap();
        let preview = Arc::new(Preview::validate(&dir.join("preview"), protected).unwrap());
        Arc::new(ServiceContext::preview(preview).unwrap())
    }

    /// A running server and an authenticated client whose URL names
    /// `caller`. The client sends no allowed-tools list: it can call any tool.
    async fn serve_and_connect(
        connection: &BrowserMcpConnection,
        server: BrowserMcpServer,
        caller: &str,
    ) -> (
        rmcp::service::RunningService<rmcp::RoleClient, ()>,
        tokio::task::JoinHandle<Result<(), String>>,
    ) {
        let server_task = tokio::spawn(server.run());
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(caller_endpoint(
                connection.endpoint(),
                Some(caller),
            ))
            .auth_header(connection.token.clone()),
        );
        let client = tokio::time::timeout(Duration::from_secs(5), ().serve(transport))
            .await
            .expect("MCP initialization timed out")
            .expect("MCP initialization failed");
        (client, server_task)
    }

    async fn call(
        client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
        tool: &'static str,
        arguments: serde_json::Value,
    ) -> CallToolResult {
        let serde_json::Value::Object(arguments) = arguments else {
            panic!("arguments must be an object");
        };
        client
            .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
            .await
            .unwrap()
    }

    /// A fake Chrome the profile's DevToolsActivePort points at, so a call
    /// that got past the gate would reach it (and `browser_open` would find
    /// it running) instead of starting real Chrome.
    async fn fake_chrome_in(profile: &Path) -> crate::browser_control::test_support::FakeDevTools {
        let devtools =
            crate::browser_control::test_support::FakeDevTools::start(&["tab-user"]).await;
        std::fs::create_dir_all(profile).unwrap();
        std::fs::write(
            profile.join("DevToolsActivePort"),
            format!("{}\n/devtools/browser/fake\n", devtools.port),
        )
        .unwrap();
        devtools
    }

    fn live_services(root: &Path) -> Arc<ServiceContext> {
        Arc::new(
            ServiceContext::production(root, "fixture-live-browser")
                .unwrap()
                .for_gpui_live(),
        )
    }

    #[tokio::test]
    async fn live_browser_mcp_two_callers_write_and_refuse_foreign_owner_and_bearer() {
        let root = tempdir().unwrap();
        let services = live_services(root.path());
        let devtools = fake_chrome_in(&services.browser_profile_dir().unwrap()).await;
        let (connection, server) =
            prepare_fixture_scoped(services, ListenerBind::LoopbackEphemeral, TEST_VERSION)
                .unwrap();
        let (a, task) = serve_and_connect(&connection, server, "fixture-chat-a").await;
        let descriptor = connection.claude_mcp_server(Some("fixture-chat-b"));
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(caller_endpoint(
                connection.endpoint(),
                Some("fixture-chat-b"),
            ))
            .auth_header(
                descriptor
                    .env
                    .iter()
                    .find(|(key, _)| key == BROWSER_MCP_TOKEN_ENV)
                    .unwrap()
                    .1
                    .clone(),
            ),
        );
        let b = ().serve(transport).await.unwrap();
        let opened = call(&a, "browser_open", serde_json::json!({})).await;
        assert_eq!(opened.is_error, Some(false), "{opened:?}");
        for (client, name) in [(&a, "design"), (&b, "implementation")] {
            let result = call(
                client,
                "browser_target_open",
                serde_json::json!({"name": name, "url": "https://example.com/fixture"}),
            )
            .await;
            assert_eq!(result.is_error, Some(false), "{result:?}");
        }
        let a_targets = call(&a, "browser_targets", serde_json::json!({}))
            .await
            .structured_content
            .unwrap();
        let b_targets = call(&b, "browser_targets", serde_json::json!({}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(a_targets["result"].as_array().unwrap().len(), 1);
        assert_eq!(b_targets["result"].as_array().unwrap().len(), 1);
        assert_ne!(
            a_targets["result"][0]["targetId"],
            b_targets["result"][0]["targetId"]
        );
        let before = devtools.calls.lock().unwrap().clone();
        for (client, foreign) in [(&a, "implementation"), (&b, "design")] {
            let denied = call(
                client,
                "browser_target_close",
                serde_json::json!({"target": foreign}),
            )
            .await;
            assert_eq!(denied.is_error, Some(true), "{denied:?}");
        }
        assert_eq!(*devtools.calls.lock().unwrap(), before);
        // Reusing a target label in another chat still creates an independent page.
        let same_label = call(
            &b,
            "browser_target_open",
            serde_json::json!({"name":"design","url":"https://example.com/fixture"}),
        )
        .await;
        assert_eq!(same_label.is_error, Some(false), "{same_label:?}");
        assert_ne!(
            same_label.structured_content.unwrap()["targetId"],
            a_targets["result"][0]["targetId"]
        );
        let before = devtools.calls.lock().unwrap().clone();

        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(caller_endpoint(
                connection.endpoint(),
                Some("fixture-chat-a"),
            ))
            .auth_header("foreign-fixture-bearer"),
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(3), ().serve(transport))
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(*devtools.calls.lock().unwrap(), before);
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(connection.endpoint().to_string())
                .auth_header(connection.token.clone()),
        );
        let unscoped = ().serve(transport).await.unwrap();
        let denied = call(
            &unscoped,
            "browser_target_close",
            serde_json::json!({"target":"design"}),
        )
        .await;
        assert!(error_text(&denied).contains("calling GitTerm tab's identity"));
        assert_eq!(*devtools.calls.lock().unwrap(), before);
        unscoped.cancel().await.unwrap();
        assert_eq!(devtools.pages.lock().unwrap().len(), 4);
        a.cancel().await.unwrap();
        b.cancel().await.unwrap();
        drop(connection);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn live_browser_admission_keeps_preview_write_denial() {
        use gitterm_core::preview::service::preview_notice;
        let root = tempdir().unwrap();
        let live = live_services(root.path());
        assert!(live.browser("browser_open", BrowserAccess::Launch).is_ok());
        assert!(!live.browser_read_only());
        let preview = preview_services(root.path());
        let devtools = fake_chrome_in(&preview.browser_profile_dir().unwrap()).await;
        let (connection, server) =
            prepare_fixture_scoped(preview, ListenerBind::LoopbackEphemeral, TEST_VERSION).unwrap();
        let (client, task) = serve_and_connect(&connection, server, "fixture-chat").await;
        let result = call(&client, "browser_open", serde_json::json!({})).await;
        assert_eq!(error_text(&result), preview_notice("browser_open"));
        assert!(devtools.calls.lock().unwrap().is_empty());
        client.cancel().await.unwrap();
        drop(connection);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn live_browser_configured_engine_and_html_runner_use_production_context() {
        use crate::browser_control::gate_html_preview;
        let root = tempdir().unwrap();
        std::fs::write(
            root.path()
                .join(crate::browser_engine::BROWSER_ENGINE_CONFIG_FILE),
            r#"{"engine":"agent-browser"}"#,
        )
        .unwrap();
        let services = live_services(root.path());
        let (connection, _) = prepare_fixture_scoped(
            services.clone(),
            ListenerBind::LoopbackEphemeral,
            TEST_VERSION,
        )
        .unwrap();
        assert_eq!(
            connection.engine().kind(),
            Some(BrowserEngineKind::AgentBrowser)
        );
        assert_eq!(
            connection.browser().profile_dir().await,
            root.path().join("browser-profile")
        );
        let runner = gate_html_preview(
            &services,
            Arc::new(|_| Box::pin(async { Ok(serde_json::json!({"fixture":true})) })),
        );
        let request = gitterm_core::content::html_render::HtmlPreviewRequest {
            html: "<p>fixture</p>".into(),
            width: None,
            theme: None,
        };
        assert_eq!(runner(request).await.unwrap()["fixture"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_browser_quit_cancels_pending_open_and_releases_owned_profile_for_iced() {
        let root = tempdir().unwrap();
        let services = live_services(root.path());
        let profile = services.browser_profile_dir().unwrap();
        let devtools = fake_chrome_in(&profile).await;
        let (connection, server) =
            prepare_fixture_scoped(services, ListenerBind::LoopbackEphemeral, TEST_VERSION)
                .unwrap();
        let server_task = tokio::spawn(server.run());
        // The owned startup child exits only when fake CDP receives Browser.close.
        // Open has not verified its endpoint yet, and must not launch Chrome.
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "read fixture"])
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let port_file = profile.join("DevToolsActivePort");
        *devtools.on_close.lock().unwrap() = Some(Box::new(move || {
            drop(stdin);
            std::fs::remove_file(port_file).unwrap();
        }));
        connection.browser().own_test_child(child).await;
        let admission = connection.ui_admission();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *devtools.next_list_gate.lock().unwrap() = Some((started.clone(), release.clone()));
        let browser = connection.browser();
        assert!(profile.join("DevToolsActivePort").exists());
        let opening_admission = admission.clone();
        let opening = tokio::spawn(async move {
            opening_admission
                .run(async {
                    browser
                        .launch(Default::default())
                        .await
                        .map_err(|e| e.to_string())
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        assert!(
            !opening.is_finished(),
            "fake Open must still be pending at quit"
        );
        let shutdown = tokio::spawn(async move { connection.shutdown().await });
        // Shorter than the request-drain timeout: success must come from UI
        // cancellation, never a manually completed fake Open or an expired drain.
        tokio::time::timeout(Duration::from_secs(2), shutdown)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(opening.await.unwrap().unwrap_err().contains("shut down"));
        assert!(admission
            .run::<()>(async { panic!("new UI work admitted during quit") })
            .await
            .is_err());
        release.notify_one();
        server_task.await.unwrap().unwrap();
        assert!(devtools
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "Browser.close"));
        assert!(!profile.join("DevToolsActivePort").exists());
        crate::browser_control::verify_profile_released(&profile).unwrap();
        let (iced, _) = prepare(root.path(), "fixture-iced-after-live", TEST_VERSION).unwrap();
        assert_eq!(iced.browser().profile_dir().await, profile);
        assert_eq!(
            iced.browser().status().await.unwrap().state,
            crate::browser_control::BrowserState::Stopped
        );
    }

    /// The tool → access table covers exactly the tools either engine
    /// routes, once each, and its Read rows are the read-only annotations.
    #[test]
    fn every_routed_tool_has_one_access() {
        let routed: std::collections::BTreeMap<String, bool> = (BrowserMcpTools::tool_router()
            + BrowserMcpTools::agent_browser_tool_router())
        .list_all()
        .into_iter()
        .map(|tool| {
            let read_only = tool
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint)
                == Some(true);
            (tool.name.to_string(), read_only)
        })
        .collect();
        let table: std::collections::BTreeMap<String, bool> = BROWSER_TOOL_ACCESS
            .iter()
            .map(|(name, access)| (name.to_string(), *access == BrowserAccess::Read))
            .collect();
        assert_eq!(table.len(), BROWSER_TOOL_ACCESS.len(), "duplicate row");
        assert_eq!(table, routed);
        let mut reads: Vec<_> = BROWSER_TOOL_ACCESS
            .iter()
            .filter(|(_, access)| *access == BrowserAccess::Read)
            .map(|(name, _)| *name)
            .collect();
        let mut allowed = CLAUDE_ALLOWED_READ_TOOLS.to_vec();
        reads.sort();
        allowed.sort();
        assert_eq!(reads, allowed);
        assert_eq!(
            browser_tool_access("browser_unknown"),
            BrowserAccess::Interact
        );
    }

    #[tokio::test]
    async fn preview_browser_reads_ok_launch_denied() {
        use gitterm_core::preview::service::preview_notice;
        let dir = tempdir().unwrap();
        let services = preview_services(dir.path());
        let (connection, server) = prepare_fixture_scoped(
            services.clone(),
            ListenerBind::LoopbackEphemeral,
            TEST_VERSION,
        )
        .unwrap();
        // The gate itself: every Read row passes, every other row is refused.
        let mut gated = BrowserMcpTools::new(connection.engine(), TEST_VERSION);
        gated.services = Some(services.clone());
        for (tool, access) in BROWSER_TOOL_ACCESS {
            match gated.gate(tool) {
                Ok(()) => assert_eq!(access, BrowserAccess::Read, "{tool}"),
                Err(denied) => {
                    assert_ne!(access, BrowserAccess::Read, "{tool}");
                    assert_eq!(denied.notice(), preview_notice(tool));
                }
            }
        }
        let devtools = fake_chrome_in(&services.browser_profile_dir().unwrap()).await;
        let (client, server_task) = serve_and_connect(&connection, server, "chat-a").await;

        let status = call(&client, "browser_status", serde_json::json!({})).await;
        assert_eq!(status.is_error, Some(false), "{status:?}");
        assert_eq!(status.structured_content.unwrap()["state"], "running");
        for (tool, arguments) in [
            ("browser_open", serde_json::json!({})),
            (
                "browser_target_open",
                serde_json::json!({"name": "design", "url": "https://example.com/"}),
            ),
        ] {
            let result = call(&client, tool, arguments).await;
            assert_eq!(error_text(&result), preview_notice(tool));
        }
        // Status listed pages; nothing opened a target or touched a page.
        assert!(devtools.calls.lock().unwrap().is_empty());
        assert_eq!(*devtools.pages.lock().unwrap(), ["tab-user"]);
        let telemetry = connection.browser().telemetry().await;
        assert_eq!(
            telemetry.last_agent_operation.unwrap().operation,
            BrowserOperation::Status
        );

        client.cancel().await.unwrap();
        drop(connection);
        server_task.await.unwrap().unwrap();
    }

    /// An authenticated client that ignores allowed-tools calls every
    /// mutating tool directly, with valid and with missing arguments: each
    /// is answered with the notice in dispatch and reaches nothing.
    #[tokio::test]
    async fn direct_browser_mutation_call_denied_in_preview() {
        use gitterm_core::preview::service::preview_notice;
        let dir = tempdir().unwrap();
        let services = preview_services(dir.path());
        let profile = services.browser_profile_dir().unwrap();
        let devtools = fake_chrome_in(&profile).await;
        let (connection, server) = prepare_fixture_scoped(
            services.clone(),
            ListenerBind::LoopbackEphemeral,
            TEST_VERSION,
        )
        .unwrap();
        let (client, server_task) = serve_and_connect(&connection, server, "chat-a").await;
        let locator = serde_json::json!({"kind": "css", "selector": "body"});
        let valid = |tool: &str| match tool {
            "browser_navigate" => serde_json::json!({"url": "https://example.com/"}),
            "browser_target_open" => {
                serde_json::json!({"name": "design", "url": "https://example.com/"})
            }
            "browser_target_focus" | "browser_target_close" => {
                serde_json::json!({"target": "default"})
            }
            "browser_click" => serde_json::json!({"locator": locator}),
            "browser_type" => serde_json::json!({"locator": locator, "text": "x"}),
            "browser_press" => serde_json::json!({"key": "enter"}),
            "browser_scroll" => serde_json::json!({"delta_y": 100.0}),
            "browser_resize" => {
                serde_json::json!({"viewport": {
                    "width": 800, "height": 600, "deviceScaleFactor": 1.0, "mobile": false,
                }})
            }
            "browser_record_start" => serde_json::json!({"label": "test"}),
            "browser_network_capture" => serde_json::json!({"action": "start"}),
            "browser_viewport" => serde_json::json!({"width": 800, "height": 600}),
            _ => serde_json::json!({}),
        };
        let mut refused = 0;
        for (tool, access) in BROWSER_TOOL_ACCESS {
            if access == BrowserAccess::Read {
                continue;
            }
            for arguments in [valid(tool), serde_json::json!({})] {
                let result = call(&client, tool, arguments).await;
                assert_eq!(error_text(&result), preview_notice(tool), "{tool}");
            }
            refused += 1;
        }
        assert_eq!(refused, 16);
        assert!(devtools.calls.lock().unwrap().is_empty());
        assert_eq!(*devtools.pages.lock().unwrap(), ["tab-user"]);
        // No operation began, and nothing but the fake's port file is in the
        // profile or anywhere else in the state root.
        let telemetry = connection.browser().telemetry().await;
        assert!(telemetry.last_agent_operation.is_none());
        let entries = |dir: &Path| -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(entries(&profile), ["DevToolsActivePort"]);
        assert!(entries(services.state_root()).contains(&"browser-profile".to_string()));

        client.cancel().await.unwrap();
        drop(connection);
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn browser_profile_inside_preview_root() {
        let dir = tempdir().unwrap();
        let services = preview_services(dir.path());
        // A browser.json selecting agent-browser is ignored in preview.
        std::fs::create_dir_all(services.state_root()).unwrap();
        std::fs::write(
            services
                .state_root()
                .join(crate::browser_engine::BROWSER_ENGINE_CONFIG_FILE),
            r#"{"engine": "agent-browser"}"#,
        )
        .unwrap();
        let (connection, _server) = prepare_fixture_scoped(
            services.clone(),
            ListenerBind::LoopbackEphemeral,
            TEST_VERSION,
        )
        .unwrap();
        let profile = connection.browser().profile_dir().await;
        assert_eq!(profile, services.browser_profile_dir().unwrap());
        assert!(profile.starts_with(services.state_root()));
        assert!(!profile.starts_with(dir.path().join("host")));
        assert_eq!(connection.engine().kind(), Some(BrowserEngineKind::Gitterm));
        // Building the server created nothing in the root.
        assert!(!profile.exists());
    }

    /// Arguments that get each Read tool past its own validation to the
    /// browser, so a call reaches `page_session_for` when it would.
    fn read_arguments(tool: &str) -> serde_json::Value {
        let locator = serde_json::json!({"kind": "css", "selector": "body"});
        match tool {
            "browser_capture" => serde_json::json!({"label": "before"}),
            "browser_wait_for" => serde_json::json!({
                "condition": {"kind": "loading_state", "state": "complete"},
                "timeout_ms": 50,
            }),
            "browser_target_diagnostics" => serde_json::json!({
                "target": crate::browser_control::DEFAULT_BROWSER_TARGET_NAME,
            }),
            "browser_node_inspect" => {
                serde_json::json!({"selector": {"kind": "locator", "locator": locator}})
            }
            _ => serde_json::json!({}),
        }
    }

    /// Chrome already runs on the preview profile and `browser_status`
    /// adopts it. No Read then opens the chat's default tab, attaches to a
    /// page or installs the title script: a page read answers that the
    /// target does not exist, and `browser_targets` lists none.
    #[tokio::test]
    async fn preview_read_tools_never_create_targets_or_scripts() {
        let dir = tempdir().unwrap();
        let services = preview_services(dir.path());
        let devtools = fake_chrome_in(&services.browser_profile_dir().unwrap()).await;
        let (connection, server) = prepare_fixture_scoped(
            services.clone(),
            ListenerBind::LoopbackEphemeral,
            TEST_VERSION,
        )
        .unwrap();
        let (client, server_task) = serve_and_connect(&connection, server, "chat-a").await;

        let status = call(&client, "browser_status", serde_json::json!({})).await;
        assert_eq!(status.structured_content.unwrap()["state"], "running");
        let not_found = crate::browser_control::browser_target_not_found(
            crate::browser_control::DEFAULT_BROWSER_TARGET_NAME,
        )
        .to_string();
        let mut page_reads = 0;
        for (tool, access) in BROWSER_TOOL_ACCESS {
            if access != BrowserAccess::Read || tool == "browser_status" {
                continue;
            }
            // Agent-browser only: the GitTerm engine the preview runs does
            // not route them, so the client cannot reach them at all.
            if matches!(tool, "browser_snapshot_refs" | "browser_diff") {
                assert!(
                    !BrowserMcpTools::tool_router().has_route(tool),
                    "{tool} is routed"
                );
                continue;
            }
            let result = call(&client, tool, read_arguments(tool)).await;
            match tool {
                "browser_targets" => {
                    assert_eq!(result.is_error, Some(false), "{result:?}");
                    assert_eq!(
                        result.structured_content.unwrap()["result"],
                        serde_json::json!([])
                    );
                }
                _ => {
                    assert_eq!(error_text(&result), not_found, "{tool}");
                    page_reads += 1;
                }
            }
        }
        // snapshot, capture, wait_for, console, network, target_diagnostics,
        // dom_outline, node_inspect.
        assert_eq!(page_reads, 8);
        // No CDP command at all: no Target.createTarget, no page session,
        // no Page.addScriptToEvaluateOnNewDocument.
        assert!(
            devtools.calls.lock().unwrap().is_empty(),
            "{:?}",
            devtools.calls.lock().unwrap()
        );
        assert!(devtools.created_target_params.lock().unwrap().is_empty());
        assert_eq!(*devtools.pages.lock().unwrap(), ["tab-user"]);

        client.cancel().await.unwrap();
        drop(connection);
        server_task.await.unwrap().unwrap();
    }

    /// Iced (no context) keeps opening the chat's default tab on its first
    /// read and marking it with the owner title script, as before the gate.
    #[tokio::test]
    async fn iced_first_read_still_opens_the_default_tab() {
        let temp = tempdir().unwrap();
        let devtools = fake_chrome_in(&temp.path().join("browser-profile")).await;
        let (connection, server) = prepare(temp.path(), "iced-default", TEST_VERSION).unwrap();
        let (client, server_task) = serve_and_connect(&connection, server, "chat-a").await;

        let status = call(&client, "browser_status", serde_json::json!({})).await;
        assert_eq!(status.structured_content.unwrap()["state"], "running");
        let listed = call(&client, "browser_targets", serde_json::json!({})).await;
        assert_eq!(listed.is_error, Some(false), "{listed:?}");
        let listed = listed.structured_content.unwrap();
        let listed = listed["result"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["targetId"], "created-page");
        let calls = devtools.calls.lock().unwrap().clone();
        assert!(
            calls.contains(&"Target.createTarget".to_string()),
            "{calls:?}"
        );
        assert!(
            calls.contains(&"Page.addScriptToEvaluateOnNewDocument".to_string()),
            "{calls:?}"
        );
        assert_eq!(
            *devtools.pages.lock().unwrap(),
            ["tab-user", "created-page"]
        );

        client.cancel().await.unwrap();
        drop(connection);
        server_task.await.unwrap().unwrap();
    }

    /// Iced's server (`prepare`) has no context: every tool passes the gate
    /// exactly as a production context would pass it, and a mutating call
    /// reaches the browser (which is not running) instead of the notice.
    #[tokio::test]
    async fn iced_browser_dispatch_unchanged() {
        let temp = tempdir().unwrap();
        let (connection, server) = prepare(temp.path(), "iced-dispatch", TEST_VERSION).unwrap();
        assert!(server.services.is_none());
        let iced = BrowserMcpTools::new(connection.engine(), TEST_VERSION);
        let mut production = BrowserMcpTools::new(connection.engine(), TEST_VERSION);
        production.services = Some(Arc::new(
            ServiceContext::production(temp.path(), "iced-dispatch").unwrap(),
        ));
        for (tool, _) in BROWSER_TOOL_ACCESS {
            assert_eq!(iced.gate(tool), Ok(()), "{tool}");
            assert_eq!(production.gate(tool), Ok(()), "{tool}");
        }
        assert_eq!(
            connection.browser().profile_dir().await,
            temp.path().join("browser-profile")
        );

        let (client, server_task) = serve_and_connect(&connection, server, "chat-a").await;
        let status = call(&client, "browser_status", serde_json::json!({})).await;
        assert_eq!(status.is_error, Some(false));
        let navigate = call(
            &client,
            "browser_navigate",
            serde_json::json!({"url": "https://example.com/"}),
        )
        .await;
        let error = error_text(&navigate);
        assert!(error.contains("browser is not running"), "{error}");
        assert_eq!(
            connection
                .browser()
                .telemetry()
                .await
                .last_agent_operation
                .unwrap()
                .operation,
            BrowserOperation::Navigate
        );

        client.cancel().await.unwrap();
        drop(connection);
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn html_preview_denied_spawns_nothing() {
        use crate::browser_control::{gate_html_preview, html_preview_runner_in};
        use gitterm_core::content::html_render::HtmlPreviewRequest;
        use gitterm_core::preview::service::preview_notice;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let runs = Arc::new(AtomicUsize::new(0));
        let recorder: gitterm_core::task_mcp::HtmlPreviewRunner = {
            let runs = runs.clone();
            Arc::new(move |_| {
                runs.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(serde_json::json!({"recorded": true})) })
            })
        };
        let request = || -> HtmlPreviewRequest {
            serde_json::from_value(serde_json::json!({"html": "<p>hi</p>"})).unwrap()
        };
        let dir = tempdir().unwrap();
        let preview = preview_services(dir.path());
        let denied = gate_html_preview(&preview, recorder.clone());
        assert_eq!(denied(request()).await, Err(preview_notice("html_preview")));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        // The real runner behind the preview gate refuses the same way.
        assert_eq!(
            html_preview_runner_in(&preview)(request()).await,
            Err(preview_notice("html_preview"))
        );

        let production = ServiceContext::production(dir.path(), "html-preview").unwrap();
        let allowed = gate_html_preview(&production, recorder);
        assert!(allowed(request()).await.is_ok());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
