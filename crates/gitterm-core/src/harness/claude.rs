//! Local Claude stream-json process service. Launch policy and all roots come
//! from the host; this module never discovers a home, config, executable or env.
use crate::chat::types::HarnessEvent;
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

#[cfg(any(feature = "claude-native-host", test))]
#[path = "claude_host.rs"]
mod host;
#[cfg(any(feature = "claude-native-host", test))]
pub(crate) use host::run_correlated_session_program;
#[cfg(any(feature = "claude-native-host", test))]
pub use host::run_session_program;

/// Awaited on the process loop, including before replying to synchronous hooks.
/// The host supplies an already rooted C4 recorder; it retains root-discovery
/// policy and the recorder's cancellation token. No callback is detached.
pub type SnapshotFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
pub trait SnapshotRecorder: Send {
    fn observe(&mut self, event: &HarnessEvent);
    fn invalidate_end(&mut self);
    fn discard_turn(&mut self);
    fn bind<'a>(&'a mut self, chat: &'a str) -> SnapshotFuture<'a>;
    fn begin(&mut self) -> SnapshotFuture<'_>;
    fn capture_end(&mut self) -> SnapshotFuture<'_>;
    fn finish(&mut self) -> SnapshotFuture<'_>;
    fn close(&mut self) -> SnapshotFuture<'_>;
    fn end(&mut self) -> SnapshotFuture<'_> {
        Box::pin(async {
            self.capture_end().await;
            self.finish().await;
        })
    }
}

#[cfg(feature = "agent-host")]
impl SnapshotRecorder for crate::turn_snapshots::Recorder {
    fn end(&mut self) -> SnapshotFuture<'_> {
        Box::pin(self.end())
    }
    fn observe(&mut self, event: &HarnessEvent) {
        self.observe(event);
    }
    fn invalidate_end(&mut self) {
        self.invalidate_end();
    }
    fn discard_turn(&mut self) {
        self.discard_turn();
    }
    fn bind<'a>(&'a mut self, chat: &'a str) -> SnapshotFuture<'a> {
        Box::pin(self.bind(chat))
    }
    fn begin(&mut self) -> SnapshotFuture<'_> {
        Box::pin(self.begin())
    }
    fn capture_end(&mut self) -> SnapshotFuture<'_> {
        Box::pin(self.capture_end())
    }
    fn finish(&mut self) -> SnapshotFuture<'_> {
        Box::pin(self.finish())
    }
    fn close(&mut self) -> SnapshotFuture<'_> {
        Box::pin(self.close())
    }
}

/// Complete local launch inputs. Environment values can include credentials:
/// deliberately no Debug implementation. The complete environment, including
/// HOME and the provider's CLAUDE_CONFIG_DIR policy, is explicit; nothing is
/// inherited by the child. MCP environment overrides are already applied by
/// the host in server order. This is not a sandbox or a preview activation gate.
pub struct Launch {
    pub flags: LaunchFlags,
    pub config: ClaudeSessionConfig,
    pub program: PathBuf,
    pub environment: Vec<(OsString, OsString)>,
    pub temporary_dir: PathBuf,
    pub snapshots: Box<dyn SnapshotRecorder>,
}

/// Typed host launch policy; callers cannot inject arbitrary CLI arguments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LaunchFlags {
    #[default]
    Standard,
    FreshPreview,
    /// `FreshPreview` plus `mcp_servers` (with their `allowed_tools`); every
    /// other restriction and flag is the same. A server's credential env
    /// values (every key not in its `public_env`) must reach the child only
    /// through env, as `${VAR}` in config.
    PreviewTools,
}
impl LaunchFlags {
    pub fn args(self, config: &ClaudeSessionConfig) -> Result<Vec<String>, String> {
        self.args_with_guidelines_file(config, config.guidelines_file.as_deref())
    }
    fn args_with_guidelines_file(
        self,
        config: &ClaudeSessionConfig,
        guidelines: Option<&Path>,
    ) -> Result<Vec<String>, String> {
        let mut args = config.args_with_guidelines_file(guidelines);
        if self == Self::PreviewTools {
            preview_env_stays_out_of_argv(&config.mcp_servers)?;
        }
        if matches!(self, Self::FreshPreview | Self::PreviewTools) {
            if config.resume.is_some()
                || config.chrome
                || (self == Self::FreshPreview && !config.mcp_servers.is_empty())
                || config.snapshot_facts_dir.is_some()
                || config.wire_log_dir.is_some()
                || guidelines.is_some()
                || config.guidelines_content.is_some()
                || config.model.is_some()
                || config.effort.is_some()
                || config.permission_mode != "default"
            {
                return Err("fresh preview requires the fixed launch configuration".into());
            }
            args.extend(["--restricted", "--strict-mcp-config", "--safe-mode"].map(str::to_owned));
        }
        Ok(args)
    }
}

/// Refuses a preview launch in which a credential, that is any server env
/// value whose key is not in that server's `public_env`, appears literally
/// in any server's `--mcp-config` or `--allowedTools`. Errors name the key,
/// never the value.
fn preview_env_stays_out_of_argv(servers: &[ClaudeMcpServer]) -> Result<(), String> {
    let mut argv = Vec::new();
    for server in servers {
        if let Some(name) = server
            .public_env
            .iter()
            .find(|name| !server.env.iter().any(|(key, _)| key == *name))
        {
            return Err(format!(
                "preview MCP public env {name} is not in the server's env"
            ));
        }
        argv.push(server.config.to_string());
        argv.extend(server.allowed_tools.iter().cloned());
    }
    for server in servers {
        for (name, value) in &server.env {
            if server.public_env.contains(name) {
                continue;
            }
            if value.is_empty() {
                return Err(format!("preview MCP env {name} is empty"));
            }
            // The JSON-escaped form is what a literal looks like inside the
            // serialized config.
            let escaped = Value::String(value.clone()).to_string();
            let escaped = &escaped[1..escaped.len() - 1];
            if argv
                .iter()
                .any(|arg| arg.contains(value.as_str()) || arg.contains(escaped))
            {
                return Err(format!(
                    "preview MCP env {name} appears literally in argv; reference it as ${{{name}}}"
                ));
            }
        }
    }
    Ok(())
}

/// One MCP server attached to a session through `--mcp-config`, mirroring
/// what GitTerm injects into terminal-launched `claude` commands.
#[derive(Clone)]
pub struct ClaudeMcpServer {
    /// The `{"mcpServers": {…}}` document passed as `--mcp-config=<json>`.
    /// Secrets must appear only as `${VAR}` references, which Claude expands
    /// from the child environment, never as literal values.
    pub config: Value,
    /// Tools pre-approved through `--allowedTools=`; empty adds no flag.
    pub allowed_tools: Vec<String>,
    /// Child environment the config's `${VAR}` references resolve from.
    /// Values may be secrets: they never reach argv, logs or `Debug`.
    pub env: Vec<(String, String)>,
    /// Keys of `env` whose values are not credentials (a caller URL) and so
    /// may also appear literally in `config`. Every other key is treated as
    /// a credential: an unlisted value is refused from argv, not allowed
    /// (`LaunchFlags::PreviewTools`).
    pub public_env: Vec<String>,
}

impl std::fmt::Debug for ClaudeMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeMcpServer")
            .field("config", &self.config)
            .field("allowed_tools", &self.allowed_tools)
            .field(
                "env",
                &self.env.iter().map(|(key, _)| key).collect::<Vec<_>>(),
            )
            .field("public_env", &self.public_env)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct ClaudeSnapshots {
    pub facts_dir: crate::turn_snapshots::FactsDirectory,
    pub checkout_grants: Option<std::collections::BTreeSet<PathBuf>>,
}

impl From<PathBuf> for ClaudeSnapshots {
    fn from(facts_dir: PathBuf) -> Self {
        Self {
            facts_dir: crate::turn_snapshots::FactsDirectory::Fixed(facts_dir),
            checkout_grants: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClaudeSessionConfig {
    /// Host-owned snapshot policy. None disables snapshot hooks.
    pub snapshot_facts_dir: Option<ClaudeSnapshots>,
    pub cwd: PathBuf,
    /// `None` leaves the model to the user's Claude settings.
    pub model: Option<String>,
    pub permission_mode: String,
    pub effort: Option<String>,
    /// Session id to continue (`--resume=<id>`).
    pub resume: Option<String>,
    /// When set, every stdin/stdout line is appended to
    /// `<dir>/claude-<pid>-{stdin,stdout}.jsonl`.
    pub wire_log_dir: Option<PathBuf>,
    /// GitTerm MCP servers to attach (task and browser controls).
    pub mcp_servers: Vec<ClaudeMcpServer>,
    /// Claude in Chrome: `--chrome` when on, `--no-chrome` when off
    /// (TRU-181). Off unless the chat's workspace switches it on: GitTerm's
    /// own browser tools are the agents' browser. Always explicit, so the
    /// CLI's own default never decides.
    pub chrome: bool,
    /// GitTerm's change guidelines (TRU-174), appended to Claude's system
    /// prompt with `--append-system-prompt-file`. The caller checks the
    /// file is readable: a missing one makes the CLI refuse to start.
    pub guidelines_file: Option<PathBuf>,
    /// Remote-start guidelines supplied by the desktop. Written to a
    /// temporary file for the Claude process lifetime on the agent.
    pub guidelines_content: Option<String>,
}

impl ClaudeSessionConfig {
    pub fn args(&self) -> Vec<String> {
        self.args_with_guidelines_file(self.guidelines_file.as_deref())
    }

    fn args_with_guidelines_file(&self, guidelines_file: Option<&Path>) -> Vec<String> {
        let mut args: Vec<String> = [
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--permission-prompt-tool",
            "stdio",
            "--include-partial-messages",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push(chrome_flag(self.chrome).into());
        if let Some(model) = &self.model {
            args.push("--model".into());
            args.push(model.clone());
        }
        // Always explicit: a user-level defaultMode (e.g. auto) would
        // otherwise answer prompts before GitTerm sees them.
        args.push("--permission-mode".into());
        args.push(self.permission_mode.clone());
        if let Some(effort) = &self.effort {
            args.push("--effort".into());
            args.push(effort.clone());
        }
        if let Some(path) = guidelines_file {
            args.push("--append-system-prompt-file".into());
            args.push(path.to_string_lossy().into_owned());
        }
        // The `=` form keeps each JSON document a single value of these
        // variadic options; repeated flags accumulate, one pair per server.
        for server in &self.mcp_servers {
            args.push(format!("--mcp-config={}", server.config));
            if !server.allowed_tools.is_empty() {
                args.push(format!("--allowedTools={}", server.allowed_tools.join(",")));
            }
        }
        if let Some(id) = &self.resume {
            args.push(format!("--resume={id}"));
        }
        args
    }
}

/// The Claude in Chrome option for a launch (TRU-181).
pub fn chrome_flag(chrome: bool) -> &'static str {
    if chrome {
        "--chrome"
    } else {
        "--no-chrome"
    }
}

/// A terminal startup command with the Claude in Chrome option added right
/// after the executable when it starts `claude` (TRU-181). A command that
/// already passes `--chrome` or `--no-chrome` keeps that choice; any other
/// command is returned unchanged.
pub fn configure_terminal_chrome(command: &str, chrome: bool) -> String {
    let trimmed = command.trim();
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let (executable, rest) = trimmed.split_at(end);
    let name = executable
        .trim_matches(['\'', '"'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(executable);
    let chosen = rest
        .split_whitespace()
        .any(|word| word == "--chrome" || word == "--no-chrome");
    if name != "claude" || chosen {
        return command.to_string();
    }
    format!("{executable} {}{rest}", chrome_flag(chrome))
}

#[cfg(test)]
mod tests {
    #[test]
    fn terminal_chrome_option_follows_the_switch() {
        assert_eq!(configure_terminal_chrome("claude", true), "claude --chrome");
        assert_eq!(
            configure_terminal_chrome("/usr/local/bin/claude --model m", false),
            "/usr/local/bin/claude --no-chrome --model m"
        );
        // An explicit choice is kept; another harness is untouched.
        assert_eq!(
            configure_terminal_chrome("claude --no-chrome", true),
            "claude --no-chrome"
        );
        assert_eq!(configure_terminal_chrome("codex", true), "codex");
    }

    use super::*;

    #[test]
    fn standard_argv_is_unchanged_and_preview_is_exactly_fenced() {
        let mut config = ClaudeSessionConfig {
            cwd: PathBuf::from("/clone"),
            snapshot_facts_dir: None,
            model: None,
            permission_mode: "default".into(),
            effort: None,
            resume: None,
            wire_log_dir: None,
            mcp_servers: vec![],
            chrome: false,
            guidelines_file: None,
            guidelines_content: None,
        };
        let standard = [
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--permission-prompt-tool",
            "stdio",
            "--include-partial-messages",
            "--no-chrome",
            "--permission-mode",
            "default",
        ];
        assert_eq!(LaunchFlags::default().args(&config).unwrap(), standard);
        let preview: Vec<_> = standard
            .into_iter()
            .chain(["--restricted", "--strict-mcp-config", "--safe-mode"])
            .collect();
        assert_eq!(LaunchFlags::FreshPreview.args(&config).unwrap(), preview);
        config.model = Some("model".into());
        config.effort = Some("high".into());
        config.resume = Some("existing-id".into());
        config.chrome = true;
        assert_eq!(LaunchFlags::Standard.args(&config).unwrap(), config.args());
        assert!(LaunchFlags::FreshPreview.args(&config).is_err());
        config.model = None;
        config.effort = None;
        config.chrome = false;
        assert!(
            LaunchFlags::FreshPreview.args(&config).is_err(),
            "resume alone refused"
        );
        config.resume = None;
        config.permission_mode = "bypassPermissions".into();
        assert!(LaunchFlags::FreshPreview.args(&config).is_err());
    }

    fn preview_config() -> ClaudeSessionConfig {
        ClaudeSessionConfig {
            cwd: PathBuf::from("/clone"),
            snapshot_facts_dir: None,
            model: None,
            permission_mode: "default".into(),
            effort: None,
            resume: None,
            wire_log_dir: None,
            mcp_servers: vec![],
            chrome: false,
            guidelines_file: None,
            guidelines_content: None,
        }
    }

    const FIXTURE_URL: &str = "http://127.0.0.1:1/mcp?caller=fixture";

    /// Shaped like the real descriptors: the caller URL is public and is in
    /// the config literally, the token only as `${VAR}`.
    fn task_server(token: &str) -> ClaudeMcpServer {
        ClaudeMcpServer {
            config: json!({"mcpServers": {"tasks": {
                "type": "http",
                "url": FIXTURE_URL,
                "headers": {"Authorization": "Bearer ${FIXTURE_TASK_TOKEN}"},
            }}}),
            allowed_tools: vec!["mcp__tasks__task_get".into()],
            env: vec![
                ("FIXTURE_TASK_URL".into(), FIXTURE_URL.into()),
                ("FIXTURE_TASK_TOKEN".into(), token.into()),
            ],
            public_env: vec!["FIXTURE_TASK_URL".into()],
        }
    }

    #[test]
    fn preview_tools_allows_only_mcp_servers() {
        let mut config = preview_config();
        let fresh = LaunchFlags::FreshPreview.args(&config).unwrap();
        assert_eq!(LaunchFlags::PreviewTools.args(&config).unwrap(), fresh);
        config.mcp_servers = vec![task_server("synthetic-token")];
        let server = &config.mcp_servers[0];
        let mut expected = fresh.clone();
        let fence = expected.len() - 3;
        expected.splice(
            fence..fence,
            [
                format!("--mcp-config={}", server.config),
                "--allowedTools=mcp__tasks__task_get".into(),
            ],
        );
        let args = LaunchFlags::PreviewTools.args(&config).unwrap();
        assert_eq!(args, expected);
        assert!(args
            .ends_with(&["--restricted", "--strict-mcp-config", "--safe-mode"].map(String::from)));
        let refused: [fn(&mut ClaudeSessionConfig); 9] = [
            |c| c.resume = Some("existing-id".into()),
            |c| c.chrome = true,
            |c| c.snapshot_facts_dir = Some(PathBuf::from("/facts").into()),
            |c| c.wire_log_dir = Some("/wire".into()),
            |c| c.guidelines_file = Some("/guidelines.md".into()),
            |c| c.guidelines_content = Some("text".into()),
            |c| c.model = Some("model".into()),
            |c| c.effort = Some("high".into()),
            |c| c.permission_mode = "bypassPermissions".into(),
        ];
        for (index, change) in refused.into_iter().enumerate() {
            let mut changed = config.clone();
            change(&mut changed);
            assert!(
                LaunchFlags::PreviewTools.args(&changed).is_err(),
                "restriction {index} must stay"
            );
        }
    }

    #[test]
    fn preview_tools_keeps_tokens_out_of_argv() {
        let token = "SYNTHETIC_TOKEN_MUST_NOT_APPEAR";
        let mut config = preview_config();
        config.mcp_servers = vec![task_server(token)];
        let args = LaunchFlags::PreviewTools.args(&config).unwrap();
        assert!(args.iter().all(|arg| !arg.contains(token)));
        assert!(args
            .iter()
            .any(|arg| arg.contains("Bearer ${FIXTURE_TASK_TOKEN}")));
        // A literal token, raw or JSON-escaped, in config or allowed tools is refused
        // without echoing it.
        for literal in [token, "tok\"en\\with-escapes"] {
            let mut server = task_server(literal);
            server.config["mcpServers"]["tasks"]["headers"]["Authorization"] =
                json!(format!("Bearer {literal}"));
            config.mcp_servers = vec![server];
            let error = LaunchFlags::PreviewTools.args(&config).unwrap_err();
            assert!(error.contains("${FIXTURE_TASK_TOKEN}"), "{error}");
            assert!(!error.contains(literal), "token leaked into the error");
        }
        let mut server = task_server(token);
        server.allowed_tools.push(format!("mcp__{token}"));
        config.mcp_servers = vec![server];
        assert!(LaunchFlags::PreviewTools.args(&config).is_err());
        config.mcp_servers = vec![task_server("")];
        assert!(LaunchFlags::PreviewTools.args(&config).is_err());

        // A token leaked into another server's config is refused too.
        let mut other = task_server("other-token");
        other.config["mcpServers"]["tasks"]["headers"]["Authorization"] =
            json!(format!("Bearer {token}"));
        config.mcp_servers = vec![task_server(token), other];
        let error = LaunchFlags::PreviewTools.args(&config).unwrap_err();
        assert!(!error.contains(token), "token leaked into the error");
    }

    #[test]
    fn preview_tools_lets_only_public_env_appear_in_argv() {
        let mut config = preview_config();
        config.mcp_servers = vec![task_server("synthetic-token")];
        let args = LaunchFlags::PreviewTools.args(&config).unwrap();
        assert!(args.iter().any(|arg| arg.contains(FIXTURE_URL)));
        // Unmarked, the URL counts as a credential: fail closed.
        config.mcp_servers[0].public_env.clear();
        let error = LaunchFlags::PreviewTools.args(&config).unwrap_err();
        assert!(error.contains("FIXTURE_TASK_URL"), "{error}");
        // A public key must name an env entry.
        config.mcp_servers[0].public_env = vec!["FIXTURE_TASK_URL".into(), "MISSING".into()];
        let error = LaunchFlags::PreviewTools.args(&config).unwrap_err();
        assert!(error.contains("MISSING"), "{error}");
    }

    #[test]
    fn fresh_preview_still_rejects_servers() {
        let mut config = preview_config();
        config.mcp_servers = vec![task_server("synthetic-token")];
        assert!(LaunchFlags::FreshPreview.args(&config).is_err());
        config.mcp_servers[0].allowed_tools.clear();
        assert!(LaunchFlags::FreshPreview.args(&config).is_err());
        assert!(LaunchFlags::PreviewTools.args(&config).is_ok());
    }
}
