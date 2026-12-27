//! Browser MCP descriptors and desktop requests.

use gitterm_core::harness::{acp::AcpMcpServer, claude::ClaudeMcpServer};
use gitterm_core::preview::service::BrowserAccess;
use gitterm_core::task_commands::mcp_protocol::caller_endpoint;
use serde::{Deserialize, Serialize};

#[cfg(feature = "agent-host")]
mod host;
#[cfg(feature = "agent-host")]
pub use host::*;

pub use gitterm_core::task_commands::mcp_protocol::{BROWSER_MCP_TOKEN_ENV, BROWSER_MCP_URL_ENV};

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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserSnapshotMode {
    #[default]
    Full,
    Display,
    Publish,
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
        #[serde(default)]
        mode: BrowserSnapshotMode,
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
