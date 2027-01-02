//! The native Claude process loop used by the agent and the legacy Iced host.
use super::Launch;
use crate::chat::runtime::{reject_queued, DeliveryOutcome, EventSink, RuntimeCommand};
use crate::chat::types::{HarnessCommand, HarnessEvent, RuntimeDecision, RuntimeRequestKind};
use crate::harness::claude_parser::{
    confirm_effort, control_request_frame, control_response_frame, permission_result,
    user_message_frame, ClaudeFrameParser, ControlResponseBody, HostRequest, ParsedFrame,
    SnapshotHook,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

/// Control subtypes the Agent SDK deliberately leaves unanswered ("for the
/// machine serving this session's tools"), copied from sdk.mjs.
const SDK_UNANSWERED_SUBTYPES: [&str; 5] = [
    "remote_tool_call",
    "remote_plumbing_call",
    "remote_tools_probe",
    "remote_tools_reannounce",
    "request_user_dialog",
];
/// How long a closed-stdin `claude` gets to exit before it is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// Lines of stderr kept for the exit report.
const STDERR_TAIL_LINES: usize = 20;

struct RemoteGuidelinesFile(PathBuf);

impl RemoteGuidelinesFile {
    fn create(temporary_dir: &Path, text: &str) -> Result<Self, String> {
        let path = temporary_dir.join(format!(
            "gitterm-v6-remote-guidelines-{}.md",
            uuid::Uuid::new_v4()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| format!("create {}: {error}", path.display()))?;
        if let Err(error) = file.write_all(text.as_bytes()).and_then(|_| file.flush()) {
            let _ = std::fs::remove_file(&path);
            return Err(format!("write {}: {error}", path.display()));
        }
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RemoteGuidelinesFile {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                harness_log(&format!(
                    "remove temporary remote guidelines {}: {error}",
                    self.0.display()
                ));
            }
        }
    }
}

fn harness_log(msg: &str) {
    eprintln!("[claude-harness] {msg}");
}

fn trim_for_log(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(max).collect::<String>())
    }
}

struct WireLog {
    stdin: std::fs::File,
    stdout: std::fs::File,
}

impl WireLog {
    fn open(dir: &Path, pid: u32) -> Result<Self, String> {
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
        Ok(Self {
            stdin: open(format!("claude-{pid}-stdin.jsonl"))?,
            stdout: open(format!("claude-{pid}-stdout.jsonl"))?,
        })
    }
}

/// A `can_use_tool` request waiting on the human.
struct PendingRequest {
    tool_use_id: String,
    input: Value,
    kind: RuntimeRequestKind,
    delivery_uncertain: bool,
}

fn record_pending(
    pending: &mut HashMap<String, PendingRequest>,
    seen_request_ids: &mut HashSet<String>,
    request_id: String,
    tool_use_id: String,
    input: Value,
    kind: RuntimeRequestKind,
) -> Result<(), String> {
    match pending.entry(request_id) {
        std::collections::hash_map::Entry::Occupied(entry) => Err(format!(
            "duplicate pending Claude request {}; original request retained",
            entry.key()
        )),
        std::collections::hash_map::Entry::Vacant(entry) => {
            // Answers can already be queued when a request is withdrawn. Never
            // let their bare ID refer to another request in this runtime.
            if !seen_request_ids.insert(entry.key().clone()) {
                return Err(format!(
                    "reused Claude request {}; IDs must be unique for the runtime; request rejected",
                    entry.key()
                ));
            }
            entry.insert(PendingRequest {
                tool_use_id,
                input,
                kind,
                delivery_uncertain: false,
            });
            Ok(())
        }
    }
}

#[derive(Debug)]
struct WriteFailure {
    message: String,
    uncertain: bool,
}

impl From<String> for WriteFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            uncertain: false,
        }
    }
}

impl WriteFailure {
    fn outcome(&self) -> DeliveryOutcome {
        if self.uncertain {
            DeliveryOutcome::Uncertain(self.message.clone())
        } else {
            DeliveryOutcome::Rejected(self.message.clone())
        }
    }
}

struct SessionIo<W = ChildStdin> {
    stdin: Option<W>,
    wire: Option<WireLog>,
    events: EventSink,
}

impl<W: AsyncWrite + Unpin> SessionIo<W> {
    async fn write(&mut self, line: String) -> Result<(), String> {
        self.write_delivery(line).await.map_err(|e| e.message)
    }

    async fn write_delivery(&mut self, line: String) -> Result<(), WriteFailure> {
        if let Some(wire) = self.wire.as_mut() {
            if let Err(e) = writeln!(wire.stdin, "{line}") {
                harness_log(&format!("wire log write failed: {e}"));
            }
        }
        let stdin = self.stdin.as_mut().ok_or_else(|| WriteFailure {
            message: "claude stdin is closed".into(),
            uncertain: false,
        })?;
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        let mut written = 0;
        while written < bytes.len() {
            match stdin.write(&bytes[written..]).await {
                Ok(0) => {
                    return Err(WriteFailure {
                        message: "write to claude stdin: write zero".into(),
                        uncertain: written != 0,
                    })
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(WriteFailure {
                        message: format!("write to claude stdin: {e}"),
                        uncertain: written != 0,
                    })
                }
            }
        }
        stdin.flush().await.map_err(|e| WriteFailure {
            message: format!("flush claude stdin: {e}"),
            uncertain: true,
        })
    }

    async fn answer(
        &mut self,
        pending: &mut HashMap<String, PendingRequest>,
        request_id: String,
        decision: RuntimeDecision,
    ) -> Result<(), WriteFailure> {
        let req = pending.get_mut(&request_id).ok_or_else(|| {
            format!("no pending Claude request {request_id} (already answered or withdrawn)")
        })?;
        if req.delivery_uncertain {
            return Err(
                format!("answer {request_id}: delivery uncertain; resending is blocked").into(),
            );
        }
        if let RuntimeDecision::Allow {
            remember: Some(update),
            ..
        } = &decision
        {
            if !matches!(&req.kind, RuntimeRequestKind::Permission { suggestions, .. } if suggestions.contains(update))
            {
                return Err(format!("answer {request_id}: remember choice was not offered for this request; not delivered").into());
            }
        }
        let body = permission_result(&decision, &req.tool_use_id, &req.input)?;
        harness_log(&format!(
            "answer {request_id}: {}",
            trim_for_log(&body.to_string(), 300)
        ));
        let frame = control_response_frame(ControlResponseBody::Success {
            request_id: request_id.clone(),
            response: body,
        });
        match self.write_delivery(frame).await {
            Ok(()) => {
                pending.remove(&request_id);
                self.emit(HarnessEvent::RuntimeRequestResolved { request_id });
                Ok(())
            }
            Err(e) => {
                req.delivery_uncertain = e.uncertain;
                Err(WriteFailure {
                    uncertain: e.uncertain,
                    message: format!(
                        "answer {request_id}: {}; {}",
                        e.message,
                        if e.uncertain {
                            "delivery uncertain; resending is blocked"
                        } else {
                            "not delivered; request remains pending"
                        }
                    ),
                })
            }
        }
    }

    fn emit(&self, ev: HarnessEvent) {
        // The receiver is gone only when the tab is; nothing to report to.
        self.events.emit(ev);
    }
}

// SessionStart SDK callbacks and additionalContext are documented at
// https://code.claude.com/docs/en/agent-sdk/hooks and /docs/en/hooks#sessionstart.
fn session_hooks(snapshots: bool, workspace_context: bool) -> Value {
    let mut hooks = json!({});
    if snapshots {
        hooks["UserPromptSubmit"] =
            json!([{"hookCallbackIds": ["gitterm_turn_start"], "timeout": 60}]);
        hooks["PreToolUse"] = json!([{"hookCallbackIds": ["gitterm_turn_tool"], "timeout": 60}]);
        hooks["Stop"] = json!([{"hookCallbackIds": ["gitterm_turn_stop"], "timeout": 60}]);
    }
    if workspace_context {
        hooks["SessionStart"] =
            json!([{"hookCallbackIds": ["gitterm_workspace_context"], "timeout": 60}]);
    }
    hooks
}

fn workspace_context_response(instructions: Option<&str>, system_workspace: Option<&str>) -> Value {
    use crate::guidelines::{chat_context_paths, workspace_checkpoint};
    let context = instructions
        .and_then(crate::guidelines::workspace_context)
        .map(|text| {
            if instructions.and_then(workspace_checkpoint)
                != system_workspace.and_then(workspace_checkpoint)
                || instructions.and_then(chat_context_paths)
                    != system_workspace.and_then(chat_context_paths)
            {
                format!(
                    "This chat now belongs to the following workspace. This note, including its \
                     checkpoint, replaces the workspace section in the system prompt.\n\n{text}"
                )
            } else {
                text
            }
        });
    context.map_or_else(
        || json!({}),
        |text| {
            json!({
                "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}
            })
        },
    )
}

/// Compatibility entry point: uncorrelated harness commands and events only.
pub async fn run_session_program(
    launch: Launch,
    commands: mpsc::UnboundedReceiver<HarnessCommand>,
    events: mpsc::UnboundedSender<HarnessEvent>,
    close_token: tokio_util::sync::CancellationToken,
    process_id: std::sync::Arc<std::sync::atomic::AtomicU32>,
) {
    run_correlated_session_program(
        launch,
        commands,
        EventSink::Harness(events),
        close_token,
        process_id,
    )
    .await;
}

pub(crate) async fn run_correlated_session_program<C: Into<RuntimeCommand>>(
    launch: Launch,
    mut commands: mpsc::UnboundedReceiver<C>,
    events: EventSink,
    close_token: tokio_util::sync::CancellationToken,
    process_id: std::sync::Arc<std::sync::atomic::AtomicU32>,
) {
    let Launch {
        flags,
        config,
        program,
        environment,
        temporary_dir,
        mut snapshots,
    } = launch;
    let mut fail = async |msg: String| {
        harness_log(&msg);
        events.emit(HarnessEvent::Error(msg));
        reject_queued(&mut commands, &events).await;
        events.emit(HarnessEvent::ProcessExited { code: None });
    };
    if let Err(error) = flags.args(&config) {
        return fail(error).await;
    }
    let remote_guidelines = match config.guidelines_content.as_deref() {
        Some(text) => match RemoteGuidelinesFile::create(&temporary_dir, text) {
            Ok(file) => Some(file),
            Err(error) => return fail(error).await,
        },
        None => None,
    };
    let guidelines_file = remote_guidelines
        .as_ref()
        .map(|file| file.path())
        .or(config.guidelines_file.as_deref());
    let mut workspace_instructions = match guidelines_file {
        Some(path) => match std::fs::read_to_string(path) {
            // Kept whole: each SessionStart rebuilds the checkpoint status
            // and fresh-read instruction from disk (TRU-237/TRU-259).
            Ok(text) => crate::guidelines::workspace_checkpoint(&text)
                .is_some()
                .then(|| std::sync::Arc::<str>::from(text)),
            Err(error) => {
                return fail(format!(
                    "cannot read chat instructions {}: {error}",
                    path.display()
                ))
                .await
            }
        },
        None => None,
    };
    // Claude retains this workspace section in its system prompt across
    // /clear; a moved chat's callback must explicitly supersede it.
    let system_workspace = workspace_instructions.clone();
    let args = match flags.args_with_guidelines_file(&config, guidelines_file) {
        Ok(args) => args,
        Err(error) => return fail(error).await,
    };
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .current_dir(&config.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .envs(environment);

    harness_log(&format!(
        "spawn: {} {} (cwd {})",
        program.display(),
        args.join(" "),
        config.cwd.display()
    ));
    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return fail(format!(
                "failed to start {} in {}: {e}",
                program.display(),
                config.cwd.display()
            ))
            .await;
        }
    };
    let pid = child.id().unwrap_or(0);
    let (Some(stdout), Some(stderr), Some(stdin)) =
        (child.stdout.take(), child.stderr.take(), child.stdin.take())
    else {
        return fail("claude child is missing a stdio pipe".to_string()).await;
    };
    process_id.store(pid, std::sync::atomic::Ordering::Relaxed);
    let wire = config
        .wire_log_dir
        .as_deref()
        .and_then(|dir| match WireLog::open(dir, pid) {
            Ok(w) => Some(w),
            Err(e) => {
                harness_log(&e);
                None
            }
        });

    let stderr_tail = std::sync::Arc::new(std::sync::Mutex::new(VecDeque::new()));
    {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        harness_log(&format!("stderr[{pid}]: {line}"));
                        if let Ok(mut t) = tail.lock() {
                            if t.len() == STDERR_TAIL_LINES {
                                t.pop_front();
                            }
                            t.push_back(line);
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        harness_log(&format!("stderr[{pid}] read failed: {e}"));
                        break;
                    }
                }
            }
        });
    }

    let mut io = SessionIo {
        stdin: Some(stdin),
        wire,
        events,
    };
    let mut parser = ClaudeFrameParser::new();
    let mut setting_receipts = HashMap::new();
    let mut answered_plan = None;
    let mut pending: HashMap<String, PendingRequest> = HashMap::new();
    // Keep IDs after every resolution/cancellation, until this process exits.
    let mut seen_request_ids = HashSet::new();
    let mut next_id: u64 = 0;
    let mut new_request_id = || {
        next_id += 1;
        format!("gitterm_{pid}_{next_id}")
    };
    let mut interrupt_requested = false;
    // Between `system/init` and `result`. A message sent mid-turn must not
    // clear an interrupt that turn is still answering.
    let mut in_turn = false;
    let mut snapshot_hooks_applied = false;
    let mut session_start_applied = false;
    let mut clear_deadline = None;
    let mut fresh_context: Option<(String, Option<String>)> = None;
    let mut fresh_hook_result: Option<Result<String, String>> = None;

    // Handshake. Its reply becomes `Ready`. Register SessionStart even
    // without a workspace note: this chat can move into a work workspace.
    let init_id = new_request_id();
    parser.register_host_request(
        init_id.clone(),
        HostRequest::Initialize {
            resume: config.resume.clone(),
        },
    );
    if let Err(e) = io
        .write(control_request_frame(
            &init_id,
            json!({"subtype": "initialize", "hooks": session_hooks(
                config.snapshot_facts_dir.is_some(), true
            )}),
        ))
        .await
    {
        io.emit(HarnessEvent::Error(e));
    }

    let mut lines = BufReader::new(stdout).lines();
    let mut shutting_down = false;
    let mut closing_tab = false;
    let mut shutdown_deadline: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(e) => {
                        io.emit(HarnessEvent::Error(format!("read claude stdout: {e}")));
                        break;
                    }
                };
                if let Some(wire) = io.wire.as_mut() {
                    if let Err(e) = writeln!(wire.stdout, "{line}") {
                        harness_log(&format!("wire log write failed: {e}"));
                    }
                }
                let was_busy = parser.background_busy();
                let frames = parser.parse_line_with_interrupt(&line, interrupt_requested);
                if was_busy != parser.background_busy() {
                    io.emit(HarnessEvent::ClaudeBackgroundBusy(parser.background_busy()));
                }
                for frame in frames {
                    match frame {
                        ParsedFrame::Event(ev) => {
                            let ev = match ev {
                                HarnessEvent::TurnStarted { session_id, model } => {
                                    if let Some(id) = &session_id { snapshots.bind(id).await; }
                                    in_turn = true;
                                    HarnessEvent::TurnStarted { session_id, model }
                                }
                                HarnessEvent::TurnCompleted {
                                    status,
                                    usage,
                                    cost_usd,
                                    rate_limit,
                                } => {
                                    answered_plan = None;
                                    // A queued hook's deadline may already be running.
                                    // Leave room for its bounded baseline capture.
                                    if tokio::time::timeout(Duration::from_secs(5), snapshots.finish()).await.is_err() {
                                        snapshots.discard_turn();
                                        io.emit(HarnessEvent::Error("Turn snapshot publication timed out; history may be incomplete".into()));
                                    }
                                    in_turn = false;
                                    interrupt_requested = false;
                                    // A request still open when its turn ends is moot.
                                    for (request_id, _) in pending.drain() {
                                        io.emit(HarnessEvent::RuntimeRequestResolved { request_id });
                                    }
                                    HarnessEvent::TurnCompleted {
                                        status,
                                        usage,
                                        cost_usd,
                                        rate_limit,
                                    }
                                }
                                HarnessEvent::Error(msg) => {
                                    harness_log(&format!("error: {msg}"));
                                    HarnessEvent::Error(msg)
                                }
                                other => other,
                            };
                            if let (HarnessEvent::TurnCompleted { status, .. }, Some((_, old_session))) =
                                (&ev, fresh_context.as_ref().filter(|(_, old)| old.is_some() || fresh_hook_result.is_some()))
                            {
                                let clearing = old_session.is_some();
                                clear_deadline = None;
                                let result = fresh_hook_result.take().unwrap_or_else(|| {
                                    Err("Claude finished /clear without requesting SessionStart context".into())
                                });
                                let result = if clearing && *status != crate::chat::types::TurnStatus::Completed {
                                    Err(format!("Claude did not finish /clear: {status:?}"))
                                } else {
                                    result
                                };
                                fresh_context = None;
                                let (session_id, error) = match result {
                                    Ok(session) => (Some(session), None),
                                    Err(error) => (None, Some(error)),
                                };
                                io.emit(HarnessEvent::FreshStartContextWritten { session_id, error, clear_rejected: false });
                                if clearing {
                                    continue;
                                }
                            }
                            snapshots.observe(&ev);
                            io.emit(ev);
                        }
                        ParsedFrame::WorkspaceContext { request_id, session_id, source } => {
                            let mut response = workspace_context_response(workspace_instructions.as_deref(), system_workspace.as_deref());
                            let carry = fresh_context.as_ref().filter(|(_, old)| match old {
                                Some(old) => source.as_deref() == Some("clear") && session_id.as_ref().is_some_and(|id| id != old),
                                None => source.as_deref() == Some("resume") && session_id.as_ref() == config.resume.as_ref(),
                            });
                            if let Some((context, _)) = carry {
                                let text = response["hookSpecificOutput"]["additionalContext"]
                                    .as_str().unwrap_or_default();
                                response = json!({"hookSpecificOutput": {
                                    "hookEventName": "SessionStart",
                                    "additionalContext": format!("{text}\n\n{context}"),
                                }});
                            }
                            let result = io.write(control_response_frame(ControlResponseBody::Success {
                                request_id, response,
                            })).await;
                            if carry.is_some() {
                                fresh_hook_result = Some(match &result {
                                    Ok(()) => session_id.ok_or_else(|| "SessionStart did not identify the Claude session".into()),
                                    Err(error) => Err(error.clone()),
                                });
                            }
                            if let Err(error) = result {
                                io.emit(HarnessEvent::Error(error));
                            }
                        }
                        ParsedFrame::SnapshotBoundary { request_id, session_id, hook } => {
                            if snapshot_hooks_applied {
                                let capture = async {
                                    snapshots.bind(&session_id).await;
                                    if hook == SnapshotHook::Tool { snapshots.invalidate_end(); }
                                    snapshots.begin().await;
                                    if hook == SnapshotHook::Stop { snapshots.capture_end().await; }
                                };
                                // Leave headroom under the registered SDK callback timeout.
                                let result = tokio::select! {
                                    _ = close_token.cancelled() => Err("snapshot chat closed".to_string()),
                                    result = tokio::time::timeout(Duration::from_secs(45), capture) => result.map_err(|_| "snapshot callback timed out; turn history is incomplete".to_string()),
                                };
                                if let Err(e) = result {
                                    snapshots.invalidate_end();
                                    // Do not put cleanup/GC ahead of the callback reply
                                    // or Shutdown. Sweep after the child is reaped.
                                    if close_token.is_cancelled() { snapshots.discard_turn(); }
                                    else { io.emit(HarnessEvent::Error(e)); }
                                }
                            }
                            in_turn = true;
                            if let Err(e) = io.write(control_response_frame(ControlResponseBody::Success {
                                request_id, response: json!({}),
                            })).await {
                                io.emit(HarnessEvent::Error(e));
                            }
                        }
                        ParsedFrame::PermissionRequest { request_id, tool_use_id, input, event } => {
                            harness_log(&format!(
                                "runtime request {request_id}: {}",
                                trim_for_log(&serde_json::to_string(&event).unwrap_or_default(), 300)
                            ));
                            if let HarnessEvent::RuntimeRequest { kind, .. } = &event {
                                match record_pending(&mut pending, &mut seen_request_ids, request_id, tool_use_id, input, kind.clone()) {
                                    Ok(()) => io.emit(event),
                                    Err(e) => io.emit(HarnessEvent::Error(e)),
                                }
                            } else {
                                io.emit(HarnessEvent::Error(format!("invalid Claude permission request event {request_id}")));
                            }
                        }
                        ParsedFrame::ControlRequest { request_id, subtype } => {
                            if let Err(e) = answer_unhandled_control(&mut io, &request_id, &subtype).await {
                                io.emit(HarnessEvent::Error(e));
                            }
                        }
                        ParsedFrame::ControlCancel { request_id } => {
                            if pending.remove(&request_id).is_some() {
                                harness_log(&format!("CLI withdrew request {request_id}"));
                                io.emit(HarnessEvent::RuntimeRequestResolved { request_id });
                            } else if answered_plan.as_ref().is_some_and(|(answered, _)| answered == &request_id) {
                                let (_, correlation) = answered_plan.take().expect("matching exit-plan answer");
                                io.events.outcome(Some(correlation), DeliveryOutcome::Rejected("Claude withdrew the plan approval".into()));
                            }
                        }
                        ParsedFrame::HostRequestDone { request_id, request, result } => {
                            let correlation = setting_receipts.remove(&request_id);
                            harness_log(&format!(
                                "{request:?} ({request_id}) -> {}",
                                match &result {
                                    // get_settings carries the user's whole
                                    // settings (env, tokens); never log it.
                                    Ok(_) if matches!(request, HostRequest::ConfirmEffort(_)) => {
                                        "ok (settings not logged)".to_string()
                                    }
                                    Ok(v) => format!("ok {}", trim_for_log(&v.to_string(), 160)),
                                    Err(e) => format!("error {e}"),
                                }
                            ));
                            if let (HostRequest::Initialize { .. }, Ok(body)) = (&request, &result) {
                                session_start_applied = body["hooks_applied"] == true;
                                snapshot_hooks_applied = config.snapshot_facts_dir.is_some()
                                    && session_start_applied;
                                if workspace_instructions.is_some() && body["hooks_applied"] != true {
                                    io.emit(HarnessEvent::Error("Workspace context reinjection unavailable: Claude did not register SessionStart hooks".into()));
                                }
                                if config.snapshot_facts_dir.is_some() && !snapshot_hooks_applied {
                                    io.emit(HarnessEvent::Error("Turn snapshots unavailable: Claude did not register synchronous snapshot hooks".into()));
                                }
                            }
                            // An accepted effort change is confirmed by
                            // reading the session's settings back.
                            if let (HostRequest::SetEffort(effort), Ok(_)) = (&request, &result) {
                                let id = new_request_id();
                                parser.register_host_request(id.clone(), HostRequest::ConfirmEffort(effort.clone()));
                                if let Err(e) = io
                                    .write(control_request_frame(&id, json!({"subtype": "get_settings"})))
                                    .await
                                {
                                    harness_log(&e);
                                    io.events.outcome(correlation, DeliveryOutcome::Uncertain(e.clone()));
                                    io.emit(HarnessEvent::Error(e));
                                } else if let Some(correlation) = correlation {
                                    setting_receipts.insert(id, correlation);
                                }
                            } else if correlation.is_some() {
                                let outcome = match result {
                                    Err(reason) => DeliveryOutcome::Rejected(reason),
                                    Ok(body) => match request {
                                        HostRequest::ConfirmEffort(requested) => match confirm_effort(&requested, &body) {
                                            HarnessEvent::Error(reason) => DeliveryOutcome::Rejected(reason),
                                            _ => DeliveryOutcome::Written,
                                        },
                                        HostRequest::SetPermissionMode(requested)
                                            if body["mode"].as_str().is_some_and(|mode| mode != requested) => {
                                            DeliveryOutcome::Rejected("Claude reported a different permission mode".into())
                                        }
                                        _ => DeliveryOutcome::Written,
                                    },
                                };
                                io.events.outcome(correlation, outcome);
                            }
                        }
                        ParsedFrame::Unparsed(line) => {
                            harness_log(&format!("non-JSON stdout: {}", trim_for_log(&line, 200)));
                        }
                    }
                }
            }
            cmd = commands.recv(), if !shutting_down => {
                let Some(cmd) = cmd else {
                    // Handle dropped without an explicit Shutdown.
                    shutting_down = true;
                    shutdown_deadline = Some(tokio::time::Instant::now() + SHUTDOWN_GRACE);
                    io.stdin = None;
                    continue;
                };
                let RuntimeCommand { command, correlation, confirm_setting } = cmd.into();
                let writes_stdin = !matches!(&command, HarnessCommand::SetWorkspaceContext(_) | HarnessCommand::Shutdown | HarnessCommand::CloseTab);
                let mut awaiting_setting = None;
                let result = match command {
                    HarnessCommand::SendUserMessage(prompt) => {
                        if fresh_context.as_ref().is_some_and(|(_, old)| old.is_none()) && !session_start_applied {
                            io.emit(HarnessEvent::FreshStartContextWritten {
                                session_id: None,
                                error: Some("Claude could not register the recovery SessionStart hook".into()),
                                clear_rejected: false,
                            });
                            continue;
                        }
                        harness_log(&format!(
                            "user message ({} chars, {} images, id {:?})",
                            prompt.text.len(),
                            prompt.images.len(),
                            prompt.id
                        ));
                        if !in_turn {
                            interrupt_requested = false;
                        }
                        io.write_delivery(user_message_frame(&prompt)).await
                    }
                    HarnessCommand::WithdrawQueuedMessage(message_id) => {
                        let id = new_request_id();
                        harness_log(&format!("cancel_async_message {message_id} ({id})"));
                        parser.register_host_request(id.clone(), HostRequest::WithdrawMessage(message_id.clone()));
                        io.write_delivery(control_request_frame(
                            &id,
                            json!({"subtype": "cancel_async_message", "message_uuid": message_id}),
                        ))
                        .await
                    }
                    HarnessCommand::Answer { request_id, decision } => {
                        let plan_answer = correlation.filter(|_| {
                            matches!(&decision, RuntimeDecision::Allow { .. })
                                && pending.get(&request_id).is_some_and(|request| {
                                    matches!(&request.kind, RuntimeRequestKind::Permission { tool_name, .. } if tool_name == "ExitPlanMode")
                                })
                        }).map(|correlation| (request_id.clone(), correlation));
                        let result = io.answer(&mut pending, request_id, decision).await;
                        if result.is_ok() && plan_answer.is_some() {
                            answered_plan = plan_answer;
                        }
                        result
                    }
                    HarnessCommand::Interrupt => {
                        let id = new_request_id();
                        harness_log(&format!("interrupt ({id})"));
                        parser.register_host_request(id.clone(), HostRequest::Interrupt);
                        interrupt_requested = true;
                        io.write_delivery(control_request_frame(&id, json!({"subtype": "interrupt"}))).await
                    }
                    HarnessCommand::SetPermissionMode(mode) => {
                        let id = new_request_id();
                        harness_log(&format!("set_permission_mode {mode:?} ({id})"));
                        parser.register_host_request(id.clone(), HostRequest::SetPermissionMode(mode.clone()));
                        awaiting_setting = Some(id.clone());
                        io.write_delivery(control_request_frame(
                            &id,
                            json!({"subtype": "set_permission_mode", "mode": mode}),
                        ))
                        .await
                    }
                    HarnessCommand::SetModel(model) => {
                        let id = new_request_id();
                        harness_log(&format!("set_model {model:?} ({id})"));
                        parser.register_host_request(id.clone(), HostRequest::SetModel(model.clone()));
                        awaiting_setting = Some(id.clone());
                        io.write_delivery(control_request_frame(
                            &id,
                            json!({"subtype": "set_model", "model": model}),
                        ))
                        .await
                    }
                    HarnessCommand::SetEffort(effort) => {
                        let id = new_request_id();
                        harness_log(&format!("apply_flag_settings effortLevel={effort:?} ({id})"));
                        parser.register_host_request(id.clone(), HostRequest::SetEffort(effort.clone()));
                        awaiting_setting = Some(id.clone());
                        io.write_delivery(control_request_frame(
                            &id,
                            json!({"subtype": "apply_flag_settings", "settings": {"effortLevel": effort}}),
                        ))
                        .await
                    }
                    HarnessCommand::CarryFreshStart { context, old_session } => {
                        let clearing = old_session.is_some();
                        if clearing && (!session_start_applied || in_turn || !pending.is_empty() || parser.background_busy()) {
                            let error = "Claude is not idle with SessionStart hooks registered";
                            io.emit(HarnessEvent::FreshStartContextWritten {
                                session_id: None, error: Some(error.into()), clear_rejected: true,
                            });
                            continue;
                        }
                        fresh_context = Some((context, old_session));
                        if clearing {
                            clear_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(75));
                            let outcome = io.write_delivery(user_message_frame(&"/clear".into())).await;
                            if let Err(error) = &outcome {
                                fresh_context = None;
                                clear_deadline = None;
                                io.emit(HarnessEvent::FreshStartContextWritten {
                                    session_id: None, error: Some(format!("Could not write /clear: {}", error.message)),
                                    clear_rejected: !error.uncertain,
                                });
                            }
                            outcome
                        } else {
                            Ok(())
                        }
                    }
                    HarnessCommand::FreshStart | HarnessCommand::ResolveFreshStartPrompt { .. } => {
                        Err(WriteFailure::from("Fresh start requires the GitTerm agent".to_owned()))
                    }
                    HarnessCommand::SetWorkspaceContext(context) => {
                        workspace_instructions = context.map(Into::into);
                        Ok(())
                    }
                    HarnessCommand::Shutdown | HarnessCommand::CloseTab => {
                        harness_log(&format!("shutdown requested (pid {pid})"));
                        shutting_down = true;
                        if command == HarnessCommand::CloseTab {
                            closing_tab = true;
                            close_token.cancel();
                        }
                        shutdown_deadline = Some(tokio::time::Instant::now() + SHUTDOWN_GRACE);
                        // Closing stdin tells the CLI to finish and exit.
                        io.stdin = None;
                        Ok(())
                    }
                };
                let outcome = match &result {
                    Ok(()) if writes_stdin => DeliveryOutcome::Written,
                    Ok(()) => DeliveryOutcome::Rejected("command does not write to Claude stdin".into()),
                    Err(error) => error.outcome(),
                };
                if let (true, Some(id), Some(correlation), Ok(())) = (confirm_setting, awaiting_setting, correlation, &result) {
                    setting_receipts.insert(id, correlation);
                } else {
                    io.events.outcome(correlation, outcome);
                }
                if let Err(e) = result {
                    harness_log(&e.message);
                    io.emit(HarnessEvent::Error(e.message));
                }
            }
            _ = tokio::time::sleep_until(clear_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if clear_deadline.is_some() => {
                clear_deadline = None;
                io.emit(HarnessEvent::FreshStartContextWritten {
                    session_id: None, error: Some("Claude did not confirm /clear before the deadline".into()),
                    clear_rejected: false,
                });
            }
            _ = tokio::time::sleep_until(shutdown_deadline.unwrap_or_else(tokio::time::Instant::now)),
                if shutdown_deadline.is_some() => {
                harness_log(&format!("claude {pid} did not exit after stdin closed; killing"));
                if let Err(e) = child.start_kill() {
                    harness_log(&format!("kill claude {pid}: {e}"));
                }
                break;
            }
        }
    }

    reject_queued(&mut commands, &io.events).await;
    let code = match child.wait().await {
        Ok(status) => status.code(),
        Err(e) => {
            harness_log(&format!("wait for claude {pid}: {e}"));
            None
        }
    };
    harness_log(&format!("claude {pid} exited with {code:?}"));
    process_id.store(0, std::sync::atomic::Ordering::Relaxed);
    if !shutting_down && code != Some(0) {
        let tail = stderr_tail
            .lock()
            .map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        io.emit(HarnessEvent::Error(if tail.is_empty() {
            format!("claude exited unexpectedly (code {code:?})")
        } else {
            format!("claude exited unexpectedly (code {code:?}):\n{tail}")
        }));
    }
    for (request_id, _) in pending.drain() {
        io.emit(HarnessEvent::RuntimeRequestResolved { request_id });
    }
    if !closing_tab {
        io.emit(HarnessEvent::ProcessExited { code });
    }
    snapshots.finish().await;
    if close_token.is_cancelled() {
        snapshots.close().await;
    }
    // Registered Close waits for the recorder as well as child reap.
    if closing_tab {
        io.emit(HarnessEvent::ProcessExited { code });
    }
}

/// Answer a CLI control request GitTerm has no handler for, the way the SDK
/// does when the matching callback is not configured.
async fn answer_unhandled_control(
    io: &mut SessionIo,
    request_id: &str,
    subtype: &str,
) -> Result<(), String> {
    if SDK_UNANSWERED_SUBTYPES.contains(&subtype) {
        harness_log(&format!(
            "leaving {subtype} {request_id} unanswered, as the SDK does"
        ));
        return Ok(());
    }
    let body = if subtype == "elicitation" {
        ControlResponseBody::Success {
            request_id: request_id.to_string(),
            response: json!({"action": "decline"}),
        }
    } else {
        harness_log(&format!(
            "unsupported control request {subtype} ({request_id})"
        ));
        ControlResponseBody::Error {
            request_id: request_id.to_string(),
            error: format!("Unsupported control request subtype: {subtype}"),
        }
    };
    io.write(control_response_frame(body)).await
}

#[cfg(test)]
#[path = "claude_answer_tests.rs"]
mod answer_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::claude::ClaudeSessionConfig;
    #[test]
    fn remote_guidelines_use_a_temporary_prompt_file() {
        let text = "Guidelines supplied by the desktop.";
        let dir = tempfile::tempdir().unwrap();
        let file = RemoteGuidelinesFile::create(dir.path(), text).unwrap();
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), text);
        let config = ClaudeSessionConfig {
            cwd: PathBuf::from("/tmp"),
            snapshot_facts_dir: None,
            model: None,
            permission_mode: "default".into(),
            effort: None,
            resume: None,
            wire_log_dir: None,
            mcp_servers: Vec::new(),
            chrome: false,
            guidelines_file: None,
            guidelines_content: None,
        };
        let args = config.args_with_guidelines_file(Some(file.path()));
        let at = args
            .iter()
            .position(|arg| arg == "--append-system-prompt-file")
            .unwrap();
        assert_eq!(args[at + 1], file.path().to_string_lossy());
    }

    #[test]
    fn no_hooks_without_context_or_snapshots() {
        assert!(session_hooks(false, false).as_object().unwrap().is_empty());
    }
}
