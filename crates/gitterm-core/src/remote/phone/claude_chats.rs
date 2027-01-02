//! Agent-owned native Claude chats (TRU-152).
//!
//! The agent is the durable host of every chat's `claude` process, the way
//! `sessions.rs` hosts terminal sessions: a `ClaudeChat` stream attaches to
//! a chat, and the stream ending only detaches it. A chat stops when a
//! client sends `Shutdown`, when its process exits, when it has sat idle
//! (no turn running, nothing awaiting the human) with nobody attached for
//! `ChatLimits::idle_timeout`, or with the agent.
//!
//! Every event a chat relays gets the next `seq` (from 1) and goes into a
//! bounded replay buffer, so a client that lost its connection attaches
//! again "after seq N" and misses nothing; when the events after N have
//! been evicted the attach reports a gap and the client reloads the
//! history instead. What is still in force (the session's ready / mode /
//! model / effort, the running turn's start, unanswered runtime requests)
//! is kept outside the buffer and redelivered on every attach, so a prompt
//! raised while nobody was watching can still be answered.

mod fresh_start;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::chat::runtime::{CommandCorrelation, DeliveryOutcome, RuntimeEvent};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::chat::state::{AcknowledgedSettings, ConfirmedEffort};
use crate::chat::transcript_model::pickers::Catalog;
use crate::chat::types::{
    HarnessCommand, HarnessEvent, RuntimeDecision, RuntimeRequestKind, SettingChange,
};
use crate::chats::ClaudeLaunchSettings;
use crate::harness::claude::ClaudeSessionConfig;
pub use crate::harness::remote_chat::{ICED_PROBE_FAILED, ICED_RESUME_BLOCKED, UNCONFIRMED_LAUNCH};
use serde_json::{json, Value};

use super::{phones::PhoneInfo, settings};

#[cfg(feature = "acp-host")]
mod acp_journal;

#[cfg(feature = "acp-host")]
pub fn sweep_acp_journals(root: &std::path::Path) -> Result<(), String> {
    acp_journal::sweep(root)
}

/// Replay buffer bounds per chat. A long turn streams a few thousand
/// events (text deltas dominate), so 8192 covers a turn or several; the
/// byte cap bounds a chat whose events are large (a Write tool call
/// carrying a whole file). Whichever bound is reached first evicts.
pub const DEFAULT_BUFFER_MAX_EVENTS: usize = 8192;
pub const DEFAULT_BUFFER_MAX_BYTES: usize = 8 * 1024 * 1024;
/// How long a chat may sit idle with nobody attached before the agent
/// stops it.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
/// Live fan-out depth per chat. A stream that falls further behind
/// catches up from the replay buffer.
const LIVE_CAPACITY: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatLimits {
    pub buffer_max_events: usize,
    pub buffer_max_bytes: usize,
    pub idle_timeout: Duration,
}

impl Default for ChatLimits {
    fn default() -> Self {
        Self {
            buffer_max_events: DEFAULT_BUFFER_MAX_EVENTS,
            buffer_max_bytes: DEFAULT_BUFFER_MAX_BYTES,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

/// One relayed event: its place in the chat and its JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct SeqEvent {
    pub seq: u64,
    pub json: Arc<str>,
    /// `ProcessExited`: the last event a chat relays.
    pub exited: bool,
    pub(super) phone_json: Option<Arc<str>>,
    pub(super) fresh_divider: bool,
    pub(super) settings: Option<Arc<ChatSettings>>,
    pub(super) plan_exit: bool,
    pub checkout: Option<crate::chat::types::CheckoutContext>,
}

impl SeqEvent {
    /// A client that did not ask for fresh start controls gets the divider as
    /// the ordinary conversation reset it already knows.
    pub fn desktop_json(&self, fresh_start: bool) -> &str {
        match &self.phone_json {
            Some(reset) if self.fresh_divider && !fresh_start => reset,
            _ => &self.json,
        }
    }

    fn bytes(&self) -> usize {
        self.json.len()
            + self.phone_json.as_ref().map_or(0, |json| json.len())
            + self.checkout.as_ref().map_or(0, |context| {
                context
                    .checkout
                    .as_ref()
                    .map_or(0, |path| path.as_os_str().len())
                    + context.branch.as_ref().map_or(0, String::len)
                    + context.label.as_ref().map_or(0, String::len)
            })
    }
}

/// The events after the requested seq are no longer buffered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap;

/// The most recent events of a chat, bounded by count and by bytes of
/// JSON. The newest event always stays, even when it alone is over the
/// byte bound.
pub struct EventBuffer {
    events: VecDeque<SeqEvent>,
    bytes: usize,
    max_events: usize,
    max_bytes: usize,
    /// The highest seq evicted so far (0: none yet).
    evicted_through: u64,
}

impl EventBuffer {
    pub fn new(max_events: usize, max_bytes: usize) -> Self {
        Self {
            events: VecDeque::new(),
            bytes: 0,
            max_events: max_events.max(1),
            max_bytes,
            evicted_through: 0,
        }
    }

    pub fn push(&mut self, event: SeqEvent) {
        self.push_with_eviction(event, |_| {});
    }

    fn push_with_eviction(&mut self, event: SeqEvent, mut evicted: impl FnMut(SeqEvent)) {
        self.bytes += event.bytes();
        self.events.push_back(event);
        while self.events.len() > 1
            && (self.events.len() > self.max_events || self.bytes > self.max_bytes)
        {
            let Some(old) = self.events.pop_front() else {
                break;
            };
            self.bytes -= old.bytes();
            self.evicted_through = old.seq;
            evicted(old);
        }
    }

    /// Every buffered event after `after_seq`, in order, or `Gap` when one
    /// of them has already been evicted.
    pub fn after(&self, after_seq: u64) -> Result<Vec<SeqEvent>, Gap> {
        if after_seq < self.evicted_through {
            return Err(Gap);
        }
        Ok(self
            .events
            .iter()
            .filter(|event| event.seq > after_seq)
            .cloned()
            .collect())
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// The process behind a chat. `ClaudeSession` in the agent; a fake in
/// tests.
pub trait ChatProcess: Send + Sync {
    fn has_started(&self) -> bool {
        true
    }
    fn start(&self) {}
    fn set_launch_allowed(&self, _allowed: bool, _without_tools: bool) {}
    fn set_snapshots(&self, _snapshots: crate::harness::claude::ClaudeSnapshots) {}
    fn send(&self, command: HarnessCommand) -> Result<(), String>;
    fn close_tab(&self) -> Result<(), String> {
        self.send(HarnessCommand::Shutdown)
    }
    fn send_answer(
        &self,
        command: HarnessCommand,
        correlation: CommandCorrelation,
    ) -> Result<(), String>;
}

/// Starts a chat's process; its events arrive on the receiver and end
/// with `ProcessExited`.
pub type ChatSpawner = Arc<
    dyn Fn(ClaudeSessionConfig) -> (Box<dyn ChatProcess>, mpsc::UnboundedReceiver<RuntimeEvent>)
        + Send
        + Sync,
>;

type ClaudeLaunchDocuments = dyn Fn(&ChatMetadata) -> Option<String> + Send + Sync;

#[cfg(feature = "acp-host")]
pub type AcpChatSpawner =
    Box<dyn FnOnce(bool) -> (Box<dyn ChatProcess>, mpsc::UnboundedReceiver<RuntimeEvent>) + Send>;

enum LazyLaunch {
    Claude(Box<ClaudeSessionConfig>, ChatSpawner),
    #[cfg(feature = "acp-host")]
    Acp(AcpChatSpawner, bool),
}

impl LazyLaunch {
    fn without_tools(&mut self) {
        match self {
            Self::Claude(config, _) => config.mcp_servers.clear(),
            #[cfg(feature = "acp-host")]
            Self::Acp(_, tools) => *tools = false,
        }
    }

    fn spawn(
        self,
        durable: bool,
    ) -> Result<(Box<dyn ChatProcess>, mpsc::UnboundedReceiver<RuntimeEvent>), String> {
        match self {
            Self::Claude(mut config, spawn) => {
                config.cwd = match std::fs::canonicalize(&config.cwd) {
                    Ok(cwd) if cwd.is_dir() && (!durable || cwd == config.cwd) => cwd,
                    result => {
                        let detail = match result {
                            Ok(cwd) if cwd.is_dir() => "canonical checkout has moved".into(),
                            Ok(_) => "not a directory".into(),
                            Err(error) => error.to_string(),
                        };
                        return Err(format!("resume chat in {}: {detail}", config.cwd.display()));
                    }
                };
                Ok(spawn(*config))
            }
            #[cfg(feature = "acp-host")]
            Self::Acp(spawn, tools) => Ok(spawn(tools)),
        }
    }
}

/// Wall-clock source for activity times and the idle reap; injectable so
/// tests can move time.
pub type ChatClock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Host identity and lifecycle policy. Remote callers never supply this policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatMetadata {
    pub workspace: String,
    pub session_uid: String,
    pub persist: bool,
}

struct LazyProcess {
    allowed: std::sync::atomic::AtomicBool,
    requested: std::sync::atomic::AtomicBool,
    draining: std::sync::atomic::AtomicBool,
    durable: bool,
    queued: Mutex<VecDeque<(HarnessCommand, Option<CommandCorrelation>)>>,
    output: mpsc::UnboundedSender<RuntimeEvent>,
    inner: Mutex<Option<Box<dyn ChatProcess>>>,
    launch: Mutex<Option<LazyLaunch>>,
}
impl ChatProcess for LazyProcess {
    fn has_started(&self) -> bool {
        self.inner.lock().expect("lazy process poisoned").is_some()
    }

    fn start(&self) {
        self.requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut inner = self.inner.lock().expect("lazy process poisoned");
        if inner.is_none() && self.allowed.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(launch) = self.launch.lock().expect("lazy launch poisoned").take() {
                let output = self.output.clone();
                let (process, mut events) = match launch.spawn(self.durable) {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = output.send(RuntimeEvent::Harness(HarnessEvent::Error(error)));
                        let _ = output.send(RuntimeEvent::Harness(HarnessEvent::ProcessExited {
                            code: None,
                        }));
                        return;
                    }
                };
                *inner = Some(process);
                tokio::spawn(async move {
                    while let Some(event) = events.recv().await {
                        if output.send(event).is_err() {
                            break;
                        }
                    }
                });
            }
        }
    }
    fn send(&self, command: HarnessCommand) -> Result<(), String> {
        self.send_queued(command, None)
    }
    fn close_tab(&self) -> Result<(), String> {
        self.send_queued(HarnessCommand::CloseTab, None)
    }
    fn send_answer(
        &self,
        command: HarnessCommand,
        correlation: CommandCorrelation,
    ) -> Result<(), String> {
        self.send_queued(command, Some(correlation))
    }
    fn set_snapshots(&self, snapshots: crate::harness::claude::ClaudeSnapshots) {
        if let Some(LazyLaunch::Claude(config, _)) =
            self.launch.lock().expect("lazy launch poisoned").as_mut()
        {
            config.snapshot_facts_dir = Some(snapshots);
        }
    }

    fn set_launch_allowed(&self, allowed: bool, without_tools: bool) {
        {
            let inner = self.inner.lock().expect("lazy process poisoned");
            if inner.is_some() {
                return;
            } // A running chat is fenced by the MCP proxy.
            if without_tools {
                if let Some(launch) = self.launch.lock().expect("lazy launch poisoned").as_mut() {
                    launch.without_tools();
                }
            }
            self.allowed
                .store(allowed, std::sync::atomic::Ordering::SeqCst);
            self.draining
                .store(allowed, std::sync::atomic::Ordering::SeqCst);
        }
        if allowed {
            if self.requested.load(std::sync::atomic::Ordering::SeqCst) {
                self.start();
            }
            let inner = self.inner.lock().expect("lazy process poisoned");
            let queued: Vec<_> = self
                .queued
                .lock()
                .expect("lazy commands poisoned")
                .drain(..)
                .collect();
            for (command, correlation) in queued {
                let result = match inner.as_ref() {
                    Some(process) => match correlation {
                        Some(id) => process.send_answer(command, id),
                        None => process.send(command),
                    },
                    None => Err("chat has no process".into()),
                };
                if let Err(error) = result {
                    let event = match correlation {
                        Some(correlation) => RuntimeEvent::CommandOutcome {
                            correlation,
                            outcome: DeliveryOutcome::Rejected(error),
                        },
                        None => RuntimeEvent::Harness(HarnessEvent::Error(error)),
                    };
                    let _ = self.output.send(event);
                }
            }
            self.draining
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}
impl LazyProcess {
    fn pending(
        launch: LazyLaunch,
        allowed: bool,
        durable: bool,
    ) -> (Box<dyn ChatProcess>, mpsc::UnboundedReceiver<RuntimeEvent>) {
        let (output, events) = mpsc::unbounded_channel();
        let process = Self {
            allowed: std::sync::atomic::AtomicBool::new(allowed),
            requested: Default::default(),
            draining: Default::default(),
            durable,
            queued: Mutex::default(),
            output,
            inner: Mutex::new(None),
            launch: Mutex::new(Some(launch)),
        };
        (Box::new(process), events)
    }

    fn send_queued(
        &self,
        command: HarnessCommand,
        correlation: Option<CommandCorrelation>,
    ) -> Result<(), String> {
        if matches!(command, HarnessCommand::Shutdown | HarnessCommand::CloseTab) {
            let inner = self.inner.lock().expect("lazy process poisoned");
            if inner.is_none() {
                self.launch.lock().expect("lazy launch poisoned").take();
                self.queued.lock().expect("lazy commands poisoned").clear();
                let _ = self
                    .output
                    .send(RuntimeEvent::Harness(HarnessEvent::ProcessExited {
                        code: None,
                    }));
                return Ok(());
            }
            if command == HarnessCommand::CloseTab {
                return inner
                    .as_ref()
                    .expect("running process checked above")
                    .close_tab();
            }
        }
        if self.durable
            && !matches!(
                command,
                HarnessCommand::SendUserMessage(_)
                    | HarnessCommand::SetModel(_)
                    | HarnessCommand::SetEffort(_)
                    | HarnessCommand::SetPermissionMode(_)
                    | HarnessCommand::CarryFreshStart {
                        old_session: None,
                        ..
                    }
            )
            && !self.requested.load(Ordering::SeqCst)
        {
            return Err("Claude has no active runtime; send a message to continue".into());
        }
        self.start();
        let inner = self.inner.lock().expect("lazy process poisoned");
        if !self.allowed.load(std::sync::atomic::Ordering::SeqCst)
            || self.draining.load(std::sync::atomic::Ordering::SeqCst)
        {
            self.queued
                .lock()
                .expect("lazy commands poisoned")
                .push_back((command, correlation));
            return Ok(());
        }
        let process = inner.as_ref().ok_or("chat has no process")?;
        match correlation {
            Some(correlation) => process.send_answer(command, correlation),
            None => process.send(command),
        }
    }
}

/// What a chat is doing, for `ListClaudeChats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatActivity {
    Idle,
    TurnRunning,
    AwaitingInput,
}

#[derive(Clone, Copy)]
pub enum DeliveryAdmission {
    IdleOnly,
    DuringTurn,
}

impl DeliveryAdmission {
    pub fn allows(self, activity: ChatActivity) -> bool {
        matches!(activity, ChatActivity::Idle)
            || matches!(
                (self, activity),
                (Self::DuringTurn, ChatActivity::TurnRunning)
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatInfo {
    pub chat_id: String,
    pub claude_session_id: Option<String>,
    pub is_acp: bool,
    pub cwd: String,
    pub workspace: String,
    pub session_uid: String,
    pub activity: ChatActivity,
    pub created_unix_secs: u64,
    pub last_activity_unix_secs: u64,
    pub attached_clients: u32,
}

impl ChatInfo {
    pub(super) fn phone_claude_session_id(&self) -> Option<&str> {
        if self.is_acp {
            None
        } else {
            self.claude_session_id.as_deref()
        }
    }
}

/// What a stream learns first about the chat it attached to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatOpened {
    pub chat_id: String,
    /// Joined a chat that was already running.
    pub attached: bool,
    pub claude_session_id: Option<String>,
    pub head_seq: u64,
    pub gap: bool,
    pub runtime_generation: Option<String>,
    pub read_only_reason: Option<String>,
}

/// Events still in force, kept outside the replay buffer.
#[derive(Default)]
struct Standing {
    ready: Option<SeqEvent>,
    permission_mode: Option<SeqEvent>,
    model: Option<SeqEvent>,
    effort: Option<SeqEvent>,
    turn: Option<SeqEvent>,
    /// Unanswered runtime requests by request id, oldest first.
    requests: Vec<(String, SeqEvent)>,
}

impl Standing {
    /// The standing events at or before `through`, oldest first: the ones
    /// a stream positioned at `through` would not get from the replay.
    fn through(&self, through: u64) -> Vec<SeqEvent> {
        let mut events: Vec<SeqEvent> = [
            &self.ready,
            &self.permission_mode,
            &self.model,
            &self.effort,
            &self.turn,
        ]
        .into_iter()
        .flatten()
        .chain(self.requests.iter().map(|(_, event)| event))
        .filter(|event| event.seq <= through)
        .cloned()
        .collect();
        events.sort_by_key(|event| event.seq);
        events
    }
}

type QueuedDelivery = (
    crate::chat::types::UserPrompt,
    oneshot::Sender<DeliveryOutcome>,
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnAdmission {
    User,
    Delivery(CommandCorrelation),
}

type ActivityObserver = Arc<dyn Fn(ChatActivity, ChatActivity) + Send + Sync>;

struct ChatState {
    activity_observer: Option<ActivityObserver>,
    published_activity: ChatActivity,
    claude_session_id: Option<String>,
    head_seq: u64,
    checkout: Option<crate::chat::types::CheckoutContext>,
    buffer: EventBuffer,
    standing: Standing,
    /// Reservations block duplicates until resolution; rejected writes release them.
    answers: HashMap<CommandCorrelation, String>,
    next_answer: u64,
    attached: u32,
    last_activity: SystemTime,
    exited: bool,
    /// The idle reap asked the process to stop.
    stopping: bool,
    rebinding: bool,
    admission: Option<TurnAdmission>,
    // Idle-only notifications can wait behind the active turn while worker results go through.
    deliveries: VecDeque<QueuedDelivery>,
    turn_deliveries: VecDeque<QueuedDelivery>,
    receipts: HashMap<CommandCorrelation, oneshot::Sender<DeliveryOutcome>>,
    settings: Option<Arc<ChatSettings>>,
    setting_control: Option<SettingControl>,
    before_plan: Option<String>,
    plan_exit: Option<PlanExit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChatSettings {
    launch: ClaudeLaunchSettings,
    applied: AcknowledgedSettings,
    models: Arc<[Value]>,
}

impl ChatSettings {
    fn from_config(config: &ClaudeSessionConfig) -> Self {
        Self {
            launch: ClaudeLaunchSettings {
                model: config.model.clone(),
                effort: config.effort.clone(),
                permission_mode: config.permission_mode.clone(),
            },
            applied: Default::default(),
            models: Arc::default(),
        }
    }

    fn catalog(&self) -> Catalog {
        let shown = AcknowledgedSettings {
            model: self
                .applied
                .model
                .clone()
                .or_else(|| self.launch.model.clone())
                .or_else(|| Some("default".into())),
            mode: self
                .applied
                .mode
                .clone()
                .or_else(|| Some(self.launch.permission_mode.clone())),
            effort: self.applied.effort.clone().or_else(|| {
                Some(ConfirmedEffort {
                    effort: self.launch.effort.clone(),
                    applied: None,
                })
            }),
        };
        Catalog::from_standing(&shown, Some((&self.models, &[])), false, [])
    }

    pub(super) fn phone_view(&self, phone: &PhoneInfo, allow_auto: bool) -> Value {
        let mut view = settings::live_options(self.catalog(), phone, allow_auto);
        view["launch"] = json!(self.launch);
        view["model"] = json!(self.applied.model);
        view["effort"] = json!(self
            .applied
            .effort
            .as_ref()
            .map(|e| json!({"requested":e.effort,"applied":e.applied})));
        view["permission_mode"] = json!(self.applied.mode);
        view
    }

    fn track(&mut self, event: &HarnessEvent) {
        match event {
            HarnessEvent::Ready {
                models,
                permission_mode,
                ..
            } => {
                self.models = models.clone().into();
                if let Some(mode) = permission_mode {
                    self.applied.mode = Some(mode.clone());
                }
            }
            HarnessEvent::PermissionModeChanged(mode) => self.applied.mode = Some(mode.clone()),
            HarnessEvent::ModelChanged(model)
            | HarnessEvent::TurnStarted {
                model: Some(model), ..
            } => {
                self.applied.model = Some(model.clone());
            }
            HarnessEvent::EffortChanged { effort, applied } => {
                self.applied.effort = Some(ConfirmedEffort {
                    effort: effort.clone(),
                    applied: applied.clone(),
                })
            }
            _ => {}
        }
    }
}

struct SettingControl {
    correlation: CommandCorrelation,
    reply: Option<oneshot::Sender<DeliveryOutcome>>,
}

pub(super) type PlanModePolicy = Arc<dyn Fn(&str) -> bool + Send + Sync>;

struct PlanExit {
    request_id: String,
    answer: CommandCorrelation,
    before: Option<String>,
    allowed: PlanModePolicy,
    correction: Option<(String, CommandCorrelation)>,
}

impl ChatState {
    fn publish_activity(&mut self) {
        if let Some(observe) = &self.activity_observer {
            let next = if self.exited {
                ChatActivity::Idle
            } else {
                self.activity()
            };
            if next != self.published_activity {
                observe(self.published_activity, next);
                self.published_activity = next;
            }
        }
    }

    fn set_admission(&mut self, admission: Option<TurnAdmission>) {
        self.admission = admission;
        self.publish_activity();
    }

    fn activity(&self) -> ChatActivity {
        if !self.standing.requests.is_empty() {
            ChatActivity::AwaitingInput
        } else if self.standing.turn.is_some() || self.admission.is_some() {
            ChatActivity::TurnRunning
        } else {
            ChatActivity::Idle
        }
    }

    fn track(&mut self, chat_id: &str, event: &HarnessEvent, seq_event: &SeqEvent) {
        match event {
            HarnessEvent::Ready { session_id, .. } => {
                self.learn_session_id(chat_id, session_id.as_deref());
                self.standing.ready = Some(seq_event.clone());
            }
            HarnessEvent::TurnStarted { session_id, .. } => {
                self.learn_session_id(chat_id, session_id.as_deref());
                self.standing.turn = Some(seq_event.clone());
            }
            HarnessEvent::TurnCompleted { .. } => {
                self.admission = None;
                self.standing.turn = None;
                self.standing.requests.clear();
                self.answers.clear();
                if self
                    .plan_exit
                    .as_ref()
                    .is_some_and(|exit| exit.correction.is_none())
                {
                    self.plan_exit = None;
                }
            }
            HarnessEvent::RuntimeRequest { request_id, .. } => {
                self.standing
                    .requests
                    .push((request_id.clone(), seq_event.clone()));
            }
            HarnessEvent::RuntimeRequestResolved { request_id } => {
                self.standing.requests.retain(|(id, _)| id != request_id);
                self.answers.retain(|_, id| id != request_id);
            }
            HarnessEvent::PermissionModeChanged(_) => {
                self.standing.permission_mode = Some(seq_event.clone());
            }
            HarnessEvent::ModelChanged(_) => self.standing.model = Some(seq_event.clone()),
            HarnessEvent::EffortChanged { .. } => self.standing.effort = Some(seq_event.clone()),
            HarnessEvent::ProcessExited { .. } => {
                self.deliveries.append(&mut self.turn_deliveries);
                self.exited = true;
                self.setting_control = None;
                self.plan_exit = None;
                for (_, reply) in self.deliveries.drain(..) {
                    let _ = reply.send(DeliveryOutcome::Rejected(
                        "chat exited before delivery".into(),
                    ));
                }
                for (_, reply) in self.receipts.drain() {
                    let _ = reply.send(DeliveryOutcome::Uncertain(
                        "chat exited before write receipt; do not retry automatically".into(),
                    ));
                }
                self.standing.turn = None;
                self.standing.requests.clear();
                self.answers.clear();
            }
            _ => {}
        }
    }

    fn learn_session_id(&mut self, chat_id: &str, session_id: Option<&str>) {
        let Some(id) = session_id else {
            return;
        };
        if self.claude_session_id.as_deref() != Some(id) {
            eprintln!(
                "[agent] claude_chat {chat_id}: Claude session {id} (was {:?})",
                self.claude_session_id
            );
            self.claude_session_id = Some(id.to_string());
        }
    }
}

type RunUpdate = Arc<HarnessEvent>;

struct ExternalRuns {
    running: HashMap<String, crate::chat::external::RunView>,
    finished: VecDeque<crate::chat::external::RunView>,
    updates: broadcast::Sender<RunUpdate>,
}

impl Default for ExternalRuns {
    fn default() -> Self {
        Self {
            running: HashMap::new(),
            finished: VecDeque::new(),
            updates: broadcast::channel(64).0,
        }
    }
}

impl ExternalRuns {
    fn remember(&mut self, run: &crate::chat::external::RunView) {
        use crate::chat::external::RunState;
        match run.state {
            RunState::Running => {
                self.running.insert(run.key.clone(), run.clone());
            }
            RunState::Finished => {
                self.running.remove(&run.key);
                self.finished.push_back(run.clone());
                if self.finished.len() > 50 {
                    self.finished.pop_front();
                }
            }
        }
    }

    fn snapshot(&self) -> Vec<crate::chat::external::RunView> {
        let mut runs: Vec<_> = self
            .running
            .values()
            .chain(&self.finished)
            .cloned()
            .collect();
        runs.sort_by(|a, b| (a.started_at_ms, &a.key).cmp(&(b.started_at_ms, &b.key)));
        runs
    }
}

/// One agent-owned chat.
pub struct Chat {
    chat_id: String,
    cwd: PathBuf,
    // An anonymous chat may adopt its saved identity without replacing the runtime.
    metadata: OnceLock<ChatMetadata>,
    durable: AtomicBool,
    read_only: Mutex<Option<&'static str>>,
    command_gate: Mutex<()>,
    created: SystemTime,
    process: Box<dyn ChatProcess>,
    state: Mutex<ChatState>,
    live: broadcast::Sender<SeqEvent>,
    removed: tokio::sync::watch::Sender<bool>,
    clock: ChatClock,
    watcher: Watcher,
    acp: bool,
    runtime_generation: Option<String>,
    external_runs: Mutex<Option<ExternalRuns>>,
    fresh_start: Mutex<Option<fresh_start::FreshStart>>,
    fresh_start_view: tokio::sync::watch::Sender<Option<crate::chat::types::FreshStartView>>,
    #[cfg(feature = "acp-host")]
    journal: OnceLock<acp_journal::Journal>,
}

impl Chat {
    /// Replay-only chat owned by a UI host; commands go through PhoneHost::command.
    pub fn external(chat_id: String, cwd: String, session_id: Option<String>) -> Arc<Self> {
        struct HostProcess;
        impl ChatProcess for HostProcess {
            fn send(&self, _: HarnessCommand) -> Result<(), String> {
                Err("use the owning host composer".into())
            }
            fn send_answer(&self, _: HarnessCommand, _: CommandCorrelation) -> Result<(), String> {
                Err("use the owning host permission path".into())
            }
        }
        let now = SystemTime::now();
        let (live, _) = broadcast::channel(LIVE_CAPACITY);
        Arc::new(Self {
            chat_id,
            cwd: cwd.into(),
            metadata: OnceLock::new(),
            durable: AtomicBool::new(false),
            read_only: Mutex::new(None),
            command_gate: Mutex::new(()),
            created: now,
            process: Box::new(HostProcess),
            state: Mutex::new(ChatState {
                activity_observer: None,
                published_activity: ChatActivity::Idle,
                claude_session_id: session_id,
                head_seq: 0,
                checkout: None,
                buffer: EventBuffer::new(DEFAULT_BUFFER_MAX_EVENTS, DEFAULT_BUFFER_MAX_BYTES),
                standing: Standing::default(),
                answers: HashMap::new(),
                next_answer: 1,
                attached: 0,
                last_activity: now,
                exited: false,
                stopping: false,
                rebinding: false,
                admission: None,
                deliveries: VecDeque::new(),
                turn_deliveries: VecDeque::new(),
                receipts: HashMap::new(),
                settings: None,
                setting_control: None,
                before_plan: None,
                plan_exit: None,
            }),
            live,
            removed: tokio::sync::watch::Sender::new(false),
            clock: Arc::new(SystemTime::now),
            watcher: Arc::default(),
            acp: false,
            runtime_generation: None,
            external_runs: Mutex::default(),
            fresh_start: Mutex::default(),
            fresh_start_view: tokio::sync::watch::Sender::new(None),
            #[cfg(feature = "acp-host")]
            journal: OnceLock::new(),
        })
    }

    /// Observe original ingestion only; attachments and history never notify.
    pub fn set_watcher(&self, watcher: Arc<dyn ChatEventWatcher>) {
        let mut slot = self.watcher.lock().expect("chat watcher poisoned");
        assert!(slot.is_none(), "a chat event watcher is already installed");
        *slot = Some(watcher);
    }

    /// Reset imported native history without retaining obsolete live authority.
    pub fn reset_history(&self) {
        let mut state = self.lock();
        state.standing.turn = None;
        state.standing.requests.clear();
        state.answers.clear();
        state.publish_activity();
    }

    pub fn chat_id(&self) -> &str {
        &self.chat_id
    }
    pub fn is_acp(&self) -> bool {
        self.acp
    }

    /// Retire the detached runtime before changing the caller identity in its launch config.
    pub async fn stop_for_rebind(&self) -> Result<bool, String> {
        let mut removed = self.removed.subscribe();
        {
            let _gate = self
                .command_gate
                .lock()
                .expect("chat command gate poisoned");
            let mut state = self.lock();
            if state.attached != 0 {
                return Ok(false);
            }
            if !state.stopping && !state.exited {
                self.process.send(HarnessCommand::Shutdown)?;
                state.stopping = true;
            }
            state.rebinding = true;
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            removed.wait_for(|removed| *removed),
        )
        .await
        .map_err(|_| "timed out waiting for the previous Claude runtime to stop".to_owned())?
        .expect("chat owns removal sender");
        Ok(true)
    }

    pub fn has_reported_ready(&self) -> bool {
        self.lock().standing.ready.is_some()
    }

    pub fn read_only_reason(&self) -> Option<&'static str> {
        *self
            .read_only
            .lock()
            .expect("chat read-only state poisoned")
    }

    pub fn set_legacy_resume_reason(&self, reason: Option<&'static str>) {
        let mut read_only = self
            .read_only
            .lock()
            .expect("chat read-only state poisoned");
        if matches!(*read_only, Some(ICED_RESUME_BLOCKED | ICED_PROBE_FAILED)) {
            *read_only = reason;
        }
    }

    pub fn require_durable_identity(&self) {
        self.durable.store(true, Ordering::Release);
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn workspace(&self) -> &str {
        self.metadata
            .get()
            .map_or("", |metadata| &metadata.workspace)
    }

    pub fn set_snapshots(&self, snapshots: crate::harness::claude::ClaudeSnapshots) {
        self.process.set_snapshots(snapshots);
    }

    pub fn request_launch(&self) {
        if self.read_only_reason().is_none() {
            self.process.start();
        }
    }

    pub fn set_launch_allowed(&self, allowed: bool, without_tools: bool) {
        self.process.set_launch_allowed(allowed, without_tools);
    }

    /// Pass a client's command to the process. Any client may send any
    /// command; `Shutdown` stops the chat for everyone.
    ///
    /// A user message is first recorded in the event stream as
    /// `UserMessageEcho` (TRU-151), so every other attached client, and
    /// any that attaches later and replays it, shows it too. It is
    /// recorded before the process gets it, so the echo always comes ahead
    /// of the message's lifecycle events and the turn it starts.
    pub fn send(&self, command: HarnessCommand) -> Result<(), String> {
        self.send_inner(command, None, None)
    }

    pub fn watch_fresh_start(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<crate::chat::types::FreshStartView>> {
        self.fresh_start_view.subscribe()
    }

    /// Called only for the authenticated local desktop stream.
    pub fn enable_fresh_start(&self) {
        let _gate = self
            .command_gate
            .lock()
            .expect("chat command gate poisoned");
        if let (Some(fresh), Some(identity)) = (
            self.fresh_start
                .lock()
                .expect("fresh start poisoned")
                .as_mut(),
            self.metadata.get(),
        ) {
            fresh.enable(self, identity);
            fresh.drain(self);
            fresh.publish(self);
        }
    }

    fn fresh_start_event(&self, event: &HarnessEvent, internal: bool) {
        let _gate = self
            .command_gate
            .lock()
            .expect("chat command gate poisoned");
        let mut fresh = self.fresh_start.lock().expect("fresh start poisoned");
        let exiting = matches!(event, HarnessEvent::ProcessExited { .. });
        if !internal && !exiting {
            let checkout = matches!(event, HarnessEvent::ConversationReset { .. }).then_some(
                crate::chat::types::CheckoutContext {
                    checkout: None,
                    branch: None,
                    label: None,
                },
            );
            self.ingest_event(event, checkout);
        }
        if let Some(fresh) = fresh.as_mut() {
            fresh.on_event(self, event);
        }
        if exiting {
            self.ingest_event(event, None);
        }
        drop(fresh);
        self.flush_delivery_locked();
    }

    /// Capture the occurrence, not only the reusable wire request id, before
    /// asynchronous phone admission. The command gate rechecks it at execution.
    pub(super) fn phone_request_instance(&self, command: &HarnessCommand) -> Option<u64> {
        let HarnessCommand::Answer { request_id, .. } = command else {
            return None;
        };
        self.lock()
            .standing
            .requests
            .iter()
            .rev()
            .find(|(id, _)| id == request_id)
            .map(|(_, event)| event.seq)
    }

    pub(super) fn send_phone(
        &self,
        command: HarnessCommand,
        request: Option<u64>,
    ) -> Result<(), String> {
        self.send_inner(command, Some(request), None)
    }

    pub(super) fn send_phone_with_mode_policy(
        &self,
        command: HarnessCommand,
        request: Option<u64>,
        allowed: PlanModePolicy,
    ) -> Result<(), String> {
        self.send_inner(command, Some(request), Some(allowed))
    }

    fn send_inner(
        &self,
        mut command: HarnessCommand,
        phone_request: Option<Option<u64>>,
        mode_policy: Option<PlanModePolicy>,
    ) -> Result<(), String> {
        let _gate = self
            .command_gate
            .lock()
            .expect("chat command gate poisoned");
        if self.durable.load(Ordering::Acquire)
            && !matches!(command, HarnessCommand::Shutdown | HarnessCommand::CloseTab)
        {
            if let Some(reason) = self.read_only_reason() {
                return Err(reason.into());
            }
            let state = self.lock();
            if state.exited || state.stopping {
                return Err("chat is stopped".into());
            }
        }
        if phone_request.is_some() {
            if self.acp
                && !matches!(
                    command,
                    HarnessCommand::SendUserMessage(_)
                        | HarnessCommand::Answer { .. }
                        | HarnessCommand::Interrupt
                )
            {
                return Err("A phone can send a message, answer a prompt or stop the turn".into());
            }
            let state = self.lock();
            if state.exited || state.stopping {
                return Err("chat is stopped".into());
            }
            if state.plan_exit.is_some() {
                return Err("Claude has not settled the phone's plan exit".into());
            }
            if matches!(command, HarnessCommand::SendUserMessage(_))
                && !state.standing.requests.is_empty()
            {
                return Err("Answer the pending request before sending".into());
            }
        }
        {
            let mut fresh = self.fresh_start.lock().expect("fresh start poisoned");
            if let Some(fresh) = fresh.as_mut() {
                fresh.recover(self);
                match &mut command {
                    HarnessCommand::FreshStart if phone_request.is_none() => {
                        return fresh.start(
                            self,
                            self.metadata.get().ok_or("Chat has no saved identity")?,
                        );
                    }
                    HarnessCommand::ResolveFreshStartPrompt { id, resend }
                        if phone_request.is_none() =>
                    {
                        return fresh.resolve(self, id, *resend);
                    }
                    HarnessCommand::SendUserMessage(prompt) => {
                        let id = prompt
                            .id
                            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
                        if fresh.holding() {
                            crate::chat::types::validate_images(&prompt.images)?;
                            return fresh.hold(self, prompt.clone());
                        }
                        fresh.track_prompt(id);
                    }
                    HarnessCommand::WithdrawQueuedMessage(id) if fresh.withdraw(self, id)? => {
                        return Ok(());
                    }
                    _ => {}
                }
            }
            if matches!(
                command,
                HarnessCommand::FreshStart
                    | HarnessCommand::ResolveFreshStartPrompt { .. }
                    | HarnessCommand::CarryFreshStart { .. }
            ) {
                return Err(
                    "Fresh start requires an agent-owned local Claude chat with notes".into(),
                );
            }
        }
        if !self.acp
            && matches!(
                command,
                HarnessCommand::SetModel(_)
                    | HarnessCommand::SetEffort(_)
                    | HarnessCommand::SetPermissionMode(_)
            )
        {
            let mut state = self.lock();
            return self.dispatch_setting(&mut state, command, None);
        }
        if matches!(command, HarnessCommand::Shutdown | HarnessCommand::CloseTab) {
            let watcher = self.watcher.lock().expect("chat watcher poisoned").clone();
            if let Some(watcher) = watcher {
                if command == HarnessCommand::CloseTab {
                    watcher.closing(&self.chat_id)?;
                } else {
                    watcher.stopping(&self.chat_id)?;
                }
            }
            self.lock().stopping = true;
        }
        if let HarnessCommand::Answer {
            request_id,
            decision,
        } = &command
        {
            let mut state = self.lock();
            if phone_request.is_some_and(|expected| {
                expected.is_none()
                    || state
                        .standing
                        .requests
                        .iter()
                        .rev()
                        .find(|(id, _)| id == request_id)
                        .map(|(_, event)| event.seq)
                        != expected
            }) || !state
                .standing
                .requests
                .iter()
                .any(|(id, _)| id == request_id)
                || state.answers.values().any(|id| id == request_id)
            {
                return Err("that prompt was already answered".into());
            }
            let correlation = CommandCorrelation(state.next_answer);
            state.next_answer += 1;
            let is_exit = mode_policy.is_some()
                && matches!(decision, RuntimeDecision::Allow { .. })
                && state
                    .standing
                    .requests
                    .iter()
                    .any(|(id, event)| id == request_id && event.plan_exit);
            if is_exit && state.setting_control.is_some() {
                return Err("Claude has not confirmed the pending settings change".into());
            }
            self.process.send_answer(command.clone(), correlation)?;
            if let Some(allowed) = mode_policy.filter(|_| is_exit) {
                state.plan_exit = Some(PlanExit {
                    request_id: request_id.clone(),
                    answer: correlation,
                    before: state.before_plan.clone(),
                    allowed,
                    correction: None,
                });
            }
            state.answers.insert(correlation, request_id.clone());
            state.last_activity = (self.clock)();
            return Ok(());
        }
        match &command {
            HarnessCommand::Shutdown | HarnessCommand::CloseTab => eprintln!(
                "[agent] claude_chat {}: a client asked it to shut down",
                self.chat_id
            ),
            HarnessCommand::SendUserMessage(prompt) => {
                self.lock().set_admission(Some(TurnAdmission::User));
                self.ingest(&HarnessEvent::UserMessageEcho {
                    id: prompt.id.clone(),
                    text: prompt.text.clone(),
                    image_count: prompt.images.len(),
                    delivery: crate::delegations::delivery_card(&prompt.text),
                });
            }
            _ => {}
        }
        self.lock().last_activity = (self.clock)();
        let prompt_id = match &command {
            HarnessCommand::SendUserMessage(prompt) => prompt.id.clone(),
            _ => None,
        };
        let result = if command == HarnessCommand::CloseTab {
            self.process.close_tab()
        } else {
            self.process.send(command)
        };
        if result.is_err() {
            self.lock().set_admission(None);
        }
        if let (Some(id), Some(fresh)) = (
            prompt_id,
            self.fresh_start
                .lock()
                .expect("fresh start poisoned")
                .as_mut(),
        ) {
            if result.is_err() {
                fresh.forget_prompt(&id);
            }
            fresh.publish(self);
        }
        result
    }

    pub(super) fn change_setting(
        &self,
        change: SettingChange,
    ) -> Result<oneshot::Receiver<DeliveryOutcome>, String> {
        let _gate = self
            .command_gate
            .lock()
            .expect("chat command gate poisoned");
        let mut state = self.lock();
        if state.standing.ready.is_none() {
            return Err("Claude is not running yet".into());
        }
        let settings = state
            .settings
            .as_ref()
            .ok_or("Claude settings are unavailable")?;
        if !settings.catalog().offers(&change) {
            return Err("Claude has not offered this choice".into());
        }
        let (tx, rx) = oneshot::channel();
        self.dispatch_setting(&mut state, settings::setting_command(&change), Some(tx))?;
        Ok(rx)
    }

    fn dispatch_setting(
        &self,
        state: &mut ChatState,
        command: HarnessCommand,
        reply: Option<oneshot::Sender<DeliveryOutcome>>,
    ) -> Result<(), String> {
        if state.exited || state.stopping {
            return Err("chat is stopped".into());
        }
        if state.setting_control.is_some() || state.plan_exit.is_some() {
            return Err("Claude has not confirmed the pending settings change".into());
        }
        let correlation = CommandCorrelation(state.next_answer);
        state.next_answer += 1;
        self.process.send_answer(command, correlation)?;
        state.setting_control = Some(SettingControl { correlation, reply });
        Ok(())
    }

    /// Admit one delivery per turn. The receipt reflects stdin writing, never
    /// just queue acceptance. Dropping a waiting client does not cancel delivery.
    pub fn deliver(
        &self,
        prompt: crate::chat::types::UserPrompt,
    ) -> (bool, oneshot::Receiver<DeliveryOutcome>) {
        self.deliver_with(prompt, DeliveryAdmission::IdleOnly)
    }

    /// Admit a delivery under the caller's turn policy and report its stdin outcome.
    pub fn deliver_with(
        &self,
        prompt: crate::chat::types::UserPrompt,
        admission: DeliveryAdmission,
    ) -> (bool, oneshot::Receiver<DeliveryOutcome>) {
        let _gate = self
            .command_gate
            .lock()
            .expect("chat command gate poisoned");
        let (tx, rx) = oneshot::channel();
        if let Some(reason) = self.read_only_reason() {
            let _ = tx.send(DeliveryOutcome::Rejected(reason.into()));
            return (false, rx);
        }
        let fresh_holding = {
            let mut fresh = self.fresh_start.lock().expect("fresh start poisoned");
            fresh.as_mut().is_some_and(|fresh| {
                fresh.recover(self);
                fresh.drain(self);
                fresh.publish(self);
                fresh.holding()
            })
        };
        let mut state = self.lock();
        if state.exited || state.stopping {
            let _ = tx.send(DeliveryOutcome::Rejected("chat is stopped".into()));
            return (false, rx);
        }
        let admission = if self.acp {
            DeliveryAdmission::IdleOnly
        } else {
            admission
        };
        let held = fresh_holding
            || !admission.allows(state.activity())
            || !state.receipts.is_empty()
            || (self.acp && state.standing.ready.is_none());
        match admission {
            DeliveryAdmission::IdleOnly => state.deliveries.push_back((prompt, tx)),
            DeliveryAdmission::DuringTurn => state.turn_deliveries.push_back((prompt, tx)),
        }
        drop(state);
        self.flush_delivery_locked();
        (held, rx)
    }

    fn flush_delivery(&self) {
        let _gate = self
            .command_gate
            .lock()
            .expect("chat command gate poisoned");
        self.flush_delivery_locked();
    }

    fn flush_delivery_locked(&self) {
        if self
            .fresh_start
            .lock()
            .expect("fresh start poisoned")
            .as_ref()
            .is_some_and(fresh_start::FreshStart::holding)
        {
            return;
        }
        loop {
            let mut state = self.lock();
            if state.exited
                || state.stopping
                || !state.receipts.is_empty()
                || (self.acp && state.standing.ready.is_none())
            {
                return;
            }
            let activity = state.activity();
            let next = match activity {
                ChatActivity::Idle => state
                    .deliveries
                    .pop_front()
                    .or_else(|| state.turn_deliveries.pop_front()),
                ChatActivity::TurnRunning => state.turn_deliveries.pop_front(),
                ChatActivity::AwaitingInput => None,
            };
            let Some((prompt, reply)) = next else {
                return;
            };
            let correlation = CommandCorrelation(state.next_answer);
            state.next_answer += 1;
            if activity == ChatActivity::Idle {
                state.set_admission(Some(TurnAdmission::Delivery(correlation)));
            }
            state.receipts.insert(correlation, reply);
            drop(state);
            self.ingest(&HarnessEvent::UserMessageEcho {
                id: prompt.id.clone(),
                text: prompt.text.clone(),
                image_count: prompt.images.len(),
                delivery: crate::delegations::delivery_card(&prompt.text),
            });
            if let Err(error) = self
                .process
                .send_answer(HarnessCommand::SendUserMessage(prompt), correlation)
            {
                self.delivery_outcome(correlation, DeliveryOutcome::Rejected(error));
            } else {
                return;
            }
        }
    }

    fn delivery_outcome(&self, correlation: CommandCorrelation, outcome: DeliveryOutcome) {
        let mut state = self.lock();
        if state
            .setting_control
            .as_ref()
            .is_some_and(|pending| pending.correlation == correlation)
        {
            if let Some(reply) = state
                .setting_control
                .take()
                .and_then(|control| control.reply)
            {
                let _ = reply.send(outcome);
            }
            return;
        }
        if let Some(exit) = &state.plan_exit {
            if exit.answer == correlation
                && exit.correction.is_none()
                && matches!(
                    outcome,
                    DeliveryOutcome::Rejected(_) | DeliveryOutcome::Uncertain(_)
                )
            {
                state.plan_exit = None;
            } else if exit
                .correction
                .as_ref()
                .is_some_and(|(_, id)| *id == correlation)
                && !matches!(outcome, DeliveryOutcome::Written)
            {
                drop(state);
                self.ingest(&HarnessEvent::Error("Phone plan exit correction is uncertain. Claude has not confirmed a safe mode.".into()));
                return;
            }
        }
        if matches!(outcome, DeliveryOutcome::Rejected(_)) {
            state.answers.remove(&correlation);
        }
        if let Some(reply) = state.receipts.remove(&correlation) {
            if matches!(outcome, DeliveryOutcome::Rejected(_))
                && state.admission == Some(TurnAdmission::Delivery(correlation))
            {
                state.set_admission(None);
            }
            let _ = reply.send(outcome);
        }
    }

    fn publish_permission_mode(&self, mode: &str, event: &HarnessEvent) {
        let _gate = self
            .command_gate
            .lock()
            .expect("chat command gate poisoned");
        let mut state = self.lock();
        let admitted = match &state.plan_exit {
            None => true,
            Some(PlanExit {
                correction: Some((target, _)),
                ..
            }) => mode == target,
            Some(exit) => {
                settings::returns_to_pre_plan(exit.before.as_deref(), mode) || (exit.allowed)(mode)
            }
        };
        if admitted {
            state.plan_exit = None;
            drop(state);
            self.ingest(event);
            return;
        }
        let exit = state.plan_exit.as_ref().expect("a pending plan exit");
        if exit.correction.is_some() {
            return;
        }
        let request_id = exit.request_id.clone();
        let target = exit.before.clone().unwrap_or_else(|| "plan".into());
        let correlation = CommandCorrelation(state.next_answer);
        state.next_answer += 1;
        state
            .plan_exit
            .as_mut()
            .expect("a pending plan exit")
            .correction = Some((target.clone(), correlation));
        let result = self.process.send_answer(
            HarnessCommand::SetPermissionMode(target.clone()),
            correlation,
        );
        drop(state);
        self.ingest(&HarnessEvent::Error(match result {
            Ok(()) => {
                format!("Phone plan exit {request_id} to {mode} refused. Restoring {target}.")
            }
            Err(error) => {
                format!(
                    "Phone plan exit {request_id} to {mode} refused. Correction uncertain: {error}"
                )
            }
        }));
    }

    /// Buffered events after `after_seq`, for a stream that fell behind
    /// the live fan-out.
    pub fn events_after(&self, after_seq: u64) -> Result<Vec<SeqEvent>, Gap> {
        self.lock().buffer.after(after_seq)
    }

    pub fn head_seq(&self) -> u64 {
        self.lock().head_seq
    }

    /// Whether runtime request `request_id` is still waiting for an answer
    /// (raised, and not yet resolved by any client's answer or the turn's
    /// end).
    pub fn awaits_answer(&self, request_id: &str) -> bool {
        self.lock()
            .standing
            .requests
            .iter()
            .any(|(id, _)| id == request_id)
    }

    pub fn waiting_ask(&self) -> Option<crate::chat_summary::WaitingAsk> {
        let json = self.lock().standing.requests.first()?.1.json.clone();
        let HarnessEvent::RuntimeRequest { kind, .. } = serde_json::from_str(&json).ok()? else {
            return None;
        };
        Some(crate::chat_summary::waiting_ask(&kind))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ChatState> {
        self.state.lock().expect("claude chat state poisoned")
    }

    pub fn watch_external_runs(&self) -> (HarnessEvent, broadcast::Receiver<RunUpdate>) {
        let mut state = self.external_runs.lock().unwrap();
        let state = state.get_or_insert_with(ExternalRuns::default);
        (
            HarnessEvent::ExternalRuns(state.snapshot()),
            state.updates.subscribe(),
        )
    }

    fn update_external_runs(&self, runs: Vec<crate::chat::external::RunView>) {
        let mut state = self.external_runs.lock().unwrap();
        let state = state.get_or_insert_with(ExternalRuns::default);
        for run in &runs {
            state.remember(run);
        }
        let _ = state
            .updates
            .send(Arc::new(HarnessEvent::ExternalRuns(runs)));
    }

    /// Number, buffer and fan out one event from the process.
    pub fn ingest(&self, event: &HarnessEvent) {
        self.ingest_with_checkout(event, None);
    }

    fn ingest_with_checkout(
        &self,
        event: &HarnessEvent,
        checkout: Option<crate::chat::types::CheckoutContext>,
    ) {
        self.ingest_event(event, checkout);
        match event {
            HarnessEvent::TurnCompleted { .. } => self.flush_delivery(),
            HarnessEvent::Ready { .. } if self.acp => self.flush_delivery(),
            HarnessEvent::RuntimeRequestResolved { .. } if !self.acp => self.flush_delivery(),
            _ => {}
        }
    }

    fn ingest_event(
        &self,
        event: &HarnessEvent,
        checkout: Option<crate::chat::types::CheckoutContext>,
    ) {
        let json: Arc<str> = match serde_json::to_string(event) {
            Ok(json) => json.into(),
            Err(err) => {
                eprintln!(
                    "[agent] claude_chat {}: could not encode {event:?}: {err}; not relayed",
                    self.chat_id
                );
                return;
            }
        };
        let mut state = self.lock();
        state.head_seq += 1;
        let settings = if matches!(
            event,
            HarnessEvent::Ready { .. }
                | HarnessEvent::ModelChanged(_)
                | HarnessEvent::PermissionModeChanged(_)
                | HarnessEvent::EffortChanged { .. }
                | HarnessEvent::TurnStarted { model: Some(_), .. }
        ) {
            if let HarnessEvent::PermissionModeChanged(mode) = event {
                let previous = state.settings.as_ref().map(|settings| {
                    settings
                        .applied
                        .mode
                        .as_ref()
                        .unwrap_or(&settings.launch.permission_mode)
                });
                if mode == "plan" && previous.is_some_and(|mode| mode != "plan") {
                    state.before_plan = previous.cloned();
                }
            }
            state.settings.as_mut().and_then(|standing| {
                let mut next = (**standing).clone();
                next.track(event);
                (next != **standing).then(|| {
                    *standing = Arc::new(next);
                    standing.clone()
                })
            })
        } else {
            None
        };
        let checkout = checkout.filter(|checkout| state.checkout.as_ref() != Some(checkout));
        if let Some(checkout) = &checkout {
            state.checkout = Some(checkout.clone());
        }
        let seq_event = SeqEvent {
            seq: state.head_seq,
            json,
            exited: matches!(event, HarnessEvent::ProcessExited { .. }),
            phone_json: super::phone_http::filtered_event(event),
            fresh_divider: matches!(event, HarnessEvent::FreshStartDivider { .. }),
            settings,
            checkout,
            plan_exit: !self.acp
                && matches!(event, HarnessEvent::RuntimeRequest { kind: RuntimeRequestKind::Permission { tool_name, .. }, .. } if tool_name == "ExitPlanMode"),
        };
        state.track(&self.chat_id, event, &seq_event);
        state.publish_activity();
        state
            .buffer
            .push_with_eviction(seq_event.clone(), |_evicted| {
                #[cfg(feature = "acp-host")]
                if let Some(journal) = self.journal.get() {
                    journal.record(_evicted);
                }
            });
        state.last_activity = (self.clock)();
        // Sent under the lock, so an attach (which subscribes under it
        // too) sees each event either in its replay or live, never both
        // and never neither. No receivers is fine: nobody is attached.
        let _ = self.live.send(seq_event);
        drop(state);
        let watcher = self.watcher.lock().expect("chat watcher poisoned").clone();
        if let Some(watcher) = watcher {
            watcher.observe(&self.chat_id, event);
        }
    }

    pub fn activity(&self) -> ChatActivity {
        self.lock().activity()
    }

    pub fn delivery_activity(&self, session_uid: &str) -> Option<ChatActivity> {
        if self
            .metadata
            .get()
            .is_none_or(|metadata| metadata.session_uid != session_uid)
        {
            return None;
        }
        let state = self.lock();
        let available = self.read_only_reason().is_none()
            && (!self.durable.load(Ordering::Acquire)
                || state.standing.ready.is_some()
                || state.claude_session_id.is_some());
        (available && !state.exited && !state.stopping).then(|| state.activity())
    }

    pub fn has_live_process(&self) -> bool {
        let exited = self.lock().exited;
        !exited && self.process.has_started()
    }

    /// Names this process run: a restarted chat counts its events from zero again.
    pub(super) fn run_id(&self) -> u64 {
        self.created
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64)
    }

    pub fn runtime_generation(&self) -> Option<&str> {
        self.runtime_generation.as_deref()
    }

    pub fn info(&self) -> Option<ChatInfo> {
        let state = self.lock();
        if state.exited {
            return None;
        }
        let metadata = self.metadata.get();
        Some(ChatInfo {
            chat_id: self.chat_id.clone(),
            claude_session_id: state.claude_session_id.clone(),
            is_acp: self.acp,
            cwd: self.cwd.to_string_lossy().into_owned(),
            workspace: metadata.map_or_else(String::new, |metadata| metadata.workspace.clone()),
            session_uid: metadata.map_or_else(String::new, |metadata| metadata.session_uid.clone()),
            activity: state.activity(),
            created_unix_secs: unix_secs(self.created),
            last_activity_unix_secs: unix_secs(state.last_activity),
            attached_clients: state.attached,
        })
    }

    /// Attach a stream: `None` when the chat has already exited.
    pub fn attach(
        self: &Arc<Self>,
        after_seq: Option<u64>,
        attached: bool,
    ) -> Option<ChatAttachment> {
        self.attach_with_identity(
            after_seq,
            attached,
            None,
            !self.durable.load(Ordering::Acquire),
            false,
        )
    }

    pub fn attach_phone(self: &Arc<Self>, after_seq: Option<u64>) -> Option<ChatAttachment> {
        if self.acp {
            return None;
        }
        self.attach_with_identity(after_seq, true, None, true, true)
    }

    pub(super) fn attach_acp_phone(
        self: &Arc<Self>,
        after_seq: Option<u64>,
    ) -> Option<ChatAttachment> {
        self.attach_with_identity(after_seq, true, None, true, true)
    }

    #[cfg(feature = "acp-host")]
    pub fn attach_acp(
        self: &Arc<Self>,
        after_seq: Option<u64>,
        generation: Option<&str>,
        attached: bool,
    ) -> Option<ChatAttachment> {
        // A cursor from a different runtime cannot describe this event stream.
        let after_seq = if generation.is_some() && generation != self.runtime_generation.as_deref()
        {
            Some(0)
        } else {
            after_seq
        };
        self.attach(after_seq, attached)
    }

    fn attach_with_identity(
        self: &Arc<Self>,
        after_seq: Option<u64>,
        attached: bool,
        adoption: Option<(&ChatMetadata, &str)>,
        start: bool,
        phone_wake: bool,
    ) -> Option<ChatAttachment> {
        let mut state = self.lock();
        if state.exited
            || state.rebinding
            || (state.stopping && (phone_wake || self.durable.load(Ordering::Acquire)))
            || (phone_wake
                && !self.acp
                && !state
                    .settings
                    .as_ref()
                    .is_some_and(|s| super::agent_host::has_wake_mode(&s.launch.permission_mode)))
        {
            return None;
        }
        if let Some((metadata, resume)) = adoption {
            if state.claude_session_id.as_deref() != Some(resume) {
                return None;
            }
            self.metadata.get_or_init(|| metadata.clone());
        }
        let live = self.live.subscribe();
        let head = state.head_seq;
        let (gap, mut replay, covered) = match after_seq {
            None => (false, Vec::new(), head),
            Some(after) if after > head => {
                eprintln!(
                    "[agent] claude_chat {}: a client resumed after seq {after}, past the head {head}; treating it as a gap",
                    self.chat_id
                );
                (true, Vec::new(), head)
            }
            Some(after) => match state.buffer.after(after) {
                Ok(replay) => (false, replay, after),
                Err(Gap) => {
                    eprintln!(
                        "[agent] claude_chat {}: events after seq {after} are no longer buffered (head {head}); the client reloads history",
                        self.chat_id
                    );
                    (true, Vec::new(), head)
                }
            },
        };
        // A fresh phone view needs a bounded history snapshot at the same
        // cursor as its live subscription. ACP has no Claude transcript.
        let acp_phone = phone_wake && self.acp;
        if acp_phone && (after_seq.is_none() || gap) {
            replay = state.buffer.events.iter().cloned().collect();
        }
        #[cfg(feature = "acp-host")]
        let journal_replay = after_seq
            .filter(|after| !acp_phone && gap && *after < state.buffer.evicted_through)
            .and_then(|after| {
                let through = state.buffer.evicted_through;
                Some(JournalReplay {
                    through,
                    events: self.journal.get()?.replay(after, through)?,
                    tail: state.buffer.after(through).ok()?,
                    redelivered: state.standing.through(after),
                })
            });
        let redelivered = state.standing.through(covered);
        state.attached += 1;
        state.last_activity = (self.clock)();
        let read_only_reason = self.read_only_reason();
        let opened = ChatOpened {
            chat_id: self.chat_id.clone(),
            attached,
            claude_session_id: if acp_phone {
                None
            } else {
                state.claude_session_id.clone()
            },
            head_seq: head,
            gap,
            runtime_generation: self.runtime_generation.clone(),
            read_only_reason: read_only_reason.map(str::to_owned),
        };
        let settings = state.settings.clone();
        let checkout = state.checkout.clone();
        drop(state);
        if start {
            self.request_launch();
        }
        Some(ChatAttachment {
            chat: self.clone(),
            opened,
            redelivered,
            replay,
            live,
            position: head,
            history: None,
            settings,
            checkout,
            #[cfg(feature = "acp-host")]
            journal_replay,
        })
    }
}

/// A stream's hold on a chat. Dropping it detaches.
pub struct ChatAttachment {
    pub chat: Arc<Chat>,
    pub opened: ChatOpened,
    /// Standing events the stream's position already covers, oldest first.
    pub redelivered: Vec<SeqEvent>,
    /// Buffered events after the stream's `after_seq`, oldest first.
    pub replay: Vec<SeqEvent>,
    pub live: broadcast::Receiver<SeqEvent>,
    /// The seq the stream is at once `replay` is sent; live events at or
    /// before it are already covered.
    pub position: u64,
    /// UI hosts freeze history at the same boundary as the replay position.
    /// Agent attachments keep their existing on-disk history lookup.
    pub history: Option<Vec<serde_json::Value>>,
    pub checkout: Option<crate::chat::types::CheckoutContext>,
    pub(super) settings: Option<Arc<ChatSettings>>,
    #[cfg(feature = "acp-host")]
    pub journal_replay: Option<JournalReplay>,
}

#[cfg(feature = "acp-host")]
pub struct JournalReplay {
    pub through: u64,
    pub events: mpsc::Receiver<Result<SeqEvent, String>>,
    pub tail: Vec<SeqEvent>,
    pub redelivered: Vec<SeqEvent>,
}

impl Drop for ChatAttachment {
    fn drop(&mut self) {
        let mut state = self.chat.lock();
        state.attached = state.attached.saturating_sub(1);
        state.last_activity = (self.chat.clock)();
        eprintln!(
            "[agent] claude_chat {}: a client detached ({} still attached)",
            self.chat.chat_id, state.attached
        );
    }
}

/// Receives original ingestion only, never replay or standing-state delivery.
pub trait ChatEventWatcher: Send + Sync {
    fn confirm_identity(
        &self,
        _chat_id: &str,
        _session_id: &str,
        _after_reset: bool,
    ) -> Result<(), String> {
        Ok(())
    }

    fn closing(&self, chat_id: &str) -> Result<(), String> {
        self.stopping(chat_id)
    }
    fn stopping(&self, _chat_id: &str) -> Result<(), String> {
        Ok(())
    }
    fn observe(&self, chat_id: &str, event: &HarnessEvent);
}

type Watcher = Arc<Mutex<Option<Arc<dyn ChatEventWatcher>>>>;

/// Every chat the agent is running.
pub struct ClaudeChatRegistry {
    #[cfg(any(test, feature = "test-chat-enumeration"))]
    enumerations: std::sync::atomic::AtomicUsize,
    activity_observer: OnceLock<ActivityObserver>,
    chats: Mutex<HashMap<String, Arc<Chat>>>,
    transcript_paths: Mutex<HashMap<String, std::path::PathBuf>>,
    fresh_start_storage: OnceLock<Arc<fresh_start::Storage>>,
    limits: ChatLimits,
    spawner: ChatSpawner,
    launch_documents: Arc<OnceLock<Box<ClaudeLaunchDocuments>>>,
    clock: ChatClock,
    watcher: Watcher,
}

impl ClaudeChatRegistry {
    pub fn with_parts(limits: ChatLimits, spawner: ChatSpawner, clock: ChatClock) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(any(test, feature = "test-chat-enumeration"))]
            enumerations: Default::default(),
            activity_observer: OnceLock::new(),
            chats: Mutex::new(HashMap::new()),
            transcript_paths: Default::default(),
            fresh_start_storage: OnceLock::new(),
            limits,
            spawner,
            launch_documents: Arc::default(),
            clock,
            watcher: Arc::default(),
        })
    }

    /// Resolve the owning tab's documents when a lazy Claude process launches,
    /// including launches from records loaded before the catalog was ready.
    pub fn install_fresh_start_storage(
        &self,
        root: PathBuf,
        projects: PathBuf,
        write: fn(&Path, &[u8]) -> Result<(), String>,
    ) {
        self.fresh_start_storage.get_or_init(|| {
            Arc::new(fresh_start::Storage {
                root,
                projects,
                write,
            })
        });
    }

    pub fn fresh_start_replaces(&self, current: &str, previous: &str) -> Result<bool, String> {
        match self.fresh_start_storage.get() {
            Some(storage) => storage.replaces(current, previous),
            None => Ok(false),
        }
    }

    pub fn fresh_start_history(
        &self,
        session: &str,
    ) -> Result<Vec<crate::harness::transcript::TimedEntry>, String> {
        match self.fresh_start_storage.get() {
            Some(storage) => storage.older_history(session),
            None => Ok(Vec::new()),
        }
    }

    pub fn install_launch_documents(
        &self,
        documents: impl Fn(&ChatMetadata) -> Option<String> + Send + Sync + 'static,
    ) {
        assert!(self.launch_documents.set(Box::new(documents)).is_ok());
    }

    /// Install before registering any runtimes. The callback runs under the
    /// chat state lock and must not call back into a chat or its registry.
    pub fn observe_activity(
        &self,
        observe: impl Fn(ChatActivity, ChatActivity) + Send + Sync + 'static,
    ) {
        let chats = self.lock();
        assert!(
            chats.is_empty(),
            "install chat activity observer before registering chats"
        );
        assert!(self.activity_observer.set(Arc::new(observe)).is_ok());
    }

    /// Install once before accepting phone traffic. Existing and future chats share it.
    pub fn set_watcher(&self, watcher: Arc<dyn ChatEventWatcher>) {
        let mut slot = self.watcher.lock().expect("chat watcher poisoned");
        assert!(slot.is_none(), "a chat event watcher is already installed");
        *slot = Some(watcher);
    }

    /// Add another host observer without replacing the phone observer.
    pub fn add_watcher(&self, watcher: Arc<dyn ChatEventWatcher>) {
        struct Pair(Arc<dyn ChatEventWatcher>, Arc<dyn ChatEventWatcher>);
        impl ChatEventWatcher for Pair {
            fn confirm_identity(
                &self,
                id: &str,
                session_id: &str,
                after_reset: bool,
            ) -> Result<(), String> {
                self.0.confirm_identity(id, session_id, after_reset)?;
                self.1.confirm_identity(id, session_id, after_reset)
            }

            fn observe(&self, id: &str, event: &HarnessEvent) {
                self.0.observe(id, event);
                self.1.observe(id, event);
            }
            fn closing(&self, id: &str) -> Result<(), String> {
                self.0.closing(id)?;
                self.1.closing(id)
            }
            fn stopping(&self, id: &str) -> Result<(), String> {
                self.0.stopping(id)?;
                self.1.stopping(id)
            }
        }
        let mut slot = self.watcher.lock().expect("chat watcher poisoned");
        *slot = Some(match slot.take() {
            Some(old) => Arc::new(Pair(old, watcher)),
            None => watcher,
        });
    }

    pub(super) fn record_transcript_path(&self, session: &str, path: std::path::PathBuf) {
        self.transcript_paths
            .lock()
            .expect("Record transcript path: lock poisoned")
            .insert(session.to_owned(), path);
    }
    pub(super) fn transcript_path(&self, session: &str) -> Option<std::path::PathBuf> {
        self.transcript_paths
            .lock()
            .expect("Read transcript path: lock poisoned")
            .get(session)
            .cloned()
    }

    pub fn running_by_session(&self, session: &str) -> Option<Arc<Chat>> {
        self.lock()
            .values()
            .filter(|chat| !chat.acp)
            .find(|chat| {
                let state = chat.lock();
                !state.exited && state.claude_session_id.as_deref() == Some(session)
            })
            .cloned()
    }

    pub fn limits(&self) -> ChatLimits {
        self.limits
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Chat>>> {
        self.chats.lock().expect("claude chat registry poisoned")
    }

    /// Start a chat for `config`, or, when `config.resume` names the Claude
    /// session of a running chat, attach to that one: one process per
    /// conversation. Must run inside a tokio runtime (the chat's event
    /// pump is a task).
    pub fn start_or_attach(
        self: &Arc<Self>,
        config: ClaudeSessionConfig,
        after_seq: Option<u64>,
    ) -> ChatAttachment {
        let mut chats = self.lock();
        if let Some(resume) = config.resume.as_deref() {
            let running = chats.values().find(|chat| {
                let state = chat.lock();
                !chat.acp && !state.exited && state.claude_session_id.as_deref() == Some(resume)
            });
            if let Some(chat) = running.cloned() {
                if let Some(attachment) = chat.attach(after_seq, true) {
                    eprintln!(
                        "[agent] claude_chat {}: attached a client to running Claude session {resume}",
                        chat.chat_id
                    );
                    return attachment;
                }
            }
        }

        let chat = self.insert_chat(
            &mut chats,
            uuid::Uuid::new_v4().to_string(),
            config,
            None,
            (None, false, None),
        );
        chat.attach(after_seq, false).expect("new chat")
    }

    pub fn start_local(
        self: &Arc<Self>,
        config: ClaudeSessionConfig,
        metadata: ChatMetadata,
        after_seq: Option<u64>,
        allowed: bool,
    ) -> Result<ChatAttachment, String> {
        self.start_local_with_id(config, metadata, after_seq, allowed, None)
    }

    fn start_local_with_id(
        self: &Arc<Self>,
        config: ClaudeSessionConfig,
        metadata: ChatMetadata,
        after_seq: Option<u64>,
        allowed: bool,
        reserved_id: Option<String>,
    ) -> Result<ChatAttachment, String> {
        let mut chats = self.lock();
        let mut identified = None;
        let mut anonymous = None;
        for chat in chats.values() {
            let state = chat.lock();
            let same_session = state.claude_session_id == config.resume;
            let active_resume = config
                .resume
                .as_deref()
                .filter(|_| !chat.acp && same_session && !state.exited);
            if let Some(identity) = chat.metadata.get() {
                if identity.session_uid == metadata.session_uid {
                    if chat.acp || identity != &metadata || !same_session {
                        return Err("session_uid already belongs to another chat".into());
                    }
                    identified = Some(chat);
                } else if let Some(resume) = active_resume {
                    return Err(format!(
                        "Claude session {resume} already belongs to session_uid {}",
                        identity.session_uid
                    ));
                }
            } else if let Some(resume) = active_resume {
                anonymous = Some((chat, resume));
            }
        }
        if let Some(chat) = identified {
            if reserved_id.as_ref().is_some_and(|id| id != chat.chat_id()) {
                return Err("session_uid already belongs to another chat".into());
            }
            return chat
                .attach(after_seq, true)
                .ok_or_else(|| "chat exited".into());
        }
        if let Some((chat, resume)) = anonymous {
            if chat.cwd != config.cwd {
                return Err(format!(
                    "Claude session {resume} is already running in another cwd"
                ));
            }
            return chat
                .attach_with_identity(after_seq, true, Some((&metadata, resume)), true, false)
                .ok_or_else(|| {
                    format!("Claude session {resume} changed or exited while attaching")
                });
        }
        let chat = self.insert_chat(
            &mut chats,
            reserved_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            config,
            Some(metadata),
            (Some(allowed), false, None),
        );
        Ok(chat.attach(after_seq, false).expect("new chat"))
    }

    pub fn start_reserved_local(
        self: &Arc<Self>,
        chat_id: String,
        config: ClaudeSessionConfig,
        metadata: ChatMetadata,
        allowed: bool,
    ) -> Result<ChatAttachment, String> {
        self.start_local_with_id(config, metadata, None, allowed, Some(chat_id))
    }

    /// Install a resumable entry without starting Claude. First attach/send starts it.
    pub fn restore_lazy(
        self: &Arc<Self>,
        chat_id: String,
        config: ClaudeSessionConfig,
        metadata: ChatMetadata,
        allowed: bool,
    ) -> Result<(), String> {
        self.restore(chat_id, config, metadata, allowed, false, None)
    }

    /// A durable registration attaches without requesting a provider launch.
    pub fn restore_registered(
        self: &Arc<Self>,
        chat_id: String,
        config: ClaudeSessionConfig,
        metadata: ChatMetadata,
        allowed: bool,
        read_only: Option<&'static str>,
    ) -> Result<(), String> {
        self.restore(chat_id, config, metadata, allowed, true, read_only)
    }

    fn restore(
        self: &Arc<Self>,
        chat_id: String,
        config: ClaudeSessionConfig,
        metadata: ChatMetadata,
        allowed: bool,
        durable: bool,
        read_only: Option<&'static str>,
    ) -> Result<(), String> {
        let mut chats = self.lock();
        if chats.contains_key(&chat_id)
            || chats.values().any(|chat| {
                chat.metadata
                    .get()
                    .is_some_and(|identity| identity.session_uid == metadata.session_uid)
                    || (!chat.acp
                        && config.resume.is_some()
                        && chat.lock().claude_session_id == config.resume)
            })
        {
            return Err("duplicate persisted chat identity".into());
        }
        self.insert_chat(
            &mut chats,
            chat_id,
            config,
            Some(metadata),
            (Some(allowed), durable, read_only),
        );
        Ok(())
    }

    fn insert_chat(
        self: &Arc<Self>,
        chats: &mut HashMap<String, Arc<Chat>>,
        chat_id: String,
        config: ClaudeSessionConfig,
        metadata: Option<ChatMetadata>,
        launch: (Option<bool>, bool, Option<&'static str>),
    ) -> Arc<Chat> {
        let (lazy, durable, read_only) = launch;
        eprintln!(
            "[agent] claude_chat {chat_id}: starting claude in {} (model {:?}, mode {}, resume {:?})",
            config.cwd.display(),
            config.model,
            config.permission_mode,
            config.resume
        );
        let cwd = config.cwd.clone();
        // A resumed session keeps its id, so it is known from the start
        // and a second start for it attaches even before Claude answers.
        let claude_session_id = config.resume.clone();
        let settings = Arc::new(ChatSettings::from_config(&config));
        let (process, events) = if let Some(allowed) = lazy {
            let spawner = match metadata.as_ref().filter(|identity| identity.persist) {
                Some(identity) => {
                    let identity = identity.clone();
                    let documents = self.launch_documents.clone();
                    let spawn = self.spawner.clone();
                    Arc::new(move |mut config: ClaudeSessionConfig| {
                        if let Some(note) = documents.get().and_then(|resolve| resolve(&identity)) {
                            let text = config.guidelines_content.get_or_insert_with(String::new);
                            crate::guidelines::set_workspace_documents(text, &note);
                        }
                        spawn(config)
                    }) as ChatSpawner
                }
                None => self.spawner.clone(),
            };
            LazyProcess::pending(
                LazyLaunch::Claude(Box::new(config), spawner),
                allowed,
                durable,
            )
        } else {
            (self.spawner)(config)
        };
        self.insert_process(
            chats,
            chat_id,
            cwd,
            claude_session_id,
            Some(settings),
            metadata,
            process,
            events,
            None,
            (durable, read_only),
        )
    }

    #[cfg(feature = "acp-host")]
    #[allow(clippy::too_many_arguments)]
    pub fn restore_acp(
        self: &Arc<Self>,
        chat_id: String,
        cwd: PathBuf,
        metadata: ChatMetadata,
        spawn: AcpChatSpawner,
        tools: bool,
        allowed: bool,
        watcher: Arc<dyn ChatEventWatcher>,
        journal_root: Option<PathBuf>,
    ) -> Result<Arc<Chat>, String> {
        let journal = journal_root.map(acp_journal::Journal::open);
        let mut chats = self.lock();
        if chats.contains_key(&chat_id) {
            return Err("chat runtime already registered".into());
        }
        let (process, events) = LazyProcess::pending(LazyLaunch::Acp(spawn, tools), allowed, false);
        let chat = self.insert_process(
            &mut chats,
            chat_id,
            cwd,
            None,
            None,
            Some(metadata),
            process,
            events,
            Some(Arc::new(Mutex::new(Some(watcher)))),
            (false, None),
        );
        if let Some(journal) = journal {
            assert!(chat.journal.set(journal).is_ok());
        }
        Ok(chat)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_process(
        self: &Arc<Self>,
        chats: &mut HashMap<String, Arc<Chat>>,
        chat_id: String,
        cwd: PathBuf,
        claude_session_id: Option<String>,
        settings: Option<Arc<ChatSettings>>,
        metadata: Option<ChatMetadata>,
        process: Box<dyn ChatProcess>,
        events: mpsc::UnboundedReceiver<RuntimeEvent>,
        acp_watcher: Option<Watcher>,
        registration: (bool, Option<&'static str>),
    ) -> Arc<Chat> {
        let (durable, read_only) = registration;
        let now = (self.clock)();
        let (live, _) = broadcast::channel(LIVE_CAPACITY);
        let fresh_start = self
            .fresh_start_storage
            .get()
            .filter(|_| durable && acp_watcher.is_none())
            .zip(metadata.as_ref())
            .map(|(storage, identity)| {
                fresh_start::FreshStart::load(
                    storage.clone(),
                    self.launch_documents.clone(),
                    &chat_id,
                    identity,
                )
            });
        let chat = Arc::new(Chat {
            chat_id: chat_id.clone(),
            cwd,
            metadata: metadata.map_or_else(OnceLock::new, OnceLock::from),
            durable: AtomicBool::new(durable),
            read_only: Mutex::new(read_only),
            command_gate: Mutex::new(()),
            created: now,
            process,
            state: Mutex::new(ChatState {
                activity_observer: self.activity_observer.get().cloned(),
                published_activity: ChatActivity::Idle,
                claude_session_id,
                head_seq: 0,
                checkout: None,
                buffer: EventBuffer::new(
                    self.limits.buffer_max_events,
                    self.limits.buffer_max_bytes,
                ),
                standing: Standing::default(),
                answers: HashMap::new(),
                next_answer: 1,
                attached: 0,
                last_activity: now,
                exited: false,
                stopping: false,
                rebinding: false,
                admission: None,
                deliveries: VecDeque::new(),
                turn_deliveries: VecDeque::new(),
                receipts: HashMap::new(),
                settings,
                setting_control: None,
                before_plan: None,
                plan_exit: None,
            }),
            live,
            removed: tokio::sync::watch::Sender::new(false),
            clock: self.clock.clone(),
            acp: acp_watcher.is_some(),
            runtime_generation: acp_watcher
                .is_some()
                .then(|| uuid::Uuid::new_v4().to_string()),
            external_runs: Mutex::default(),
            fresh_start: Mutex::new(fresh_start),
            fresh_start_view: tokio::sync::watch::Sender::new(None),
            watcher: acp_watcher.unwrap_or_else(|| self.watcher.clone()),
            #[cfg(feature = "acp-host")]
            journal: OnceLock::new(),
        });
        chats.insert(chat_id, chat.clone());
        tokio::spawn(pump(Arc::downgrade(self), chat.clone(), events));
        chat
    }

    /// Attach to a running chat by id; `None` when there is none (it
    /// stopped, or the agent restarted since).
    pub fn attach(&self, chat_id: &str, after_seq: Option<u64>) -> Option<ChatAttachment> {
        let chat = self.lock().get(chat_id).cloned()?;
        chat.attach(after_seq, true)
    }

    /// Open the initial stream after its durable registration has committed.
    pub fn open_reserved(
        &self,
        chat_id: &str,
        after_seq: Option<u64>,
        attached: bool,
        launch: bool,
    ) -> Option<ChatAttachment> {
        let chat = self.lock().get(chat_id).cloned()?;
        chat.attach_with_identity(after_seq, attached, None, launch, false)
    }

    pub fn get(&self, chat_id: &str) -> Option<Arc<Chat>> {
        self.lock().get(chat_id).cloned()
    }

    /// The running chats, oldest first.
    pub fn list(&self) -> Vec<ChatInfo> {
        self.list_chats(false)
    }

    pub fn list_with_acp(&self) -> Vec<ChatInfo> {
        self.list_chats(true)
    }

    #[cfg(feature = "acp-host")]
    pub async fn shutdown_acp(&self) -> Result<(), String> {
        let chats: Vec<_> = self
            .lock()
            .values()
            .filter(|chat| chat.acp)
            .cloned()
            .collect();
        let mut pending = tokio::task::JoinSet::new();
        let mut first_error = None;
        for chat in chats {
            let mut live = {
                let state = chat.lock();
                if state.exited {
                    continue;
                }
                chat.live.subscribe()
            };
            if let Err(error) = chat.send(HarnessCommand::Shutdown) {
                if !chat.lock().exited {
                    first_error.get_or_insert(error);
                }
                continue;
            }
            pending.spawn(async move {
                loop {
                    match live.recv().await {
                        Ok(event) if event.exited => break,
                        Err(broadcast::error::RecvError::Closed) => break,
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                            if chat.lock().exited {
                                break;
                            }
                        }
                    }
                }
            });
        }
        tokio::time::timeout(Duration::from_secs(12), async {
            while pending.join_next().await.is_some() {}
        })
        .await
        .map_err(|_| "timed out reaping ACP providers during agent shutdown".to_string())?;
        first_error.map_or(Ok(()), Err)
    }

    fn list_chats(&self, include_acp: bool) -> Vec<ChatInfo> {
        #[cfg(any(test, feature = "test-chat-enumeration"))]
        self.enumerations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let chats: Vec<Arc<Chat>> = self.lock().values().cloned().collect();
        let mut infos: Vec<ChatInfo> = chats
            .iter()
            .filter(|chat| include_acp || !chat.acp)
            .filter_map(|chat| chat.info())
            .collect();
        infos.sort_by(|a, b| {
            a.created_unix_secs
                .cmp(&b.created_unix_secs)
                .then_with(|| a.chat_id.cmp(&b.chat_id))
        });
        infos
    }

    #[cfg(any(test, feature = "test-chat-enumeration"))]
    pub fn enumeration_count(&self) -> usize {
        self.enumerations.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Ask every chat that has been idle with nobody attached for the idle
    /// timeout to stop. Returns their ids; each leaves the registry when
    /// its process exits.
    pub fn reap_idle(&self) -> Vec<String> {
        let now = (self.clock)();
        let chats: Vec<Arc<Chat>> = self.lock().values().cloned().collect();
        let mut stopped = Vec::new();
        for chat in chats {
            let idle_for = {
                let mut state = chat.lock();
                let idle = (chat.acp
                    || !chat.metadata.get().is_some_and(|metadata| metadata.persist))
                    && !state.exited
                    && !state.stopping
                    && state.attached == 0
                    && state.activity() == ChatActivity::Idle;
                let idle_for = now
                    .duration_since(state.last_activity)
                    .unwrap_or(Duration::ZERO);
                if !idle || idle_for < self.limits.idle_timeout {
                    continue;
                }
                state.stopping = true;
                idle_for
            };
            eprintln!(
                "[agent] claude_chat {}: idle with no clients for {}s; stopping it",
                chat.chat_id,
                idle_for.as_secs()
            );
            if let Err(err) = chat.process.send(HarnessCommand::Shutdown) {
                eprintln!(
                    "[agent] claude_chat {}: could not ask it to stop: {err}",
                    chat.chat_id
                );
            }
            stopped.push(chat.chat_id.clone());
        }
        stopped
    }

    fn remove(&self, chat_id: &str) {
        self.lock().remove(chat_id);
    }
}

fn followed_checkout(
    cwd: &std::path::Path,
    paths: &[std::path::PathBuf],
    home: Option<&std::path::Path>,
) -> Option<crate::chat::types::CheckoutContext> {
    use crate::{chat::types::CheckoutContext, worktree_follow as follow};
    let worktrees = follow::list_worktrees(cwd).ok()?;
    let cwd = follow::resolve_for_match(cwd);
    let paths: Vec<_> = paths
        .iter()
        .map(|path| follow::resolve_for_match(path))
        .collect();
    match follow::decide_all(&paths, &cwd, &worktrees) {
        follow::FollowDecision::Follow(row) => Some(CheckoutContext {
            label: Some(follow::short_worktree_label(&row.path, &worktrees, home)),
            checkout: Some(row.path),
            branch: row.branch,
        }),
        follow::FollowDecision::ReturnToRoot => Some(CheckoutContext {
            checkout: None,
            branch: None,
            label: None,
        }),
        follow::FollowDecision::Ignore => None,
    }
}

/// Feed one chat's process events into the chat until the process exits,
/// then drop the chat from the registry.
async fn pump(
    registry: Weak<ClaudeChatRegistry>,
    chat: Arc<Chat>,
    mut events: mpsc::UnboundedReceiver<RuntimeEvent>,
) {
    let mut tool_inputs = crate::chat::tool_input::ToolInputTracker::default();
    let home = dirs::home_dir();
    let mut exited = false;
    let mut confirmed = None;
    let mut after_reset = false;
    let mut identity_failed = false;
    while let Some(event) = events.recv().await {
        let event = match event {
            RuntimeEvent::Harness(HarnessEvent::ExternalRuns(runs)) => {
                if !identity_failed {
                    chat.update_external_runs(runs);
                }
                continue;
            }
            RuntimeEvent::Harness(event) => event,
            RuntimeEvent::CommandOutcome {
                correlation,
                outcome,
            } => {
                chat.delivery_outcome(correlation, outcome);
                chat.flush_delivery();
                continue;
            }
        };
        exited = matches!(event, HarnessEvent::ProcessExited { .. });
        if identity_failed && !exited {
            continue;
        }
        if matches!(event, HarnessEvent::ConversationReset { .. }) {
            after_reset = true;
            if chat
                .fresh_start
                .lock()
                .expect("fresh start poisoned")
                .as_ref()
                .is_some_and(fresh_start::FreshStart::clearing)
            {
                continue;
            }
        }
        if after_reset
            && matches!(event, HarnessEvent::TurnStarted { .. })
            && chat
                .fresh_start
                .lock()
                .expect("fresh start poisoned")
                .as_ref()
                .is_some_and(fresh_start::FreshStart::clearing)
        {
            continue;
        }
        let reset_turn = after_reset && matches!(event, HarnessEvent::TurnStarted { .. });
        let identity = match &event {
            HarnessEvent::Ready { session_id, .. }
            | HarnessEvent::TurnStarted { session_id, .. } => session_id.as_ref().filter(|id| {
                chat.durable.load(Ordering::Acquire)
                    && (reset_turn || confirmed.as_ref() != Some(*id))
            }),
            _ => None,
        };
        if let Some(identity) = identity {
            let watcher = chat.watcher.lock().expect("chat watcher poisoned").clone();
            if let Some(watcher) = watcher {
                let id = chat.chat_id.clone();
                let provider_id = identity.clone();
                let result = tokio::task::spawn_blocking(move || {
                    watcher.confirm_identity(&id, &provider_id, reset_turn)
                })
                .await
                .map_err(|error| format!("join identity confirmation: {error}"))
                .and_then(|result| result);
                if let Err(error) = result {
                    identity_failed = true;
                    chat.ingest(&HarnessEvent::Error(error));
                    let _ = chat.process.send(HarnessCommand::Shutdown);
                    continue;
                }
                confirmed = Some(identity.clone());
                after_reset &= !reset_turn;
            }
        }
        let fresh_event = fresh_start::FreshStart::pending_event(&event)
            && chat
                .fresh_start
                .lock()
                .expect("fresh start poisoned")
                .is_some();
        let internal = matches!(
            event,
            HarnessEvent::FreshStartContextWritten { .. } | HarnessEvent::ClaudeBackgroundBusy(_)
        );
        if fresh_event {
            let worker = chat.clone();
            let fresh = event.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                worker.fresh_start_event(&fresh, internal);
            })
            .await
            {
                chat.ingest(&HarnessEvent::Error(format!(
                    "Fresh start event failed: {error}"
                )));
            }
            if exited {
                break;
            }
            if matches!(event, HarnessEvent::FreshStartContextWritten { .. }) {
                // The fresh-start handler commits the new durable ID at the same
                // boundary as the recorded context, before any held prompt.
                confirmed = chat.lock().claude_session_id.clone();
                after_reset = false;
            }
            continue;
        }
        if internal {
            continue;
        }
        if !chat.acp
            && matches!(
                &event,
                HarnessEvent::PermissionModeChanged(_)
                    | HarnessEvent::ModelChanged(_)
                    | HarnessEvent::EffortChanged { .. }
            )
        {
            let worker = chat.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                if let HarnessEvent::PermissionModeChanged(mode) = &event {
                    worker.publish_permission_mode(mode, &event);
                } else {
                    worker.ingest(&event);
                }
            })
            .await
            {
                eprintln!("[agent] {}: settings event failed: {error}", chat.chat_id);
            }
        } else {
            let paths = tool_inputs.observe(&event, home.as_deref());
            let checkout = if matches!(event, HarnessEvent::ConversationReset { .. }) {
                Some(crate::chat::types::CheckoutContext {
                    checkout: None,
                    branch: None,
                    label: None,
                })
            } else if paths.is_empty() {
                None
            } else {
                let cwd = chat.cwd.clone();
                let home = home.clone();
                tokio::task::spawn_blocking(move || {
                    followed_checkout(&cwd, &paths, home.as_deref())
                })
                .await
                .ok()
                .flatten()
            };
            chat.ingest_with_checkout(&event, checkout);
        }
        if exited {
            break;
        }
    }
    if !exited {
        eprintln!(
            "[agent] claude_chat {}: its event channel closed without an exit; ending it",
            chat.chat_id
        );
        let event = HarnessEvent::ProcessExited { code: None };
        if chat
            .fresh_start
            .lock()
            .expect("fresh start poisoned")
            .is_some()
        {
            let worker = chat.clone();
            if let Err(error) =
                tokio::task::spawn_blocking(move || worker.fresh_start_event(&event, false)).await
            {
                chat.ingest(&HarnessEvent::Error(format!(
                    "Report Claude exit during fresh start: {error}"
                )));
                chat.ingest(&HarnessEvent::ProcessExited { code: None });
            }
        } else {
            chat.ingest(&event);
        }
    }
    eprintln!(
        "[agent] claude_chat {}: claude exited; chat removed",
        chat.chat_id
    );
    if let Some(registry) = registry.upgrade() {
        registry.remove(&chat.chat_id);
    }
    chat.removed.send_replace(true);
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct TestEvents(mpsc::UnboundedSender<RuntimeEvent>);
#[cfg(test)]
impl TestEvents {
    pub fn send(
        &self,
        event: HarnessEvent,
    ) -> Result<(), Box<mpsc::error::SendError<RuntimeEvent>>> {
        self.0.send(RuntimeEvent::Harness(event)).map_err(Box::new)
    }
    pub fn outcome(&self, correlation: CommandCorrelation, outcome: DeliveryOutcome) {
        self.0
            .send(RuntimeEvent::CommandOutcome {
                correlation,
                outcome,
            })
            .unwrap();
    }
}
#[cfg(test)]
pub(super) fn test_event_channel() -> (TestEvents, mpsc::UnboundedReceiver<RuntimeEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (TestEvents(tx), rx)
}

#[cfg(test)]
pub(super) fn test_acp_chat() -> Arc<Chat> {
    let mut chat = Chat::external("fixture-acp".into(), "/fixture".into(), None);
    Arc::get_mut(&mut chat).unwrap().acp = true;
    chat.ingest(&HarnessEvent::TextDelta("First buffered event".into()));
    chat.ingest(&HarnessEvent::TextDelta("Last buffered event".into()));
    chat
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn external_run_snapshot_orders_starts_and_keeps_the_last_fifty_finished() {
        use crate::chat::external::{RunState, RunView};

        let run = |i| -> RunView {
            serde_json::from_value(serde_json::json!({
                "key": format!("fixture-{i}"), "pid": i, "started_at_ms": i,
                "state": "running", "add_dirs": [], "subagents": []
            }))
            .unwrap()
        };
        let chat = Chat::external("fixture".into(), "/fixture/repo".into(), None);
        chat.update_external_runs(vec![run(60), run(0)]);
        for i in (1..=55).rev() {
            let mut run = run(i);
            run.finish(120 - i64::from(i));
            chat.update_external_runs(vec![run]);
        }
        let (HarnessEvent::ExternalRuns(runs), _) = chat.watch_external_runs() else {
            panic!("expected a run snapshot");
        };
        assert_eq!(
            runs.iter().map(|run| run.started_at_ms).collect::<Vec<_>>(),
            (0..=50).chain([60]).collect::<Vec<_>>()
        );
        assert_eq!(
            runs.iter()
                .filter(|run| run.state == RunState::Finished)
                .count(),
            50
        );
    }

    #[test]
    fn replacing_history_keeps_process_settings_but_clears_turn_authority() {
        let chat = Chat::external("fixture".into(), "/fixture/repo".into(), None);
        chat.ingest(&HarnessEvent::Ready {
            session_id: None,
            permission_mode: Some("default".into()),
            models: vec![],
            modes: vec![],
            commands: vec![],
        });
        chat.ingest(&HarnessEvent::PermissionModeChanged("default".into()));
        chat.ingest(&HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        });
        chat.ingest(&HarnessEvent::RuntimeRequest {
            request_id: "old".into(),
            tool_use_id: "tool".into(),
            kind: crate::chat::types::RuntimeRequestKind::Permission {
                tool_name: "Bash".into(),
                input: serde_json::json!({}),
                suggestions: vec![],
                decision_reason: None,
            },
        });
        chat.reset_history();
        let attachment = chat.attach(Some(chat.head_seq()), true).unwrap();
        assert_eq!(attachment.redelivered.len(), 2);
        assert!(attachment
            .redelivered
            .iter()
            .any(|event| event.json.contains("\"ready\"")));
        assert!(attachment
            .redelivered
            .iter()
            .any(|event| event.json.contains("permission_mode_changed")));
        assert!(!chat.awaits_answer("old"));
        assert_eq!(chat.info().unwrap().activity, ChatActivity::Idle);
    }

    #[test]
    fn followed_checkout_is_delivered_on_change_and_on_attach() {
        use crate::chat::types::CheckoutContext;

        let chat = Chat::external("fixture".into(), "/fixture/repo".into(), None);
        let checkout = CheckoutContext {
            checkout: Some("/fixture/worktree".into()),
            branch: Some("fixture-branch".into()),
            label: Some("worktree".into()),
        };
        let event = HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        };
        let mut live = chat.attach(None, true).unwrap();
        chat.ingest_with_checkout(&event, Some(checkout.clone()));
        assert_eq!(
            live.live.try_recv().unwrap().checkout,
            Some(checkout.clone())
        );
        chat.ingest_with_checkout(&event, Some(checkout.clone()));
        assert_eq!(live.live.try_recv().unwrap().checkout, None);
        assert_eq!(chat.attach(None, true).unwrap().checkout, Some(checkout));

        let root = CheckoutContext {
            checkout: None,
            branch: None,
            label: None,
        };
        chat.ingest_with_checkout(&event, Some(root.clone()));
        assert_eq!(live.live.try_recv().unwrap().checkout, Some(root.clone()));
        assert_eq!(chat.attach(None, true).unwrap().checkout, Some(root));
    }

    fn event(seq: u64, json: &str) -> SeqEvent {
        SeqEvent {
            seq,
            json: json.into(),
            exited: false,
            phone_json: None,
            fresh_divider: false,
            settings: None,
            plan_exit: false,
            checkout: None,
        }
    }

    fn seqs(events: &[SeqEvent]) -> Vec<u64> {
        events.iter().map(|event| event.seq).collect()
    }

    #[test]
    fn buffer_keeps_the_newest_events_by_count() {
        let mut buffer = EventBuffer::new(3, usize::MAX);
        for seq in 1..=5 {
            buffer.push(event(seq, "{}"));
        }
        assert_eq!(buffer.len(), 3);
        assert_eq!(seqs(&buffer.after(2).unwrap()), vec![3, 4, 5]);
        assert_eq!(seqs(&buffer.after(4).unwrap()), vec![5]);
        assert!(buffer.after(5).unwrap().is_empty());
        // Seq 2 was evicted: a client that saw only 1 has a gap.
        assert_eq!(buffer.after(1), Err(Gap));
        assert_eq!(buffer.after(0), Err(Gap));
    }

    #[test]
    fn buffer_keeps_the_newest_events_by_bytes() {
        let mut buffer = EventBuffer::new(100, 10);
        buffer.push(event(1, "aaaa"));
        buffer.push(event(2, "bbbb"));
        assert_eq!((buffer.len(), buffer.bytes()), (2, 8));
        buffer.push(event(3, "cccc"));
        assert_eq!((buffer.len(), buffer.bytes()), (2, 8));
        assert_eq!(buffer.after(0), Err(Gap));
        assert_eq!(seqs(&buffer.after(1).unwrap()), vec![2, 3]);
        // One event over the byte bound evicts everything older but stays.
        buffer.push(event(4, "dddddddddddddddddddd"));
        assert_eq!((buffer.len(), buffer.bytes()), (1, 20));
        assert_eq!(buffer.after(2), Err(Gap));
        assert_eq!(seqs(&buffer.after(3).unwrap()), vec![4]);
    }

    #[test]
    fn empty_buffer_never_reports_a_gap() {
        let buffer = EventBuffer::new(4, 1024);
        assert!(buffer.is_empty());
        assert_eq!(buffer.after(0), Ok(Vec::new()));
    }

    /// A process the test drives: it records commands, and the test feeds
    /// its events.
    struct FakeProcess {
        commands: mpsc::UnboundedSender<HarnessCommand>,
    }

    impl ChatProcess for FakeProcess {
        fn send_answer(
            &self,
            command: HarnessCommand,
            _: CommandCorrelation,
        ) -> Result<(), String> {
            self.send(command)
        }
        fn send(&self, command: HarnessCommand) -> Result<(), String> {
            self.commands
                .send(command)
                .map_err(|_| "fake process gone".to_string())
        }
    }

    struct Spawned {
        resume: Option<String>,
        events: TestEvents,
        commands: mpsc::UnboundedReceiver<HarnessCommand>,
    }

    struct Harness {
        registry: Arc<ClaudeChatRegistry>,
        spawned: Arc<Mutex<Vec<Spawned>>>,
        now: Arc<Mutex<SystemTime>>,
    }

    impl Harness {
        fn new(limits: ChatLimits) -> Self {
            let spawned: Arc<Mutex<Vec<Spawned>>> = Arc::default();
            let now = Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1_000_000)));
            let spawner: ChatSpawner = {
                let spawned = spawned.clone();
                Arc::new(move |config: ClaudeSessionConfig| {
                    let (event_tx, event_rx) = test_event_channel();
                    let (command_tx, command_rx) = mpsc::unbounded_channel();
                    spawned.lock().unwrap().push(Spawned {
                        resume: config.resume.clone(),
                        events: event_tx,
                        commands: command_rx,
                    });
                    (
                        Box::new(FakeProcess {
                            commands: command_tx,
                        }) as Box<dyn ChatProcess>,
                        event_rx,
                    )
                })
            };
            let clock: ChatClock = {
                let now = now.clone();
                Arc::new(move || *now.lock().unwrap())
            };
            Self {
                registry: ClaudeChatRegistry::with_parts(limits, spawner, clock),
                spawned,
                now,
            }
        }

        fn spawn_count(&self) -> usize {
            self.spawned.lock().unwrap().len()
        }

        fn emit(&self, process: usize, event: HarnessEvent) {
            self.spawned.lock().unwrap()[process]
                .events
                .send(event)
                .unwrap();
        }

        fn advance(&self, by: Duration) {
            *self.now.lock().unwrap() += by;
        }

        fn commands(&self, process: usize) -> Vec<HarnessCommand> {
            let mut spawned = self.spawned.lock().unwrap();
            let mut out = Vec::new();
            while let Ok(command) = spawned[process].commands.try_recv() {
                out.push(command);
            }
            out
        }
    }

    #[tokio::test]
    async fn fresh_start_writes_the_context_before_sending_clear_and_keeps_prompt_order() {
        use crate::chat::types::{TurnStatus, UserPrompt};

        struct Confirm;
        impl ChatEventWatcher for Confirm {
            fn observe(&self, _: &str, _: &HarnessEvent) {}
        }

        let fixture = tempfile::tempdir().unwrap();
        let projects = fixture.path().join("projects");
        let project = projects.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let original = concat!(
            "{\"type\":\"user\",\"message\":{\"content\":\"Question\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Answer\"}]}}\n",
        );
        let old = project.join("old.jsonl");
        std::fs::write(&old, original).unwrap();
        let note = fixture.path().join("notes.md");
        let workspace = fixture.path().join("checkpoint.md");
        let note_text = fixture.path().join("notes.md");
        let h = Harness::new(ChatLimits::default());
        h.registry.install_fresh_start_storage(
            fixture.path().into(),
            projects,
            crate::atomic_file::write_atomically,
        );
        h.registry.install_launch_documents(move |_| Some(format!(
            "# Documents for this work (added by GitTerm)\n\n- Workspace checkpoint: `{}` (missing).\n- This chat's notes: `{}` (not written yet).\n",
            workspace.display(), note_text.display(),
        )));
        h.registry.set_watcher(Arc::new(Confirm));
        let mut launch = config(Some("old"));
        launch.cwd = fixture.path().canonicalize().unwrap();
        h.registry
            .restore_registered(
                "fixture-chat".into(),
                launch,
                ChatMetadata {
                    workspace: "fixture".into(),
                    session_uid: "fixture-tab".into(),
                    persist: true,
                },
                true,
                None,
            )
            .unwrap();
        let chat = h.registry.get("fixture-chat").unwrap();
        chat.request_launch();
        let ready = HarnessEvent::Ready {
            session_id: Some("old".into()),
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        };
        h.emit(0, ready);
        wait_until(|| chat.has_reported_ready()).await;
        chat.enable_fresh_start();
        chat.send(HarnessCommand::FreshStart).unwrap();
        assert!(matches!(h.commands(0).as_slice(),
            [HarnessCommand::SendUserMessage(prompt)] if prompt.text.contains("exactly what each approval covered")));
        for text in ["one", "two"] {
            chat.send(HarnessCommand::SendUserMessage(UserPrompt::from(text)))
                .unwrap();
        }
        assert!(h.commands(0).is_empty());
        let notes = "title: Fixture\nstatus: open\nnext: Example\nupdated: Now\n## Asked for\nSomething\n## Decisions and limits\nNone\n## Done\nNotes\n## Running\nNone\n## Next step\nContinue\n## Where to look\nHere\n";
        std::fs::write(&note, notes).unwrap();
        let completed = HarnessEvent::TurnCompleted {
            status: TurnStatus::Completed,
            usage: Value::Null,
            cost_usd: None,
            rate_limit: None,
        };
        h.emit(0, completed.clone());
        let path = fixture.path().join("fresh-start-fixture-chat.json");
        wait_until(|| {
            chat.fresh_start
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .clearing()
        })
        .await;
        let record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let commands = h.commands(0);
        let [HarnessCommand::CarryFreshStart {
            context,
            old_session,
        }] = commands.as_slice()
        else {
            panic!("expected exactly one clear");
        };
        assert_eq!(old_session.as_deref(), Some("old"));
        assert_eq!(record["context"], context.as_str());
        assert!(context.contains(notes));
        assert!(context.contains("User:\nQuestion\n\nAssistant:\nAnswer"));
        assert_eq!(record["pending"][0]["text"], "one");
        assert_eq!(record["pending"][1]["text"], "two");
        std::fs::write(project.join("new.jsonl"), serde_json::json!({
            "type":"attachment","attachment":{
                "type":"hook_additional_context", "hookEvent":"SessionStart", "content":[context],
            },
        }).to_string()).unwrap();
        h.emit(
            0,
            HarnessEvent::ConversationReset {
                trigger: Some("clear".into()),
            },
        );
        h.emit(
            0,
            HarnessEvent::FreshStartContextWritten {
                session_id: Some("new".into()),
                error: None,
                clear_rejected: false,
            },
        );
        wait_until(|| {
            let _gate = chat.command_gate.lock().unwrap();
            let record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            record["in_flight"]["text"] == "one"
        })
        .await;
        let commands = h.commands(0);
        let [HarnessCommand::SendUserMessage(first)] = commands.as_slice() else {
            panic!("expected the first held prompt");
        };
        assert_eq!(first.text, "one");
        h.emit(
            0,
            HarnessEvent::MessageLifecycle {
                id: first.id.clone().unwrap(),
                state: crate::chat::types::MessageState::Completed,
            },
        );
        h.emit(0, completed);
        wait_until(|| {
            let _gate = chat.command_gate.lock().unwrap();
            let record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            record["in_flight"]["text"] == "two"
        })
        .await;
        assert!(
            matches!(h.commands(0).as_slice(), [HarnessCommand::SendUserMessage(prompt)] if prompt.text == "two")
        );
        assert_eq!(std::fs::read_to_string(old).unwrap(), original);
        assert_eq!(
            chat.info().unwrap().claude_session_id.as_deref(),
            Some("new")
        );
    }

    #[tokio::test]
    async fn fresh_start_recovers_by_saved_id_without_repeating_clear() {
        for (checkpoint, saved) in [(false, "old"), (true, "old"), (true, "new")] {
            let fixture = tempfile::tempdir().unwrap();
            let projects = fixture.path().join("projects");
            let project = projects.join("project");
            std::fs::create_dir_all(&project).unwrap();
            let marker = "fixture carry";
            std::fs::write(project.join("new.jsonl"), serde_json::json!({
                "type":"attachment","attachment":{
                    "type":"hook_additional_context", "hookEvent":"SessionStart", "content":[marker],
                },
            }).to_string()).unwrap();
            let h = Harness::new(ChatLimits::default());
            h.registry.install_fresh_start_storage(
                fixture.path().into(),
                projects,
                crate::atomic_file::write_atomically,
            );
            let path = fixture.path().join("fresh-start-fixture-chat.json");
            let original = serde_json::json!({
                "chat_id":"fixture-chat", "session_uid":"fixture-tab", "old_session":"old",
                "notes":fixture.path().join("notes.md"), "marker":marker,
                "context":checkpoint.then_some(marker), "context_delivered":false,
                "pending":[
                    {"text":"first","id":"first","images":[]},
                    {"text":"second","id":"second","images":[]},
                ],
                "in_flight":{"text":"possibly sent","id":"uncertain","images":[]},
                "unconfirmed":[],
            });
            std::fs::write(&path, original.to_string()).unwrap();
            let mut launch = config(Some(saved));
            launch.cwd = fixture.path().canonicalize().unwrap();
            h.registry
                .restore_registered(
                    "fixture-chat".into(),
                    launch,
                    ChatMetadata {
                        workspace: "fixture".into(),
                        session_uid: "fixture-tab".into(),
                        persist: true,
                    },
                    true,
                    None,
                )
                .unwrap();
            let chat = h.registry.get("fixture-chat").unwrap();
            chat.enable_fresh_start();
            assert_eq!(
                h.commands(0),
                vec![HarnessCommand::SendUserMessage(
                    crate::chat::types::UserPrompt {
                        text: "first".into(),
                        id: Some("first".into()),
                        images: vec![]
                    },
                )]
            );
            h.emit(
                0,
                HarnessEvent::MessageLifecycle {
                    id: "first".into(),
                    state: crate::chat::types::MessageState::Completed,
                },
            );
            h.emit(
                0,
                HarnessEvent::TurnCompleted {
                    status: crate::chat::types::TurnStatus::Completed,
                    usage: Value::Null,
                    cost_usd: None,
                    rate_limit: None,
                },
            );
            wait_until(|| {
                let _gate = chat.command_gate.lock().unwrap();
                let bytes = std::fs::read(&path).unwrap();
                let record: Value = serde_json::from_slice(&bytes).unwrap();
                record["in_flight"]["id"] == "second"
            })
            .await;
            assert_eq!(
                h.commands(0),
                vec![HarnessCommand::SendUserMessage(
                    crate::chat::types::UserPrompt {
                        text: "second".into(),
                        id: Some("second".into()),
                        images: vec![]
                    },
                )]
            );
            let bytes = std::fs::read(&path).unwrap();
            let record: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(record["unconfirmed"][0]["text"], "possibly sent");
            assert_eq!(record["context_delivered"], saved == "new");
        }
    }

    fn paused_fixture(journal: &str) -> (tempfile::TempDir, Harness, Arc<Chat>) {
        let fixture = tempfile::tempdir().unwrap();
        let h = Harness::new(ChatLimits::default());
        h.registry.install_fresh_start_storage(
            fixture.path().into(),
            fixture.path().join("projects"),
            crate::atomic_file::write_atomically,
        );
        std::fs::write(
            fixture.path().join("fresh-start-fixture-chat.json"),
            journal,
        )
        .unwrap();
        let mut launch = config(Some("old"));
        launch.cwd = fixture.path().canonicalize().unwrap();
        h.registry
            .restore_registered(
                "fixture-chat".into(),
                launch,
                ChatMetadata {
                    workspace: "fixture".into(),
                    session_uid: "fixture-tab".into(),
                    persist: true,
                },
                true,
                None,
            )
            .unwrap();
        let chat = h.registry.get("fixture-chat").unwrap();
        (fixture, h, chat)
    }

    #[tokio::test]
    async fn fresh_start_with_an_unreadable_record_does_not_block_the_chat() {
        let (fixture, h, chat) = paused_fixture("not json");
        chat.enable_fresh_start();
        assert!(chat.send(HarnessCommand::FreshStart).is_err());
        chat.send(HarnessCommand::SendUserMessage("hello".into()))
            .unwrap();
        assert!(matches!(h.commands(0).as_slice(),
            [HarnessCommand::SendUserMessage(prompt)] if prompt.text == "hello"));
        let path = fixture.path().join("fresh-start-fixture-chat.json");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "not json");
    }

    #[tokio::test]
    async fn paused_fresh_start_retries_in_order_with_the_next_message() {
        let record = serde_json::json!({
            "chat_id":"fixture-chat", "session_uid":"fixture-tab", "old_session":"old",
            "notes":"notes.md", "marker":"marker", "context":null, "context_delivered":false,
            "pending":[{"text":"first","id":"first","images":[]}],
            "in_flight":null, "unconfirmed":[],
        });
        // The missing projects folder makes the first delivery fail.
        let (fixture, h, chat) = paused_fixture(&record.to_string());
        chat.enable_fresh_start();
        let view = chat.watch_fresh_start().borrow().clone().unwrap();
        assert!(view.notice.unwrap().contains("tried again"));
        std::fs::create_dir(fixture.path().join("projects")).unwrap();
        chat.send(HarnessCommand::SendUserMessage("second".into()))
            .unwrap();
        assert!(matches!(h.commands(0).as_slice(),
            [HarnessCommand::SendUserMessage(prompt)] if prompt.text == "first"));
        let path = fixture.path().join("fresh-start-fixture-chat.json");
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["pending"][0]["text"], "second");
        chat.send(HarnessCommand::CloseTab).unwrap();
        assert!(path.exists(), "closing keeps undelivered messages");
    }

    #[test]
    fn clients_without_fresh_start_get_an_ordinary_reset() {
        let chat = Chat::external("fixture".into(), "/fixture".into(), None);
        let mut live = chat.attach(None, true).unwrap();
        chat.ingest(&HarnessEvent::FreshStartDivider {
            at: 1,
            notes: "notes.md".into(),
            session_id: "new".into(),
        });
        let event = live.live.try_recv().unwrap();
        let reset = HarnessEvent::ConversationReset {
            trigger: Some("clear".into()),
        };
        let decode = |json: &str| serde_json::from_str::<HarnessEvent>(json).unwrap();
        assert_eq!(decode(event.desktop_json(false)), reset);
        assert_eq!(decode(event.phone_json.as_deref().unwrap()), reset);
        assert!(matches!(
            decode(event.desktop_json(true)),
            HarnessEvent::FreshStartDivider { .. }
        ));
    }

    fn config(resume: Option<&str>) -> ClaudeSessionConfig {
        ClaudeSessionConfig {
            snapshot_facts_dir: None,
            cwd: PathBuf::from("/tmp"),
            model: Some("haiku".into()),
            permission_mode: "default".into(),
            effort: None,
            resume: resume.map(str::to_string),
            wire_log_dir: None,
            mcp_servers: Vec::new(),
            chrome: false,
            guidelines_file: None,
            guidelines_content: None,
        }
    }

    /// Wait for the pump to have ingested through `seq`.
    async fn settle(chat: &Chat, seq: u64) {
        for _ in 0..200 {
            if chat.head_seq() >= seq {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("chat stuck at seq {} waiting for {seq}", chat.head_seq());
    }

    async fn wait_until(mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached");
    }

    fn turn_started(session_id: &str) -> HarnessEvent {
        HarnessEvent::TurnStarted {
            session_id: Some(session_id.into()),
            model: None,
        }
    }

    fn request(id: &str) -> HarnessEvent {
        HarnessEvent::RuntimeRequest {
            request_id: id.into(),
            tool_use_id: format!("tool-{id}"),
            kind: crate::chat::types::RuntimeRequestKind::Permission {
                tool_name: "Bash".into(),
                input: serde_json::json!({"command": "ls"}),
                suggestions: Vec::new(),
                decision_reason: None,
            },
        }
    }

    fn decode(event: &SeqEvent) -> HarnessEvent {
        serde_json::from_str(&event.json).unwrap()
    }

    #[tokio::test]
    async fn one_phone_watcher_covers_all_chats_and_never_observes_redelivery() {
        use super::super::phone_push::PhonePushWatcher;
        use super::super::phones::PushKind;
        use std::time::Instant;
        let h = Harness::new(ChatLimits::default());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let start = Instant::now();
        let now = start + Duration::from_secs(5);
        h.registry.set_watcher(Arc::new(PhonePushWatcher::new(
            start,
            Arc::new(move || now),
            tx,
        )));
        let first = h.registry.start_or_attach(config(None), None);
        let second = h.registry.start_or_attach(config(None), None);
        h.emit(0, request("r1"));
        h.emit(1, request("r2"));
        settle(&first.chat, 1).await;
        settle(&second.chat, 1).await;
        let a = rx.try_recv().unwrap();
        let b = rx.try_recv().unwrap();
        assert_eq!(a.kind, PushKind::NeedsYou);
        assert_eq!(b.kind, PushKind::NeedsYou);
        assert_ne!(a.chat_id, b.chat_id);
        for chat in [&first.chat, &second.chat] {
            let back = h.registry.attach(chat.chat_id(), Some(0)).unwrap();
            assert_eq!(back.replay.len(), 1);
            let fresh = h.registry.attach(chat.chat_id(), None).unwrap();
            assert_eq!(fresh.redelivered.len(), 1);
        }
        assert!(rx.try_recv().is_err());
        h.emit(0, HarnessEvent::ProcessExited { code: None });
        wait_until(|| {
            !h.registry
                .list()
                .iter()
                .any(|chat| chat.chat_id == first.opened.chat_id)
        })
        .await;
        let stopped = rx.try_recv().unwrap();
        assert_eq!(stopped.kind, PushKind::Stopped);
        assert_eq!(stopped.chat_id, first.opened.chat_id);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_start_for_a_running_session_attaches_instead_of_spawning() {
        let h = Harness::new(ChatLimits::default());
        let first = h.registry.start_or_attach(config(None), None);
        assert!(!first.opened.attached);
        assert_eq!(first.opened.claude_session_id, None);
        h.emit(
            0,
            HarnessEvent::Ready {
                session_id: None,
                permission_mode: Some("default".into()),
                models: Vec::new(),
                modes: Vec::new(),
                commands: Vec::new(),
            },
        );
        h.emit(0, turn_started("s1"));
        settle(&first.chat, 2).await;

        // The fresh chat registered its session id when Claude reported it.
        let second = h.registry.start_or_attach(config(Some("s1")), None);
        assert!(second.opened.attached);
        assert_eq!(second.opened.chat_id, first.opened.chat_id);
        assert_eq!(second.opened.claude_session_id.as_deref(), Some("s1"));
        assert_eq!(h.spawn_count(), 1, "no second process");
        assert_eq!(h.registry.list()[0].attached_clients, 2);

        // Another conversation is another process.
        let other = h.registry.start_or_attach(config(Some("s2")), None);
        assert!(!other.opened.attached);
        assert_eq!(h.spawn_count(), 2);
        assert_eq!(h.spawned.lock().unwrap()[1].resume.as_deref(), Some("s2"));
        // A resumed chat is findable by its id before Claude answers.
        let again = h.registry.start_or_attach(config(Some("s2")), None);
        assert!(again.opened.attached);
        assert_eq!(again.opened.chat_id, other.opened.chat_id);
        assert_eq!(h.spawn_count(), 2);
        assert_eq!(h.registry.list().len(), 2);
    }

    #[tokio::test]
    async fn a_running_anonymous_chat_adopts_saved_identity_in_place() {
        let h = Harness::new(ChatLimits::default());
        let mut phone = h.registry.start_or_attach(config(Some("saved")), None);
        let pending = request("pending");
        let text = HarnessEvent::TextDelta("partial reply".into());
        h.emit(0, turn_started("saved"));
        h.emit(0, pending.clone());
        h.emit(0, text.clone());
        settle(&phone.chat, 3).await;

        let desktop = h
            .registry
            .start_local(
                config(Some("saved")),
                ChatMetadata {
                    workspace: "Example".into(),
                    session_uid: "saved-uid".into(),
                    persist: true,
                },
                Some(2),
                true,
            )
            .unwrap();
        assert!(desktop.opened.attached);
        assert!(Arc::ptr_eq(&phone.chat, &desktop.chat));
        assert_eq!(h.spawn_count(), 1);
        assert_eq!(
            desktop.replay.iter().map(decode).collect::<Vec<_>>(),
            [text]
        );
        assert!(desktop
            .redelivered
            .iter()
            .any(|event| decode(event) == pending));
        assert!(desktop.chat.awaits_answer("pending"));
        let chats = h.registry.list();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].session_uid, "saved-uid");
        assert_eq!(chats[0].workspace, "Example");
        assert_eq!(chats[0].attached_clients, 2);

        let continued = HarnessEvent::TextDelta(" continued".into());
        h.emit(0, continued.clone());
        settle(&phone.chat, 4).await;
        for _ in 0..3 {
            phone.live.try_recv().unwrap();
        }
        assert_eq!(decode(&phone.live.try_recv().unwrap()), continued);
    }

    #[tokio::test]
    async fn an_exited_identified_chat_takes_precedence_over_an_anonymous_chat() {
        let h = Harness::new(ChatLimits::default());
        let first = h.registry.start_or_attach(config(None), None);
        let second = h.registry.start_or_attach(config(None), None);
        let metadata = ChatMetadata {
            workspace: "Example".into(),
            session_uid: "saved-uid".into(),
            persist: true,
        };
        // Place the identified runtime first in the registry's iteration order.
        let (identified, anonymous) =
            if h.registry.lock().values().next().unwrap().chat_id() == first.chat.chat_id() {
                (&first.chat, &second.chat)
            } else {
                (&second.chat, &first.chat)
            };
        identified.metadata.set(metadata.clone()).unwrap();
        identified.ingest(&turn_started("saved"));
        // Model the window before the pump removes the exited runtime.
        identified.ingest(&HarnessEvent::ProcessExited { code: Some(0) });
        anonymous.ingest(&turn_started("saved"));

        let result = h
            .registry
            .start_local(config(Some("saved")), metadata, None, true);
        assert_eq!(result.err().as_deref(), Some("chat exited"));
        assert!(anonymous.metadata.get().is_none());
        assert_eq!(h.spawn_count(), 2);
    }

    #[tokio::test]
    async fn reattach_replays_after_seq_and_redelivers_standing_events() {
        let h = Harness::new(ChatLimits::default());
        let first = h.registry.start_or_attach(config(None), None);
        let chat_id = first.opened.chat_id.clone();
        h.emit(
            0,
            HarnessEvent::Ready {
                session_id: None,
                permission_mode: Some("default".into()),
                models: Vec::new(),
                modes: Vec::new(),
                commands: Vec::new(),
            },
        ); // 1
        h.emit(0, turn_started("s1")); // 2
        h.emit(0, HarnessEvent::TextDelta("hi".into())); // 3
        h.emit(0, request("r1")); // 4
        h.emit(0, HarnessEvent::TextDelta("more".into())); // 5
        settle(&first.chat, 5).await;
        drop(first);
        assert_eq!(h.registry.list()[0].attached_clients, 0);
        assert_eq!(h.registry.list()[0].activity, ChatActivity::AwaitingInput);

        // Saw through 3: 4 and 5 replay; ready and the turn start are
        // redelivered (the request comes in the replay).
        let back = h.registry.attach(&chat_id, Some(3)).unwrap();
        assert!(!back.opened.gap);
        assert_eq!(back.opened.head_seq, 5);
        assert_eq!(seqs(&back.replay), vec![4, 5]);
        assert_eq!(seqs(&back.redelivered), vec![1, 2]);
        assert_eq!(back.position, 5);

        // Saw through 4: the request is redelivered, 5 replays.
        let back = h.registry.attach(&chat_id, Some(4)).unwrap();
        assert_eq!(seqs(&back.replay), vec![5]);
        assert_eq!(seqs(&back.redelivered), vec![1, 2, 4]);
        assert!(matches!(
            decode(&back.redelivered[2]),
            HarnessEvent::RuntimeRequest { request_id, .. } if request_id == "r1"
        ));

        // No position: no replay, everything standing.
        let fresh = h.registry.attach(&chat_id, None).unwrap();
        assert!(fresh.replay.is_empty() && !fresh.opened.gap);
        assert_eq!(seqs(&fresh.redelivered), vec![1, 2, 4]);

        // Answered: the request is no longer standing.
        h.emit(
            0,
            HarnessEvent::RuntimeRequestResolved {
                request_id: "r1".into(),
            },
        ); // 6
        settle(&fresh.chat, 6).await;
        let after = h.registry.attach(&chat_id, None).unwrap();
        assert_eq!(seqs(&after.redelivered), vec![1, 2]);
        assert_eq!(h.registry.list()[0].activity, ChatActivity::TurnRunning);
    }

    #[tokio::test]
    async fn reattach_past_the_buffer_reports_a_gap() {
        let h = Harness::new(ChatLimits {
            buffer_max_events: 2,
            ..ChatLimits::default()
        });
        let first = h.registry.start_or_attach(config(None), None);
        let chat_id = first.opened.chat_id.clone();
        h.emit(0, turn_started("s1"));
        h.emit(0, request("r1"));
        for n in 0..4 {
            h.emit(0, HarnessEvent::TextDelta(format!("{n}")));
        }
        settle(&first.chat, 6).await;
        drop(first);

        let back = h.registry.attach(&chat_id, Some(1)).unwrap();
        assert!(back.opened.gap);
        assert!(back.replay.is_empty());
        assert_eq!(back.position, 6);
        // The unanswered request survives eviction.
        assert_eq!(seqs(&back.redelivered), vec![1, 2]);

        let ok = h.registry.attach(&chat_id, Some(4)).unwrap();
        assert!(!ok.opened.gap);
        assert_eq!(seqs(&ok.replay), vec![5, 6]);

        let bogus = h.registry.attach(&chat_id, Some(99)).unwrap();
        assert!(bogus.opened.gap, "a position past the head is a gap");
    }

    #[tokio::test]
    async fn live_events_reach_every_attached_client() {
        let h = Harness::new(ChatLimits::default());
        let mut a = h.registry.start_or_attach(config(Some("s1")), None);
        let mut b = h.registry.start_or_attach(config(Some("s1")), None);
        h.emit(0, HarnessEvent::TextDelta("x".into()));
        let from_a = a.live.recv().await.unwrap();
        let from_b = b.live.recv().await.unwrap();
        assert_eq!(from_a, from_b);
        assert_eq!(from_a.seq, 1);
        // Either client's command reaches the one process.
        a.chat.send(HarnessCommand::Interrupt).unwrap();
        b.chat.send(HarnessCommand::Interrupt).unwrap();
        assert_eq!(h.commands(0).len(), 2);
    }

    #[tokio::test]
    async fn a_sent_message_is_echoed_in_order_and_replayed_on_reattach() {
        let h = Harness::new(ChatLimits::default());
        let mut sender = h.registry.start_or_attach(config(Some("s1")), None);
        let chat_id = sender.opened.chat_id.clone();
        let mut other = h.registry.attach(&chat_id, None).unwrap();
        h.emit(0, HarnessEvent::TextDelta("before".into())); // 1
        settle(&sender.chat, 1).await;

        let image = crate::chat::types::ImageAttachment {
            media_type: "image/png".into(),
            data: "aGk=".into(),
        };
        let prompt = crate::chat::types::UserPrompt {
            text: "look at this".into(),
            images: vec![image],
            id: Some("u1".into()),
        };
        sender
            .chat
            .send(HarnessCommand::SendUserMessage(prompt.clone()))
            .unwrap(); // 2
                       // The process still gets the whole message, images and all.
        assert_eq!(h.commands(0), vec![HarnessCommand::SendUserMessage(prompt)]);
        h.emit(
            0,
            HarnessEvent::MessageLifecycle {
                id: "u1".into(),
                state: crate::chat::types::MessageState::Queued,
            },
        ); // 3
        settle(&sender.chat, 3).await;

        let echo = HarnessEvent::UserMessageEcho {
            id: Some("u1".into()),
            text: "look at this".into(),
            image_count: 1,
            delivery: None,
        };
        for attachment in [&mut sender, &mut other] {
            let seen: Vec<SeqEvent> = (0..3)
                .map(|_| attachment.live.try_recv().unwrap())
                .collect();
            assert_eq!(seqs(&seen), vec![1, 2, 3]);
            assert_eq!(decode(&seen[1]), echo);
            assert!(matches!(
                decode(&seen[2]),
                HarnessEvent::MessageLifecycle { .. }
            ));
        }
        // Only the count of images is relayed, never their bytes.
        assert!(!sender.chat.events_after(1).unwrap()[0]
            .json
            .contains("aGk="));

        // A client that saw through 1 gets the echo again on reattach.
        drop(other);
        let back = h.registry.attach(&chat_id, Some(1)).unwrap();
        assert_eq!(seqs(&back.replay), vec![2, 3]);
        assert_eq!(decode(&back.replay[0]), echo);
        // It is not a standing event: a fresh attach (which reads the
        // transcript) does not get it redelivered.
        let fresh = h.registry.attach(&chat_id, None).unwrap();
        assert!(fresh
            .redelivered
            .iter()
            .all(|event| !matches!(decode(event), HarnessEvent::UserMessageEcho { .. })));
    }

    #[tokio::test]
    async fn a_worker_result_wakes_only_a_confirmed_writable_durable_registration() {
        let root = tempfile::tempdir().unwrap();
        for (resume, read_only, wakes) in [
            (Some("session"), None, true),
            (Some("session"), Some(ICED_RESUME_BLOCKED), false),
            (None, Some(UNCONFIRMED_LAUNCH), false),
        ] {
            let h = Harness::new(ChatLimits::default());
            let mut config = config(resume);
            config.cwd = root.path().canonicalize().unwrap();
            h.registry
                .restore_registered(
                    "registered".into(),
                    config,
                    ChatMetadata {
                        workspace: "workspace".into(),
                        session_uid: "caller".into(),
                        persist: true,
                    },
                    true,
                    read_only,
                )
                .unwrap();
            let chat = h.registry.get("registered").unwrap();
            assert_eq!(
                chat.delivery_activity("caller"),
                wakes.then_some(ChatActivity::Idle)
            );
            assert_eq!(h.spawn_count(), 0);
            let prompt = crate::chat::types::UserPrompt {
                id: Some("delivery".into()),
                text: "worker result".into(),
                images: vec![],
            };
            let (_, receipt) = chat.deliver(prompt.clone());
            if wakes {
                assert_eq!(h.spawn_count(), 1);
                let mut spawned = h.spawned.lock().unwrap();
                assert_eq!(spawned[0].resume.as_deref(), resume);
                assert_eq!(
                    spawned[0].commands.try_recv().unwrap(),
                    HarnessCommand::SendUserMessage(prompt)
                );
                assert!(spawned[0].commands.try_recv().is_err());
            } else {
                assert_eq!(h.spawn_count(), 0);
                assert!(matches!(
                    receipt.await.unwrap(),
                    DeliveryOutcome::Rejected(_)
                ));
            }
        }
    }

    #[tokio::test]
    async fn a_ready_chat_can_receive_results_before_its_first_provider_id() {
        let h = Harness::new(ChatLimits::default());
        let root = tempfile::tempdir().unwrap();
        let mut config = config(None);
        config.cwd = root.path().canonicalize().unwrap();
        h.registry
            .restore_registered(
                "registered".into(),
                config,
                ChatMetadata {
                    workspace: "workspace".into(),
                    session_uid: "caller".into(),
                    persist: true,
                },
                true,
                None,
            )
            .unwrap();
        let attachment = h
            .registry
            .open_reserved("registered", None, false, true)
            .unwrap();
        assert_eq!(attachment.chat.delivery_activity("caller"), None);
        h.emit(
            0,
            HarnessEvent::Ready {
                session_id: None,
                permission_mode: Some("default".into()),
                models: vec![],
                modes: vec![],
                commands: vec![],
            },
        );
        settle(&attachment.chat, 1).await;
        assert_eq!(
            attachment.chat.delivery_activity("caller"),
            Some(ChatActivity::Idle)
        );
    }

    #[tokio::test]
    async fn setting_changes_wake_a_sleeping_saved_chat() {
        let root = tempfile::tempdir().unwrap();
        for command in [
            HarnessCommand::SetModel("sonnet".into()),
            HarnessCommand::SetPermissionMode("plan".into()),
            HarnessCommand::SetEffort(Some("high".into())),
        ] {
            let h = Harness::new(ChatLimits::default());
            let mut config = config(Some("session"));
            config.cwd = root.path().canonicalize().unwrap();
            h.registry
                .restore_registered(
                    "registered".into(),
                    config,
                    ChatMetadata {
                        workspace: "workspace".into(),
                        session_uid: "caller".into(),
                        persist: true,
                    },
                    true,
                    None,
                )
                .unwrap();
            let chat = h.registry.get("registered").unwrap();
            assert_eq!(h.spawn_count(), 0);
            chat.send(command.clone()).unwrap();
            assert_eq!(h.spawn_count(), 1);
            assert_eq!(
                h.spawned.lock().unwrap()[0].commands.try_recv().unwrap(),
                command
            );
        }
    }

    #[tokio::test]
    async fn turn_delivery_waits_for_final_admission_and_write_receipt() {
        let h = Harness::new(ChatLimits::default());
        let attachment = h.registry.start_or_attach(config(Some("session")), None);
        let chat = &attachment.chat;
        chat.ingest(&turn_started("session"));
        let (held, _idle_receipt) = chat.deliver("idle-only result".into());
        assert!(held);

        // A request can arrive after the executor selected this chat.
        chat.ingest(&request("permission"));
        let prompt = crate::chat::types::UserPrompt::from("worker result");
        let (held, mut receipt) = chat.deliver_with(prompt.clone(), DeliveryAdmission::DuringTurn);
        assert!(held);
        assert!(h.commands(0).is_empty());

        chat.ingest(&HarnessEvent::RuntimeRequestResolved {
            request_id: "permission".into(),
        });
        assert_eq!(chat.info().unwrap().activity, ChatActivity::TurnRunning);
        assert_eq!(h.commands(0), vec![HarnessCommand::SendUserMessage(prompt)]);
        assert_eq!(receipt.try_recv(), Err(oneshot::error::TryRecvError::Empty));

        let correlation = *chat.lock().receipts.keys().next().unwrap();
        h.spawned.lock().unwrap()[0]
            .events
            .outcome(correlation, DeliveryOutcome::Written);
        let outcome = tokio::time::timeout(Duration::from_secs(2), receipt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, DeliveryOutcome::Written);
    }

    #[tokio::test]
    async fn acp_delivery_waits_for_turn_end_even_with_during_turn_admission() {
        let h = Harness::new(ChatLimits::default());
        let (_events, receive) = test_event_channel();
        let (commands, mut dispatched) = mpsc::unbounded_channel();
        let chat = h.registry.insert_process(
            &mut h.registry.lock(),
            "acp-chat".into(),
            "/fixture/repo".into(),
            None,
            None,
            None,
            Box::new(FakeProcess { commands }),
            receive,
            Some(Arc::new(Mutex::new(None))),
            (false, None),
        );
        chat.ingest(&HarnessEvent::Ready {
            session_id: Some("session".into()),
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        });
        chat.ingest(&turn_started("session"));
        let prompt = crate::chat::types::UserPrompt::from("worker result");
        let (held, _receipt) = chat.deliver_with(prompt.clone(), DeliveryAdmission::DuringTurn);
        assert!(held);
        assert_eq!(dispatched.try_recv(), Err(mpsc::error::TryRecvError::Empty));

        chat.ingest(&HarnessEvent::TurnCompleted {
            status: crate::chat::types::TurnStatus::Completed,
            usage: Value::Null,
            cost_usd: None,
            rate_limit: None,
        });
        assert_eq!(
            dispatched.try_recv().unwrap(),
            HarnessCommand::SendUserMessage(prompt)
        );
        assert_eq!(dispatched.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn phone_admission_rechecks_request_occurrence_and_reserves_answers() {
        use super::super::PhoneHost;
        struct Host;
        impl PhoneHost for Host {
            fn list_chats(
                &self,
            ) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), String> {
                unreachable!()
            }
            fn history(&self, _: &str) -> Result<Option<Vec<serde_json::Value>>, String> {
                unreachable!()
            }
            fn attach(&self, _: &str, _: Option<u64>) -> Option<ChatAttachment> {
                unreachable!()
            }
        }
        let h = Harness::new(ChatLimits::default());
        let attachment = h.registry.start_or_attach(config(Some("session")), None);
        let chat = attachment.chat.clone();
        let answer = HarnessCommand::Answer {
            request_id: "permission".into(),
            decision: crate::chat::types::RuntimeDecision::Deny {
                message: "No".into(),
            },
        };
        chat.ingest(&request("permission"));
        let stale = Host.command(chat.clone(), answer.clone());
        chat.ingest(&HarnessEvent::RuntimeRequestResolved {
            request_id: "permission".into(),
        });
        chat.ingest(&request("permission"));
        assert_eq!(stale.await, Err("that prompt was already answered".into()));
        assert!(Host
            .command(
                chat.clone(),
                HarnessCommand::SendUserMessage(crate::chat::types::UserPrompt {
                    text: "Next".into(),
                    images: vec![],
                    id: None
                })
            )
            .await
            .is_err());
        Host.command(chat.clone(), answer.clone()).await.unwrap();
        assert_eq!(
            Host.command(chat.clone(), answer).await,
            Err("that prompt was already answered".into())
        );
        assert_eq!(h.commands(0).len(), 1);
        chat.ingest(&HarnessEvent::ProcessExited { code: None });
        for command in [
            HarnessCommand::Interrupt,
            HarnessCommand::SendUserMessage(crate::chat::types::UserPrompt {
                text: "After exit".into(),
                images: vec![],
                id: None,
            }),
        ] {
            assert_eq!(
                Host.command(chat.clone(), command).await,
                Err("chat is stopped".into())
            );
        }
        assert!(h.commands(0).is_empty());
    }

    #[tokio::test]
    async fn persisted_workspace_chats_are_not_idle_reaped_or_launched() {
        let h = Harness::new(ChatLimits::default());
        h.registry
            .restore_lazy(
                "saved".into(),
                config(Some("saved-session")),
                ChatMetadata {
                    workspace: "Example".into(),
                    session_uid: "saved-uid".into(),
                    persist: true,
                },
                false,
            )
            .unwrap();
        h.advance(DEFAULT_IDLE_TIMEOUT * 2);
        assert!(h.registry.reap_idle().is_empty());
        assert_eq!(h.registry.list()[0].chat_id, "saved");
        assert_eq!(h.spawn_count(), 0);
    }

    #[tokio::test]
    async fn idle_chats_with_no_clients_are_reaped_after_the_timeout() {
        let h = Harness::new(ChatLimits::default());
        let attachment = h.registry.start_or_attach(config(Some("s1")), None);
        h.emit(0, turn_started("s1")); // 1
        h.emit(0, request("r1")); // 2
        settle(&attachment.chat, 2).await;
        drop(attachment);

        // Awaiting input: never reaped, however long it waits.
        h.advance(DEFAULT_IDLE_TIMEOUT * 2);
        assert!(h.registry.reap_idle().is_empty());
        h.emit(
            0,
            HarnessEvent::RuntimeRequestResolved {
                request_id: "r1".into(),
            },
        );
        h.emit(
            0,
            HarnessEvent::TurnCompleted {
                status: crate::chat::types::TurnStatus::Completed,
                usage: serde_json::Value::Null,
                cost_usd: None,
                rate_limit: None,
            },
        );
        let chat = h
            .registry
            .attach(&h.registry.list()[0].chat_id, None)
            .unwrap();
        settle(&chat.chat, 4).await;

        // Idle, but a client is attached.
        h.advance(DEFAULT_IDLE_TIMEOUT * 2);
        assert!(h.registry.reap_idle().is_empty());
        drop(chat);

        // Idle and alone, but only just.
        h.advance(DEFAULT_IDLE_TIMEOUT - Duration::from_secs(1));
        assert!(h.registry.reap_idle().is_empty());
        h.advance(Duration::from_secs(1));
        assert_eq!(h.registry.reap_idle().len(), 1);
        assert_eq!(h.commands(0), vec![HarnessCommand::Shutdown]);
        // Asked once; it leaves the registry when the process exits.
        assert!(h.registry.reap_idle().is_empty());
        assert_eq!(h.registry.list().len(), 1);
        h.emit(0, HarnessEvent::ProcessExited { code: Some(0) });
        let registry = h.registry.clone();
        wait_until(move || registry.list().is_empty()).await;
    }

    #[tokio::test]
    async fn an_exited_chat_cannot_be_attached_and_a_resume_starts_anew() {
        let h = Harness::new(ChatLimits::default());
        let attachment = h.registry.start_or_attach(config(Some("s1")), None);
        let chat_id = attachment.opened.chat_id.clone();
        let mut live = attachment.chat.live.subscribe();
        attachment.chat.send(HarnessCommand::Shutdown).unwrap();
        assert_eq!(h.commands(0), vec![HarnessCommand::Shutdown]);
        h.emit(0, HarnessEvent::ProcessExited { code: Some(0) });
        assert!(live.recv().await.unwrap().exited);
        let registry = h.registry.clone();
        wait_until(move || registry.list().is_empty()).await;
        assert!(h.registry.attach(&chat_id, None).is_none());
        let again = h.registry.start_or_attach(config(Some("s1")), None);
        assert!(!again.opened.attached);
        assert_eq!(h.spawn_count(), 2);
    }
}
