//! ACP launch policy and the desktop's backend defaults.
use super::acp::*;
#[cfg(feature = "acp-host")]
use super::claude::SnapshotRecorder;
use crate::chat::types::AgentBackendConfig;
use serde_json::{json, Value};
use std::path::PathBuf;

/// OpenCode merges this JSON into its configuration (verified with 2.0.32:
/// an agent defined here shows up in `session/new`'s mode options).
const OPENCODE_CONFIG_CONTENT_ENV: &str = "OPENCODE_CONFIG_CONTENT";
/// Set to a directory to log every ACP stdin/stdout frame there (MCP
/// header values are redacted).
pub const ACP_WIRE_LOG_ENV: &str = "GITTERM_V6_ACP_WIRE_LOG_DIR";

// ---------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------

/// The OpenCode configuration GitTerm layers over the user's own through
/// `OPENCODE_CONFIG_CONTENT`: edits and shell commands ask first (OpenCode
/// otherwise runs them unprompted in `build`). The user's config files are
/// never written.
pub fn opencode_config_content() -> Value {
    json!({"permission": {"edit": "ask", "bash": "ask"}})
}

pub fn opencode_config_content_with_guidelines(
    guidelines: Option<&crate::guidelines::Guidelines>,
) -> Value {
    let mut config = opencode_config_content();
    if let Some(guidelines) = guidelines {
        config["instructions"] = json!([guidelines.path]);
    }
    config
}

/// Send launch instructions separately from user prompts.
pub fn session_params(config: &AcpSessionConfig, mcp_servers: Vec<Value>) -> Value {
    let mut params = json!({"cwd": config.cwd, "mcpServers": mcp_servers});
    if config.agent == AcpAgent::Antigravity {
        if let Some(guidelines) = &config.guidelines {
            params["_meta"] = json!({"antigravity": {"systemPrompt": {"append": guidelines.text}}});
        }
    } else if config.agent == AcpAgent::Codex {
        if let Some(guidelines) = &config.guidelines {
            params["systemPrompt"] = json!({
                "mode": "append",
                "content": [{"type": "text", "text": guidelines.text}],
            });
        }
        if !config.add_dirs.is_empty() {
            params["additionalDirectories"] = json!(config.add_dirs);
        }
    }
    params
}

pub fn supports_http_mcp(agent: AcpAgent, result: &Value) -> bool {
    // agy 1.5.11 omits mcpCapabilities, but accepts HTTP MCP servers and
    // initializes/lists/calls their tools (covered by the headless smoke).
    agent == AcpAgent::Antigravity || result["agentCapabilities"]["mcpCapabilities"]["http"] == true
}

// ---------------------------------------------------------------------------
// Session config
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AcpSessionConfig {
    /// Local turn snapshots; None for remote/test processes.
    pub snapshot_facts_dir: Option<PathBuf>,
    pub agent: AcpAgent,
    pub cwd: PathBuf,
    /// Session id to continue through `session/load`.
    pub resume: Option<String>,
    /// Model, mode and effort to apply once the session exists; `None`
    /// keeps what the agent picks.
    pub model: Option<String>,
    pub mode: Option<String>,
    pub effort: Option<String>,
    /// GitTerm MCP servers to attach (task and browser controls).
    pub mcp_servers: Vec<AcpMcpServer>,
    /// Extra child environment. Values may be secrets: they never reach
    /// logs or `Debug`.
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub add_dirs: Vec<PathBuf>,
    pub dangerously_skip_permissions: bool,
    /// When set, every stdin/stdout frame is appended to
    /// `<dir>/acp-<agent>-<pid>-{stdin,stdout}.jsonl`.
    pub wire_log_dir: Option<PathBuf>,
    /// GitTerm's change guidelines, when enabled for this repo.
    pub guidelines: Option<crate::guidelines::Guidelines>,
}

impl std::fmt::Debug for AcpSessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpSessionConfig")
            .field("agent", &self.agent)
            .field("cwd", &self.cwd)
            .field("resume", &self.resume)
            .field("model", &self.model)
            .field("mode", &self.mode)
            .field("effort", &self.effort)
            .field("mcp_servers", &self.mcp_servers)
            .field(
                "env",
                &self.env.iter().map(|(key, _)| key).collect::<Vec<_>>(),
            )
            .field("wire_log_dir", &self.wire_log_dir)
            .field("guidelines", &self.guidelines.as_ref().map(|g| &g.path))
            .finish()
    }
}

impl AcpSessionConfig {
    pub fn args(&self) -> Vec<String> {
        if self.agent == AcpAgent::Codex {
            // codex-acp speaks ACP directly, without an "acp" subcommand.
            return Vec::new();
        }
        let mut args = vec!["acp".to_string()];
        if self.agent == AcpAgent::Antigravity {
            if self.dangerously_skip_permissions {
                args.push("--dangerously-skip-permissions".into());
            }
            for dir in &self.add_dirs {
                args.push("--add-dir".into());
                args.push(dir.to_string_lossy().into_owned());
            }
        }
        args
    }
}

/// Locate `program` on the child PATH.
pub fn resolve_program(program: &str) -> Result<PathBuf, String> {
    resolve_program_on_path(program, &super::local_launch::child_path())
}

/// Explicit PATH seam for host fixtures; the desktop always uses child_path.
pub fn resolve_program_on_path(program: &str, path: &std::ffi::OsStr) -> Result<PathBuf, String> {
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            if program == AcpAgent::Codex.program() {
                return "Could not find `codex-acp` on PATH. Install it with `npm install -g @agentclientprotocol/codex-acp` and sign in with `codex login`.".into();
            }
            format!(
                "could not find the `{program}` executable on PATH ({})",
                path.to_string_lossy()
            )
        })
}

/// Process-local settings only. Each agent uses its own sign-in.
pub fn prepare_agent_env(config: &AcpSessionConfig) -> Vec<(String, String)> {
    match config.agent {
        AcpAgent::OpenCode => vec![(
            OPENCODE_CONFIG_CONTENT_ENV.to_string(),
            opencode_config_content_with_guidelines(config.guidelines.as_ref()).to_string(),
        )],
        AcpAgent::Codex => vec![(
            "INITIAL_AGENT_MODE".into(),
            config.agent.default_mode().into(),
        )],
        AcpAgent::Antigravity | AcpAgent::Gemini => Vec::new(),
    }
}

/// A frame as it may be logged: MCP header values (bearer tokens) are
/// replaced.
pub fn redact_frame(frame: &Value) -> Value {
    let mut out = frame.clone();
    if let Some(servers) = out["params"]["mcpServers"].as_array_mut() {
        for server in servers {
            if let Some(headers) = server["headers"].as_array_mut() {
                for header in headers {
                    header["value"] = json!("<redacted>");
                }
            }
        }
    }
    out
}

#[cfg(feature = "acp-host")]
pub struct Launch {
    pub client_version: &'static str,
    pub config: AcpSessionConfig,
    pub program: PathBuf,
    pub snapshots: Box<dyn SnapshotRecorder>,
    pub(crate) strict_resume: bool,
    pub(crate) history_only: bool,
    pub(crate) check_spawn: Option<SpawnCheck>,
    pub(crate) register_process: Option<ProcessRegistration>,
    pub(crate) confirm_identity: Option<IdentityConfirmation>,
}

#[cfg(feature = "acp-host")]
type SpawnCheck = Box<dyn FnOnce() -> Result<(), String> + Send>;

#[cfg(feature = "acp-host")]
pub(crate) type ProcessRegistration = Box<dyn FnOnce(u32) -> Result<(), String> + Send>;

#[cfg(feature = "acp-host")]
pub(crate) type IdentityConfirmation = Box<dyn FnOnce(&str) -> Result<(), String> + Send>;

#[cfg(feature = "acp-host")]
impl Launch {
    pub fn require_resume_identity(mut self) -> Self {
        self.strict_resume = true;
        self
    }

    /// Replay a saved session, then exit before applying settings or accepting input.
    pub fn history_only(mut self) -> Self {
        self.strict_resume = true;
        self.history_only = true;
        self
    }

    /// Recheck the host's publication immediately before the provider starts.
    pub fn with_spawn_check(
        mut self,
        check: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Self {
        self.check_spawn = Some(Box::new(check));
        self
    }

    /// Persist ownership before sending any ACP request to the child.
    pub fn with_process_registration(
        mut self,
        register: impl FnOnce(u32) -> Result<(), String> + Send + 'static,
    ) -> Self {
        self.register_process = Some(Box::new(register));
        self
    }

    pub fn with_identity_confirmation(
        mut self,
        confirm: impl FnOnce(&str) -> Result<(), String> + Send + 'static,
    ) -> Self {
        self.confirm_identity = Some(Box::new(confirm));
        self
    }
}

#[cfg(feature = "acp-host")]
pub fn local_launch(
    client_version: &'static str,
    config: AcpSessionConfig,
    program: PathBuf,
    snapshots: Box<dyn SnapshotRecorder>,
) -> Launch {
    Launch {
        client_version,
        config,
        program,
        snapshots,
        strict_resume: false,
        history_only: false,
        check_spawn: None,
        register_process: None,
        confirm_identity: None,
    }
}

/// The same config used by Iced for new and restored tabs. Retired Gemini
/// remains read-only and is never redirected to another provider.
pub fn session_config(
    config: &AgentBackendConfig,
    cwd: PathBuf,
    resume: Option<String>,
    mcp_servers: Vec<AcpMcpServer>,
    guidelines: Option<crate::guidelines::Guidelines>,
) -> Option<AcpSessionConfig> {
    let AgentBackendConfig::Acp {
        agent,
        model,
        mode,
        effort,
    } = config
    else {
        return None;
    };
    if config.read_only_note().is_some() {
        return None;
    }
    let model = model.trim();
    Some(AcpSessionConfig {
        snapshot_facts_dir: None,
        agent: *agent,
        cwd,
        resume,
        model: (!model.is_empty()).then(|| model.to_string()),
        mode: Some(
            mode.clone()
                .unwrap_or_else(|| agent.default_mode().to_string()),
        ),
        effort: effort.clone(),
        mcp_servers,
        env: Vec::new(),
        env_remove: Vec::new(),
        add_dirs: Vec::new(),
        dangerously_skip_permissions: false,
        wire_log_dir: std::env::var_os(ACP_WIRE_LOG_ENV).map(PathBuf::from),
        guidelines,
    })
}

pub fn new_chat_config(
    chat: &crate::settings::ChatDefaults,
    agent: AcpAgent,
) -> AgentBackendConfig {
    let model = match agent {
        AcpAgent::Antigravity => chat.antigravity_model.trim().to_string(),
        AcpAgent::Gemini | AcpAgent::Codex => String::new(),
        AcpAgent::OpenCode => chat.opencode_model.trim().to_string(),
    };
    AgentBackendConfig::Acp {
        agent,
        model,
        mode: Some(agent.default_mode().to_string()),
        effort: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_starts_the_adapter_with_workspace_context_and_interactive_defaults() {
        let agent = AcpAgent::Codex;
        let backend = new_chat_config(&Default::default(), agent);
        let saved = serde_json::to_value(&backend).unwrap();
        assert_eq!(saved["agent"], "codex");
        let mut config = session_config(
            &serde_json::from_value(saved).unwrap(),
            "/project".into(),
            Some("existing".into()),
            vec![],
            Some(crate::guidelines::Guidelines {
                path: "/guidelines.md".into(),
                text: "Use the workspace tools".into(),
            }),
        )
        .unwrap();
        assert_eq!(config.agent.program(), "codex-acp");
        assert!(config.args().is_empty());
        assert_eq!(config.mode.as_deref(), Some("read-only"));
        assert_eq!(config.resume.as_deref(), Some("existing"));
        assert_eq!(config.model, None);
        assert_eq!(
            prepare_agent_env(&config),
            [("INITIAL_AGENT_MODE".into(), "read-only".into())]
        );
        config.add_dirs.push("/sibling".into());
        let params = session_params(
            &config,
            vec![json!({"name": agent.mcp_server_name("gitterm_tasks")})],
        );
        assert_eq!(params["mcpServers"][0]["name"], "gitterm_tasks");
        assert_eq!(params["additionalDirectories"], json!(["/sibling"]));
        assert_eq!(
            params["systemPrompt"],
            json!({
                "mode":"append","content":[{"type":"text","text":"Use the workspace tools"}]
            })
        );
    }

    #[test]
    fn acp_launch_args_preserve_interactive_defaults_and_scope_worker_flags_to_antigravity() {
        for agent in [AcpAgent::Antigravity, AcpAgent::OpenCode] {
            let backend = AgentBackendConfig::Acp {
                agent,
                model: String::new(),
                mode: None,
                effort: None,
            };
            let mut config =
                session_config(&backend, "/fixture".into(), None, vec![], None).unwrap();
            assert_eq!(config.args(), ["acp"]);
            assert!(config.env_remove.is_empty() && config.add_dirs.is_empty());
            assert!(!config.dangerously_skip_permissions);
            config.env_remove.push("SECRET".into());
            config.add_dirs = vec!["/extra one".into(), "/extra-two".into()];
            config.dangerously_skip_permissions = true;
            if agent == AcpAgent::Antigravity {
                assert_eq!(
                    config.args(),
                    [
                        "acp",
                        "--dangerously-skip-permissions",
                        "--add-dir",
                        "/extra one",
                        "--add-dir",
                        "/extra-two"
                    ]
                );
            } else {
                assert_eq!(config.args(), ["acp"]);
            }
        }
    }
}
