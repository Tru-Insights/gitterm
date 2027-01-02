//! ACP stdio session loop shared unchanged by the desktop hosts.
use super::*;
use crate::chat::{
    runtime::{DeliveryOutcome, EventSink, RuntimeCommand},
    types::HarnessCommand,
};
use crate::harness::acp_launch::*;
use std::borrow::Cow;
use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const STDERR_TAIL_LINES: usize = 20;
// session/load replay can arrive after its response; wait for quiet as Iced did.
const HISTORY_QUIET: Duration = Duration::from_millis(400);
const STEERING_METHOD: &str = "_session/steering";
// Allow a racing steer reply to arrive without letting it hold a finished turn indefinitely.
const STEERING_REPLY_GRACE: Duration = Duration::from_secs(10);
/// A request GitTerm sent and is waiting on.
#[derive(Debug)]
enum Call {
    Initialize,
    NewSession,
    LoadSession,
    /// Applying the configured model/mode/effort before `Ready`.
    Setup(Setting, Option<String>),
    /// A change the human asked for.
    Change(Setting, Option<String>),
    Prompt,
    Steer,
}

enum Steering {
    InFlight {
        request_id: u64,
        prompt: UserPrompt,
        turn_end: Option<DeferredTurnEnd>,
    },
    Fallback(UserPrompt),
}

struct DeferredTurnEnd {
    status: TurnStatus,
    usage: Value,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initializing,
    Creating,
    /// `session/load` answered; its replay may still be arriving.
    History,
    Setup,
    Ready,
    /// The session could not be created; the process is being stopped.
    Failed,
}

struct PendingPermission {
    rpc_id: Value,
    options: Vec<Value>,
}

struct WireLog {
    stdin: std::fs::File,
    stdout: std::fs::File,
}

impl WireLog {
    fn open(dir: &Path, agent: AcpAgent, pid: u32) -> Result<Self, String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("create wire log dir {}: {e}", dir.display()))?;
        let open = |name: String| {
            let path = dir.join(name);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| format!("open wire log {}: {e}", path.display()))
        };
        let agent = agent.program();
        Ok(Self {
            stdin: open(format!("acp-{agent}-{pid}-stdin.jsonl"))?,
            stdout: open(format!("acp-{agent}-{pid}-stdout.jsonl"))?,
        })
    }
}

#[derive(Clone)]
struct McpSecrets(std::sync::Arc<[String]>);

impl McpSecrets {
    fn new(servers: &[AcpMcpServer]) -> Self {
        let mut values = Vec::new();
        for (_, value) in servers.iter().flat_map(|server| &server.headers) {
            // Some peers reflect the authorization header, others only its token.
            let bare_token = value
                .split_once(' ')
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, token)| token.trim());
            for secret in [Some(value.as_str()), bare_token].into_iter().flatten() {
                if !secret.is_empty() {
                    values.push(secret.to_string());
                    let encoded = json!(secret).to_string();
                    let escaped = &encoded[1..encoded.len() - 1];
                    if escaped != secret {
                        values.push(escaped.to_string());
                    }
                }
            }
        }
        values.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Self(values.into())
    }

    fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut text = Cow::Borrowed(text);
        for secret in self.0.iter() {
            if text.contains(secret) {
                text = Cow::Owned(text.replace(secret, "<redacted>"));
            }
        }
        text
    }

    fn log(&self, text: &str) {
        acp_log(&self.redact(text));
    }
}

struct Session {
    snapshots: Box<dyn crate::harness::claude::SnapshotRecorder>,
    config: AcpSessionConfig,
    secrets: McpSecrets,
    bound_worker_writes: bool,
    strict_resume: bool,
    history_only: bool,
    confirm_identity: Option<IdentityConfirmation>,
    stdin: Option<ChildStdin>,
    wire: Option<WireLog>,
    events: EventSink,
    pid: u32,
    next_id: u64,
    calls: HashMap<u64, Call>,
    phase: Phase,
    session_id: Option<String>,
    settings: SessionSettings,
    mapper: UpdateMapper,
    history: HistoryBuilder,
    history_deadline: Option<tokio::time::Instant>,
    setup: VecDeque<(Setting, Option<String>)>,
    load_session: bool,
    http_mcp: bool,
    images: bool,
    supports_steering: bool,
    steering: Option<Steering>,
    queue: PromptQueue,
    in_turn: bool,
    turn_number: u64,
    /// The prompts accepted by the running turn, in order.
    turn_messages: Vec<String>,
    interrupted: bool,
    permissions: HashMap<String, PendingPermission>,
    next_request: u64,
    logged_methods: HashSet<String>,
}

impl Session {
    fn emit(&self, ev: HarnessEvent) {
        // The receiver is gone only when the tab is; nothing to report to.
        self.events.emit(ev);
    }

    fn error(&self, msg: String) {
        let msg = self.secrets.redact(&msg);
        acp_log(&msg);
        self.emit(HarnessEvent::Error(msg.into_owned()));
    }

    async fn write(&mut self, frame: Value) -> Result<(), String> {
        if let Some(wire) = self.wire.as_mut() {
            let logged = redact_frame(&frame);
            if let Err(e) = writeln!(wire.stdin, "{}", self.secrets.redact(&logged.to_string())) {
                self.secrets.log(&format!("wire log write failed: {e}"));
            }
        }
        let stdin = self.stdin.as_mut().ok_or("the agent's stdin is closed")?;
        let mut bytes = frame.to_string().into_bytes();
        bytes.push(b'\n');
        let write = async {
            stdin
                .write_all(&bytes)
                .await
                .map_err(|e| format!("write to the agent's stdin: {e}"))?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("flush the agent's stdin: {e}"))
        };
        if self.bound_worker_writes {
            match tokio::time::timeout(SHUTDOWN_GRACE, write).await {
                Ok(result) => result,
                Err(_) => {
                    // A partial frame cannot be resumed. Close stdin so EOF
                    // can finish even if the peer never reads the worker's brief.
                    self.stdin = None;
                    Err("timed out writing to the Antigravity worker's stdin".into())
                }
            }
        } else {
            write.await
        }
    }

    async fn call(&mut self, method: &str, params: Value, call: Call) -> Result<(), String> {
        self.next_id += 1;
        let id = self.next_id;
        self.secrets.log(&format!("-> {method} ({id}) {call:?}"));
        self.calls.insert(id, call);
        self.write(request_frame(id, method, params)).await
    }

    fn mcp_servers(&self) -> Vec<Value> {
        if self.config.mcp_servers.is_empty() {
            return Vec::new();
        }
        if !self.http_mcp {
            self.error(format!(
                "{} does not take HTTP MCP servers, so GitTerm's task and browser tools are not \
                 attached to this chat.",
                self.config.agent.label()
            ));
            return Vec::new();
        }
        self.config
            .mcp_servers
            .iter()
            .map(|server| server.to_acp(self.config.agent))
            .collect()
    }

    async fn create_session(&mut self) -> Result<(), String> {
        self.phase = Phase::Creating;
        let mut params = session_params(&self.config, self.mcp_servers());
        match self.config.resume.clone() {
            Some(id) if self.load_session => {
                params["sessionId"] = json!(id);
                self.call("session/load", params, Call::LoadSession).await
            }
            Some(id) if self.strict_resume => {
                self.fail(format!(
                    "{} does not support loading saved session {id}",
                    self.config.agent.label()
                ));
                Ok(())
            }
            resume => {
                if let Some(id) = resume {
                    self.error(format!(
                        "{} cannot resume sessions; session {id} starts over as a new session.",
                        self.config.agent.label()
                    ));
                }
                self.call("session/new", params, Call::NewSession).await
            }
        }
    }

    /// Queue the configured settings the agent does not already have.
    async fn begin_setup(&mut self) -> Result<(), String> {
        self.phase = Phase::Setup;
        let wanted = [
            (Setting::Model, self.config.model.clone()),
            (Setting::Mode, self.config.mode.clone()),
            (Setting::Effort, self.config.effort.clone()),
        ];
        for (setting, value) in wanted {
            let Some(value) = value else { continue };
            if self.settings.current(setting).as_deref() == Some(value.as_str()) {
                continue;
            }
            if !self.settings.supports(setting) {
                self.secrets.log(&format!(
                    "{} has no {} setting; ignoring configured {value:?}",
                    self.config.agent.label(),
                    setting.label()
                ));
                continue;
            }
            self.setup.push_back((setting, Some(value)));
        }
        self.next_setup().await
    }

    async fn next_setup(&mut self) -> Result<(), String> {
        while let Some((setting, value)) = self.setup.pop_front() {
            let session_id = self.session_id.clone().unwrap_or_default();
            match self
                .settings
                .change_request(&session_id, setting, value.as_deref())
            {
                Ok((method, params)) => {
                    return self.call(method, params, Call::Setup(setting, value)).await;
                }
                Err(e) => self.error(format!(
                    "Could not start on {} {}: {e}",
                    setting.label(),
                    value.as_deref().unwrap_or("default")
                )),
            }
        }
        self.ready().await
    }

    async fn ready(&mut self) -> Result<(), String> {
        let session_id = self.session_id.clone();
        if let Some(confirm) = self.confirm_identity.take() {
            let id = session_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                confirm(
                    id.as_deref()
                        .ok_or("provider did not supply an ACP session ID")?,
                )
            })
            .await
            .map_err(|error| format!("confirm ACP identity: {error}"))
            .and_then(|result| result);
            if let Err(error) = result {
                self.fail(error);
                return Ok(());
            }
        }
        self.phase = Phase::Ready;
        self.secrets.log(&format!(
            "{} session {} ready (model {:?}, mode {:?}, effort {:?})",
            self.config.agent.label(),
            session_id.as_deref().unwrap_or("?"),
            self.settings.current(Setting::Model),
            self.settings.current(Setting::Mode),
            self.settings.current(Setting::Effort),
        ));
        self.emit(HarnessEvent::Ready {
            session_id,
            permission_mode: self.settings.current(Setting::Mode),
            models: self.settings.page_models(),
            modes: self.settings.page_modes(),
            commands: Vec::new(),
        });
        // The tab and page start from the tab's config; where the agent
        // ended up elsewhere (a rejected setting, or no model configured),
        // they follow the agent.
        if let Some(current) = self.settings.current(Setting::Model) {
            if self.config.model.as_deref() != Some(current.as_str()) {
                self.emit(HarnessEvent::ModelChanged(current));
            }
        }
        if let (Some(_), Some(current)) = (&self.config.mode, self.settings.current(Setting::Mode))
        {
            if self.config.mode.as_deref() != Some(current.as_str()) {
                self.emit(HarnessEvent::PermissionModeChanged(current));
            }
        }
        if self.settings.supports(Setting::Effort)
            && self.config.effort != self.settings.current(Setting::Effort)
        {
            self.emit(HarnessEvent::EffortChanged {
                effort: self.settings.current(Setting::Effort),
                applied: None,
            });
        }
        self.pump_queue().await
    }

    async fn pump_queue(&mut self) -> Result<(), String> {
        if self.phase != Phase::Ready
            || self.stdin.is_none()
            || matches!(self.steering, Some(Steering::InFlight { .. }))
        {
            return Ok(());
        }
        if self.in_turn {
            if self.supports_steering && !self.interrupted && self.steering.is_none() {
                if let Some(prompt) = self.queue.pop_steerable(self.turn_number) {
                    return self.send_steer(prompt).await;
                }
            }
            return Ok(());
        }
        let next = match self.steering.take() {
            Some(Steering::Fallback(prompt)) => Some(prompt),
            _ => self.queue.pop_next(),
        };
        match next {
            Some(prompt) => self.send_prompt(prompt).await,
            None => Ok(()),
        }
    }

    fn warn_about_omitted_images(&self, prompt: &UserPrompt) {
        if !prompt.images.is_empty() && !self.images {
            self.error(format!(
                "{} takes no images; this message went without its {} image(s).",
                self.config.agent.label(),
                prompt.images.len()
            ));
        }
    }

    fn start_message(&mut self, id: Option<String>) {
        if let Some(id) = id {
            self.emit(HarnessEvent::MessageLifecycle {
                id: id.clone(),
                state: MessageState::Started,
            });
            self.turn_messages.push(id);
        }
    }

    async fn send_steer(&mut self, prompt: UserPrompt) -> Result<(), String> {
        let params = json!({
            "sessionId": self.session_id,
            "prompt": prompt_blocks(&prompt, self.images),
            "_meta": {"steering": {"idleBehavior": "promptRequired"}},
        });
        let result = self.call(STEERING_METHOD, params, Call::Steer).await;
        self.steering = Some(Steering::InFlight {
            request_id: self.next_id,
            prompt,
            turn_end: None,
        });
        if let Err(error) = result {
            // A partial write leaves the transport unusable. The exit event
            // returns this and other waiting prompts to the client as unsent.
            self.stdin = None;
            return Err(format!("{STEERING_METHOD}: {error}"));
        }
        Ok(())
    }

    fn steering_deadline(&self) -> Option<Instant> {
        match &self.steering {
            Some(Steering::InFlight { turn_end, .. }) => turn_end.as_ref().map(|end| end.deadline),
            _ => None,
        }
    }

    async fn settle_unanswered_steer(&mut self) -> Result<(), String> {
        let Some(Steering::InFlight {
            request_id,
            prompt,
            turn_end: Some(end),
        }) = self.steering.take()
        else {
            unreachable!("settling a steer requires a deferred turn end");
        };
        self.calls.remove(&request_id);
        self.end_turn(end.status, end.usage).await;
        if let Some(id) = prompt.id {
            // Clear the queued marker and keep the message visible for the user.
            self.emit(HarnessEvent::MessageLifecycle {
                id,
                state: MessageState::Completed,
            });
        }
        self.error(
            "The agent did not confirm this message. Check its answer and send it again if needed."
                .into(),
        );
        self.pump_queue().await
    }

    async fn send_prompt(&mut self, prompt: UserPrompt) -> Result<(), String> {
        let session_id = self.session_id.clone().unwrap_or_default();
        self.snapshots.bind(&session_id).await;
        self.snapshots.begin().await;
        self.warn_about_omitted_images(&prompt);
        let blocks = prompt_blocks(&prompt, self.images);
        self.secrets.log(&format!(
            "prompt ({} chars, {} images, id {:?})",
            prompt.text.len(),
            prompt.images.len(),
            prompt.id
        ));
        self.in_turn = true;
        self.turn_number += 1;
        self.interrupted = false;
        self.start_message(prompt.id);
        self.emit(HarnessEvent::TurnStarted {
            session_id: Some(session_id.clone()),
            model: self.settings.current(Setting::Model),
        });
        let result = self
            .call(
                "session/prompt",
                json!({"sessionId": session_id, "prompt": blocks}),
                Call::Prompt,
            )
            .await;
        if let Err(e) = &result {
            self.end_turn(TurnStatus::Failed(e.clone()), Value::Null)
                .await;
        }
        result
    }

    fn resolve_permissions(&mut self) {
        let ids: Vec<String> = self.permissions.drain().map(|(id, _)| id).collect();
        for request_id in ids {
            self.emit(HarnessEvent::RuntimeRequestResolved { request_id });
        }
    }

    async fn end_turn(&mut self, status: TurnStatus, usage: Value) {
        let status = match status {
            TurnStatus::Failed(text) => TurnStatus::Failed(self.secrets.redact(&text).into_owned()),
            other => other,
        };
        self.snapshots.end().await;
        self.secrets.log(&format!(
            "turn completed: {status:?} cost={:?}",
            self.mapper.cost_usd
        ));
        self.in_turn = false;
        self.interrupted = false;
        self.resolve_permissions();
        self.emit(HarnessEvent::TurnCompleted {
            status,
            usage,
            cost_usd: self.mapper.cost_usd,
            rate_limit: None,
        });
        for id in self.turn_messages.drain(..) {
            self.events.emit(HarnessEvent::MessageLifecycle {
                id,
                state: MessageState::Completed,
            });
        }
    }

    async fn finish_history(&mut self) -> Result<(), String> {
        self.history_deadline = None;
        let entries = std::mem::take(&mut self.history).finish();
        self.secrets.log(&format!(
            "session {} replayed {} history entries",
            self.session_id.as_deref().unwrap_or("?"),
            entries.len()
        ));
        self.emit(HarnessEvent::HistoryReplayed { entries });
        if self.history_only {
            self.stdin = None;
            return Ok(());
        }
        self.begin_setup().await
    }

    /// Stop after a failure that leaves no usable session.
    fn fail(&mut self, msg: String) {
        self.error(msg);
        self.phase = Phase::Failed;
        self.stdin = None;
    }

    fn rpc_error_text(&self, error: &Value) -> String {
        rpc_error_text(error, |text| self.secrets.redact(text))
    }

    async fn on_response(&mut self, id: u64, msg: &Value) -> Result<(), String> {
        let Some(call) = self.calls.remove(&id) else {
            self.secrets
                .log(&format!("response to unknown request {id}"));
            return Ok(());
        };
        let error = msg.get("error").filter(|e| !e.is_null());
        let result = &msg["result"];
        match call {
            Call::Initialize => {
                if let Some(error) = error {
                    self.fail(format!(
                        "{} refused the ACP handshake: {}",
                        self.config.agent.label(),
                        self.rpc_error_text(error)
                    ));
                    return Ok(());
                }
                let caps = &result["agentCapabilities"];
                self.load_session = caps["loadSession"] == true;
                self.http_mcp = supports_http_mcp(self.config.agent, result);
                if self.config.agent == AcpAgent::Antigravity
                    && self.config.guidelines.is_some()
                    && !supports_system_prompt_append(result)
                {
                    self.fail("Antigravity does not advertise systemPrompt.append; GitTerm instructions cannot be attached. Update agy and try again.".into());
                    return Ok(());
                }
                self.images = caps["promptCapabilities"]["image"] == true;
                self.supports_steering = result["_meta"]["steering"]["supported"] == true;
                self.secrets.log(&format!(
                    "initialized {} {} (protocol {}, loadSession {}, http MCP {}, images {})",
                    result["agentInfo"]["name"].as_str().unwrap_or("?"),
                    result["agentInfo"]["version"].as_str().unwrap_or("?"),
                    result["protocolVersion"],
                    self.load_session,
                    self.http_mcp,
                    self.images
                ));
                self.create_session().await
            }
            Call::NewSession => {
                if let Some(error) = error {
                    let text = self.rpc_error_text(error);
                    let msg = if error["code"].as_i64() == Some(ERR_AUTH_REQUIRED) {
                        format!(
                            "{} could not start a session: {text}{}",
                            self.config.agent.label(),
                            auth_hint(self.config.agent)
                        )
                    } else {
                        format!(
                            "{} could not start a session: {text}",
                            self.config.agent.label()
                        )
                    };
                    self.fail(msg);
                    return Ok(());
                }
                let Some(id) = result["sessionId"].as_str() else {
                    self.fail(format!(
                        "{} answered session/new without a sessionId",
                        self.config.agent.label()
                    ));
                    return Ok(());
                };
                self.session_id = Some(id.to_string());
                self.settings = SessionSettings::for_agent(self.config.agent, result);
                self.begin_setup().await
            }
            Call::LoadSession => {
                if let Some(error) = error {
                    if self.strict_resume {
                        self.fail(format!(
                            "Could not resume {}: {}",
                            self.config.agent.label(),
                            self.rpc_error_text(error)
                        ));
                        return Ok(());
                    }
                    let resume = self.config.resume.take().unwrap_or_default();
                    self.error(format!(
                        "Could not resume {} session {resume}: {}. Starting a new session.",
                        self.config.agent.label(),
                        self.rpc_error_text(error)
                    ));
                    self.history = HistoryBuilder::default();
                    return self.create_session().await;
                }
                if self.strict_resume
                    && result
                        .get("sessionId")
                        .is_some_and(|id| id.as_str() != self.config.resume.as_deref())
                {
                    self.fail("ACP provider returned another session ID on load".into());
                    return Ok(());
                }
                self.session_id = self.config.resume.clone();
                self.settings = SessionSettings::for_agent(self.config.agent, result);
                self.phase = Phase::History;
                self.history_deadline = Some(tokio::time::Instant::now() + HISTORY_QUIET);
                Ok(())
            }
            Call::Setup(setting, value) | Call::Change(setting, value) if error.is_some() => {
                let during_setup = self.phase == Phase::Setup;
                self.error(format!(
                    "Could not change the {} to {}: {}",
                    setting.label(),
                    value.as_deref().unwrap_or("default"),
                    self.rpc_error_text(error.unwrap_or(&Value::Null))
                ));
                if during_setup {
                    return self.next_setup().await;
                }
                Ok(())
            }
            Call::Setup(setting, value) | Call::Change(setting, value) => {
                let before = self.settings.clone();
                match result["configOptions"].as_array() {
                    Some(options) => self.settings.set_config_options(options.clone()),
                    None => {
                        if let Some(value) = &value {
                            self.settings.set_current(setting, value);
                        }
                    }
                }
                if self.config.agent == AcpAgent::Antigravity && setting == Setting::Model {
                    if let Some(value) = &value {
                        self.settings.set_current(setting, value);
                    }
                }
                if self.phase == Phase::Setup {
                    return self.next_setup().await;
                }
                // Confirm what was asked for; a set_config_option reply
                // can also move another setting (a new model's efforts).
                let mut changes = settings_changes(&before, &self.settings);
                let confirmed = match setting {
                    Setting::Model => value.clone().map(HarnessEvent::ModelChanged),
                    Setting::Mode => value.clone().map(HarnessEvent::PermissionModeChanged),
                    Setting::Effort => Some(HarnessEvent::EffortChanged {
                        effort: value.clone(),
                        applied: None,
                    }),
                };
                if let Some(confirmed) = confirmed {
                    if !changes.contains(&confirmed) {
                        changes.retain(|c| {
                            std::mem::discriminant(c) != std::mem::discriminant(&confirmed)
                        });
                        changes.push(confirmed);
                    }
                }
                for change in changes {
                    self.emit(change);
                }
                Ok(())
            }
            Call::Prompt => {
                if let Some(error) = error.filter(|_| self.interrupted) {
                    self.secrets.log(&format!(
                        "prompt failed after cancel: {}",
                        self.rpc_error_text(error)
                    ));
                }
                let (status, usage) =
                    prompt_reply(msg, self.interrupted, |error| self.rpc_error_text(error));
                if let Some(Steering::InFlight { turn_end, .. }) = &mut self.steering {
                    // Keep the queue and turn open until we know which
                    // turn accepted the in-flight message.
                    *turn_end = Some(DeferredTurnEnd {
                        status,
                        usage,
                        deadline: Instant::now() + STEERING_REPLY_GRACE,
                    });
                    return Ok(());
                }
                self.end_turn(status, usage).await;
                self.pump_queue().await
            }
            Call::Steer => {
                let Some(Steering::InFlight {
                    prompt, turn_end, ..
                }) = self.steering.take()
                else {
                    return Err(format!("{STEERING_METHOD}: no steer in flight"));
                };
                if error.is_none() && result["outcome"] == "injected" {
                    // The host already journaled UserMessageEcho on admission,
                    // just as it does for prompts that start their own turn.
                    self.warn_about_omitted_images(&prompt);
                    self.start_message(prompt.id);
                } else {
                    let reason = match (error, result["outcome"].as_str()) {
                        (Some(error), _) => {
                            format!("RPC error (code {:?})", error["code"].as_i64())
                        }
                        (None, Some("promptRequired")) => "promptRequired".into(),
                        (None, Some("failed")) => "failed".into(),
                        _ => "unexpected outcome".into(),
                    };
                    self.secrets.log(&format!(
                        "{STEERING_METHOD}: {reason}; keeping prompt queued"
                    ));
                    self.steering = Some(Steering::Fallback(prompt));
                }
                if let Some(end) = turn_end {
                    self.end_turn(end.status, end.usage).await;
                }
                self.pump_queue().await
            }
        }
    }

    async fn on_agent_request(&mut self, msg: &Value, params: &Value) -> Result<(), String> {
        let method = msg["method"].as_str().unwrap_or("");
        let id = msg["id"].clone();
        if method != "session/request_permission" {
            self.secrets.log(&format!(
                "agent called {method:?}, which GitTerm does not offer"
            ));
            return self
                .write(error_frame(
                    &id,
                    ERR_METHOD_NOT_FOUND,
                    &format!("GitTerm does not implement {method}"),
                ))
                .await;
        }
        if self.history_only {
            return self
                .write(response_frame(
                    &id,
                    json!({"outcome": {"outcome": "cancelled"}}),
                ))
                .await;
        }
        let (items, tool_use_id, kind) = self.mapper.permission(params);
        for item in items {
            self.emit(item);
        }
        self.next_request += 1;
        let request_id = format!("acp_{}_{}", self.pid, self.next_request);
        self.secrets.log(&format!(
            "permission request {request_id} for {tool_use_id}: {}",
            trim_for_log(
                &self
                    .secrets
                    .redact(&serde_json::to_string(&kind).unwrap_or_default()),
                300
            )
        ));
        self.permissions.insert(
            request_id.clone(),
            PendingPermission {
                rpc_id: id,
                options: msg["params"]["options"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            },
        );
        self.emit(HarnessEvent::RuntimeRequest {
            request_id,
            tool_use_id,
            kind,
        });
        Ok(())
    }

    fn on_update(&mut self, params: &Value) {
        let expected = self.session_id.as_deref().or(self.config.resume.as_deref());
        if self.strict_resume
            && expected.is_some()
            && params
                .get("sessionId")
                .is_some_and(|id| id.as_str() != expected)
        {
            self.fail("ACP provider sent an update for a different session".into());
            return;
        }
        let update = &params["update"];
        for mapped in self.mapper.map(update) {
            if self.phase == Phase::History || self.phase == Phase::Creating {
                match mapped {
                    Mapped::Event(ev) => {
                        self.history.event(ev);
                        self.extend_history();
                    }
                    Mapped::UserChunk { message_id, text } => {
                        self.history.user_chunk(message_id, &text);
                        self.extend_history();
                    }
                    Mapped::Mode(mode) => self.settings.set_current(Setting::Mode, &mode),
                    Mapped::ConfigOptions(options) => self.settings.set_config_options(options),
                }
                continue;
            }
            match mapped {
                Mapped::Event(ev) => {
                    self.snapshots.observe(&ev);
                    self.emit(ev);
                }
                Mapped::UserChunk { .. } => {}
                Mapped::Mode(mode) => {
                    if self.settings.current(Setting::Mode).as_deref() != Some(mode.as_str()) {
                        self.settings.set_current(Setting::Mode, &mode);
                        self.emit(HarnessEvent::PermissionModeChanged(mode));
                    }
                }
                Mapped::ConfigOptions(options) => {
                    let before = self.settings.clone();
                    self.settings.set_config_options(options);
                    if self.phase == Phase::Ready {
                        for change in settings_changes(&before, &self.settings) {
                            self.emit(change);
                        }
                    }
                }
            }
        }
    }

    fn extend_history(&mut self) {
        if self.history_deadline.is_some() {
            self.history_deadline = Some(tokio::time::Instant::now() + HISTORY_QUIET);
        }
    }

    async fn on_line(&mut self, line: &str) -> Result<(), String> {
        let redacted = self.secrets.redact(line);
        if let Some(wire) = self.wire.as_mut() {
            if let Err(e) = writeln!(wire.stdout, "{redacted}") {
                self.secrets.log(&format!("wire log write failed: {e}"));
            }
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                self.secrets.log(&format!(
                    "non-JSON stdout: {}",
                    trim_for_log(&redacted, 200)
                ));
                return Ok(());
            }
        };
        let method = msg["method"].as_str();
        let has_id = msg.get("id").is_some_and(|id| !id.is_null());
        let sanitized: Value;
        let params = match (method, has_id, &redacted) {
            (Some("session/update"), false, Cow::Owned(line))
            | (Some("session/request_permission"), true, Cow::Owned(line)) => {
                // Use the original envelope for routing and RPC identifiers.
                sanitized = match serde_json::from_str(line) {
                    Ok(msg) => msg,
                    Err(_) => {
                        self.secrets.log(
                            "ignoring session update or permission with invalid redacted JSON",
                        );
                        if has_id {
                            return self
                                .write(response_frame(
                                    &msg["id"],
                                    json!({"outcome": {"outcome": "cancelled"}}),
                                ))
                                .await;
                        }
                        return Ok(());
                    }
                };
                &sanitized["params"]
            }
            _ => &msg["params"],
        };
        match (method, has_id) {
            (Some(_), true) => self.on_agent_request(&msg, params).await,
            (Some(method), false) => {
                if method == "session/update" {
                    self.on_update(params);
                } else if self.logged_methods.insert(method.to_string()) {
                    self.secrets.log(&format!(
                        "ignoring notification {method:?} (logged once per session)"
                    ));
                }
                Ok(())
            }
            (None, true) => match msg["id"].as_u64() {
                Some(id) => self.on_response(id, &msg).await,
                None => {
                    self.secrets
                        .log(&format!("response with a foreign id {}", msg["id"]));
                    Ok(())
                }
            },
            (None, false) => {
                self.secrets.log(&format!(
                    "unrecognized frame: {}",
                    trim_for_log(&redacted, 200)
                ));
                Ok(())
            }
        }
    }

    async fn on_command(&mut self, cmd: HarnessCommand) -> Result<(), String> {
        match cmd {
            HarnessCommand::SendUserMessage(prompt) => {
                if self.phase == Phase::Failed {
                    return Err(format!(
                        "Not sent: the {} session did not start.",
                        self.config.agent.label()
                    ));
                }
                let ready = self.phase == Phase::Ready;
                let idle = ready && !self.in_turn && self.steering.is_none();
                let steer_turn = (self.supports_steering
                    && ready
                    && self.in_turn
                    && !self.interrupted
                    && !prompt.text.trim_start().starts_with('/'))
                .then_some(self.turn_number);
                let (now, events) = self.queue.submit(prompt, idle, steer_turn);
                for ev in events {
                    self.emit(ev);
                }
                match now {
                    Some(prompt) => self.send_prompt(prompt).await,
                    None => {
                        self.secrets
                            .log(&format!("queued a prompt ({} waiting)", self.queue.len()));
                        self.pump_queue().await
                    }
                }
            }
            HarnessCommand::WithdrawQueuedMessage(id) => {
                let ev = self.queue.withdraw(&id);
                self.secrets.log(&format!("withdraw {id}: {ev:?}"));
                self.emit(ev);
                self.pump_queue().await
            }
            HarnessCommand::Answer {
                request_id,
                decision,
            } => {
                let Some(pending) = self.permissions.remove(&request_id) else {
                    return Err(format!(
                        "no pending permission request {request_id} (already answered or withdrawn)"
                    ));
                };
                match permission_outcome(&decision, &pending.options) {
                    Ok(outcome) => {
                        self.secrets.log(&format!("answer {request_id}: {outcome}"));
                        let written = self.write(response_frame(&pending.rpc_id, outcome)).await;
                        self.emit(HarnessEvent::RuntimeRequestResolved { request_id });
                        written
                    }
                    Err(e) => {
                        // Keep it answerable; the page can pick again.
                        self.permissions.insert(request_id, pending);
                        Err(e)
                    }
                }
            }
            HarnessCommand::Interrupt => {
                if self.steering_deadline().is_some() {
                    return self.settle_unanswered_steer().await;
                }
                if !self.in_turn {
                    self.secrets
                        .log("interrupt with no turn running; nothing to cancel");
                    return Ok(());
                }
                self.secrets.log("session/cancel");
                self.interrupted = true;
                let session_id = self.session_id.clone().unwrap_or_default();
                let result = self
                    .write(notification_frame(
                        "session/cancel",
                        json!({"sessionId": session_id}),
                    ))
                    .await;
                // The spec has the client answer every open permission
                // request of the cancelled turn with `cancelled`.
                let open: Vec<(String, PendingPermission)> = self.permissions.drain().collect();
                for (request_id, pending) in open {
                    self.write(response_frame(
                        &pending.rpc_id,
                        json!({"outcome": {"outcome": "cancelled"}}),
                    ))
                    .await?;
                    self.emit(HarnessEvent::RuntimeRequestResolved { request_id });
                }
                result
            }
            HarnessCommand::SetPermissionMode(mode) => self.change(Setting::Mode, Some(mode)).await,
            HarnessCommand::SetModel(model) => self.change(Setting::Model, Some(model)).await,
            HarnessCommand::SetEffort(effort) => self.change(Setting::Effort, effort).await,
            HarnessCommand::SetWorkspaceContext(_)
            | HarnessCommand::CarryFreshStart { .. }
            | HarnessCommand::FreshStart
            | HarnessCommand::ResolveFreshStartPrompt { .. } => {
                Err("Workspace SessionStart context is only supported by Claude".into())
            }
            HarnessCommand::Shutdown | HarnessCommand::CloseTab => {
                self.secrets
                    .log(&format!("shutdown requested (pid {})", self.pid));
                self.stdin = None;
                Ok(())
            }
        }
    }

    async fn change(&mut self, setting: Setting, value: Option<String>) -> Result<(), String> {
        if self.phase != Phase::Ready {
            return Err(format!(
                "The {} session is still starting; change the {} once it is ready.",
                self.config.agent.label(),
                setting.label()
            ));
        }
        let session_id = self.session_id.clone().unwrap_or_default();
        let (method, params) = self
            .settings
            .change_request(&session_id, setting, value.as_deref())
            .map_err(|e| {
                format!(
                    "Could not change the {} to {}: {e}",
                    setting.label(),
                    value.as_deref().unwrap_or("default")
                )
            })?;
        self.call(method, params, Call::Change(setting, value))
            .await
    }
    async fn drive<C: Into<RuntimeCommand>>(
        &mut self,
        stdout: ChildStdout,
        mut commands: mpsc::UnboundedReceiver<C>,
        client_version: &str,
    ) -> Option<Instant> {
        let label = self.config.agent.label();
        if let Err(e) = self
            .call(
                "initialize",
                json!({
                    "protocolVersion": ACP_PROTOCOL_VERSION,
                    "clientCapabilities": {
                        "fs": {"readTextFile": false, "writeTextFile": false},
                        "terminal": false,
                    },
                    "clientInfo": {"name": "gitterm", "version": client_version},
                }),
                Call::Initialize,
            )
            .await
        {
            self.error(e);
        }

        let mut lines = BufReader::new(stdout).lines();
        let mut kill_deadline: Option<tokio::time::Instant> = None;
        loop {
            if self.stdin.is_none() && kill_deadline.is_none() {
                // Shutdown, a dropped handle or a failed start: the agent gets
                // a grace period to exit on its closed stdin.
                kill_deadline = Some(tokio::time::Instant::now() + SHUTDOWN_GRACE);
            }
            let history_deadline = self.history_deadline;
            let steering_deadline = self.steering_deadline();
            tokio::select! {
                line = lines.next_line() => {
                    let line = match line {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(e) => {
                            self.error(format!("read {label} stdout: {e}"));
                            break;
                        }
                    };
                    if let Err(e) = self.on_line(&line).await {
                        self.error(e);
                    }
                }
                cmd = commands.recv(), if kill_deadline.is_none() && !self.history_only => {
                    let Some(cmd) = cmd else {
                        // Handle dropped without an explicit Shutdown.
                        self.stdin = None;
                        continue;
                    };
                    let RuntimeCommand { command, correlation, .. } = cmd.into();
                    let prompt = matches!(command, HarnessCommand::SendUserMessage(_));
                    if correlation.is_some() && prompt && (self.phase != Phase::Ready || self.in_turn) {
                        self.events.outcome(correlation, DeliveryOutcome::Rejected("ACP chat is busy".into()));
                        continue;
                    }
                    match self.on_command(command).await {
                        Ok(()) => self.events.outcome(correlation, DeliveryOutcome::Written),
                        Err(error) => {
                            self.error(error.clone());
                            let outcome = if prompt {
                                DeliveryOutcome::Uncertain(error)
                            } else {
                                DeliveryOutcome::Rejected(error)
                            };
                            self.events.outcome(correlation, outcome);
                        }
                    }
                }
                _ = tokio::time::sleep_until(history_deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if history_deadline.is_some() => {
                    if let Err(e) = self.finish_history().await {
                        self.error(e);
                    }
                }
                _ = async {
                    if let Some(deadline) = steering_deadline {
                        tokio::time::sleep_until(deadline).await;
                    }
                }, if steering_deadline.is_some() && kill_deadline.is_none() => {
                    if let Err(e) = self.settle_unanswered_steer().await {
                        self.error(e);
                    }
                }
                _ = tokio::time::sleep_until(kill_deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if kill_deadline.is_some() => {
                    break;
                }
            }
        }
        kill_deadline
    }
}

pub(crate) async fn run_session<C: Into<RuntimeCommand>>(
    launch: Launch,
    commands: mpsc::UnboundedReceiver<C>,
    events: EventSink,
    shutdown: Option<oneshot::Receiver<()>>,
) {
    let Launch {
        client_version,
        config,
        program,
        snapshots,
        strict_resume,
        history_only,
        check_spawn,
        register_process,
        confirm_identity,
    } = launch;
    let label = config.agent.label();
    let secrets = McpSecrets::new(&config.mcp_servers);
    let fail = |msg: String| {
        let msg = secrets.redact(&msg);
        acp_log(&msg);
        events.emit(HarnessEvent::Error(msg.into_owned()));
        events.emit(HarnessEvent::ProcessExited { code: None });
    };
    if config.agent == AcpAgent::Gemini {
        return fail(GEMINI_REPLACED_NOTE.into());
    }
    if history_only && config.resume.is_none() {
        return fail("ACP history replay requires a saved session".into());
    }
    let agent_env = prepare_agent_env(&config);
    let args = config.args();
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .current_dir(&config.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("PATH", crate::harness::local_launch::child_path());
    let grouped = cfg!(unix) && (register_process.is_some() || history_only);
    #[cfg(unix)]
    if grouped {
        cmd.process_group(0);
    }
    // Secrets (MCP tokens) travel only through the
    // environment and stdin.
    for key in &config.env_remove {
        cmd.env_remove(key);
    }
    cmd.envs(agent_env.iter().map(|(k, v)| (k, v)));
    cmd.envs(config.env.iter().map(|(k, v)| (k, v)));
    secrets.log(&format!(
        "spawn: {} {} (cwd {}, env {:?})",
        program.display(),
        args.join(" "),
        config.cwd.display(),
        agent_env
            .iter()
            .chain(config.env.iter())
            .map(|(k, _)| k)
            .collect::<Vec<_>>()
    ));
    if let Some(check) = check_spawn {
        if let Err(error) = check() {
            return fail(error);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return fail(format!(
                "failed to start {} in {}: {e}",
                program.display(),
                config.cwd.display()
            ))
        }
    };
    let pid = child.id().unwrap_or(0);
    if let Some(register) = register_process {
        let registered = tokio::task::spawn_blocking(move || register(pid))
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        if let Err(error) = registered {
            wait_for_child(child, label, pid, grouped, Some(Instant::now())).await;
            return fail(format!("register {label} process: {error}"));
        }
    }
    let (Some(stdout), Some(stderr), Some(stdin)) =
        (child.stdout.take(), child.stderr.take(), child.stdin.take())
    else {
        return fail(format!("the {label} child is missing a stdio pipe"));
    };
    let wire = config.wire_log_dir.as_deref().and_then(|dir| {
        match WireLog::open(dir, config.agent, pid) {
            Ok(w) => Some(w),
            Err(e) => {
                secrets.log(&e);
                None
            }
        }
    });
    let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let mut stderr_reader = {
        let tail = stderr_tail.clone();
        let agent = config.agent.program();
        let secrets = secrets.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let line = secrets.redact(&line);
                        acp_log(&format!(
                            "{agent} stderr[{pid}]: {}",
                            trim_for_log(&line, 400)
                        ));
                        if let Ok(mut t) = tail.lock() {
                            if t.len() == STDERR_TAIL_LINES {
                                t.pop_front();
                            }
                            t.push_back(line.into_owned());
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        acp_log(&format!("{agent} stderr[{pid}] read failed: {e}"));
                        break;
                    }
                }
            }
        })
    };

    let bound_worker_writes = shutdown.is_some();
    let mut session = Session {
        snapshots,
        config,
        secrets,
        bound_worker_writes,
        strict_resume,
        history_only,
        confirm_identity,
        stdin: Some(stdin),
        wire,
        events,
        pid,
        next_id: 0,
        calls: HashMap::new(),
        phase: Phase::Initializing,
        session_id: None,
        settings: SessionSettings::default(),
        mapper: UpdateMapper::new(),
        history: HistoryBuilder::default(),
        history_deadline: None,
        setup: VecDeque::new(),
        load_session: false,
        http_mcp: false,
        images: false,
        supports_steering: false,
        steering: None,
        queue: PromptQueue::default(),
        in_turn: false,
        turn_number: 0,
        turn_messages: Vec::new(),
        interrupted: false,
        permissions: HashMap::new(),
        next_request: 0,
        logged_methods: HashSet::new(),
    };
    let deadline = tokio::select! {
        biased;
        _ = async {
            match shutdown {
                Some(stop) => { let _ = stop.await; }
                None => std::future::pending::<()>().await,
            }
        } => {
            // Drop the protocol future before closing stdin, even during a write.
            session.stdin = None;
            Some(Instant::now() + SHUTDOWN_GRACE)
        }
        deadline = session.drive(stdout, commands, client_version) => deadline,
    };
    let reap_deadline = deadline.or_else(|| grouped.then(|| Instant::now() + SHUTDOWN_GRACE));
    let code = wait_for_child(child, label, pid, grouped, reap_deadline).await;
    let stderr_result = if bound_worker_writes {
        // Another process may have inherited stderr from the now-reaped child.
        let deadline = deadline.unwrap_or_else(|| Instant::now() + SHUTDOWN_GRACE);
        match tokio::time::timeout_at(deadline, &mut stderr_reader).await {
            Ok(result) => result,
            Err(_) => {
                stderr_reader.abort();
                stderr_reader.await
            }
        }
    } else {
        stderr_reader.await
    };
    if let Err(error) = stderr_result {
        if !error.is_cancelled() {
            acp_log(&format!("{label} stderr reader: {error}"));
        }
    }
    let shutting_down = deadline.is_some();
    acp_log(&format!("{label} {pid} exited with {code:?}"));
    let failed_start = session.phase == Phase::Failed;
    if !shutting_down && !failed_start && code != Some(0) {
        let tail = stderr_tail
            .lock()
            .map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        session.emit(HarnessEvent::Error(if tail.is_empty() {
            format!("{label} exited unexpectedly (code {code:?})")
        } else {
            format!("{label} exited unexpectedly (code {code:?}):\n{tail}")
        }));
    }
    if let Some(Steering::InFlight {
        turn_end: Some(end),
        ..
    }) = session.steering.take()
    {
        session.end_turn(end.status, end.usage).await;
    } else if session.in_turn {
        session
            .end_turn(
                TurnStatus::Failed(format!("{label} exited mid-turn")),
                Value::Null,
            )
            .await;
    }
    session.snapshots.end().await;
    session.resolve_permissions();
    session.emit(HarnessEvent::ProcessExited { code });
}

async fn wait_for_child(
    mut child: Child,
    label: &str,
    pid: u32,
    grouped: bool,
    deadline: Option<Instant>,
) -> Option<i32> {
    #[cfg(unix)]
    if grouped {
        let group = crate::worker_process::OwnedProcessGroup::new(child, true);
        let wait = || async {
            loop {
                if let Some(status) = group.try_wait()? {
                    return Ok(status);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let status = if let Some(deadline) = deadline {
            match tokio::time::timeout_at(deadline, wait()).await {
                Ok(status) => status,
                Err(_) => {
                    if let Err(error) = group.kill() {
                        acp_log(&format!("kill {label} group {pid}: {error}"));
                        return None;
                    }
                    wait().await
                }
            }
        } else {
            wait().await
        };
        return exit_code(status, label, pid);
    }
    #[cfg(not(unix))]
    let _ = grouped;
    let status = if let Some(deadline) = deadline {
        match tokio::time::timeout_at(deadline, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                acp_log(&format!(
                    "{label} {pid} did not exit after stdin closed; killing"
                ));
                if let Err(e) = child.start_kill() {
                    acp_log(&format!("kill {label} {pid}: {e}"));
                }
                child.wait().await
            }
        }
    } else {
        child.wait().await
    };
    exit_code(status, label, pid)
}

fn exit_code(
    status: std::io::Result<std::process::ExitStatus>,
    label: &str,
    pid: u32,
) -> Option<i32> {
    match status {
        Ok(status) => status.code(),
        Err(e) => {
            acp_log(&format!("wait for {label} {pid}: {e}"));
            None
        }
    }
}
