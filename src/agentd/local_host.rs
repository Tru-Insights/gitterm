//! Local app link, persisted launch policy and delivery receipts.
pub(super) mod acp;
use acp::records::Records;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::claude_chats::{ChatActivity, ChatAttachment, ClaudeChatRegistry, DeliveryAdmission};
use super::mcp_proxy::{validate_hello, AppConnection, AppLink, BrowserLaunchGrant, McpProxy};
use super::protocol::v6::{
    task_host_event, ChatRegistered, ChatState, ChatUnregistered, DeliveryResult, TaskHostDeliver,
    TaskHostEvent, TaskHostHello,
};
use crate::harness::{claude::RemoteClaudeChatStart, HarnessEvent};
use gitterm_core::chat::runtime::DeliveryOutcome;
use gitterm_core::chats::ClaudeLaunchSettings;
use gitterm_core::harness::claude::{ClaudeMcpServer, ClaudeSessionConfig, ClaudeSnapshots};
use gitterm_core::remote::phone::agent_host::{ContinueTarget, PhoneStart, PhoneWake};
use gitterm_core::remote::phone::claude_chats::{
    ChatEventWatcher, ChatMetadata, ICED_PROBE_FAILED, ICED_RESUME_BLOCKED, UNCONFIRMED_LAUNCH,
};
use gitterm_core::remote::phone::settings::{admit_start_mode, StartReceipt, StartSelection};
#[cfg(any(not(target_os = "macos"), test))]
use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tonic::Status;

type LinkSender = mpsc::UnboundedSender<Result<TaskHostEvent, Status>>;
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    chat_id: String,
    start: RemoteClaudeChatStart,
    confirmed: bool,
    #[serde(default = "Record::legacy_allowed_tools_set")]
    allowed_tools_set: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    legacy_pending: bool,
    #[serde(skip)]
    recovery_required: bool,
    /// The app rejected this caller: `start.gitterm_tools` is off in memory for
    /// this agent run only, and the saved record keeps its tools.
    #[serde(skip)]
    tools_rejected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acp: Option<acp::Registration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phone_start: Option<PhoneStartRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PhoneStartRecord {
    pairing: String,
    selection: StartSelection,
    settings: ClaudeLaunchSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_uid: Option<String>,
    #[serde(default)]
    terminal: bool,
}

impl Record {
    #[cfg(target_os = "macos")]
    fn matches_live_acp(&self, chat: &super::claude_chats::ChatInfo) -> bool {
        chat.is_acp
            && self.chat_id == chat.chat_id
            && self.start.session_uid == chat.session_uid
            && self.start.cwd == chat.cwd
            && self.confirmed
            && self.start.resume.is_some()
            && self.start.resume == chat.claude_session_id
    }

    #[cfg(target_os = "macos")]
    fn matches_reserved_acp(&self, chat: &super::claude_chats::ChatInfo) -> bool {
        chat.is_acp
            && self.chat_id == chat.chat_id
            && self.start.session_uid == chat.session_uid
            && self.start.cwd == chat.cwd
            && chat.claude_session_id.is_none()
    }

    fn has_live_uid(&self) -> bool {
        !self.is_phone_terminal() && self.acp.as_ref().is_none_or(|acp| acp.is_open())
    }

    fn legacy_allowed_tools_set() -> bool {
        // Older rows do not record whether they came from a saved tab.
        true
    }

    fn is_persistable(&self) -> bool {
        self.acp.is_some()
            || (self.start.persist
                && (self.is_durable() || self.is_confirmed())
                && !self.is_phone_terminal())
    }

    fn is_durable(&self) -> bool {
        self.start.workspace_uid.is_some()
    }

    fn is_confirmed(&self) -> bool {
        self.confirmed && self.start.resume.is_some()
    }

    fn is_phone_terminal(&self) -> bool {
        self.phone_start
            .as_ref()
            .is_some_and(|phone| phone.terminal)
    }

    fn phone_terminal(&self) -> Option<Self> {
        self.phone_start.as_ref()?;
        let mut terminal = self.clone();
        terminal.phone_start.as_mut()?.terminal = true;
        terminal.start.gitterm_tools = false;
        terminal.tools_rejected = false;
        Some(terminal)
    }

    /// Every start that reaches this registry has GitTerm tools except a phone
    /// terminal and a closed ACP chat. Claude Preview chats, the only other
    /// tools-off start, live in their isolated agent's own registry.
    fn stripped_by_rejection(&self) -> bool {
        !self.start.gitterm_tools
            && !self.is_phone_terminal()
            && self.acp.as_ref().is_none_or(|acp| !acp.is_closed())
    }

    /// The saved form: a rejection never reaches disk.
    fn stored(&self) -> std::borrow::Cow<'_, Self> {
        if !self.tools_rejected {
            return std::borrow::Cow::Borrowed(self);
        }
        let mut stored = self.clone();
        stored.start.gitterm_tools = true;
        stored.tools_rejected = false;
        std::borrow::Cow::Owned(stored)
    }
}
#[derive(Default)]
struct LinkState {
    sender: Option<LinkSender>,
    // Persisted IDs fence retries across both link loss and agent restarts.
    deliveries: HashMap<String, LoggedDelivery>,
    replayed: HashSet<String>,
    announced: HashSet<String>,
    replay_done: bool,
    browser_push: bool,
    browser_ready: bool,
    browser_revision: u64,
    #[cfg(target_os = "macos")]
    pane_inflight: HashSet<String>,
    #[cfg(target_os = "macos")]
    pane_drain_until: Option<tokio::time::Instant>,
}

pub(super) const PANE_DELIVERY_RETIRED: &str =
    "Pane delivery is retired; results go to the agent chat";

#[cfg(target_os = "macos")]
fn settle_pane_delivery(row: &mut LoggedDelivery, status: String, detail: String) {
    if status == "held" {
        row.status = "failed".into();
        row.detail = format!("Retired pane outcome was held; never resend: {detail}");
    } else {
        row.status = status;
        row.detail = detail;
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct LoggedDelivery {
    id: String,
    session_uid: String,
    prompt: String,
    status: String,
    detail: String,
}
impl LoggedDelivery {
    fn result(&self) -> DeliveryResult {
        DeliveryResult {
            id: self.id.clone(),
            status: self.status.clone(),
            detail: self.detail.clone(),
        }
    }
}

const CLOSE_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;
const MAX_CLOSED_CHATS: usize = 1_000;

// Accept the original untimestamped log once; its unknown ages start at upgrade.
#[derive(Deserialize)]
#[serde(untagged)]
enum ClosedLog {
    Timestamped(HashMap<String, u64>),
    Legacy(HashSet<String>),
}
fn prune_closed(closed: &mut HashMap<String, u64>, now: u64) -> bool {
    let before = closed.len();
    closed.retain(|_, at| now.saturating_sub(*at) <= CLOSE_RETENTION_SECS);
    if closed.len() > MAX_CLOSED_CHATS {
        let mut oldest: Vec<_> = closed.iter().map(|(uid, at)| (uid.clone(), *at)).collect();
        oldest.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        for (uid, _) in oldest.into_iter().take(closed.len() - MAX_CLOSED_CHATS) {
            closed.remove(&uid);
        }
    }
    closed.len() != before
}
fn legacy_resume_gate(root: &Path) -> Option<&'static str> {
    #[cfg(all(target_os = "macos", not(test)))]
    let probe = crate::iced_retirement::iced_running(root);
    // Tests model an Iced owner with an isolated lifetime lock. Platforms
    // without the retirement inventory also treat a busy lock conservatively.
    #[cfg(any(not(target_os = "macos"), test))]
    let probe = StateLock::try_acquire(root, gitterm_core::state_lock::LOCK_FILE)
        .map(|lock| lock.is_none())
        .map_err(|error| error.to_string());
    match probe {
        Ok(false) => None,
        Ok(true) => Some(ICED_RESUME_BLOCKED),
        Err(error) => {
            eprintln!("[agent] check Iced lifetime at {}: {error}", root.display());
            Some(ICED_PROBE_FAILED)
        }
    }
}

fn close_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time before epoch")
        .as_secs()
}
fn write_closed(path: &Path, closed: &HashMap<String, u64>) -> Result<(), String> {
    let bytes =
        serde_json::to_vec(closed).map_err(|e| format!("encode requested chat closes: {e}"))?;
    atomic_write(path, &bytes)
}

use gitterm_core::session::valid_task_host_uid;

/// Test stand-in for the Iced probe.
#[cfg(test)]
type AcpTestProbe = fn(&Path) -> Result<bool, String>;

pub struct LocalHost {
    chats: Weak<ClaudeChatRegistry>,
    #[cfg(target_os = "macos")]
    pub(super) machine: String,
    pub proxy: McpProxy,
    app: Arc<AppLink>,
    link: Mutex<LinkState>,
    records: Mutex<Records>,
    path: PathBuf,
    acp_path: PathBuf,
    acp_replay: Option<PathBuf>,
    acp_recovery: Mutex<()>,
    acp_exit: std::sync::Condvar,
    #[cfg(test)]
    acp_test_probe: Option<AcpTestProbe>,
    workspace_root: Option<PathBuf>,
    delivery_path: PathBuf,
    closed_path: PathBuf,
    closed: Mutex<HashMap<String, u64>>,
    task_events: Mutex<Option<mpsc::UnboundedSender<ChatState>>>,
    snapshot_maintenance:
        std::sync::OnceLock<mpsc::UnboundedSender<super::server::maintenance::ClosedChat>>,
    task_owner: std::sync::RwLock<Weak<super::task_host::AgentTaskHost>>,
    task_progress: Arc<super::task_host::progress::Inbox>,
    #[cfg(target_os = "macos")]
    pane_receipts: tokio::sync::Notify,
    pr_recipients: tokio::sync::watch::Sender<u64>,
    pr_agent_recipients: Mutex<HashMap<String, String>>,
    browser_generation: std::sync::atomic::AtomicU64,
    browser_terminal_sessions: std::sync::OnceLock<Weak<super::sessions::SessionManager>>,
    task_host_error: Mutex<String>,
    #[cfg(target_os = "macos")]
    workspace_catalog: std::sync::OnceLock<super::workspace_catalog::CatalogWriter>,
    task_recovery_notice: Mutex<Option<String>>,
    #[cfg(target_os = "macos")]
    attention: std::sync::OnceLock<Arc<super::attention_service::AttentionHub>>,
}

pub struct LinkGuard(Arc<LocalHost>);
impl Drop for LinkGuard {
    fn drop(&mut self) {
        let mut link = self.0.link.lock().expect("task link poisoned");
        *self.0.app.state.lock().expect("app link poisoned") = AppConnection::default();
        link.sender = None;
        #[cfg(target_os = "macos")]
        self.0.pane_receipts.notify_waiters();
        link.replayed.clear();
        link.announced.clear();
        link.replay_done = false;
        // Release unstarted chats when the window goes away: tools fail closed
        // at the proxy, while chats and already queued user messages continue.
        let ids: Vec<_> = self
            .0
            .records
            .lock()
            .expect("registry poisoned")
            .keys()
            .cloned()
            .collect();
        if let Some(chats) = self.0.chats.upgrade() {
            for id in ids {
                if let Some(chat) = chats.get(&id) {
                    chat.set_launch_allowed(true, false);
                }
            }
        }
    }
}

impl LocalHost {
    #[cfg(test)]
    pub fn new(
        chats: &Arc<ClaudeChatRegistry>,
        root: &Path,
        machine: String,
    ) -> Result<Arc<Self>, String> {
        Self::new_with_workspace_root(chats, root, machine, None, true)
    }

    /// `repair_tools` is false only for the isolated Claude Preview agent,
    /// whose chat is started without GitTerm tools.
    pub(super) fn new_with_workspace_root(
        chats: &Arc<ClaudeChatRegistry>,
        root: &Path,
        machine: String,
        workspace_root: Option<PathBuf>,
        repair_tools: bool,
    ) -> Result<Arc<Self>, String> {
        if let Some(config) = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
            .filter(|_| repair_tools)
        {
            chats.install_fresh_start_storage(
                root.to_owned(),
                config.join("projects"),
                atomic_write,
            );
        }
        let path = root.join("chats.json");
        let acp_path = root.join("acp-chats.json");
        let records = read_records(&path)?;
        let mut acp_records = read_records(&acp_path)?;
        if records.iter().any(|record| record.acp.is_some())
            || acp_records.iter().any(|record| record.acp.is_none())
        {
            return Err("chat record is in the wrong backend registry file".into());
        }
        let acp_replay = root.join("acp-replay");
        let acp_replay = match prepare_acp_replay(&acp_replay) {
            Ok(()) => Some(acp_replay),
            Err(error) => {
                eprintln!("[ACP] {}: {error}", acp_replay.display());
                None
            }
        };
        let delivery_path = root.join("deliveries.json");
        let closed_path = root.join("closed-chats.json");
        let (mut closed, legacy) = match std::fs::read(&closed_path) {
            Ok(bytes) => match serde_json::from_slice::<ClosedLog>(&bytes)
                .map_err(|e| format!("read requested chat closes {}: {e}", closed_path.display()))?
            {
                ClosedLog::Timestamped(rows) => (rows, false),
                ClosedLog::Legacy(rows) => (
                    rows.into_iter().map(|uid| (uid, close_time())).collect(),
                    true,
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (HashMap::new(), false),
            Err(e) => {
                return Err(format!(
                    "read requested chat closes {}: {e}",
                    closed_path.display()
                ))
            }
        };
        let now = close_time();
        acp::recover_records(&acp_path, &mut acp_records, &closed, now)?;
        // Finish every durable intent before expiring tombstones or restoring any chat.
        let before = records.len();
        let records: Vec<_> = records
            .into_iter()
            .filter_map(|mut record| {
                if closed.contains_key(&record.start.session_uid) {
                    record = record.phone_terminal()?;
                }
                Some(record)
            })
            .collect();
        // Commit recovery before pruning: even an expired intent must not resurrect a chat.
        if records.len() != before
            || records
                .iter()
                .any(|r| closed.contains_key(&r.start.session_uid))
        {
            let bytes = serde_json::to_vec_pretty(&records)
                .map_err(|e| format!("encode chat registry recovery: {e}"))?;
            atomic_write(&path, &bytes)?;
        }
        let pruned = prune_closed(&mut closed, now);
        if legacy || pruned {
            write_closed(&closed_path, &closed)?;
        }
        let deliveries: Vec<LoggedDelivery> = match std::fs::read(&delivery_path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| "invalid persisted delivery log".to_owned())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                return Err(format!(
                    "read delivery log {}: {e}",
                    delivery_path.display()
                ))
            }
        };
        let mut loaded = HashMap::new();
        #[cfg(target_os = "macos")]
        let mut pane_inflight = HashSet::new();
        for mut delivery in deliveries {
            if uuid::Uuid::parse_str(&delivery.id).is_err()
                || !["delivered", "failed", "held"].contains(&delivery.status.as_str())
                || loaded.contains_key(&delivery.id)
            {
                return Err("invalid delivery log identity or outcome".into());
            }
            #[cfg(target_os = "macos")]
            if delivery.status == "held" && delivery.detail == "awaiting pane receipt" {
                pane_inflight.insert(delivery.id.clone());
                loaded.insert(delivery.id.clone(), delivery);
                continue;
            }
            if delivery.status == "held" {
                delivery.detail =
                    "outcome unknown after agent restart; never retried automatically".into();
            }
            loaded.insert(delivery.id.clone(), delivery);
        }
        let app = Arc::new(AppLink::default());
        #[cfg(target_os = "macos")]
        let chat_machine = machine.clone();
        let proxy = McpProxy::start(machine, app.clone())?;
        let host = Arc::new(Self {
            chats: Arc::downgrade(chats),
            #[cfg(target_os = "macos")]
            machine: chat_machine,
            proxy,
            app,
            link: Mutex::new(LinkState {
                deliveries: loaded,
                #[cfg(target_os = "macos")]
                pane_inflight,
                ..Default::default()
            }),
            records: Mutex::default(),
            path,
            acp_path,
            acp_replay,
            acp_recovery: Mutex::new(()),
            acp_exit: std::sync::Condvar::new(),
            #[cfg(test)]
            acp_test_probe: None,
            workspace_root,
            task_owner: Default::default(),
            task_progress: Default::default(),
            delivery_path,
            closed_path,
            closed: Mutex::new(closed),
            task_events: Mutex::default(),
            snapshot_maintenance: Default::default(),
            #[cfg(target_os = "macos")]
            pane_receipts: tokio::sync::Notify::new(),
            pr_recipients: tokio::sync::watch::channel(0).0,
            pr_agent_recipients: Mutex::default(),
            browser_generation: std::sync::atomic::AtomicU64::new(1),
            browser_terminal_sessions: Default::default(),
            task_host_error: Mutex::new(String::new()),
            #[cfg(target_os = "macos")]
            workspace_catalog: std::sync::OnceLock::new(),
            task_recovery_notice: Mutex::new(None),
            #[cfg(target_os = "macos")]
            attention: Default::default(),
        });
        let mut uids = HashSet::new();
        let mut ids = HashSet::new();
        let mut repaired_acp = false;
        for mut record in records.into_iter().chain(acp_records) {
            // Earlier agents saved a rejection's tools-off into the record, so
            // the chat started without tools on every later agent start.
            if repair_tools && record.stripped_by_rejection() {
                eprintln!(
                    "[agent] GitTerm tools restored for chat {} (caller {}), saved off by an earlier rejection",
                    record.chat_id, record.start.session_uid
                );
                record.start.gitterm_tools = true;
                repaired_acp |= record.acp.is_some();
            }
            super::server::validate_claude_session_id(&record.chat_id)
                .map_err(|e| e.message().to_owned())?;
            if !ids.insert(record.chat_id.clone())
                || (!record.is_phone_terminal()
                    && !record
                        .acp
                        .as_ref()
                        .is_some_and(acp::Registration::is_closed)
                    && !uids.insert(record.start.session_uid.clone()))
            {
                return Err("duplicate persisted chat identity".into());
            }
            if record.acp.is_none() {
                validate_start(&record.start, true).map_err(|e| e.message().to_owned())?;
                if record.is_persistable() {
                    if record.confirmed && record.start.resume.is_none() {
                        return Err("registry contains a non-resumable chat".into());
                    }
                    if record.is_confirmed() {
                        host.restore_record(chats, &record, true)?;
                    } else {
                        record.recovery_required = true;
                    }
                } else if record.phone_start.is_none() {
                    return Err("registry contains a non-resumable chat".into());
                }
            }
            host.records
                .lock()
                .expect("registry poisoned")
                .insert(record.chat_id.clone(), record);
        }
        host.save()?;
        if repaired_acp {
            host.write_acp_records(&host.records.lock().expect("registry poisoned"))?;
        }
        host.save_deliveries(&host.link.lock().expect("task link poisoned"))?;
        Ok(host)
    }

    pub(super) fn owns_tasks(&self) -> bool {
        self.app.tasks.lock().expect("task MCP poisoned").is_some()
    }

    pub(super) fn install_task_owner(&self, owner: &Arc<super::task_host::AgentTaskHost>) {
        *self.task_owner.write().unwrap() = Arc::downgrade(owner);
    }

    pub(super) fn task_progress(&self) -> &Arc<super::task_host::progress::Inbox> {
        &self.task_progress
    }

    // Only a local-owner admission can bind a registered chat to a task session.
    fn admit_task_progress(&self, record: &Record) {
        if record.phone_start.is_none()
            && !record.tools_rejected
            && record.acp.as_ref().is_none_or(|acp| !acp.is_closed())
        {
            #[cfg(target_os = "macos")]
            let workspace = match &record.acp {
                Some(acp) => acp.attention_workspace(),
                None => record.start.workspace_uid.as_deref(),
            };
            self.task_progress.admit_chat(
                &record.chat_id,
                &record.start.session_uid,
                #[cfg(target_os = "macos")]
                workspace,
                #[cfg(target_os = "macos")]
                self.workspace_catalog(),
            );
        }
    }

    fn admit_acp_workspace(
        &self,
        record: &Record,
        _workspace: &gitterm_core::workspace_config::WorkspaceConfig<String>,
    ) {
        if record.tools_rejected || !record.start.gitterm_tools {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(uid) = _workspace.workspace_uid.as_deref() {
            self.task_progress.admit_chat(
                &record.chat_id,
                &record.start.session_uid,
                Some(uid),
                self.workspace_catalog(),
            );
        }
        #[cfg(not(target_os = "macos"))]
        self.admit_task_progress(record);
    }

    fn observe_task_progress(&self, chat_id: &str, event: &HarnessEvent) {
        if let Some(owner) = self.task_owner.read().unwrap().upgrade() {
            owner.observe_chat_progress(chat_id, event);
        }
    }

    fn discard_task_progress(&self, chat_id: &str) {
        self.task_progress.discard_chat(chat_id);
    }

    pub(super) fn snapshot_facts_dir(
        self: &Arc<Self>,
        desktop: &Path,
    ) -> gitterm_core::turn_snapshots::FactsDirectory {
        let host = Arc::downgrade(self);
        let historical = gitterm_core::chat_facts::facts_dir(desktop);
        gitterm_core::turn_snapshots::FactsDirectory::Current(Arc::new(move || {
            host.upgrade()
                .and_then(|host| host.task_owner.read().unwrap().upgrade())
                .map_or_else(|| historical.clone(), |owner| owner.chat_facts_dir())
        }))
    }

    pub(super) fn install_snapshot_maintenance(
        &self,
        sender: mpsc::UnboundedSender<super::server::maintenance::ClosedChat>,
    ) {
        let _ = self.snapshot_maintenance.set(sender);
    }

    fn maintain_closed_snapshots(&self, chat_id: &str, start: &RemoteClaudeChatStart) {
        let Some((sender, id)) = self.snapshot_maintenance.get().zip(start.resume.as_ref()) else {
            return;
        };
        // A running recorder already cancels publication and performs its
        // close cleanup. Cover saved and never-launched chats here.
        if self
            .chats
            .upgrade()
            .and_then(|chats| chats.get(chat_id))
            .is_some_and(|chat| chat.has_live_process())
        {
            return;
        }
        if sender
            .send(super::server::maintenance::ClosedChat {
                id: id.clone(),
                checkout: PathBuf::from(&start.cwd),
            })
            .is_err()
        {
            eprintln!("[turns] could not enqueue closed chat snapshot maintenance");
        }
    }

    fn record_tab_close(&self, uid: &str) -> Result<bool, String> {
        let mut closed = self.closed.lock().expect("requested closes poisoned");
        let now = close_time();
        let mut next = closed.clone();
        let pruned = prune_closed(&mut next, now);
        let inserted = !next.contains_key(uid);
        if inserted {
            if next.len() == MAX_CLOSED_CHATS {
                let oldest = next
                    .iter()
                    .min_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)))
                    .map(|(uid, _)| uid.clone())
                    .expect("full close log");
                next.remove(&oldest);
            }
            next.insert(uid.to_owned(), now);
        }
        if inserted || pruned {
            write_closed(&self.closed_path, &next)?;
            *closed = next;
        }
        Ok(inserted)
    }

    #[cfg(test)]
    pub(super) fn seed_closed_health_fixture(&self, count: usize) {
        let now = close_time();
        self.closed
            .lock()
            .unwrap()
            .extend((0..count).map(|row| (format!("fixture-closed-{row}"), now)));
    }

    /// A close becomes visible after registry removal commits; startup finishes
    /// durable intents before restoring the registry.
    pub fn closed_session_uids(&self) -> Vec<String> {
        let records = self.records.lock().expect("registry poisoned");
        let closed = self.closed.lock().expect("requested closes poisoned");
        if closed.is_empty() {
            return Vec::new();
        }
        let now = close_time();
        let live: std::collections::HashSet<_> = records
            .values()
            .filter(|record| record.has_live_uid())
            .map(|record| record.start.session_uid.as_str())
            .collect();
        closed
            .iter()
            .filter(|(uid, at)| {
                now.saturating_sub(**at) <= CLOSE_RETENTION_SECS && !live.contains(uid.as_str())
            })
            .map(|(uid, _)| uid.clone())
            .collect()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn uid_is_registered(&self, uid: &str) -> bool {
        self.records
            .lock()
            .expect("registry poisoned")
            .values()
            .any(|record| {
                record.acp.is_none()
                    && !record.is_phone_terminal()
                    && record.start.session_uid == uid
            })
    }

    pub(super) fn install_browser_terminal_sessions(
        &self,
        sessions: &Arc<super::sessions::SessionManager>,
    ) {
        let _ = self.browser_terminal_sessions.set(Arc::downgrade(sessions));
    }

    fn browser_terminal_live(&self, uid: &str) -> bool {
        self.browser_terminal_sessions
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|sessions| sessions.local_browser_terminal_live_or_starting(uid))
    }

    #[cfg(test)]
    pub(super) fn browser_terminal_caller(&self, uid: &str) -> bool {
        self.browser_terminal_generation(uid).is_some()
    }

    pub(super) fn browser_terminal_generation(&self, uid: &str) -> Option<u64> {
        let app = self.app.state.lock().expect("app link poisoned");
        if !app.ready {
            return None;
        }
        app.browser_callers.get(uid).copied().or_else(|| {
            app.browser_launches
                .get(uid)
                .filter(|grant| grant.is_current() && self.browser_terminal_live(uid))
                .map(|grant| grant.generation)
        })
    }

    pub(super) fn require_browser_link(&self, link_generation: &str) -> Result<(), String> {
        let app = self.app.state.lock().expect("app link poisoned");
        if app.link_generation != link_generation || !app.ready {
            return Err("browser snapshot requires its Ready app link".into());
        }
        Ok(())
    }

    /// The local-owner StartSession route already admitted this managed UID.
    /// Register before spawning its command, which can use the endpoint before
    /// GPUI receives the first PTY event. The next publication reconciles it.
    pub(super) fn begin_browser_terminal(&self, uid: &str) -> Option<u64> {
        let link = self.link.lock().expect("task link poisoned");
        if !link.browser_ready {
            return None;
        }
        let mut app = self.app.state.lock().expect("app link poisoned");
        if !app.ready || app.browser_callers.contains_key(uid) {
            return None;
        }
        if app
            .browser_launches
            .get(uid)
            .is_some_and(BrowserLaunchGrant::is_current)
        {
            return None;
        }
        let generation = self
            .browser_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        app.browser_launches.insert(
            uid.into(),
            BrowserLaunchGrant {
                generation,
                expires_at: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
            },
        );
        Some(generation)
    }

    pub(super) fn abort_browser_terminal(&self, uid: &str, generation: u64) {
        let mut app = self.app.state.lock().expect("app link poisoned");
        if app
            .browser_launches
            .get(uid)
            .is_some_and(|grant| grant.generation == generation)
        {
            app.browser_launches.remove(uid);
        }
    }

    pub(super) fn set_browser_callers(
        &self,
        callers: &[String],
        link_generation: &str,
    ) -> Result<(), String> {
        let mut app = self.app.state.lock().expect("app link poisoned");
        if app.link_generation != link_generation {
            return Err("stale browser app link generation".into());
        }
        if !app.ready && !callers.is_empty() {
            return Err("browser terminal callers require a Ready app".into());
        }
        let callers: HashSet<_> = callers.iter().cloned().collect();
        app.browser_callers.retain(|uid, _| callers.contains(uid));
        for uid in callers {
            let launch_generation = app
                .browser_launches
                .remove(&uid)
                .filter(BrowserLaunchGrant::is_current)
                .map(|grant| grant.generation);
            app.browser_callers.entry(uid).or_insert_with(|| {
                launch_generation.unwrap_or_else(|| {
                    self.browser_generation
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                })
            });
        }
        // An in-flight publication can predate the new pane. Keep the
        // launch grant while its PTY is live and its adoption window is open.
        app.browser_launches
            .retain(|uid, grant| grant.is_current() && self.browser_terminal_live(uid));
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn browser_caller_generation(&self, uid: &str) -> u64 {
        if self
            .agent_chats()
            .iter()
            .any(|chat| chat.session_uid == uid)
        {
            0
        } else {
            let app = self.app.state.lock().expect("app link poisoned");
            app.browser_callers
                .get(uid)
                .copied()
                .or_else(|| {
                    app.browser_launches
                        .get(uid)
                        .filter(|grant| grant.is_current())
                        .map(|grant| grant.generation)
                })
                .unwrap_or(app.browser_generation)
        }
    }

    pub(super) fn browser_terminal_environment(
        &self,
        uid: &str,
    ) -> Result<Option<[(String, String); 2]>, String> {
        use gitterm_browser::browser_mcp::BrowserMcpEndpoint;
        self.app
            .browser
            .lock()
            .expect("browser MCP poisoned")
            .clone()
            .map(|(url, token)| {
                BrowserMcpEndpoint::from_local_owner(url, token)
                    .map(|endpoint| endpoint.terminal_environment(Some(uid)))
            })
            .transpose()
    }

    pub(super) fn install_browser(&self, browser: Option<(String, String)>) {
        {
            let mut current = self.app.browser.lock().expect("browser MCP poisoned");
            if *current == browser {
                return;
            }
            *current = browser;
        }
        self.browser_ui_changed();
    }

    pub(super) fn browser_ui_changed(&self) {
        let mut link = self.link.lock().expect("task link poisoned");
        link.browser_revision += 1;
        Self::send_browser_revision(&link);
    }

    fn send_browser_revision(link: &LinkState) {
        if let (true, Some(sender)) = (link.browser_ready, &link.sender) {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(task_host_event::Message::BrowserRevision(
                    link.browser_revision,
                )),
            }));
        }
    }

    pub(super) fn set_task_host_error(&self, error: String) {
        let link = self.link.lock().expect("task link poisoned");
        let mut current = self
            .task_host_error
            .lock()
            .expect("task host status poisoned");
        if *current == error {
            return;
        }
        *current = error.clone();
        if let (true, Some(sender)) = (link.replay_done, &link.sender) {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(task_host_event::Message::TaskHostErrorChanged(error)),
            }));
        }
    }

    pub(super) fn set_task_recovery_notice(&self, notice: String) {
        let link = self.link.lock().expect("task link poisoned");
        *self
            .task_recovery_notice
            .lock()
            .expect("task notice poisoned") = Some(notice);
        if link.replay_done {
            self.send_task_recovery_notice(&link);
        }
    }

    fn send_task_recovery_notice(&self, link: &LinkState) {
        let notice = self
            .task_recovery_notice
            .lock()
            .expect("task notice poisoned");
        if let (Some(sender), Some(notice)) = (&link.sender, notice.as_ref()) {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(task_host_event::Message::TaskRecoveryNotice(notice.clone())),
            }));
        }
    }

    pub(super) fn install_tasks(&self, tasks: Option<super::mcp_proxy::OwnedTasks>) {
        *self.app.tasks.lock().expect("task MCP poisoned") = tasks;
    }

    pub(super) fn install_task_events(&self, sender: Option<mpsc::UnboundedSender<ChatState>>) {
        *self.task_events.lock().expect("task events poisoned") = sender;
    }

    fn task_chat_state(&self, state: ChatState) {
        if let Some(sender) = &*self.task_events.lock().expect("task events poisoned") {
            let _ = sender.send(state);
        }
    }

    pub(super) fn pr_recipient_revisions(&self) -> tokio::sync::watch::Receiver<u64> {
        self.pr_recipients.subscribe()
    }

    fn pr_recipients_changed(&self) {
        self.pr_recipients.send_modify(|revision| *revision += 1);
    }

    fn update_pr_recipient(&self, uid: &str, conversation: Option<&str>) {
        let mut recipients = self
            .pr_agent_recipients
            .lock()
            .expect("PR recipients poisoned");
        if recipients.get(uid).map(String::as_str) == conversation {
            return;
        }
        if let Some(conversation) = conversation {
            recipients.insert(uid.into(), conversation.into());
        } else {
            recipients.remove(uid);
        }
        self.pr_recipients_changed();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn watch_codex_sessions(&self, home: &Path) {
        if let Some(chats) = self.chats.upgrade() {
            chats.watch_codex_sessions(home);
        }
    }

    pub(super) fn agent_chats(&self) -> Vec<super::claude_chats::ChatInfo> {
        let Some(chats) = self.chats.upgrade() else {
            return Vec::new();
        };
        let records = self.records.lock().expect("registry poisoned");
        chats
            .list_with_acp()
            .into_iter()
            .filter(|chat| {
                records
                    .get(&chat.chat_id)
                    .is_some_and(|r| r.start.gitterm_tools)
            })
            .collect()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn live_chat_info(&self) -> Vec<super::claude_chats::ChatInfo> {
        self.chats
            .upgrade()
            .map_or_else(Vec::new, |chats| chats.list_with_acp())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn acp_caller_owner<'a>(
        &self,
        catalog: &acp::catalog::Catalog<'a>,
        chat: &super::claude_chats::ChatInfo,
        check_checkout: bool,
    ) -> Result<&'a gitterm_core::workspace_config::WorkspaceConfig<String>, String> {
        let records = self.records.lock().expect("registry poisoned");
        let record = records
            .get(&chat.chat_id)
            .ok_or("missing ACP registration")?;
        if !record.start.gitterm_tools || record.tools_rejected || !record.matches_live_acp(chat) {
            return Err("ACP caller identity changed".into());
        }
        let owner = catalog.owner(record)?;
        if check_checkout {
            drop(records);
            owner
                .validate_cwd(&chat.cwd)
                .map_err(|error| error.message().to_owned())?;
        }
        let workspace = owner.workspace;
        if !workspace.active {
            return Err("calling workspace is closed or unknown".into());
        }
        Ok(workspace)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn live_acp_caller(
        &self,
        uid: &str,
    ) -> Result<Option<(super::claude_chats::ChatInfo, String)>, String> {
        self.live_acp_caller_with(uid, false)
    }

    #[cfg(target_os = "macos")]
    fn live_acp_caller_with(
        &self,
        uid: &str,
        bootstrap: bool,
    ) -> Result<Option<(super::claude_chats::ChatInfo, String)>, String> {
        let id = format!("acp-{uid}");
        let Some(registry) = self.chats.upgrade() else {
            return Err("agent shutting down".into());
        };
        let records = self.records.lock().expect("registry poisoned");
        let live = registry.get(&id);
        let Some(record) = records.get(&id) else {
            return if live.is_none() {
                Ok(None)
            } else {
                Err("missing ACP registration".into())
            };
        };
        if record.acp.is_none() {
            return Ok(None);
        }
        let live = live.ok_or("ACP caller is closed or unknown")?;
        let chat = live.info().ok_or("ACP caller is closed or unknown")?;
        if !record.start.gitterm_tools
            || record.tools_rejected
            || !(record.matches_live_acp(&chat) || bootstrap && record.matches_reserved_acp(&chat))
        {
            return Err("ACP caller identity changed or is awaiting provider confirmation".into());
        }
        let generation = live
            .runtime_generation()
            .ok_or("missing ACP runtime generation")?
            .to_owned();
        Ok(Some((chat, generation)))
    }

    pub(super) fn has_live_snapshot_chat(&self, id: &str) -> bool {
        self.chats.upgrade().is_some_and(|chats| {
            chats
                .list_with_acp()
                .iter()
                .any(|chat| chat.claude_session_id.as_deref() == Some(id) || chat.session_uid == id)
        })
    }

    pub(super) fn hosted_claude_sessions(&self) -> HashSet<String> {
        self.chats
            .upgrade()
            .into_iter()
            .flat_map(|chats| chats.list())
            .filter_map(|chat| chat.claude_session_id)
            .collect()
    }

    pub(super) fn validate_delivery(
        &self,
        request: &gitterm_core::task_host::exec::DeliveryRequest,
    ) -> Result<(), String> {
        let link = self.link.lock().expect("task link poisoned");
        if link.deliveries.get(&request.id).is_some_and(|previous| {
            previous.session_uid != request.session_uid || previous.prompt != request.prompt
        }) {
            return Err("delivery id reused with different contents".into());
        }
        Ok(())
    }

    pub(super) fn delivery_receipt(&self, id: &str) -> Option<DeliveryResult> {
        self.link
            .lock()
            .expect("task link poisoned")
            .deliveries
            .get(id)
            .map(LoggedDelivery::result)
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn drain_pane_receipts(&self, timeout: std::time::Duration) {
        use tokio::time::{timeout_at, Instant};
        let deadline = Instant::now() + timeout;
        self.link
            .lock()
            .expect("task link poisoned")
            .pane_drain_until = Some(deadline);
        let _ = timeout_at(deadline, async {
            loop {
                let changed = self.pane_receipts.notified();
                {
                    let link = self.link.lock().expect("task link poisoned");
                    if link.sender.is_none() || link.pane_inflight.is_empty() {
                        break;
                    }
                }
                changed.await;
            }
        })
        .await;
        self.link
            .lock()
            .expect("task link poisoned")
            .pane_drain_until = None;
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)]
    pub(super) fn pane_delivery_result(
        &self,
        result: super::protocol::v6::PaneDeliveryResult,
    ) -> Result<(), Status> {
        let mut link = self.link.lock().expect("task link poisoned");
        if !link
            .pane_drain_until
            .is_some_and(|until| tokio::time::Instant::now() <= until)
            || !self.app.state.lock().expect("app link poisoned").ready
            || !link.pane_inflight.contains(&result.id)
        {
            return Err(Status::failed_precondition(PANE_DELIVERY_RETIRED));
        }
        if !matches!(result.status.as_str(), "delivered" | "held" | "failed") {
            return Err(Status::invalid_argument("unknown pane receipt status"));
        }
        let row = link
            .deliveries
            .get_mut(&result.id)
            .expect("pane receipt has a known ID");
        let previous = row.clone();
        settle_pane_delivery(row, result.status, result.detail);
        if let Err(error) = self.save_deliveries(&link) {
            link.deliveries.insert(result.id, previous);
            return Err(Status::internal(error));
        }
        link.pane_inflight.remove(&result.id);
        self.pane_receipts.notify_waiters();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn import_pane_receipts(
        &self,
        receipts: std::collections::BTreeMap<
            String,
            gitterm_core::remote::task_host_link::PaneDeliveryResult,
        >,
    ) -> Result<
        std::collections::BTreeMap<
            String,
            gitterm_core::remote::task_host_link::PaneDeliveryResult,
        >,
        String,
    > {
        let mut link = self.link.lock().expect("task link poisoned");
        let mut previous = Vec::new();
        let mut provenance = std::collections::BTreeMap::new();
        for (id, receipt) in receipts {
            let Some(row) = link.deliveries.get_mut(&id) else {
                provenance.insert(id, receipt);
                continue;
            };
            if row.status == "held" {
                previous.push(row.clone());
                settle_pane_delivery(row, receipt.status, receipt.detail);
            }
        }
        // A pane that closed before confirming its submission has an
        // uncertain outcome. Finalize it without sending the prompt again.
        let pending = std::mem::take(&mut link.pane_inflight);
        for id in &pending {
            if let Some(row) = link
                .deliveries
                .get_mut(id)
                .filter(|row| row.status == "held")
            {
                previous.push(row.clone());
                settle_pane_delivery(
                    row,
                    "held".into(),
                    "No final receipt from the retired pane".into(),
                );
            }
        }
        if !previous.is_empty() {
            if let Err(error) = self.save_deliveries(&link) {
                link.pane_inflight = pending;
                for row in previous {
                    link.deliveries.insert(row.id.clone(), row);
                }
                return Err(error);
            }
        }
        Ok(provenance)
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn config(&self, start: &RemoteClaudeChatStart) -> Result<ClaudeSessionConfig, Status> {
        let cwd = super::server::canonical_dir(&start.cwd, "cwd")?;
        Ok(self.config_at(start, cwd))
    }
    fn config_at(&self, start: &RemoteClaudeChatStart, cwd: PathBuf) -> ClaudeSessionConfig {
        let mut config = start.clone().into_config(cwd);
        if start.gitterm_tools {
            let caller: String =
                url::form_urlencoded::byte_serialize(start.session_uid.as_bytes()).collect();
            config.mcp_servers.push(ClaudeMcpServer {
                config: serde_json::json!({"mcpServers":{
                    "gitterm_tasks":{"type":"http","url":format!("{}/tasks/mcp?caller={caller}",self.proxy.endpoint),"headers":{"Authorization":"Bearer ${GITTERM_V6_AGENT_MCP_TOKEN}"}},
                    "gitterm_browser":{"type":"http","url":format!("{}/browser/mcp?caller={caller}",self.proxy.endpoint),"headers":{"Authorization":"Bearer ${GITTERM_V6_AGENT_MCP_TOKEN}"}}
                }}),
                allowed_tools: start.allowed_tools.clone(),
                env: vec![("GITTERM_V6_AGENT_MCP_TOKEN".into(), self.proxy.token.clone())],
                public_env: Vec::new(),
            });
        }
        config
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn start(
        &self,
        start: RemoteClaudeChatStart,
        after: Option<u64>,
        local: bool,
    ) -> Result<ChatAttachment, Status> {
        self.start_recorded(start, after, false, local, None)
    }

    // Run on a blocking worker: rebinding may wait for the detached provider to exit.
    #[allow(clippy::result_large_err)]
    pub(super) fn open_durable(
        &self,
        mut start: RemoteClaudeChatStart,
        after: Option<u64>,
        snapshots: Option<ClaudeSnapshots>,
        launch: bool,
        iced_root: &Path,
        local: bool,
    ) -> Result<ChatAttachment, Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        let (link, mut records, previous_id) = loop {
            let link = self.link.lock().expect("task link poisoned");
            let mut records = self.records.lock().expect("registry poisoned");
            if self
                .closed
                .lock()
                .expect("requested closes poisoned")
                .contains_key(&start.session_uid)
            {
                return Err(Status::not_found("saved Claude chat was closed"));
            }
            if let Some(record) = records
                .values_mut()
                .find(|r| r.start.session_uid == start.session_uid && !r.is_phone_terminal())
            {
                if record.acp.is_some() {
                    return Err(Status::already_exists("session UID belongs to an ACP chat"));
                }
                let same_workspace = if record.is_durable() {
                    record.start.workspace_uid == start.workspace_uid
                } else {
                    record.start.workspace == start.workspace
                };
                let same_checkout = if record.is_durable() {
                    record.start.cwd == start.cwd
                } else {
                    super::server::canonical_dir(&record.start.cwd, "registered cwd")?
                        == Path::new(&start.cwd)
                };
                let mismatch =
                    || Status::already_exists("session_uid already belongs to another Claude chat");
                if !record.start.persist || !same_workspace || !same_checkout {
                    return Err(mismatch());
                }
                if let Some(requested) = start
                    .resume
                    .as_deref()
                    .filter(|resume| record.start.resume.as_deref() != Some(*resume))
                {
                    let current = record.start.resume.as_deref().ok_or_else(mismatch)?;
                    if !local
                        || !chats
                            .fresh_start_replaces(current, requested)
                            .map_err(Status::data_loss)?
                    {
                        return Err(mismatch());
                    }
                }
                let id = record.chat_id.clone();
                if !record.is_durable() {
                    if !record.is_confirmed() {
                        return Err(Status::failed_precondition(
                            "wait for the existing Claude launch to confirm",
                        ));
                    }
                    let previous = record.clone();
                    record.start.workspace_uid = start.workspace_uid;
                    record.start.cwd = start.cwd;
                    if let Err(error) = self.write_records(&records) {
                        records.insert(id, previous);
                        return Err(Status::internal(error));
                    }
                    if let Some(chat) = chats.get(&id) {
                        chat.require_durable_identity();
                    }
                }
                drop(records);
                drop(link);
                self.restore_missing(&id)?;
                self.admit_legacy_resume(&id, iced_root)?;
                if let (Some(chat), Some(snapshots)) = (chats.get(&id), snapshots) {
                    chat.set_snapshots(snapshots);
                }
                let attachment = chats
                    .open_reserved(&id, after, true, launch)
                    .ok_or_else(|| Status::unavailable("Claude chat exited while attaching"))?;
                if local {
                    self.admit_registered_task_chat(&id);
                }
                return Ok(attachment);
            }

            if records.values().any(|record| {
                record.start.session_uid == start.session_uid
                    && record.is_phone_terminal()
                    && !(record.start.resume.is_some() && record.start.resume == start.resume)
            }) {
                return Err(Status::already_exists(
                    "session_uid already belongs to a phone start",
                ));
            }
            let previous_id = resumable_chat_id(&records, start.resume.as_deref());
            if let Some(id) = &previous_id {
                if !local {
                    return Err(Status::already_exists(
                        "Claude provider identity belongs to another registration",
                    ));
                }
                if let Some(chat) = chats.get(id) {
                    drop(records);
                    drop(link);
                    let detached = tokio::runtime::Handle::current()
                        .block_on(chat.stop_for_rebind())
                        .map_err(Status::unavailable)?;
                    if !detached {
                        return Err(Status::already_exists(
                            "This chat is already open in another tab",
                        ));
                    }
                    // Recheck ownership after exit. Another opener may have won the race.
                    continue;
                }
            }
            break (link, records, previous_id);
        };
        let previous = previous_id.as_ref().map(|id| records[id].clone());
        let legacy = start.resume.is_some();
        let read_only = if legacy && previous.as_ref().is_none_or(|r| r.legacy_pending) {
            legacy_resume_gate(iced_root)
        } else {
            None
        };
        if let Some(previous) = &previous {
            start.model.clone_from(&previous.start.model);
            start
                .permission_mode
                .clone_from(&previous.start.permission_mode);
            start.effort.clone_from(&previous.start.effort);
        }
        let legacy_pending = read_only.is_some();
        let allowed = self.owns_tasks() || !start.gitterm_tools || link.sender.is_none();
        let id = uuid::Uuid::new_v4().to_string();
        let mut config = self.config_at(&start, PathBuf::from(&start.cwd));
        config.snapshot_facts_dir = snapshots;
        let identity = metadata(&start);
        if let Some(previous) = &previous {
            records.remove(&previous.chat_id);
            if let Some(terminal) = previous.phone_terminal() {
                records.insert(terminal.chat_id.clone(), terminal);
            }
        }
        records.insert(
            id.clone(),
            Record {
                chat_id: id.clone(),
                start,
                confirmed: legacy,
                allowed_tools_set: true,
                acp: None,
                legacy_pending,
                recovery_required: false,
                tools_rejected: false,
                phone_start: None,
            },
        );
        if let Err(error) = self.write_records(&records) {
            records.remove(&id);
            if let Some(previous) = previous {
                records.insert(previous.chat_id.clone(), previous);
            }
            return Err(Status::internal(error));
        }
        if let Err(error) =
            chats.restore_registered(id.clone(), config, identity, allowed, read_only)
        {
            records.remove(&id);
            if let Some(previous) = previous {
                records.insert(previous.chat_id.clone(), previous);
            }
            self.write_records(&records).map_err(Status::internal)?;
            return Err(Status::already_exists(error));
        }
        if let Some(previous) = &previous {
            self.task_progress.forget_chat(&previous.chat_id);
        }
        // A replacement gets a new stream id so an in-flight attach authorized for
        // the old workspace cannot use its old chat id to reach this registration.
        let attachment = chats
            .open_reserved(&id, after, false, false)
            .ok_or_else(|| Status::unavailable("Claude chat exited while attaching"))?;
        if local {
            self.admit_task_progress(&records[&id]);
        }
        drop(records);
        drop(link);
        if launch {
            attachment.chat.request_launch();
        }
        self.registered(&id);
        Ok(attachment)
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn admit_legacy_resume(&self, id: &str, iced_root: &Path) -> Result<(), Status> {
        let mut records = self.records.lock().expect("registry poisoned");
        if !records.get(id).is_some_and(|record| record.legacy_pending) {
            return Ok(());
        }
        let reason = legacy_resume_gate(iced_root);
        let chat = self.chats.upgrade().and_then(|chats| chats.get(id));
        if reason.is_some() {
            if let Some(chat) = chat {
                chat.set_legacy_resume_reason(reason);
            }
            return Ok(());
        }
        records
            .get_mut(id)
            .expect("legacy record checked")
            .legacy_pending = false;
        if let Err(error) = self.write_records(&records) {
            records
                .get_mut(id)
                .expect("legacy record checked")
                .legacy_pending = true;
            return Err(Status::internal(error));
        }
        if let Some(chat) = chat {
            chat.set_legacy_resume_reason(None);
        }
        Ok(())
    }

    pub(super) fn admit_registered_task_chat(&self, chat_id: &str) {
        if let Some(record) = self.records.lock().unwrap().get(chat_id) {
            if self
                .chats
                .upgrade()
                .and_then(|chats| chats.get(chat_id))
                .is_some_and(|chat| chat.info().is_some())
            {
                self.admit_task_progress(record);
            }
        }
    }

    fn task_progress_chat_ready(&self, chat_id: &str) -> bool {
        self.chats
            .upgrade()
            .and_then(|chats| chats.get(chat_id))
            .is_some_and(|chat| chat.has_reported_ready())
    }

    pub(super) fn durable_start(&self, chat_id: &str) -> Option<RemoteClaudeChatStart> {
        self.records
            .lock()
            .expect("registry poisoned")
            .get(chat_id)
            .filter(|record| record.is_durable())
            .map(|record| record.start.clone())
    }

    #[allow(clippy::result_large_err)]
    pub fn start_saved(
        &self,
        start: RemoteClaudeChatStart,
        after: Option<u64>,
    ) -> Result<ChatAttachment, Status> {
        validate_start(&start, true)?;
        self.start_recorded(start, after, true, false, None)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_workspace_catalog(
        &self,
        writer: super::workspace_catalog::CatalogWriter,
    ) {
        assert!(
            self.workspace_catalog.set(writer).is_ok(),
            "catalog already installed"
        );
        self.workspace_catalog()
            .unwrap()
            .install_task_progress(&self.task_progress);
    }

    #[cfg(test)]
    #[cfg(target_os = "macos")]
    pub(super) fn install_catalog_fixture(&self, source: &Path, agent: &Path) {
        use super::workspace_catalog::{initialize, Activation, CatalogWriter};

        let document = match std::fs::read(source.join("workspaces.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                serde_json::from_value(serde_json::json!({"active_workspace": 0, "workspaces": []}))
                    .unwrap()
            }
            Err(error) => panic!("Read fixture workspaces: {error}"),
        };
        let writer = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    initialize(
                        agent,
                        Activation {
                            source: source.canonicalize().unwrap(),
                            source_identity: None,
                            backup: None,
                            source_file: None,
                            replaces: None,
                        },
                        document,
                    )
                    .unwrap();
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(CatalogWriter::start(agent.to_owned()))
                        .unwrap()
                })
                .join()
                .unwrap()
        });
        self.install_workspace_catalog(writer);
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_attention(&self, attention: Arc<super::attention_service::AttentionHub>) {
        assert!(
            self.attention.set(attention).is_ok(),
            "Attention already installed"
        );
    }

    #[cfg(target_os = "macos")]
    pub(super) fn observe_attention(&self, chat_id: &str, event: &HarnessEvent) {
        if !super::attention_service::AttentionHub::observes_chat(event) {
            return;
        }
        let Some(attention) = self.attention() else {
            return;
        };
        let target = self
            .records
            .lock()
            .unwrap()
            .get(chat_id)
            .filter(|record| record.phone_start.is_none() && record.start.gitterm_tools)
            .and_then(|record| {
                let workspace = match &record.acp {
                    Some(acp) => acp.attention_workspace(),
                    None => record.start.workspace_uid.as_deref(),
                }?;
                Some((
                    workspace.to_owned(),
                    record.start.session_uid.clone(),
                    record.start.workspace.clone(),
                ))
            });
        if let Some((workspace, session, title)) = target {
            attention.chat_event(&workspace, &session, &title, event);
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn attention(&self) -> Option<&Arc<super::attention_service::AttentionHub>> {
        self.attention.get()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn workspace_catalog(&self) -> Option<&super::workspace_catalog::CatalogWriter> {
        self.workspace_catalog.get()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn phone_workspace_uid(&self, chat_id: &str) -> Option<String> {
        let records = self.records.lock().expect("registry poisoned");
        let record = records.get(chat_id)?;
        record
            .start
            .workspace_uid
            .clone()
            .or_else(|| record.phone_start.as_ref()?.workspace_uid.clone())
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn start_phone(&self, request: PhoneStart<'_>) -> Result<StartReceipt, Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        let workspace = request.admit()?;
        let mut prepared: Option<Result<(RemoteClaudeChatStart, ClaudeSessionConfig), Status>> =
            None;
        let (link, mut records, start, config) =
            loop {
                let allow_auto = request.allows_auto();
                let link = self.link.lock().expect("task link poisoned");
                let records = self.records.lock().expect("registry poisoned");
                let phone = request.admit_phone()?;
                let closed = self
                    .closed
                    .lock()
                    .expect("requested closes poisoned")
                    .contains_key(&request.session_uid);
                let mut matching = records
                    .values()
                    .filter(|r| r.start.session_uid == request.session_uid);
                if let Some(record) = matching
                    .clone()
                    .find(|r| r.phone_start.is_some())
                    .or_else(|| matching.next())
                {
                    let original = record
                        .phone_start
                        .as_ref()
                        .filter(|start| {
                            start.pairing == request.pairing
                                && start.workspace_uid.as_ref().map_or_else(
                                    || record.start.workspace == workspace.name,
                                    |id| workspace.workspace_uid.as_ref() == Some(id),
                                )
                                && start.selection == request.selection
                        })
                        .ok_or_else(|| {
                            Status::already_exists("session_uid already belongs to another chat")
                        })?;
                    admit_start_mode(&phone, &original.settings.permission_mode, allow_auto)?;
                    if closed || original.terminal {
                        return Err(Status::already_exists("this start already ended"));
                    }
                    if !record.is_persistable()
                        && chats
                            .get(&record.chat_id)
                            .and_then(|chat| chat.info())
                            .is_none()
                    {
                        return Err(Status::unknown("start outcome is uncertain"));
                    }
                    return Ok(StartReceipt {
                        chat_id: record.chat_id.clone(),
                        session_uid: record.start.session_uid.clone(),
                        settings: original.settings.clone(),
                    });
                }
                if closed {
                    return Err(Status::already_exists("this session_uid was closed"));
                }
                if let Some(result) = prepared.take() {
                    let (start, config) = result?;
                    admit_start_mode(&phone, &start.permission_mode, allow_auto)?;
                    break (link, records, start, config);
                }
                drop(records);
                drop(link);
                // Read defaults and guidelines outside the watcher locks. The next
                // pass can return a receipt if another caller reserved the UID first.
                prepared = Some(request.resolve(&phone, &workspace, allow_auto).and_then(
                    |start| {
                        let config = self.config(&start)?;
                        Ok((start, config))
                    },
                ));
            };
        let metadata = metadata(&start);
        let chat_id = uuid::Uuid::new_v4().to_string();
        let settings = ClaudeLaunchSettings {
            model: start.model.clone(),
            effort: start.effort.clone(),
            permission_mode: start.permission_mode.clone(),
        };
        let record = Record {
            chat_id: chat_id.clone(),
            start,
            confirmed: false,
            allowed_tools_set: false,
            acp: None,
            legacy_pending: false,
            recovery_required: false,
            tools_rejected: false,
            phone_start: Some(PhoneStartRecord {
                pairing: request.pairing.to_owned(),
                selection: request.selection,
                settings: settings.clone(),
                workspace_uid: workspace.workspace_uid,
                terminal: false,
            }),
        };
        records.insert(chat_id.clone(), record);
        if let Err(error) = self.write_records(&records) {
            records.remove(&chat_id);
            return Err(Status::internal(error));
        }
        let allowed = self.owns_tasks() || link.sender.is_none();
        let attachment = chats
            .start_reserved_local(chat_id.clone(), config, metadata, allowed)
            .map_err(Status::already_exists)?;
        drop(records);
        drop(link);
        self.registered(&chat_id);
        drop(attachment);
        Ok(StartReceipt {
            chat_id,
            session_uid: request.session_uid,
            settings,
        })
    }

    #[allow(clippy::result_large_err)]
    pub fn start_anonymous(
        &self,
        config: ClaudeSessionConfig,
        after: Option<u64>,
    ) -> Result<ChatAttachment, Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        // An identified start may have recorded the session while the caller
        // was reading workspaces.json. Serialize the fallback with that start.
        let records = self.records.lock().expect("registry poisoned");
        if let Some(id) = resumable_chat_id(&records, config.resume.as_deref()) {
            drop(records);
            self.restore_missing(&id)?;
            chats
                .attach(&id, after)
                .ok_or_else(|| Status::unavailable("Claude chat exited while attaching"))
        } else {
            Ok(chats.start_or_attach(config, after))
        }
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn continue_phone(&self, wake: PhoneWake<'_>) -> Result<String, Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        let existing = {
            let link = self.link.lock().expect("task link poisoned");
            let records = self.records.lock().expect("registry poisoned");
            self.attach_known_phone_chat(&chats, &wake, &link, &records)?
        };
        let attachment = match existing {
            Some(attachment) => {
                self.registered(&attachment.opened.chat_id);
                attachment
            }
            None => {
                if matches!(wake.target, ContinueTarget::Chat) {
                    return Err(Status::not_found("chat is unavailable"));
                }
                let start = wake
                    .saved_start()?
                    .ok_or_else(|| Status::not_found("saved chat is unavailable"))?;
                if start.workspace_uid.is_some() {
                    wake.admit_start(&start)?;
                    validate_start(&start, true)?;
                    let attachment =
                        self.open_durable(start, None, None, true, wake.workspace_root(), false)?;
                    return Ok(attachment.opened.chat_id.clone());
                }
                self.start_recorded(start, None, true, false, Some(&wake))?
            }
        };
        let id = &attachment.opened.chat_id;
        if matches!(
            attachment.chat.read_only_reason(),
            Some(ICED_RESUME_BLOCKED | ICED_PROBE_FAILED)
        ) {
            self.admit_legacy_resume(id, wake.workspace_root())?;
            attachment.chat.request_launch();
        }
        Ok(id.clone())
    }

    #[allow(clippy::result_large_err)]
    fn attach_known_phone_chat(
        &self,
        chats: &Arc<ClaudeChatRegistry>,
        wake: &PhoneWake<'_>,
        link: &LinkState,
        records: &HashMap<String, Record>,
    ) -> Result<Option<ChatAttachment>, Status> {
        let running = match wake.target {
            ContinueTarget::Chat => chats.get(wake.id),
            ContinueTarget::Session => chats.running_by_session(wake.id),
        };
        if let Some(chat) = running {
            let info = chat
                .info()
                .ok_or_else(|| Status::not_found("chat is unavailable"))?;
            let workspace_uid = records.get(&info.chat_id).and_then(|record| {
                record
                    .start
                    .workspace_uid
                    .as_deref()
                    .or_else(|| record.phone_start.as_ref()?.workspace_uid.as_deref())
            });
            wake.admit_checkout(&info.workspace, workspace_uid, &info.cwd)?;
            return chat.attach_phone(None).map(Some).ok_or_else(|| {
                Status::failed_precondition("chat has no host-owned permission mode")
            });
        }
        let record = match wake.target {
            ContinueTarget::Chat => records
                .get(wake.id)
                .filter(|record| record.is_persistable()),
            ContinueTarget::Session => records.values().find(|record| {
                record.is_persistable() && record.start.resume.as_deref() == Some(wake.id)
            }),
        };
        let Some(record) = record else {
            return Ok(None);
        };
        wake.admit_start(&record.start)?;
        self.restore_linked_record(chats, link, record)?;
        Ok(chats
            .get(&record.chat_id)
            .and_then(|chat| chat.attach_phone(None)))
    }

    #[allow(clippy::result_large_err)]
    fn start_recorded(
        &self,
        start: RemoteClaudeChatStart,
        after: Option<u64>,
        from_workspace: bool,
        local: bool,
        wake: Option<&PhoneWake<'_>>,
    ) -> Result<ChatAttachment, Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        if wake.is_none() {
            if let Some(resume) = start.resume.as_deref() {
                self.restore_by_resume(resume)?;
            }
        }
        // A fast resumed process may report Ready on another runtime thread.
        // Reserve its record before the event watcher can observe that report.
        let link = self.link.lock().expect("task link poisoned");
        let allowed = self.owns_tasks() || !start.gitterm_tools || link.sender.is_none();
        let mut records = self.records.lock().expect("registry poisoned");
        if records.contains_key(&format!("acp-{}", start.session_uid)) {
            return Err(Status::already_exists("session UID belongs to an ACP chat"));
        }
        if let Some(wake) = wake {
            if let Some(attachment) = self.attach_known_phone_chat(&chats, wake, &link, &records)? {
                drop(records);
                drop(link);
                self.registered(&attachment.opened.chat_id);
                return Ok(attachment);
            }
            wake.admit_start(&start)?;
            validate_start(&start, true)?;
        }
        if records
            .values()
            .any(|record| record.is_durable() && record.start.session_uid == start.session_uid)
        {
            return Err(Status::failed_precondition(
                "Claude chat requires its owning workspace UID",
            ));
        }
        if records.values().any(|record| {
            record.start.session_uid == start.session_uid
                && record.phone_start.is_some()
                && chats.get(&record.chat_id).is_none()
                && !(record.is_phone_terminal()
                    && record.start.resume.is_some()
                    && record.start.resume == start.resume)
        }) {
            return Err(Status::already_exists(
                "session_uid already belongs to a phone start",
            ));
        }
        if from_workspace
            && self
                .closed
                .lock()
                .expect("requested closes poisoned")
                .contains_key(&start.session_uid)
        {
            return Err(Status::not_found("saved Claude chat was closed"));
        }
        let attachment = chats
            .start_local(self.config(&start)?, metadata(&start), after, allowed)
            .map_err(Status::already_exists)?;
        let attachment = if wake.is_some() {
            attachment
                .chat
                .attach_phone(None)
                .ok_or_else(|| Status::unavailable("Claude chat exited while attaching"))?
        } else {
            attachment
        };
        let chat_id = attachment.opened.chat_id.clone();
        use std::collections::hash_map::Entry;
        let save = match records.claude_entry(chat_id.clone()) {
            Entry::Vacant(entry) => {
                // An adopted process may have reported Ready before it had a record.
                let confirmed = attachment.chat.has_reported_ready();
                entry
                    .insert(Record {
                        chat_id: chat_id.clone(),
                        start,
                        confirmed,
                        allowed_tools_set: !from_workspace,
                        acp: None,
                        legacy_pending: false,
                        recovery_required: false,
                        tools_rejected: false,
                        phone_start: None,
                    })
                    .is_persistable()
            }
            Entry::Occupied(mut entry) => {
                let record = entry.get_mut();
                if record.acp.is_some() {
                    return Err(Status::already_exists(
                        "chat ID belongs to an ACP registration",
                    ));
                }
                if local && !from_workspace && !record.allowed_tools_set {
                    // Claude reads --allowedTools at launch. Save the owner's list for restore.
                    record.start.allowed_tools = start.allowed_tools;
                    record.allowed_tools_set = true;
                    record.is_persistable()
                } else {
                    false
                }
            }
        };
        let write_error = if save {
            self.write_records(&records).err()
        } else {
            None
        };
        if local && wake.is_none() && write_error.is_none() {
            self.admit_task_progress(&records[&chat_id]);
        }
        drop(records);
        drop(link);
        if let Some(error) = write_error {
            eprintln!("[agent] {error}");
            attachment.chat.ingest(&HarnessEvent::Error(error));
        }
        self.registered(&chat_id);
        Ok(attachment)
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn restore_missing(&self, chat_id: &str) -> Result<(), Status> {
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        if chats.get(chat_id).is_some() {
            return Ok(());
        }
        let link = self.link.lock().expect("task link poisoned");
        if chats.get(chat_id).is_some() {
            return Ok(());
        }
        let records = self.records.lock().expect("registry poisoned");
        let record = records
            .get(chat_id)
            .filter(|record| record.acp.is_none() && record.is_persistable());
        if let Some(record) = record {
            self.restore_linked_record(&chats, &link, record)?;
            drop(records);
            drop(link);
            self.registered(chat_id);
        }
        Ok(())
    }
    #[allow(clippy::result_large_err)]
    fn restore_linked_record(
        &self,
        chats: &Arc<ClaudeChatRegistry>,
        link: &LinkState,
        record: &Record,
    ) -> Result<(), Status> {
        let allowed = self.owns_tasks()
            || !record.start.gitterm_tools
            || link.sender.is_none()
            || self
                .app
                .state
                .lock()
                .expect("app link poisoned")
                .accepted
                .contains(&record.start.session_uid);
        self.restore_record(chats, record, allowed)
            .map_err(Status::internal)
    }

    fn restore_record(
        &self,
        chats: &Arc<ClaudeChatRegistry>,
        record: &Record,
        allowed: bool,
    ) -> Result<(), String> {
        let id = record.chat_id.clone();
        let config = self.config_at(&record.start, PathBuf::from(&record.start.cwd));
        let identity = metadata(&record.start);
        if record.is_durable() {
            let read_only = if record.legacy_pending {
                Some(ICED_RESUME_BLOCKED)
            } else if !record.is_confirmed() {
                Some(UNCONFIRMED_LAUNCH)
            } else {
                None
            };
            chats.restore_registered(id, config, identity, allowed, read_only)
        } else {
            chats.restore_lazy(id, config, identity, allowed)
        }
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn restore_by_resume(&self, resume: &str) -> Result<Option<String>, Status> {
        let id = resumable_chat_id(
            &self.records.lock().expect("registry poisoned"),
            Some(resume),
        );
        if let Some(id) = &id {
            self.restore_missing(id)?;
        }
        Ok(id)
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    #[cfg(test)]
    pub fn register(
        self: &Arc<Self>,
        hello: TaskHostHello,
        sender: LinkSender,
    ) -> Result<LinkGuard, Status> {
        self.register_link(hello, sender, false)
    }

    #[allow(clippy::result_large_err)]
    pub fn register_link(
        self: &Arc<Self>,
        hello: TaskHostHello,
        sender: LinkSender,
        browser_push: bool,
    ) -> Result<LinkGuard, Status> {
        validate_hello(&hello)?;
        let mut link = self.link.lock().expect("task link poisoned");
        if link.sender.is_some() {
            return Err(Status::already_exists("another GitTerm app is linked"));
        }
        let browser_generation = self
            .browser_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.app.state.lock().expect("app link poisoned") = AppConnection {
            link_generation: uuid::Uuid::new_v4().to_string(),
            browser_generation,
            ..Default::default()
        };
        let ids: Vec<_> = self
            .records
            .lock()
            .expect("registry poisoned")
            .values()
            .filter(|r| r.start.gitterm_tools)
            .map(|r| r.chat_id.clone())
            .collect();
        if let Some(chats) = self.chats.upgrade() {
            for id in ids {
                if let Some(chat) = chats.get(&id) {
                    chat.set_launch_allowed(self.owns_tasks(), false);
                }
            }
        }
        link.replayed.clear();
        link.announced.clear();
        link.replay_done = false;
        link.browser_push = browser_push;
        link.browser_ready = false;
        link.sender = Some(sender);
        drop(link);
        Ok(LinkGuard(self.clone()))
    }
    pub fn snapshot(&self) {
        for session_uid in self.closed_session_uids() {
            self.emit(task_host_event::Message::ChatClosed(
                super::protocol::v6::ChatClosed { session_uid },
            ));
        }
        let registrations = self.chats.upgrade().map_or_else(Vec::new, |chats| {
            let chats = chats.list_with_acp();
            #[cfg(target_os = "macos")]
            let snapshot = chats
                .iter()
                .any(|chat| chat.is_acp)
                .then(|| self.acp_catalog_snapshot().ok())
                .flatten();
            #[cfg(target_os = "macos")]
            let catalog = snapshot
                .as_deref()
                .and_then(|snapshot| acp::catalog::Catalog::new(snapshot).ok());
            let records = self.records.lock().expect("registry poisoned");
            chats
                .into_iter()
                .filter_map(|mut chat| {
                    let record = records.get(&chat.chat_id)?;
                    let acp = record.acp.is_some();
                    #[cfg(target_os = "macos")]
                    if acp {
                        let owner = catalog.as_ref()?.owner(record).ok()?;
                        if chat.cwd != record.start.cwd
                            || chat.session_uid != record.start.session_uid
                            || chat
                                .claude_session_id
                                .as_ref()
                                .is_some_and(|id| Some(id) != record.start.resume.as_ref())
                        {
                            return None;
                        }
                        chat.workspace.clone_from(&owner.workspace.name);
                        chat.claude_session_id = record
                            .confirmed
                            .then(|| record.start.resume.clone())
                            .flatten();
                    }
                    Some((
                        chat,
                        record.start.gitterm_tools,
                        acp,
                        record
                            .acp
                            .as_ref()
                            .and_then(acp::Registration::durable_binding),
                    ))
                })
                .collect()
        });
        for (info, tools, acp, binding) in registrations {
            self.emit_registered(info, tools, acp, binding);
        }
        let mut link = self.link.lock().expect("task link poisoned");
        link.replay_done = true;
        if let Some(sender) = &link.sender {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(task_host_event::Message::ReplayDone(
                    super::protocol::v6::ReplayDone {
                        link_generation: self
                            .app
                            .state
                            .lock()
                            .expect("app link poisoned")
                            .link_generation
                            .clone(),
                        task_host_error: self
                            .task_host_error
                            .lock()
                            .expect("task host status poisoned")
                            .clone(),
                    },
                )),
            }));
        }
        self.send_task_recovery_notice(&link);
    }
    #[allow(clippy::result_large_err)]
    pub fn ready(&self) -> Result<(), Status> {
        let mut link = self.link.lock().expect("task link poisoned");
        if !link.replay_done {
            return Err(Status::failed_precondition(
                "wait for ReplayDone before Ready",
            ));
        }
        let uids: Vec<_> = link.replayed.iter().cloned().collect();
        {
            let mut app = self.app.state.lock().expect("app link poisoned");
            app.ready = true;
            app.accepted.extend(uids.iter().cloned());
        }
        if link.browser_push && !link.browser_ready {
            link.browser_ready = true;
            Self::send_browser_revision(&link);
        }
        drop(link);
        for uid in uids {
            self.release(&uid, false)?;
        }
        Ok(())
    }
    #[allow(clippy::result_large_err)]
    pub fn ack(&self, uid: &str) -> Result<(), Status> {
        if !self
            .link
            .lock()
            .expect("task link poisoned")
            .announced
            .contains(uid)
        {
            return Err(Status::not_found("caller was not registered on this link"));
        }
        self.app
            .state
            .lock()
            .expect("app link poisoned")
            .accepted
            .insert(uid.into());
        if let Err(error) = self.release(uid, false) {
            self.app
                .state
                .lock()
                .expect("app link poisoned")
                .accepted
                .remove(uid);
            return Err(error);
        }
        Ok(())
    }
    #[allow(clippy::result_large_err)]
    pub fn reject(&self, uid: &str, reason: &str) -> Result<(), Status> {
        {
            let mut link = self.link.lock().expect("task link poisoned");
            link.replayed.remove(uid);
            self.app
                .state
                .lock()
                .expect("app link poisoned")
                .accepted
                .remove(uid);
        }
        self.release(uid, true)?;
        eprintln!("[agent] GitTerm tools disabled for rejected caller {uid}: {reason}");
        Ok(())
    }
    #[allow(clippy::result_large_err)]
    fn release(&self, uid: &str, without_tools: bool) -> Result<(), Status> {
        let mut records = self.records.lock().expect("registry poisoned");
        let record = records
            .values_mut()
            .find(|r| r.start.session_uid == uid && r.start.gitterm_tools)
            .ok_or_else(|| Status::not_found("unknown GitTerm tools caller"))?;
        let id = record.chat_id.clone();
        if without_tools {
            // Only this run loses the tools; the saved record keeps them, so
            // the next agent start launches the chat with tools again.
            record.start.gitterm_tools = false;
            record.tools_rejected = true;
            self.discard_task_progress(&id);
        }
        drop(records);
        if without_tools {
            self.update_pr_recipient(uid, None);
        }
        if let Some(chat) = self.chats.upgrade().and_then(|chats| chats.get(&id)) {
            chat.set_launch_allowed(true, without_tools);
        }
        Ok(())
    }

    fn emit(&self, message: task_host_event::Message) {
        if let task_host_event::Message::ChatState(state) = &message {
            self.task_chat_state(state.clone());
        }
        let sender = self.link.lock().expect("task link poisoned").sender.clone();
        if let Some(sender) = sender {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(message),
            }));
        }
    }
    fn unregistered(&self, uid: String) {
        self.update_pr_recipient(&uid, None);
        let mut link = self.link.lock().expect("task link poisoned");
        link.replayed.remove(&uid);
        link.announced.remove(&uid);
        self.app
            .state
            .lock()
            .expect("app link poisoned")
            .accepted
            .remove(&uid);
        if let Some(sender) = &link.sender {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(task_host_event::Message::ChatUnregistered(
                    ChatUnregistered { session_uid: uid },
                )),
            }));
        }
    }
    fn registered(&self, chat_id: &str) {
        let (tools, acp, binding, provider) = {
            let records = self.records.lock().expect("registry poisoned");
            let Some(record) = records.get(chat_id) else {
                return;
            };
            (
                record.start.gitterm_tools,
                record.acp.is_some(),
                record
                    .acp
                    .as_ref()
                    .and_then(acp::Registration::durable_binding),
                record
                    .confirmed
                    .then(|| record.start.resume.clone())
                    .flatten(),
            )
        };
        if !tools && !acp {
            return;
        }
        let Some(mut info) = self
            .chats
            .upgrade()
            .and_then(|chats| chats.get(chat_id))
            .and_then(|chat| chat.info())
        else {
            return;
        };
        if acp {
            info.claude_session_id = provider;
        }
        self.emit_registered(info, tools, acp, binding);
    }

    fn emit_registered(
        &self,
        info: super::claude_chats::ChatInfo,
        tools: bool,
        acp: bool,
        acp_binding: Option<super::protocol::v6::AcpChatBinding>,
    ) {
        if !tools && !acp {
            return;
        }
        if tools {
            self.update_pr_recipient(
                &info.session_uid,
                if info.activity == ChatActivity::Idle {
                    info.claude_session_id.as_deref()
                } else {
                    None
                },
            );
        }
        let mut link = self.link.lock().expect("task link poisoned");
        if link.sender.is_none() {
            return;
        }
        if tools {
            // ACP registration adoption can be waiting for the desktop's
            // ordered catalog or repo keys even after the link is Ready.
            if !link.replay_done && !acp {
                link.replayed.insert(info.session_uid.clone());
            }
            link.announced.insert(info.session_uid.clone());
        }
        let sender = link.sender.as_ref().expect("linked sender");
        if tools {
            let _ = sender.send(Ok(TaskHostEvent {
                message: Some(task_host_event::Message::ChatRegistered(ChatRegistered {
                    session_uid: info.session_uid.clone(),
                    chat_session_id: info.claude_session_id.clone().unwrap_or_default(),
                    agent_chat_id: info.chat_id,
                    claude_session_id: info.claude_session_id,
                    workspace: info.workspace,
                    cwd: info.cwd,
                    acp_binding,
                })),
            }));
        }
        let _ = sender.send(Ok(TaskHostEvent {
            message: Some(task_host_event::Message::ChatState(ChatState {
                session_uid: info.session_uid,
                busy: info.activity != ChatActivity::Idle,
                turn_ended: false,
                rate_limit_json: None,
                acp_attention: None,
                acp_awaiting_input: acp.then_some(info.activity == ChatActivity::AwaitingInput),
            })),
        }));
    }

    // Preserve the gRPC status code for the RPC boundary.
    #[allow(clippy::result_large_err)]
    pub fn deliver(self: &Arc<Self>, request: TaskHostDeliver) -> Result<(), Status> {
        self.start_delivery(request, DeliveryAdmission::IdleOnly)
    }

    // A known target can be unavailable while its saved registration is read-only.
    pub(super) fn delivery_target(
        &self,
        uid: &str,
    ) -> Option<(String, Option<ChatActivity>, bool)> {
        let records = self.records.lock().expect("registry poisoned");
        let record = records
            .values()
            .find(|record| record.start.session_uid == uid && record.start.gitterm_tools)?;
        if let Some(acp) = &record.acp {
            return Some((
                record.chat_id.clone(),
                (!acp.is_closed()).then_some(ChatActivity::Idle),
                true,
            ));
        }
        let activity = match self.chats.upgrade()?.get(&record.chat_id) {
            Some(chat) => chat.delivery_activity(uid),
            None if record.is_confirmed() && !record.legacy_pending => Some(ChatActivity::Idle),
            None => None,
        };
        Some((record.chat_id.clone(), activity, false))
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn validate_deliver_request(request: &TaskHostDeliver) -> Result<(), Status> {
        if uuid::Uuid::parse_str(&request.id).is_err()
            || !valid_task_host_uid(&request.session_uid)
            || request.prompt.is_empty()
        {
            return Err(Status::invalid_argument(
                "Deliver requires a UUID id, a valid session_uid and a prompt",
            ));
        }
        Ok(())
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn start_delivery(
        self: &Arc<Self>,
        request: TaskHostDeliver,
        admission: DeliveryAdmission,
    ) -> Result<(), Status> {
        Self::validate_deliver_request(&request)?;
        let mut link = self.link.lock().expect("task link poisoned");
        if let Some(previous) = link.deliveries.get(&request.id) {
            if previous.session_uid != request.session_uid || previous.prompt != request.prompt {
                return Err(Status::invalid_argument(
                    "delivery id was reused with different contents",
                ));
            }
            let result = previous.result();
            drop(link);
            self.emit(task_host_event::Message::DeliveryResult(result));
            return Ok(());
        }
        // Keep the chosen registration even if the tab is rebound before submission.
        let destination = self.delivery_target(&request.session_uid);
        link.deliveries.insert(
            request.id.clone(),
            LoggedDelivery {
                id: request.id.clone(),
                session_uid: request.session_uid.clone(),
                prompt: request.prompt.clone(),
                status: "held".into(),
                detail: "awaiting chat admission or write receipt".into(),
            },
        );
        if let Err(error) = self.save_deliveries(&link) {
            link.deliveries.remove(&request.id);
            return Err(Status::internal(error));
        }
        drop(link);
        let host = self.clone();
        tokio::spawn(async move {
            let mut result = host.deliver_inner(&request, destination, admission).await;
            let mut link = host.link.lock().expect("task link poisoned");
            let row = link
                .deliveries
                .get_mut(&request.id)
                .expect("delivery ledger entry");
            row.status = result.status.clone();
            row.detail = result.detail.clone();
            if let Err(error) = host.save_deliveries(&link) {
                let row = link
                    .deliveries
                    .get_mut(&request.id)
                    .expect("delivery ledger entry");
                row.status = "held".into();
                row.detail = format!("outcome durability unknown; never retry: {error}");
                result = row.result();
            }
            drop(link);
            host.emit(task_host_event::Message::DeliveryResult(result));
        });
        Ok(())
    }
    fn save_deliveries(&self, link: &LinkState) -> Result<(), String> {
        // Retain IDs indefinitely (at least the contract's seven days), including
        // unknown crash outcomes. Eviction would authorize duplicate submissions.
        let rows: Vec<_> = link.deliveries.values().collect();
        atomic_write(
            &self.delivery_path,
            &serde_json::to_vec(&rows).map_err(|e| format!("encode delivery log: {e}"))?,
        )
    }
    async fn deliver_inner(
        self: &Arc<Self>,
        request: &TaskHostDeliver,
        destination: Option<(String, Option<ChatActivity>, bool)>,
        admission: DeliveryAdmission,
    ) -> DeliveryResult {
        let failure = |detail: String| DeliveryResult {
            id: request.id.clone(),
            status: "failed".into(),
            detail,
        };
        let Some(chats) = self.chats.upgrade() else {
            return failure("agent shutting down".into());
        };
        let Some((id, _, acp)) = destination else {
            return failure("unknown agent chat session_uid".into());
        };
        let (chat, admission) = if acp {
            let chat = if let Some(chat) = chats.get(&id) {
                chat
            } else {
                let host = self.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let root = match &host.workspace_root {
                        Some(root) => root.clone(),
                        None => gitterm_core::config_paths::desktop_config_dir()
                            .map_err(|error| error.to_string())?
                            .to_path_buf(),
                    };
                    match host
                        .attach_acp(root, &id, None, None)
                        .map_err(|error| error.message().to_owned())?
                    {
                        acp::OpenAcp::Live(attachment) => Ok(attachment.chat.clone()),
                        acp::OpenAcp::History { reason, .. } => Err(reason.to_owned()),
                    }
                })
                .await;
                match result {
                    Ok(Ok(chat)) => chat,
                    Ok(Err(error)) => return failure(error),
                    Err(error) => {
                        return failure(format!("restore ACP delivery destination: {error}"))
                    }
                }
            };
            (chat, DeliveryAdmission::IdleOnly)
        } else {
            if let Err(error) = self.restore_missing(&id) {
                return failure(error.message().into());
            }
            let Some(chat) = chats.get(&id) else {
                return failure("chat is not running".into());
            };
            (chat, admission)
        };
        let (held, receipt) = chat.deliver_with(
            crate::harness::UserPrompt {
                text: request.prompt.clone(),
                images: vec![],
                id: Some(request.id.clone()),
            },
            admission,
        );
        if held {
            self.emit(task_host_event::Message::DeliveryResult(DeliveryResult {
                id: request.id.clone(),
                status: "held".into(),
                detail: "waiting for chat admission or write receipt".into(),
            }));
        }
        match receipt.await {
            Ok(DeliveryOutcome::Written) => DeliveryResult {
                id: request.id.clone(),
                status: "delivered".into(),
                detail: String::new(),
            },
            Ok(DeliveryOutcome::Rejected(error)) => failure(error),
            Ok(DeliveryOutcome::Uncertain(error)) => DeliveryResult {
                id: request.id.clone(),
                status: "held".into(),
                detail: format!("write uncertain; do not retry automatically: {error}"),
            },
            Err(_) => DeliveryResult {
                id: request.id.clone(),
                status: "held".into(),
                detail: "write receipt lost; do not retry automatically".into(),
            },
        }
    }
    fn save(&self) -> Result<(), String> {
        let records = self.records.lock().expect("registry poisoned");
        self.write_records(&records)
    }
    fn write_records(&self, records: &HashMap<String, Record>) -> Result<(), String> {
        write_records_to(
            &self.path,
            records
                .values()
                .filter(|r| r.acp.is_none() && (r.is_persistable() || r.phone_start.is_some())),
        )
    }

    fn write_acp_records(&self, records: &HashMap<String, Record>) -> Result<(), String> {
        write_records_to(
            &self.acp_path,
            records.values().filter(|record| record.acp.is_some()),
        )
    }
}

fn prepare_acp_replay(path: &Path) -> Result<(), String> {
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
                return Err("ACP replay path is not a directory".into());
            }
        }
        Err(error) => return Err(format!("create ACP replay directory: {error}")),
    }
    gitterm_core::remote::phone::claude_chats::sweep_acp_journals(path)
}

fn write_records_to<'a>(
    path: &Path,
    records: impl Iterator<Item = &'a Record>,
) -> Result<(), String> {
    let rows: Vec<_> = records.map(Record::stored).collect();
    let bytes =
        serde_json::to_vec_pretty(&rows).map_err(|e| format!("encode chat registry: {e}"))?;
    atomic_write(path, &bytes)
}

fn read_records(path: &Path) -> Result<Vec<Record>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            format!(
                "read registry {}: invalid JSON at {}:{}",
                path.display(),
                error.line(),
                error.column()
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("read registry {}: {error}", path.display())),
    }
}

fn resumable_chat_id(records: &HashMap<String, Record>, resume: Option<&str>) -> Option<String> {
    let resume = resume?;
    records
        .values()
        .find(|record| {
            record.acp.is_none()
                && record.start.persist
                && record.start.resume.as_deref() == Some(resume)
                && !record.is_phone_terminal()
        })
        .map(|record| record.chat_id.clone())
}

fn metadata(start: &RemoteClaudeChatStart) -> ChatMetadata {
    ChatMetadata {
        workspace: start.workspace.clone(),
        session_uid: start.session_uid.clone(),
        persist: start.persist,
    }
}
impl ChatEventWatcher for LocalHost {
    fn confirm_identity(
        &self,
        chat_id: &str,
        session_id: &str,
        after_reset: bool,
    ) -> Result<(), String> {
        let mut rows = self.records.lock().expect("registry poisoned");
        let Some(record) = rows
            .get_mut(chat_id)
            .filter(|record| record.acp.is_none() && record.is_durable())
        else {
            return Ok(());
        };
        super::server::validate_claude_session_id(session_id)
            .map_err(|error| error.message().to_owned())?;
        record.recovery_required = true;
        if let Some(recorded) = &record.start.resume {
            if recorded != session_id && !(after_reset && record.is_confirmed()) {
                return Err("Claude reported an identity different from its registration".into());
            }
            if recorded == session_id && record.is_confirmed() {
                return Ok(());
            }
        }
        if rows.values().any(|other| {
            other.chat_id != chat_id
                && !other.is_phone_terminal()
                && other.start.resume.as_deref() == Some(session_id)
        }) {
            return Err("Claude provider identity belongs to another registration".into());
        }
        let record = rows.get_mut(chat_id).expect("record checked above");
        let previous = record.clone();
        record.start.resume = Some(session_id.into());
        record.confirmed = true;
        if let Err(error) = self.write_records(&rows) {
            rows.insert(chat_id.into(), previous);
            return Err(error);
        }
        Ok(())
    }

    fn observe(&self, chat_id: &str, event: &HarnessEvent) {
        self.observe_task_progress(chat_id, event);
        #[cfg(target_os = "macos")]
        self.observe_attention(chat_id, event);
        if !matches!(
            event,
            HarnessEvent::Ready { .. }
                | HarnessEvent::TurnStarted { .. }
                | HarnessEvent::ModelChanged(_)
                | HarnessEvent::PermissionModeChanged(_)
                | HarnessEvent::EffortChanged { .. }
                | HarnessEvent::UserMessageEcho { .. }
                | HarnessEvent::TurnCompleted { .. }
                | HarnessEvent::RuntimeRequest { .. }
                | HarnessEvent::RuntimeRequestResolved { .. }
                | HarnessEvent::Error(_)
                | HarnessEvent::ProcessExited { .. }
        ) {
            return;
        }
        #[cfg(target_os = "macos")]
        let wake_reason = {
            use gitterm_core::{attention::harness_event_attention_reason, park::WakeReason};
            match event {
                HarnessEvent::ProcessExited { code } => Some(if *code == Some(0) {
                    WakeReason::Finished
                } else {
                    WakeReason::Failed
                }),
                _ => harness_event_attention_reason(event).and_then(WakeReason::for_attention),
            }
        };
        let mut rows = self.records.lock().expect("registry poisoned");
        let Some(record) = rows.get_mut(chat_id).filter(|record| record.acp.is_none()) else {
            return;
        };
        let mut changed = false;
        match event {
            HarnessEvent::Ready {
                session_id,
                permission_mode,
                ..
            } => {
                if !record.is_durable() {
                    if let Some(id) = session_id {
                        changed = record.start.resume.as_ref() != Some(id);
                        record.start.resume = Some(id.clone());
                    }
                    changed |= !record.confirmed;
                    record.confirmed = true;
                }
                if let (Some(mode), Some(_)) = (permission_mode, &record.phone_start) {
                    changed |= record.start.permission_mode != *mode;
                    record.start.permission_mode.clone_from(mode);
                }
            }
            HarnessEvent::TurnStarted {
                session_id: Some(id),
                ..
            } if !record.is_durable() && record.start.resume.as_ref() != Some(id) => {
                record.start.resume = Some(id.clone());
                changed = true;
            }
            HarnessEvent::ModelChanged(model) if record.start.model.as_ref() != Some(model) => {
                record.start.model = Some(model.clone());
                changed = true;
            }
            HarnessEvent::PermissionModeChanged(mode) if record.start.permission_mode != *mode => {
                record.start.permission_mode = mode.clone();
                changed = true;
            }
            HarnessEvent::EffortChanged { effort, .. } if record.start.effort != *effort => {
                record.start.effort = effort.clone();
                changed = true;
            }
            _ => {}
        }
        let uid = record.start.session_uid.clone();
        #[cfg(target_os = "macos")]
        let wake = wake_reason
            .filter(|_| record.phone_start.is_none())
            .zip(record.start.workspace_uid.as_deref())
            .map(|(reason, workspace_uid)| (reason, workspace_uid.to_owned()));
        let tools = record.start.gitterm_tools;
        let persistable = record.is_persistable();
        let phone_start = record.phone_start.is_some();
        let exited = matches!(event, HarnessEvent::ProcessExited { .. });
        let discard = exited
            && record.phone_start.is_none()
            && (!persistable || (!record.is_confirmed() && !record.recovery_required));
        if exited && (discard || !self.task_progress_chat_ready(chat_id)) {
            self.task_progress.forget_chat(chat_id);
        }
        let removed = if discard { rows.remove(chat_id) } else { None };
        let write_error = if (persistable || phone_start) && (changed || removed.is_some()) {
            self.write_records(&rows).err()
        } else {
            None
        };
        if let (Some(_), Some(mut record)) = (&write_error, removed) {
            record.recovery_required = true;
            rows.insert(chat_id.into(), record);
        }
        drop(rows);
        #[cfg(target_os = "macos")]
        if let Some((catalog, (reason, workspace_uid))) = self.workspace_catalog().zip(wake) {
            catalog.wake_parked_session(&workspace_uid, &uid, reason, self.attention().cloned());
        }
        if let Some(error) = write_error {
            eprintln!("[agent] {error}");
            if let Some(chat) = self.chats.upgrade().and_then(|chats| chats.get(chat_id)) {
                chat.ingest(&HarnessEvent::Error(error));
            }
        }
        if tools
            && matches!(
                event,
                HarnessEvent::Ready { .. } | HarnessEvent::TurnStarted { .. }
            )
        {
            self.registered(chat_id);
        }
        if tools
            && matches!(
                event,
                HarnessEvent::TurnStarted { .. }
                    | HarnessEvent::UserMessageEcho { .. }
                    | HarnessEvent::TurnCompleted { .. }
                    | HarnessEvent::RuntimeRequest { .. }
                    | HarnessEvent::RuntimeRequestResolved { .. }
            )
        {
            let info = self
                .chats
                .upgrade()
                .and_then(|chats| chats.get(chat_id))
                .and_then(|chat| chat.info());
            let busy = info
                .as_ref()
                .is_some_and(|info| info.activity != ChatActivity::Idle);
            let conversation = info
                .as_ref()
                .filter(|info| info.activity == ChatActivity::Idle)
                .and_then(|info| info.claude_session_id.as_deref());
            self.update_pr_recipient(&uid, conversation);
            self.emit(task_host_event::Message::ChatState(ChatState {
                session_uid: uid.clone(),
                busy,
                turn_ended: matches!(event, HarnessEvent::TurnCompleted { .. }),
                acp_attention: None,
                acp_awaiting_input: None,
                rate_limit_json: match event {
                    HarnessEvent::TurnCompleted {
                        rate_limit: Some(reading),
                        ..
                    } => serde_json::to_string(reading).ok(),
                    _ => None,
                },
            }));
        }
        if tools && matches!(event, HarnessEvent::ProcessExited { .. }) {
            self.unregistered(uid);
        }
    }
    fn closing(&self, chat_id: &str) -> Result<(), String> {
        let mut rows = self.records.lock().expect("registry poisoned");
        let Some(record) = rows.get(chat_id) else {
            return Ok(());
        };
        self.record_tab_close(&record.start.session_uid)?;
        let record = rows.remove(chat_id).expect("record checked above");
        if let Some(terminal) = record.phone_terminal() {
            rows.insert(chat_id.into(), terminal);
        }
        if let Err(error) = self.write_records(&rows) {
            rows.insert(chat_id.into(), record);
            return Err(error);
        }
        self.discard_task_progress(chat_id);
        drop(rows);
        if record.is_durable() {
            self.maintain_closed_snapshots(chat_id, &record.start);
        }
        #[cfg(target_os = "macos")]
        if let Some(attention) = self.attention() {
            attention.close_chat(&record.start.session_uid);
        }
        self.emit(task_host_event::Message::ChatClosed(
            super::protocol::v6::ChatClosed {
                session_uid: record.start.session_uid.clone(),
            },
        ));
        self.unregistered(record.start.session_uid);
        Ok(())
    }
    fn stopping(&self, chat_id: &str) -> Result<(), String> {
        let mut rows = self.records.lock().expect("registry poisoned");
        if rows.get(chat_id).is_some_and(|record| {
            record.is_durable() && (record.is_confirmed() || !record.recovery_required)
        }) {
            return Ok(());
        }
        let Some(record) = rows.remove(chat_id) else {
            return Ok(());
        };
        if let Some(terminal) = record.phone_terminal() {
            rows.insert(chat_id.into(), terminal);
        }
        if let Err(error) = self.write_records(&rows) {
            rows.insert(chat_id.into(), record);
            return Err(error);
        }
        self.task_progress.forget_chat(chat_id);
        drop(rows);
        self.unregistered(record.start.session_uid);
        Ok(())
    }
}

#[allow(clippy::result_large_err)]
pub fn validate_start(start: &RemoteClaudeChatStart, local: bool) -> Result<(), Status> {
    if let Some(uid) = &start.workspace_uid {
        if !start.persist || uuid::Uuid::parse_str(uid).is_err() {
            return Err(Status::invalid_argument(
                "durable Claude open requires persist and a valid workspace_uid",
            ));
        }
    }
    if (start.gitterm_tools || start.persist) && !local {
        return Err(Status::permission_denied(
            "gitterm_tools and persist require loopback plus the agent's own token file",
        ));
    }
    if (start.gitterm_tools || start.persist)
        && (start.session_uid.is_empty()
            || (start.workspace.is_empty() && start.workspace_uid.is_none()))
    {
        return Err(Status::invalid_argument(
            "local host chat requires workspace and session_uid",
        ));
    }
    if start.workspace_uid.is_some() {
        if !valid_task_host_uid(&start.session_uid) {
            return Err(Status::invalid_argument(
                "session_uid must be a saved pane identity",
            ));
        }
    } else if (start.gitterm_tools || start.persist)
        && uuid::Uuid::parse_str(&start.session_uid).is_err()
    {
        return Err(Status::invalid_argument("session_uid must be a UUID"));
    }
    if !Path::new(&start.cwd).is_absolute() {
        return Err(Status::invalid_argument("cwd must be absolute"));
    }
    if start.session_uid.len() > 256 {
        return Err(Status::invalid_argument("session_uid is too long"));
    }
    if start.permission_mode.trim().is_empty() {
        return Err(Status::invalid_argument(
            "permission_mode must not be empty",
        ));
    }
    if let Some(id) = &start.resume {
        super::server::validate_claude_session_id(id)?;
    }
    Ok(())
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok::<_, std::io::Error>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| format!("write chat registry {}: {e}", path.display()))
}

pub fn own_token(root: &Path) -> Result<String, String> {
    host_token(root, "token")
}

pub(super) fn host_token(root: &Path, file_name: &str) -> Result<String, String> {
    std::fs::create_dir_all(root)
        .map_err(|e| format!("create agent root {}: {e}", root.display()))?;
    let path = root.join(file_name);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err("agent token is not a regular file".into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if meta.uid() != unsafe { libc::geteuid() }
                    || meta.permissions().mode() & 0o077 != 0
                {
                    return Err("agent token must be owned by this user and private (0600)".into());
                }
            }
            let token =
                std::fs::read_to_string(&path).map_err(|e| format!("read agent token: {e}"))?;
            if token.trim().is_empty() {
                return Err("agent token file is empty".into());
            }
            Ok(token.trim().into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Write;
            let token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(path)
                .map_err(|e| format!("create agent token: {e}"))?;
            file.write_all(token.as_bytes())
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("write agent token: {e}"))?;
            Ok(token)
        }
        Err(e) => Err(format!("inspect agent token: {e}")),
    }
}

#[cfg(test)]
mod tests {
    include!("pr_watch_delivery_tests.rs");
    use super::*;
    use crate::harness::HarnessCommand;
    use gitterm_core::chat::runtime::{CommandCorrelation, RuntimeEvent};
    use gitterm_core::remote::phone::claude_chats::{ChatLimits, ChatProcess, ChatSpawner};
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    #[derive(Default)]
    struct Spawned {
        configs: Vec<ClaudeSessionConfig>,
        commands: Vec<HarnessCommand>,
        events: Vec<mpsc::UnboundedSender<RuntimeEvent>>,
        outcome: Option<DeliveryOutcome>,
    }
    struct Fake {
        state: Arc<Mutex<Spawned>>,
        events: mpsc::UnboundedSender<RuntimeEvent>,
    }
    impl ChatProcess for Fake {
        fn send(&self, command: HarnessCommand) -> Result<(), String> {
            self.state.lock().unwrap().commands.push(command);
            Ok(())
        }
        fn send_answer(
            &self,
            command: HarnessCommand,
            correlation: CommandCorrelation,
        ) -> Result<(), String> {
            self.send(command)?;
            self.events
                .send(RuntimeEvent::CommandOutcome {
                    correlation,
                    outcome: self
                        .state
                        .lock()
                        .unwrap()
                        .outcome
                        .clone()
                        .unwrap_or(DeliveryOutcome::Written),
                })
                .map_err(|e| e.to_string())
        }
    }
    fn registry(state: &Arc<Mutex<Spawned>>) -> Arc<ClaudeChatRegistry> {
        let state = state.clone();
        let spawner: ChatSpawner = Arc::new(move |config| {
            let (tx, rx) = mpsc::unbounded_channel();
            {
                let mut state = state.lock().unwrap();
                state.configs.push(config);
                state.events.push(tx.clone());
            }
            (
                Box::new(Fake {
                    state: state.clone(),
                    events: tx,
                }),
                rx,
            )
        });
        ClaudeChatRegistry::with_parts(
            ChatLimits {
                idle_timeout: Duration::ZERO,
                ..Default::default()
            },
            spawner,
            Arc::new(SystemTime::now),
        )
    }
    fn start(root: &Path) -> RemoteClaudeChatStart {
        serde_json::from_value(json!({"cwd":root,"workspace":"fixture","session_uid":"10000000-0000-4000-8000-000000000001","gitterm_tools":true,"persist":true,"allowed_tools":["mcp__gitterm_tasks__task_get"],"permission_mode":"default","chrome":false})).unwrap()
    }
    fn hello() -> TaskHostHello {
        TaskHostHello {
            ..Default::default()
        }
    }
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)] // The phone host callbacks return tonic::Status.
    async fn device_token_continues_confirmed_and_saved_modes_without_an_override() {
        use gitterm_core::remote::phone::{
            agent_host::{AgentPhoneHost, CONTINUE_CAPABILITY},
            phone_http::{routes, PhoneState},
            phones::{PhoneRegistry, PhoneScope},
            settings::CAPABILITIES_HEADER,
        };

        for (confirmed, durable) in [(true, false), (false, false), (false, true)] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path();
            let session = "wake-fixture";
            let recorded_mode = if confirmed {
                "bypassPermissions"
            } else {
                "auto"
            };
            let mut launch = start(dir);
            launch.resume = Some(session.into());
            launch.permission_mode = recorded_mode.into();
            let saved_mode = if confirmed { "default" } else { "auto" };
            let workspace_uid = durable.then(|| uuid::Uuid::new_v4().to_string());
            std::fs::write(dir.join("workspaces.json"), json!({
                "active_workspace": 0,
                "workspaces": [{"name":"fixture", "dir":dir, "abbrev":"F", "color":"blue",
                    "workspace_uid":workspace_uid,
                    "guidelines_off":true, "tabs":[{"dir":dir, "tab_kind":"agent", "agent_local":true,
                        "agent_chat_ended":durable,
                        "session_uid":launch.session_uid, "chat_session_id":session,
                        "agent_config":{"backend":"claude", "model":"opus", "permission_mode":saved_mode}}]}]
            }).to_string()).unwrap();
            let state = Arc::new(Mutex::new(Spawned::default()));
            let chats = registry(&state);
            let local = LocalHost::new(&chats, dir, "fixture".into()).unwrap();
            if confirmed {
                let id = "confirmed-wake".to_owned();
                // No running registry entry: a confirmed row arrives during this agent lifetime.
                local.records.lock().unwrap().insert(
                    id.clone(),
                    Record {
                        chat_id: id,
                        start: launch,
                        confirmed: true,
                        allowed_tools_set: true,
                        legacy_pending: false,
                        recovery_required: false,
                        tools_rejected: false,
                        phone_start: None,
                        acp: None,
                    },
                );
            }
            let phones = PhoneRegistry::load(dir).unwrap();
            let pair = |scope| {
                let code = phones.create_pairing("Fixture", scope).unwrap().code;
                phones.redeem(&code).unwrap()
            };
            let act = pair(PhoneScope::Act);
            let view = pair(PhoneScope::View);
            let start_host = local.clone();
            let wake_host = local.clone();
            let fixture = dir.to_path_buf();
            let host = AgentPhoneHost::new((**chats).clone(), dir.into(), dir.into(), dir.into())
                .with_catalog_workspaces(
                    move || {
                        gitterm_core::workspace_document::read_legacy_local_workspaces(&fixture)
                            .map(Arc::from)
                            .map_err(Status::internal)
                    },
                    |_| None,
                )
                .with_phone_settings(move |request| start_host.start_phone(request), || false)
                .with_phone_wake(move |wake| wake_host.continue_phone(wake));
            let http =
                routes(PhoneState::new("fixture".into(), phones.clone(), Arc::new(host)).unwrap());
            let request = |token: &str, body: serde_json::Value| {
                warp::test::request()
                    .method("POST")
                    .path("/api/chats/wake-fixture/continue")
                    .header("authorization", format!("Bearer {token}"))
                    .header(CAPABILITIES_HEADER, CONTINUE_CAPABILITY)
                    .json(&body)
            };
            let body = json!({"target":"session"});
            assert_eq!(
                request("invalid", body.clone()).reply(&http).await.status(),
                401
            );
            assert_eq!(
                request(&view.token, body.clone())
                    .reply(&http)
                    .await
                    .status(),
                403
            );
            assert_eq!(
                request(
                    &act.token,
                    json!({"target":"session", "permission_mode":"default"})
                )
                .reply(&http)
                .await
                .status(),
                400
            );
            assert!(state.lock().unwrap().configs.is_empty());
            let iced = durable.then(|| StateLock::acquire(dir).unwrap());
            let first = request(&act.token, body.clone()).reply(&http).await;
            assert_eq!(first.status(), 200, "{:?}", first.body());
            if let Some(iced) = iced {
                let receipt: serde_json::Value = serde_json::from_slice(first.body()).unwrap();
                let id = receipt["chat_id"].as_str().unwrap();
                assert_eq!(
                    local.durable_start(id).unwrap().workspace_uid,
                    workspace_uid
                );
                assert_eq!(
                    chats.get(id).unwrap().read_only_reason(),
                    Some(ICED_RESUME_BLOCKED)
                );
                assert!(state.lock().unwrap().configs.is_empty());
                drop(iced);
            }
            let repeated = request(&act.token, body).reply(&http).await;
            assert_eq!(first.body(), repeated.body());
            let spawned = state.lock().unwrap();
            assert_eq!(spawned.configs.len(), 1);
            assert_eq!(spawned.configs[0].permission_mode, recorded_mode);
        }
    }

    #[tokio::test]
    // The fixture closure returns tonic::Status, as the production API does.
    #[allow(clippy::result_large_err)]
    async fn phone_start_reauthorizes_durable_receipts_and_resolves_host_defaults_once() {
        use gitterm_core::remote::phone::{
            agent_host::AgentPhoneHost,
            phone_http::{routes, PhoneState},
            phones::{PhoneRegistry, PhoneScope},
            settings::CAPABILITIES_HEADER,
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = tempfile::tempdir().unwrap();
        let directory = root.path();
        let policy_path = directory.join("config.json");
        let allow_auto = |allow| {
            std::fs::write(
                &policy_path,
                json!({"phone_allow_auto_mode":allow}).to_string(),
            )
            .unwrap();
        };
        allow_auto(true);
        let workspace = json!({"name":"fixture","dir":directory,"abbrev":"F","color":"blue","tabs":[],"run_chats_in_agent":true});
        let save_workspace = |workspaces| {
            std::fs::write(
                directory.join("workspaces.json"),
                json!({"active_workspace":0, "workspaces":workspaces}).to_string(),
            )
            .unwrap();
        };
        save_workspace(vec![workspace.clone()]);
        let save_settings_document = |source: &str| {
            std::fs::write(directory.join("settings.json"), source).unwrap();
            #[cfg(target_os = "macos")]
            if let Ok(settings) = serde_json::from_str(source) {
                gitterm_core::host_view::publish(
                    directory,
                    gitterm_core::host_view::HostView {
                        settings: Arc::new(settings),
                        guidelines: Default::default(),
                        profiles: None,
                    },
                );
            }
        };
        let save_settings = |model: &str| {
            save_settings_document(
                &json!({"chat":{"last":{"model":model,"effort":"high"}}}).to_string(),
            );
        };
        let phones = PhoneRegistry::load(directory).unwrap();
        let pair = |scope, grant| {
            let code = phones
                .create_pairing_with_grant("Fixture", scope, grant)
                .unwrap()
                .code;
            phones.redeem(&code).unwrap()
        };
        let phone = pair(PhoneScope::Act, true);
        let other = pair(PhoneScope::Full, true);
        let no_grant = pair(PhoneScope::Act, false);
        let check_retry_locks = Arc::new(AtomicBool::new(false));
        let attach_host = |chats: Arc<ClaudeChatRegistry>| {
            let local = LocalHost::new(&chats, directory, "fixture".into()).unwrap();
            chats.add_watcher(local.clone());
            let policy_path = policy_path.clone();
            let watcher = local.clone();
            let check_retry_locks = check_retry_locks.clone();
            let fixture = directory.to_path_buf();
            let host = AgentPhoneHost::new(
                (**chats).clone(),
                directory.into(),
                directory.into(),
                directory.into(),
            )
            .with_catalog_workspaces(
                move || {
                    gitterm_core::workspace_document::read_legacy_local_workspaces(&fixture)
                        .map(Arc::from)
                        .map_err(Status::internal)
                },
                |_| None,
            )
            .with_phone_settings(
                move |request| local.start_phone(request),
                move || {
                    if check_retry_locks.load(Ordering::Relaxed) {
                        assert!(
                            watcher.link.try_lock().is_ok(),
                            "policy read with link locked"
                        );
                        assert!(
                            watcher.records.try_lock().is_ok(),
                            "policy read with records locked"
                        );
                    }
                    super::super::config::AgentConfigFile::phone_allows_auto(&policy_path)
                },
            );
            PhoneState::new("fixture".into(), phones.clone(), Arc::new(host)).unwrap()
        };
        let state = Arc::new(Mutex::new(Spawned::default()));
        let original = registry(&state);
        let http = routes(attach_host(original.clone()));
        let authorization = |token: &str| format!("Bearer {token}");
        let path = "/api/workspaces/fixture";
        let options = || {
            warp::test::request()
                .path(&format!("{path}/chat-options"))
                .header("authorization", authorization(&phone.token))
                .header(CAPABILITIES_HEADER, "chat_start_v1")
        };
        for source in [
            None,
            Some("not JSON"),
            Some(r#"{"chat":{"last":{"model":"opus","effort":"max"}}}"#),
        ] {
            if let Some(source) = source {
                save_settings_document(source);
            }
            let response = options().reply(&http).await;
            assert_eq!(response.status(), 200, "{:?}", response.body());
            let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
            assert_eq!(body["defaults"]["model"], "opus");
            assert_eq!(
                body["defaults"]["effort"],
                if source.is_some_and(|text| text.starts_with('{')) {
                    json!("max")
                } else {
                    serde_json::Value::Null
                }
            );
            if let Some(source) = source {
                assert_eq!(
                    std::fs::read_to_string(directory.join("settings.json")).unwrap(),
                    source
                );
            }
        }
        save_settings("sonnet");
        let uid = uuid::Uuid::new_v4().to_string();
        let request = json!({"session_uid":uid,"launch_overrides":{"effort":"auto","permission_mode":"auto"}});
        let post = |token: &str, body: &serde_json::Value| {
            warp::test::request()
                .method("POST")
                .path(&format!("{path}/chats"))
                .header("authorization", authorization(token))
                .header(CAPABILITIES_HEADER, "chat_start_v1")
                .json(body)
        };
        assert_eq!(
            post(&no_grant.token, &request).reply(&http).await.status(),
            403
        );
        let (first, second) = tokio::join!(
            post(&phone.token, &request).reply(&http),
            post(&phone.token, &request).reply(&http)
        );
        assert_eq!(first.status(), 200, "{:?}", first.body());
        assert_eq!(first.body(), second.body());
        let receipt: serde_json::Value = serde_json::from_slice(first.body()).unwrap();
        assert_eq!(
            receipt["settings"],
            json!({"model":"sonnet","effort":null,"permission_mode":"auto"})
        );
        assert_eq!(state.lock().unwrap().configs.len(), 1);
        save_settings("haiku");
        check_retry_locks.store(true, Ordering::Relaxed);
        assert_eq!(
            post(&phone.token, &request).reply(&http).await.body(),
            first.body()
        );
        check_retry_locks.store(false, Ordering::Relaxed);
        assert_eq!(
            post(&other.token, &request).reply(&http).await.status(),
            409
        );
        let different = json!({"session_uid":uid,"launch_overrides":{}});
        assert_eq!(
            post(&phone.token, &different).reply(&http).await.status(),
            409
        );

        let recovered = Arc::new(Mutex::new(Spawned::default()));
        let pending = registry(&recovered);
        let recovered_http = routes(attach_host(pending.clone()));
        assert_eq!(
            post(&phone.token, &request)
                .reply(&recovered_http)
                .await
                .status(),
            503
        );
        allow_auto(false);
        assert_eq!(
            post(&phone.token, &request)
                .reply(&recovered_http)
                .await
                .status(),
            403
        );
        std::fs::write(&policy_path, "invalid config").unwrap();
        assert_eq!(
            post(&phone.token, &request)
                .reply(&recovered_http)
                .await
                .status(),
            403
        );
        allow_auto(true);
        save_workspace(Vec::<serde_json::Value>::new());
        assert_eq!(
            post(&phone.token, &request)
                .reply(&recovered_http)
                .await
                .status(),
            404
        );
        save_workspace(vec![workspace]);
        assert!(recovered.lock().unwrap().configs.is_empty());
        event(
            &state,
            HarnessEvent::Ready {
                session_id: Some("fixture-session".into()),
                permission_mode: Some("auto".into()),
                models: vec![],
                modes: vec![],
                commands: vec![],
            },
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let records: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(directory.join("chats.json")).unwrap())
                        .unwrap();
                if records[0]["confirmed"] == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let restored = registry(&recovered);
        let restored_http = routes(attach_host(restored.clone()));
        assert_eq!(
            post(&phone.token, &request)
                .reply(&restored_http)
                .await
                .body(),
            first.body()
        );
        assert!(recovered.lock().unwrap().configs.is_empty());
        allow_auto(false);
        let chat_id = receipt["chat_id"].as_str().unwrap();
        let mut socket = warp::test::ws()
            .path("/api/ws")
            .handshake(restored_http.clone())
            .await
            .unwrap();
        socket
            .send_text(json!({"type":"hello","token":no_grant.token,"chat_id":chat_id}).to_string())
            .await;
        let opened: serde_json::Value =
            serde_json::from_str(socket.recv().await.unwrap().to_str().unwrap()).unwrap();
        assert_eq!(opened["type"], "opened");
        assert_eq!(opened["claude_session_id"], "fixture-session");
        assert_eq!(recovered.lock().unwrap().configs[0].permission_mode, "auto");
        assert_eq!(
            restored
                .attach(chat_id, None)
                .unwrap()
                .opened
                .claude_session_id
                .as_deref(),
            Some("fixture-session")
        );
        assert_eq!(recovered.lock().unwrap().configs.len(), 1);
        phones.revoke(&phone.phone.id).unwrap();
        assert_eq!(
            post(&phone.token, &request)
                .reply(&recovered_http)
                .await
                .status(),
            401
        );
    }
    fn event(state: &Arc<Mutex<Spawned>>, event: HarnessEvent) {
        state
            .lock()
            .unwrap()
            .events
            .last()
            .unwrap()
            .send(RuntimeEvent::Harness(event))
            .unwrap();
    }
    fn turn_end() -> HarnessEvent {
        HarnessEvent::TurnCompleted {
            status: gitterm_core::chat::types::TurnStatus::Completed,
            usage: json!({}),
            cost_usd: None,
            rate_limit: None,
        }
    }

    async fn browser_rpc(
        host: &LocalHost,
        uid: &str,
        session: Option<&str>,
        value: serde_json::Value,
    ) -> (String, serde_json::Value) {
        let mut request = hyper::Request::builder()
            .method("POST")
            .uri(format!("{}/browser/mcp?caller={uid}", host.proxy.endpoint))
            .header("authorization", format!("Bearer {}", host.proxy.token))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        let response = hyper::Client::new()
            .request(request.body(hyper::Body::from(value.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let session = response
            .headers()
            .get("mcp-session-id")
            .map(|s| s.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let bytes = hyper::body::to_bytes(response).await.unwrap();
        assert_eq!(
            status,
            hyper::StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let json = text
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .next_back()
            .unwrap_or(&text)
            .trim();
        (session, serde_json::from_str(json).unwrap())
    }

    /// Minimal loopback CDP peer, never launches or adopts a real Chrome.
    async fn fake_cdp(profile: &Path) -> tokio::task::JoinHandle<()> {
        fake_cdp_with_stops(profile, Arc::default()).await
    }

    async fn fake_cdp_with_stops(
        profile: &Path,
        stops: Arc<Mutex<Vec<String>>>,
    ) -> tokio::task::JoinHandle<()> {
        use futures_util::{SinkExt, StreamExt};
        use warp::Filter;
        let pages = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let port = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let list_pages = pages.clone();
        let list = warp::path!("json" / "list")
            .map(move || warp::reply::json(&*list_pages.lock().unwrap()));
        let ws_port = port.clone();
        let ws = warp::path("devtools").and(warp::path::tail()).and(warp::ws()).map(move |path: warp::path::Tail, ws: warp::ws::Ws| {
            let path = path.as_str().to_owned();
            let stops = stops.clone();
            let (pages, port) = (pages.clone(), ws_port.clone());
            ws.on_upgrade(move |mut socket| async move {
                while let Some(Ok(message)) = socket.next().await {
                    let Ok(text) = message.to_str() else { continue; };
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else { continue; };
                    if value["method"] == "Page.stopScreencast" { stops.lock().unwrap().push(path.clone()); }
                    let result = if value["method"] == "Target.createTarget" {
                        let mut pages = pages.lock().unwrap();
                        let id = format!("target-{}", pages.len());
                        pages.push(json!({"id":id,"type":"page","url":value["params"]["url"],"title":"fixture","webSocketDebuggerUrl":format!("ws://127.0.0.1:{}/devtools/page/{id}",port.load(std::sync::atomic::Ordering::SeqCst))}));
                        json!({"targetId":id})
                    } else if value["method"] == "Page.addScriptToEvaluateOnNewDocument" { json!({"identifier":"fixture"})
                    } else if value["method"] == "Runtime.evaluate" { json!({"result":{"value":true}})
                    } else { json!({}) };
                    if socket.send(warp::ws::Message::text(json!({"id":value["id"],"result":result}).to_string())).await.is_err() { break; }
                }
            })
        });
        let (address, server) = warp::serve(list.or(ws)).bind_ephemeral(([127, 0, 0, 1], 0));
        port.store(address.port(), std::sync::atomic::Ordering::SeqCst);
        std::fs::create_dir_all(profile).unwrap();
        std::fs::write(
            profile.join("DevToolsActivePort"),
            format!("{}\n/devtools/browser/fixture\n", address.port()),
        )
        .unwrap();
        tokio::spawn(server)
    }

    fn ready_browser_link(host: &Arc<LocalHost>) -> (LinkGuard, String) {
        let (sender, _events) = mpsc::unbounded_channel();
        let guard = host.register(hello(), sender).unwrap();
        host.snapshot();
        host.ready().unwrap();
        let generation = host.app.state.lock().unwrap().link_generation.clone();
        (guard, generation)
    }

    fn terminal_admission(
        host: &Arc<LocalHost>,
        active: &Arc<Mutex<HashMap<String, u64>>>,
    ) -> gitterm_browser::browser_mcp::BrowserCallerAdmission {
        let host = host.clone();
        let active = active.clone();
        Arc::new(move |uid, expected| {
            let (host, active) = (host.clone(), active.clone());
            Box::pin(async move {
                if !host.browser_terminal_caller(&uid) {
                    return Err("closed caller".into());
                }
                let generation = host.browser_caller_generation(&uid);
                if expected.is_some_and(|old| old != generation) {
                    return Err("stale caller".into());
                }
                active.lock().unwrap().insert(uid, generation);
                Ok(generation)
            })
        })
    }

    #[tokio::test]
    async fn browser_caller_set_changes_preserve_other_targets_and_recordings() {
        use super::super::browser_host::reap_callers;
        use gitterm_browser::{
            browser_control::BrowserControlService, browser_engine::BrowserEngine,
        };
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let (_guard, link) = ready_browser_link(&host);
        host.set_browser_callers(&["a".into(), "b".into()], &link)
            .unwrap();
        let active = Arc::new(Mutex::new(HashMap::new()));
        let check = terminal_admission(&host, &active);
        let a = check("a".into(), None).await.unwrap();
        let b = check("b".into(), None).await.unwrap();
        let pane = host.browser_caller_generation("pane");
        let stops = Arc::new(Mutex::new(Vec::new()));
        let cdp = fake_cdp_with_stops(&root.path().join("browser-profile"), stops.clone()).await;
        let engine = BrowserEngine::GitTerm(BrowserControlService::with_profile_dir(
            root.path().join("browser-profile"),
            gitterm_browser::browser_control::DefaultTarget::Never,
        ));
        engine.service().status().await.unwrap();
        let mut target_ids = HashMap::new();
        for uid in ["a", "b"] {
            let target = engine
                .open_target(uid, "private", "https://example.com")
                .await
                .unwrap();
            target_ids.insert(uid, target.target_id);
            engine
                .record_start(uid, Some("private"), uid)
                .await
                .unwrap();
        }
        host.set_browser_callers(&["a".into(), "b".into(), "c".into()], &link)
            .unwrap();
        assert_eq!(host.browser_caller_generation("a"), a);
        assert_eq!(host.browser_caller_generation("b"), b);
        assert_eq!(host.browser_caller_generation("pane"), pane);
        reap_callers(&active, &check, |uid| {
            let engine = engine.clone();
            async move {
                engine
                    .release_owners(&[uid].into_iter().collect())
                    .await
                    .map_err(|e| e.to_string())
            }
        })
        .await;
        assert!(stops.lock().unwrap().is_empty());
        for uid in ["a", "b"] {
            assert_eq!(engine.targets(uid).await.unwrap().len(), 1);
        }
        host.set_browser_callers(&["a".into(), "c".into()], &link)
            .unwrap();
        reap_callers(&active, &check, |uid| {
            let engine = engine.clone();
            async move {
                engine
                    .release_owners(&[uid].into_iter().collect())
                    .await
                    .map_err(|e| e.to_string())
            }
        })
        .await;
        assert_eq!(engine.targets("a").await.unwrap().len(), 1);
        assert!(engine.targets("b").await.unwrap().is_empty());
        assert_eq!(
            *stops.lock().unwrap(),
            vec![format!("page/{}", target_ids["b"])]
        );
        host.set_browser_callers(&["a".into(), "b".into(), "c".into()], &link)
            .unwrap();
        assert_ne!(host.browser_caller_generation("b"), b);
        assert_eq!(host.browser_caller_generation("a"), a);
        // No frames are supplied: cleanup still stops recording and retains diagnostic metadata.
        let _ = engine
            .release_owners(&["a".into()].into_iter().collect())
            .await;
        std::fs::remove_file(root.path().join("browser-profile/DevToolsActivePort")).unwrap();
        cdp.abort();
    }

    #[tokio::test]
    async fn stale_browser_snapshot_after_relink_cannot_restore_callers() {
        use super::super::task_host::AgentTaskHost;
        use gitterm_browser::browser_mcp::BrowserUiRequest;
        let root = tempfile::tempdir().unwrap();
        let desktop = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let owner = AgentTaskHost::start(
            desktop.path(),
            root.path(),
            Arc::new(crate::agentd::sessions::SessionManager::default()),
            &host,
        )
        .unwrap();
        let (guard, old) = ready_browser_link(&host);
        let snapshot = |link_generation, caller: &str| BrowserUiRequest::Snapshot {
            mode: gitterm_browser::browser_mcp::BrowserSnapshotMode::Publish,
            labels: Default::default(),
            callers: vec![caller.into()],
            link_generation,
        };
        owner
            .browser_ui(snapshot(old.clone(), "old"))
            .await
            .unwrap();
        for mode in [None, Some(serde_json::json!("full"))] {
            let mut wire = serde_json::json!({
                "Snapshot": {"labels": {"planted": "label"}, "callers": ["planted"], "link_generation": old}
            });
            if let Some(mode) = mode {
                wire["Snapshot"]["mode"] = mode;
            }
            assert!(serde_json::from_value::<BrowserUiRequest>(wire).is_err());
            assert!(host.browser_terminal_caller("old"));
            assert!(!host.browser_terminal_caller("planted"));
        }
        let queued = snapshot(old.clone(), "old");
        drop(guard);
        let (_guard, new) = ready_browser_link(&host);
        assert_ne!(old, new);
        owner.browser_ui(snapshot(new, "new")).await.unwrap();
        assert!(owner.browser_ui(queued).await.is_err());
        assert!(!host.browser_terminal_caller("old"));
        assert!(host.browser_terminal_caller("new"));
        owner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn browser_readmission_during_release_tracks_later_targets() {
        use super::super::browser_host::reap_callers;
        use gitterm_browser::{
            browser_control::BrowserControlService, browser_engine::BrowserEngine,
        };
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let (guard, old) = ready_browser_link(&host);
        host.set_browser_callers(&["a".into()], &old).unwrap();
        let active = Arc::new(Mutex::new(HashMap::new()));
        let check = terminal_admission(&host, &active);
        let old_registration = check("a".into(), None).await.unwrap();
        let cdp = fake_cdp(&root.path().join("browser-profile")).await;
        let engine = BrowserEngine::GitTerm(BrowserControlService::with_profile_dir(
            root.path().join("browser-profile"),
            gitterm_browser::browser_control::DefaultTarget::Never,
        ));
        engine.service().status().await.unwrap();
        engine
            .open_target("a", "old", "https://example.com")
            .await
            .unwrap();
        drop(guard);
        let (released, entered) = tokio::sync::oneshot::channel();
        let (resume, resumed) = tokio::sync::oneshot::channel();
        let cleanup = {
            let (active, check, engine) = (active.clone(), check.clone(), engine.clone());
            tokio::spawn(async move {
                let mut barrier = Some((released, resumed));
                reap_callers(&active, &check, |uid| {
                    let engine = engine.clone();
                    let (released, resumed) = barrier.take().unwrap();
                    async move {
                        engine
                            .release_owners(&[uid].into_iter().collect())
                            .await
                            .map_err(|e| e.to_string())?;
                        released.send(()).unwrap();
                        resumed.await.unwrap();
                        Ok(())
                    }
                })
                .await;
            })
        };
        entered.await.unwrap();
        let (_guard, new) = ready_browser_link(&host);
        host.set_browser_callers(&["a".into()], &new).unwrap();
        let fresh = check("a".into(), None).await.unwrap();
        assert_ne!(fresh, old_registration);
        resume.send(()).unwrap();
        cleanup.await.unwrap();
        assert_eq!(active.lock().unwrap().get("a"), Some(&fresh));
        engine
            .open_target("a", "later", "https://example.com")
            .await
            .unwrap();
        host.set_browser_callers(&[], &new).unwrap();
        reap_callers(&active, &check, |uid| {
            let engine = engine.clone();
            async move {
                engine
                    .release_owners(&[uid].into_iter().collect())
                    .await
                    .map_err(|e| e.to_string())
            }
        })
        .await;
        assert!(active.lock().unwrap().is_empty());
        assert!(engine.targets("a").await.unwrap().is_empty());
        std::fs::remove_file(root.path().join("browser-profile/DevToolsActivePort")).unwrap();
        cdp.abort();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn owned_browser_without_app_scopes_targets_and_ignores_app_backend() {
        use crate::agentd::task_host::AgentTaskHost;
        let root = tempfile::tempdir().unwrap();
        let desktop = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        std::fs::write(desktop.path().join("workspaces.json"), json!({"workspaces":[{"name":"fixture","abbrev":"fx","dir":root.path(),"repos":[],"color":"Blue","tabs":[]}],"active_workspace":0}).to_string()).unwrap();
        host.install_catalog_fixture(desktop.path(), root.path());
        let owner = AgentTaskHost::start(
            desktop.path(),
            root.path(),
            Arc::new(crate::agentd::sessions::SessionManager::default()),
            &host,
        )
        .unwrap();
        let a = start(root.path());
        let mut b = a.clone();
        b.session_uid = uuid::Uuid::new_v4().to_string();
        let _a = host.start(a.clone(), None, true).unwrap();
        let _b = host.start(b.clone(), None, true).unwrap();
        let profile = desktop.path().join("browser-profile");
        let cdp = fake_cdp(&profile).await;
        let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}});
        let (sa, _) = browser_rpc(&host, &a.session_uid, None, initialize.clone()).await;
        let (sb, _) = browser_rpc(&host, &b.session_uid, None, initialize).await;
        let tool = |name: &str, arguments: serde_json::Value| json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        for (uid, session, name) in [
            (&a.session_uid, &sa, "private-a"),
            (&b.session_uid, &sb, "private-b"),
        ] {
            let (_, status) =
                browser_rpc(&host, uid, Some(session), tool("browser_status", json!({}))).await;
            assert_ne!(status["result"]["isError"], true, "{status}");
            let (_, opened) = browser_rpc(
                &host,
                uid,
                Some(session),
                tool(
                    "browser_target_open",
                    json!({"name":name,"url":"https://example.com"}),
                ),
            )
            .await;
            assert_ne!(opened["result"]["isError"], true, "{opened}");
        }
        // An owning proxy never falls back to a linked app's deliberately dead backend.
        let (send, _events) = mpsc::unbounded_channel();
        let guard = host.register(hello(), send).unwrap();
        for (uid, session, own, other) in [
            (&a.session_uid, &sa, "private-a", "private-b"),
            (&b.session_uid, &sb, "private-b", "private-a"),
        ] {
            let (_, targets) = browser_rpc(
                &host,
                uid,
                Some(session),
                tool("browser_targets", json!({})),
            )
            .await;
            assert!(targets.to_string().contains(own), "{targets}");
            assert!(!targets.to_string().contains(other), "{targets}");
            let (_, refused) = browser_rpc(
                &host,
                uid,
                Some(session),
                tool("browser_target_focus", json!({"target":other})),
            )
            .await;
            assert_eq!(refused["result"]["isError"], true, "{refused}");
        }
        host.snapshot();
        host.ready().unwrap();
        let generation = host.app.state.lock().unwrap().link_generation.clone();
        host.set_browser_callers(&["terminal-99".into()], &generation)
            .unwrap();
        let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}});
        let (terminal, _) = browser_rpc(&host, "terminal-99", None, initialize).await;
        let (_, status) = browser_rpc(
            &host,
            "terminal-99",
            Some(&terminal),
            tool("browser_status", json!({})),
        )
        .await;
        assert_ne!(status["result"]["isError"], true, "{status}");
        drop(guard);
        let (_, refused) = browser_rpc(
            &host,
            "terminal-99",
            Some(&terminal),
            tool("browser_status", json!({})),
        )
        .await;
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        let (_, status) = browser_rpc(
            &host,
            &a.session_uid,
            Some(&sa),
            tool("browser_status", json!({})),
        )
        .await;
        assert_ne!(status["result"]["isError"], true);
        std::fs::remove_file(profile.join("DevToolsActivePort")).unwrap();
        let (_new_link, generation) = ready_browser_link(&host);
        owner
            .browser_ui(gitterm_browser::browser_mcp::BrowserUiRequest::Snapshot {
                mode: gitterm_browser::browser_mcp::BrowserSnapshotMode::Display,
                labels: Default::default(),
                callers: vec![],
                link_generation: generation,
            })
            .await
            .unwrap();
        cdp.abort();
        owner.shutdown().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn claude_chat_tools_scope_shared_folders_by_owner() {
        use rmcp::{
            model::CallToolRequestParams,
            transport::streamable_http_client::{
                StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
            },
            ServiceExt,
        };

        // The Find controller disables native watches process-wide after a timeout.
        // Give this agent fixture its own controller, as with the worker rehearsal.
        const CHILD: &str = "GITTERM_V6_CHAT_TOOLS_FIXTURE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agentd::local_host::tests::claude_chat_tools_scope_shared_folders_by_owner",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(
                status.success(),
                "Claude chat tool fixture failed: {status}"
            );
            return;
        }

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let desktop = root.join("desktop");
        let agent = root.join("agent");
        let home = root.join("home");
        let shared = root.join("shared");
        let sibling = root.join("shared-sibling");
        let outside = root.join("outside");
        let bulk = root.join("bulk");
        for dir in [&desktop, &agent, &home, &shared, &sibling, &outside, &bulk] {
            std::fs::create_dir(dir).unwrap();
        }
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, &agent, "fixture-mac".into()).unwrap();
        chats.add_watcher(host.clone());
        let mut caller = start(&shared);
        caller.workspace_uid = Some("10000000-0000-4000-8000-000000000010".into());
        caller.resume = Some("owned-here".into());
        let hidden_ids: Vec<_> = (0..201).map(|index| format!("bulk-{index}")).collect();
        let workspace = json!({"workspaces":[
            {"name":"fixture","abbrev":"A","dir":shared,"color":"blue","workspace_uid":caller.workspace_uid,
             "chats":["owned-here"],"tabs":[{"dir":shared,"session_uid":caller.session_uid,"chat_session_id":"owned-here"}]},
            {"name":"Other Fixture","abbrev":"B","dir":outside,"repos":[shared],"color":"blue",
             "workspace_uid":"10000000-0000-4000-8000-000000000011","chats":["owned-there"],"tabs":[]},
            {"name":"Bulk Fixture","abbrev":"C","dir":bulk,"color":"blue",
             "workspace_uid":"10000000-0000-4000-8000-000000000012","chats":hidden_ids,"tabs":[]}
        ],"active_workspace":0});
        std::fs::write(desktop.join("workspaces.json"), workspace.to_string()).unwrap();
        host.install_catalog_fixture(&desktop, &agent);
        let projects = home.join(".claude/projects/fixture");
        std::fs::create_dir_all(&projects).unwrap();
        for (id, cwd) in [
            ("owned-here", &shared),
            ("owned-there", &shared),
            ("unowned-here", &shared),
            ("unowned-outside", &outside),
            ("unowned-sibling", &sibling),
        ] {
            let user = json!({"type":"user","cwd":cwd,"message":{"content":"Synthetic question"}});
            let assistant = json!({"type":"assistant","timestamp":"2026-01-01T00:00:00Z",
                "message":{"model":"fixture-model","content":[{"type":"text","text":"Synthetic reply"}]}});
            std::fs::write(
                projects.join(format!("{id}.jsonl")),
                format!("{user}\n{assistant}\n"),
            )
            .unwrap();
        }
        let rollouts = home.join(".codex/sessions/2026/01/01");
        std::fs::create_dir_all(&rollouts).unwrap();
        let hidden = json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":"Synthetic hidden chat"}]}});
        for id in &hidden_ids {
            let metadata =
                json!({"type":"session_meta","payload":{"id":id,"cwd":outside,"source":"cli"}});
            std::fs::write(
                rollouts.join(format!("rollout-{id}.jsonl")),
                format!("{metadata}\n{hidden}\n"),
            )
            .unwrap();
        }
        let owner = crate::agentd::task_host::AgentTaskHost::start_find_fixture(
            &desktop, &agent, home, &host,
        )
        .unwrap();
        let _attachment = host.start(caller.clone(), None, true).unwrap();
        owner.wait_for_fixture_chat("claude:unowned-sibling").await;
        let endpoint = format!(
            "{}/tasks/mcp?caller={}",
            host.proxy.endpoint, caller.session_uid
        );
        let mcp = ()
            .serve(StreamableHttpClientTransport::from_config(
                StreamableHttpClientTransportConfig::with_uri(endpoint)
                    .auth_header(host.proxy.token.clone()),
            ))
            .await
            .unwrap();
        let call = |name: &'static str, args: serde_json::Value| {
            mcp.call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            )
        };
        let list = call("chat_list", json!({}))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        let rows = list["chats"].as_array().unwrap();
        let ids: HashSet<_> = rows
            .iter()
            .map(|chat| chat["source"]["chat_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            HashSet::from(["claude:owned-here", "claude:unowned-here"])
        );
        assert!(
            rows.iter()
                .all(|chat| chat["model"] == "fixture-model"
                    && chat["source"]["mac"] == "fixture-mac")
        );
        for id in ["owned-there", "unowned-outside", "unowned-sibling"] {
            let result = call("chat_read", json!({"id":format!("claude:{id}")}))
                .await
                .unwrap();
            assert_eq!(result.is_error, Some(true), "{id}");
        }
        let read = call("chat_read", json!({"id":"claude:owned-here","page_size":1}))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(read["page"]["messages"][0]["text"], "Synthetic reply");
        let page_two = call(
            "chat_read",
            json!({"id":"claude:owned-here","cursor":read["page"]["next_cursor"]}),
        )
        .await
        .unwrap()
        .structured_content
        .unwrap();
        assert_eq!(
            page_two["page"]["messages"][0]["text"],
            "Synthetic question"
        );
        let switched = call(
            "chat_read",
            json!({"id":"claude:owned-there","workspace":"Other Fixture"}),
        )
        .await
        .unwrap();
        assert!(switched.structured_content.is_some(), "{switched:?}");
        let capped = call("chat_list", json!({"workspace":"Other Fixture"}))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(capped["scan_capped"], false);
        assert_eq!(capped["result_capped"], false);
        assert!(capped["chats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chat| { chat["source"]["chat_id"] == "claude:owned-there" }));
        let inexact = call("chat_list", json!({"workspace":"other fixture"}))
            .await
            .unwrap();
        assert_eq!(inexact.is_error, Some(true));
        mcp.cancel().await.unwrap();
        owner.shutdown().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn owned_sink_delivers_once_without_any_app_and_reuses_p2_ledger() {
        use crate::agentd::task_host::{AgentDeliverySink, AgentTaskHost};
        use gitterm_core::{
            remote::catalog::Mutation,
            task_host::exec::{DeliveryRequest, DeliverySink, DeliveryStatus},
        };
        let root = tempfile::tempdir().unwrap();
        let desktop = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let workspace = json!({"workspaces":[{"name":"fixture","abbrev":"fx","dir":root.path(),"repos":[root.path()],"color":"Blue","tabs":[]}],"active_workspace":0});
        std::fs::write(
            desktop.path().join("workspaces.json"),
            workspace.to_string(),
        )
        .unwrap();
        host.install_catalog_fixture(desktop.path(), root.path());
        let owner = AgentTaskHost::start(
            desktop.path(),
            root.path(),
            Arc::new(crate::agentd::sessions::SessionManager::default()),
            &host,
        )
        .unwrap();
        let attachment = host.start(start(root.path()), None, true).unwrap();
        let sink = AgentDeliverySink(Arc::downgrade(&host));
        let request = DeliveryRequest {
            id: uuid::Uuid::new_v4().to_string(),
            session_uid: start(root.path()).session_uid,
            prompt: "durable result".into(),
        };
        let caller = host
            .app
            .tasks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .callers
            .caller(&request.session_uid)
            .unwrap();
        assert_eq!(caller.tab.home, root.path());
        assert_eq!(caller.tab.repos, vec![root.path().to_path_buf()]);
        // The same proxy descriptors work with no app linked; task MCP is core's
        // real streamable HTTP servers, with no app hello or readiness needed.
        let client = hyper::Client::new();
        let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}});
        let response = client
            .request(
                hyper::Request::builder()
                    .method(hyper::Method::POST)
                    .uri(format!(
                        "{}/tasks/mcp?caller={}",
                        host.proxy.endpoint, request.session_uid
                    ))
                    .header("authorization", format!("Bearer {}", host.proxy.token))
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(hyper::Body::from(initialize.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), hyper::StatusCode::OK);
        let (browser_session, _) = browser_rpc(&host, &request.session_uid, None, initialize).await;
        let (_, listed) = browser_rpc(
            &host,
            &request.session_uid,
            Some(&browser_session),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .await;
        assert!(listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "browser_status"));
        let (_, status) = browser_rpc(&host, &request.session_uid, Some(&browser_session), json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_status","arguments":{}}})).await;
        assert_ne!(status["result"]["isError"], true, "{status}");
        assert!(status.to_string().contains("browser-profile"));
        assert!(sink.chat_state(&request.session_uid).unwrap().is_some());
        assert_eq!(
            sink.deliver(request.clone()).await.unwrap(),
            DeliveryStatus::Held
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while sink.receipt(&request.id).unwrap() != Some(DeliveryStatus::Delivered) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            sink.deliver(request.clone()).await.unwrap(),
            DeliveryStatus::Delivered
        );
        assert_eq!(state.lock().unwrap().commands.len(), 1);
        let rows: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("deliveries.json")).unwrap())
                .unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["id"], request.id);
        assert_eq!(rows[0]["status"], "delivered");
        // Caller roots are resolved afresh and closure revokes authority.
        let catalog = host.workspace_catalog().unwrap();
        let snapshot = catalog.snapshot().unwrap();
        let workspace_uid = snapshot.document["workspaces"][0]["workspace_uid"]
            .as_str()
            .unwrap();
        catalog
            .mutate(
                Some(snapshot.catalog_id.clone()),
                "local-owner".into(),
                "remove-fixture-repos".into(),
                snapshot.revision,
                Mutation::PatchWorkspace {
                    workspace_uid: workspace_uid.into(),
                    fields: [("repos".into(), json!([]))].into_iter().collect(),
                },
            )
            .await
            .unwrap();
        let current = host
            .app
            .tasks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .callers
            .caller(&request.session_uid)
            .unwrap();
        assert_ne!(caller, current);
        chats
            .get(&attachment.opened.chat_id)
            .unwrap()
            .ingest(&HarnessEvent::ProcessExited { code: Some(0) });
        assert!(host
            .app
            .tasks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .callers
            .caller(&request.session_uid)
            .is_err());
        owner.shutdown().await.unwrap();
        drop(attachment);
        drop(host);
        drop(chats);
        let restarted_chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        let restarted = LocalHost::new(&restarted_chats, root.path(), "fixture".into()).unwrap();
        let sink = AgentDeliverySink(Arc::downgrade(&restarted));
        assert_eq!(
            sink.receipt(&request.id).unwrap(),
            Some(DeliveryStatus::Delivered)
        );
    }

    #[tokio::test]
    async fn local_start_uses_proxy_env_allowlist_and_remote_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let start = start(root.path());
        assert_eq!(
            validate_start(&start, false).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        assert!(validate_start(&start, true).is_ok());
        let config = host.config(&start).unwrap();
        let args = config.args().join(" ");
        assert!(args.contains(&host.proxy.endpoint));
        assert!(args.contains("caller=10000000-0000-4000-8000-000000000001"));
        assert!(args.contains("--allowedTools=mcp__gitterm_tasks__task_get"));
        assert!(args.contains("${GITTERM_V6_AGENT_MCP_TOKEN}"));
        assert!(!args.contains(&host.proxy.token));
        let environment = gitterm_core::harness::local_launch::child_environment(
            Vec::new(),
            "/usr/bin".into(),
            &config.mcp_servers,
        );
        assert!(environment
            .iter()
            .any(|(key, value)| key == "GITTERM_V6_AGENT_MCP_TOKEN"
                && value == host.proxy.token.as_str()));
        assert!(!args.contains("backend-secret"));
    }

    #[tokio::test]
    async fn link_refuses_second_hello_holds_delivery_until_turn_end_and_deduplicates() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = host.register(hello(), tx.clone()).unwrap();
        host.snapshot();
        host.ready().unwrap();
        assert_eq!(
            host.register(hello(), tx).map(drop).unwrap_err().message(),
            "another GitTerm app is linked"
        );
        let attachment = host.start(start(root.path()), None, true).unwrap();
        host.ack("10000000-0000-4000-8000-000000000001").unwrap();
        event(
            &state,
            HarnessEvent::TurnStarted {
                session_id: Some("claude-id".into()),
                model: None,
            },
        );
        settle().await;
        let request = TaskHostDeliver {
            id: "20000000-0000-4000-8000-000000000001".into(),
            session_uid: "10000000-0000-4000-8000-000000000001".into(),
            prompt: "worker result".into(),
        };
        host.deliver(request.clone()).unwrap();
        settle().await;
        assert!(state.lock().unwrap().commands.is_empty());
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(event.unwrap().message, Some(task_host_event::Message::DeliveryResult(result)) if result.status == "held")));
        event(&state, turn_end());
        let delivered = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let message = rx.recv().await.unwrap().unwrap().message.unwrap();
                if let task_host_event::Message::DeliveryResult(result) = message {
                    if result.status != "held" {
                        break result;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(delivered.status, "delivered");
        assert_eq!(state.lock().unwrap().commands.len(), 1);
        host.deliver(request).unwrap();
        settle().await;
        assert_eq!(state.lock().unwrap().commands.len(), 1);
        drop(guard);
        assert!(host.register(hello(), mpsc::unbounded_channel().0).is_ok());
        drop(attachment);
    }

    #[tokio::test]
    async fn closing_durable_claude_queues_snapshot_cleanup_only_without_a_live_process() {
        for launch in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let checkout = root.path().canonicalize().unwrap();
            let state = Arc::new(Mutex::new(Spawned::default()));
            let chats = registry(&state);
            let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
            chats.add_watcher(host.clone());
            let (send, mut close_jobs) = mpsc::unbounded_channel();
            host.install_snapshot_maintenance(send);
            let mut start = start(&checkout);
            start.workspace_uid = Some("10000000-0000-4000-8000-000000000002".into());
            start.resume = Some("fixture-conversation".into());
            let attached = host
                .open_durable(start, None, None, launch, root.path(), true)
                .unwrap();
            assert_eq!(attached.chat.has_live_process(), launch);

            attached.chat.send(HarnessCommand::CloseTab).unwrap();
            if launch {
                assert_eq!(state.lock().unwrap().commands, [HarnessCommand::Shutdown]);
            } else {
                let job = close_jobs.try_recv().unwrap();
                assert_eq!(job.id, "fixture-conversation");
                assert_eq!(job.checkout, checkout);
            }
            assert!(host.records.lock().unwrap().is_empty());
            assert!(close_jobs.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn pending_close_is_recovered_before_restore_and_replayed() {
        let root = tempfile::tempdir().unwrap();
        let mut start = start(root.path());
        start.resume = Some("fixture-conversation".into());
        let uid = start.session_uid.clone();
        std::fs::write(
            root.path().join("chats.json"),
            serde_json::to_vec(&vec![Record {
                chat_id: "fixture-chat".into(),
                start,
                confirmed: true,
                allowed_tools_set: true,
                acp: None,
                legacy_pending: false,
                recovery_required: false,
                tools_rejected: false,
                phone_start: None,
            }])
            .unwrap(),
        )
        .unwrap();
        // Crash after the original close-intent write, before registry removal.
        std::fs::write(
            root.path().join("closed-chats.json"),
            serde_json::to_vec(&vec![&uid]).unwrap(),
        )
        .unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        assert!(chats.list().is_empty());
        assert!(state.lock().unwrap().configs.is_empty());
        assert_eq!(
            std::fs::read_to_string(root.path().join("chats.json")).unwrap(),
            "[]"
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(hello(), tx).unwrap();
        host.snapshot();
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
            event.unwrap().message, Some(task_host_event::Message::ChatClosed(c)) if c.session_uid == uid
        )));
    }

    #[tokio::test]
    async fn ordinary_shutdown_has_no_close_intent_or_close_event_on_reconnect() {
        // Both Stop chat and workspace Stop use this same ordinary Shutdown.
        for _ in ["stop_chat", "workspace_stop", "provider_cleanup"] {
            let root = tempfile::tempdir().unwrap();
            let state = Arc::new(Mutex::new(Spawned::default()));
            let chats = registry(&state);
            let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
            chats.add_watcher(host.clone());
            let attached = host.start(start(root.path()), None, true).unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let guard = host.register(hello(), tx).unwrap();
            attached.chat.send(HarnessCommand::Shutdown).unwrap();
            assert_eq!(
                state.lock().unwrap().commands,
                vec![HarnessCommand::Shutdown]
            );
            assert!(host.closed_session_uids().is_empty());
            assert!(!root.path().join("closed-chats.json").exists());
            assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|e| matches!(
                e.unwrap().message,
                Some(task_host_event::Message::ChatClosed(_))
            )));
            drop(guard);
            let (tx, mut rx) = mpsc::unbounded_channel();
            let _guard = host.register(hello(), tx).unwrap();
            host.snapshot();
            assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|e| matches!(
                e.unwrap().message,
                Some(task_host_event::Message::ChatClosed(_))
            )));
            assert!(
                host.records.lock().unwrap().is_empty(),
                "retain pre-close-patch stop semantics"
            );
        }
    }

    #[tokio::test]
    async fn close_snapshot_filters_expired_entries_without_persisting_until_a_close() {
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let mut closed = HashMap::from([
            (
                "fixture-expired".into(),
                close_time() - CLOSE_RETENTION_SECS - 1,
            ),
            ("fixture-current".into(), close_time()),
        ]);
        write_closed(&host.closed_path, &closed).unwrap();
        host.closed.lock().unwrap().clone_from(&closed);
        let bytes = std::fs::read(&host.closed_path).unwrap();

        assert_eq!(host.closed_session_uids(), ["fixture-current"]);
        assert_eq!(std::fs::read(&host.closed_path).unwrap(), bytes);

        assert!(host.record_tab_close("fixture-new").unwrap());
        closed.remove("fixture-expired");
        let saved: HashMap<String, u64> =
            serde_json::from_slice(&std::fs::read(&host.closed_path).unwrap()).unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved.get("fixture-current"), closed.get("fixture-current"));
        assert!(saved.contains_key("fixture-new"));
    }

    #[tokio::test]
    async fn close_log_expires_caps_oldest_and_does_not_rewrite_on_snapshot_or_retry() {
        let root = tempfile::tempdir().unwrap();
        let now = close_time();
        let mut closed: HashMap<_, _> = (0..MAX_CLOSED_CHATS + 2)
            .map(|n| (format!("old-{n:04}"), now - 2_000 + n as u64))
            .collect();
        closed.insert("expired".into(), now - CLOSE_RETENTION_SECS - 1);
        write_closed(&root.path().join("closed-chats.json"), &closed).unwrap();
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let closed = host.closed.lock().unwrap().clone();
        assert_eq!(closed.len(), MAX_CLOSED_CHATS);
        for uid in ["expired", "old-0000", "old-0001"] {
            assert!(!closed.contains_key(uid));
        }
        let attached = host.start(start(root.path()), None, true).unwrap();
        let registry_path = root.path().join("chats.json");
        std::fs::remove_file(&registry_path).unwrap();
        std::fs::create_dir(&registry_path).unwrap();
        assert!(host.closing(&attached.opened.chat_id).is_err());
        let path = root.path().join("closed-chats.json");
        let saved: HashMap<String, u64> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.len(), MAX_CLOSED_CHATS);
        assert!(saved.contains_key(&start(root.path()).session_uid));
        assert!(!saved.contains_key("old-0002"));
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::remove_dir(&registry_path).unwrap();
        host.closing(&attached.opened.chat_id).unwrap();
        host.snapshot();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn requested_close_write_failure_keeps_registry_and_emits_no_close() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let attached = host.start(start(root.path()), None, true).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(hello(), tx).unwrap();
        host.snapshot();
        while rx.try_recv().is_ok() {}
        std::fs::create_dir(root.path().join("closed-chats.json")).unwrap();
        assert!(attached.chat.send(HarnessCommand::CloseTab).is_err());
        assert!(host.closed_session_uids().is_empty());
        assert!(host
            .records
            .lock()
            .unwrap()
            .contains_key(&attached.opened.chat_id));
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
                event.unwrap().message,
                Some(task_host_event::Message::ChatClosed(_))
            ))
        );
    }

    #[tokio::test]
    async fn browser_revisions_wait_for_ready_and_replay_once() {
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let (send, mut receive) = mpsc::unbounded_channel();
        let link = host.register_link(hello(), send, true).unwrap();
        host.snapshot();
        while receive.try_recv().is_ok() {}
        host.browser_ui_changed();
        assert!(receive.try_recv().is_err());
        host.ready().unwrap();
        assert!(matches!(
            receive.try_recv().unwrap().unwrap().message,
            Some(task_host_event::Message::BrowserRevision(1))
        ));
        host.ready().unwrap();
        assert!(receive.try_recv().is_err());
        let caller = "new-terminal";
        let grant = host.begin_browser_terminal(caller).unwrap();
        assert_eq!(host.browser_caller_generation(caller), grant);
        let generation = host.app.state.lock().unwrap().link_generation.clone();
        host.set_browser_callers(&[caller.into()], &generation)
            .unwrap();
        assert!(host.browser_terminal_caller(caller));
        assert_eq!(host.browser_caller_generation(caller), grant);
        host.browser_ui_changed();
        assert!(matches!(
            receive.try_recv().unwrap().unwrap().message,
            Some(task_host_event::Message::BrowserRevision(2))
        ));
        drop(link);
        assert!(!host.browser_terminal_caller(caller));
        let (send, mut receive) = mpsc::unbounded_channel();
        let _link = host.register_link(hello(), send, true).unwrap();
        host.snapshot();
        while receive.try_recv().is_ok() {}
        host.ready().unwrap();
        assert!(matches!(
            receive.try_recv().unwrap().unwrap().message,
            Some(task_host_event::Message::BrowserRevision(2))
        ));
        assert!(receive.try_recv().is_err());
    }

    #[tokio::test]
    async fn browser_launch_grant_survives_a_publication_before_the_pane_opens() {
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let sessions = Arc::new(super::super::sessions::SessionManager::default());
        host.install_browser_terminal_sessions(&sessions);
        let (send, _receive) = mpsc::unbounded_channel();
        let _link = host.register_link(hello(), send, true).unwrap();
        host.snapshot();
        host.ready().unwrap();
        let link_generation = host.app.state.lock().unwrap().link_generation.clone();
        let caller = "first-browser-call";
        let mut grant = None;
        let result = sessions.start_managed_terminal(
            "fixture".into(),
            gitterm_core::remote::launch::AgentSessionLaunch {
                cwd: root.path().to_str().unwrap().into(),
                kind: "shell".into(),
                command: vec![],
                env: vec![],
                cols: 80,
                rows: 24,
                adopt_codex_session_id: None,
                local_browser: true,
                ensure_workspace_docs: false,
                preparation: None,
            },
            caller,
            false,
            None,
            None,
            |_, _| {
                grant = host.begin_browser_terminal(caller);
                host.set_browser_callers(&[], &link_generation).unwrap();
                assert!(host.browser_terminal_caller(caller));
                assert_eq!(Some(host.browser_caller_generation(caller)), grant);
                Err("fixture stops before spawning a process".into())
            },
        );
        assert!(result.is_err());
        assert!(!host.browser_terminal_caller(caller));
        host.abort_browser_terminal(caller, grant.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn browser_launch_grants_expire_unless_the_app_adopts_them() {
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let sessions = Arc::new(super::super::sessions::SessionManager::default());
        host.install_browser_terminal_sessions(&sessions);
        let (send, _receive) = mpsc::unbounded_channel();
        let _link = host.register_link(hello(), send, true).unwrap();
        host.snapshot();
        host.ready().unwrap();
        let link = host.app.state.lock().unwrap().link_generation.clone();

        let start = |caller: &str| {
            let mut generation = None;
            let terminal = sessions
                .start_managed_terminal(
                    "fixture".into(),
                    gitterm_core::remote::launch::AgentSessionLaunch {
                        cwd: root.path().to_str().unwrap().into(),
                        kind: "shell".into(),
                        command: vec!["/bin/cat".into()],
                        env: vec![],
                        cols: 80,
                        rows: 24,
                        adopt_codex_session_id: None,
                        local_browser: true,
                        ensure_workspace_docs: false,
                        preparation: None,
                    },
                    caller,
                    false,
                    None,
                    None,
                    |_, _| {
                        generation = host.begin_browser_terminal(caller);
                        Ok(None)
                    },
                )
                .unwrap();
            (terminal.session_id, generation.unwrap())
        };
        let (unadopted_terminal, unadopted) = start("unadopted");
        let (adopted_terminal, adopted) = start("adopted");
        tokio::time::advance(std::time::Duration::from_secs(29)).await;
        assert_eq!(
            host.browser_terminal_generation("unadopted"),
            Some(unadopted)
        );
        assert_eq!(host.browser_terminal_generation("adopted"), Some(adopted));
        host.set_browser_callers(&["adopted".into()], &link)
            .unwrap();
        assert_eq!(host.browser_terminal_generation("adopted"), Some(adopted));

        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert!(host.browser_terminal_live("unadopted"));
        assert_eq!(host.browser_terminal_generation("unadopted"), None);
        assert_eq!(host.browser_terminal_generation("adopted"), Some(adopted));
        host.set_browser_callers(&["unadopted".into(), "adopted".into()], &link)
            .unwrap();
        assert_ne!(
            host.browser_terminal_generation("unadopted").unwrap(),
            unadopted
        );
        for terminal in [unadopted_terminal, adopted_terminal] {
            sessions.stop_session(&terminal).unwrap();
        }
    }

    #[test]
    fn legacy_registry_record_keeps_its_tool_policy() {
        let root = tempfile::tempdir().unwrap();
        let record: Record = serde_json::from_value(json!({
            "chat_id": "legacy-chat",
            "start": start(root.path()),
            "confirmed": true
        }))
        .unwrap();
        assert!(record.allowed_tools_set);
    }

    #[tokio::test]
    async fn registry_reloads_lazily_preserves_tools_is_not_reaped_and_close_removes() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let attachment = host.start(start(root.path()), None, true).unwrap();
        let id = attachment.opened.chat_id.clone();
        assert_eq!(
            std::fs::read_to_string(root.path().join("chats.json")).unwrap(),
            "[]"
        );
        event(
            &state,
            HarnessEvent::Ready {
                session_id: None,
                permission_mode: Some("auto".into()),
                models: vec![],
                modes: vec![],
                commands: vec![],
            },
        );
        event(
            &state,
            HarnessEvent::TurnStarted {
                session_id: Some("claude-session".into()),
                model: None,
            },
        );
        settle().await;
        event(&state, turn_end());
        settle().await;
        drop(attachment);
        assert!(chats.reap_idle().is_empty());
        let saved = std::fs::read_to_string(root.path().join("chats.json")).unwrap();
        assert!(saved.contains("claude-session") && saved.contains("mcp__gitterm_tasks__task_get"));
        assert!(!saved.contains(&host.proxy.token));
        // A new registry/host models the agent restarting, with a fresh proxy token.
        let restarted_state = Arc::new(Mutex::new(Spawned::default()));
        let restarted_chats = registry(&restarted_state);
        let restarted_host =
            LocalHost::new(&restarted_chats, root.path(), "fixture".into()).unwrap();
        restarted_chats.add_watcher(restarted_host.clone());
        assert!(restarted_state.lock().unwrap().configs.is_empty());
        assert_eq!(restarted_chats.list()[0].workspace, "fixture");
        assert!(restarted_chats.reap_idle().is_empty());
        let attached = restarted_chats.attach(&id, None).unwrap();
        let config = restarted_state.lock().unwrap().configs[0].clone();
        assert!(config.args().contains(&"--resume=claude-session".into()));
        assert_eq!(config.permission_mode, "default");
        assert_eq!(
            config.mcp_servers[0].allowed_tools,
            ["mcp__gitterm_tasks__task_get"]
        );
        assert_ne!(host.proxy.token, restarted_host.proxy.token);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = restarted_host.register(hello(), tx).unwrap();
        restarted_host.snapshot();
        assert!(restarted_host.closed_session_uids().is_empty());
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
                event.unwrap().message,
                Some(task_host_event::Message::ChatClosed(_))
            )),
            "agent restart must not report a requested close"
        );
        attached.chat.send(HarnessCommand::CloseTab).unwrap();
        let closed = restarted_host.closed_session_uids();
        assert_eq!(closed, vec![start(root.path()).session_uid]);
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
            event.unwrap().message, Some(task_host_event::Message::ChatClosed(c)) if c.session_uid == closed[0]
        )));
        assert_eq!(
            std::fs::read_to_string(root.path().join("chats.json")).unwrap(),
            "[]"
        );
        let third = registry(&Arc::new(Mutex::new(Spawned::default())));
        let third_host = LocalHost::new(&third, root.path(), "fixture".into()).unwrap();
        assert!(third.list().is_empty());
        assert_eq!(third_host.closed_session_uids(), closed);
    }

    #[tokio::test]
    async fn admission_gap_holds_and_uncertain_writes_are_not_retried() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(hello(), tx).unwrap();
        host.snapshot();
        host.ready().unwrap();
        let attachment = host.start(start(root.path()), None, true).unwrap();
        host.ack("10000000-0000-4000-8000-000000000001").unwrap();
        attachment
            .chat
            .send(HarnessCommand::SendUserMessage("first prompt".into()))
            .unwrap();
        state.lock().unwrap().outcome =
            Some(DeliveryOutcome::Uncertain("partial stdin write".into()));
        let request = TaskHostDeliver {
            id: "20000000-0000-4000-8000-000000000002".into(),
            session_uid: "10000000-0000-4000-8000-000000000001".into(),
            prompt: "result".into(),
        };
        host.deliver(request.clone()).unwrap();
        settle().await;
        assert_eq!(
            state.lock().unwrap().commands.len(),
            1,
            "no result admitted before TurnStarted"
        );
        event(&state, turn_end());
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(task_host_event::Message::DeliveryResult(result)) =
                    rx.recv().await.unwrap().unwrap().message
                {
                    if result.status == "held" && result.detail.contains("uncertain") {
                        break result;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(result.detail.contains("uncertain"));
        host.deliver(request).unwrap();
        settle().await;
        assert_eq!(
            state.lock().unwrap().commands.len(),
            2,
            "uncertain writes must not be duplicated"
        );
    }

    #[tokio::test]
    async fn exited_nonpersistent_chats_release_their_caller_identity() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let mut options = start(root.path());
        options.persist = false;
        let first = host.start(options.clone(), None, true).unwrap();
        event(&state, HarnessEvent::ProcessExited { code: Some(0) });
        settle().await;
        assert!(!host
            .records
            .lock()
            .unwrap()
            .contains_key(&first.opened.chat_id));
        let second = host.start(options, None, true).unwrap();
        assert_ne!(first.opened.chat_id, second.opened.chat_id);
        assert_eq!(host.records.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stage6_owning_agent_replays_without_publishing_credentials() {
        struct NoCallers;
        impl gitterm_core::task_host::exec::CallerFacts for NoCallers {
            fn caller(&self, uid: &str) -> Result<gitterm_core::delegation_state::Caller, String> {
                Err(format!("no caller {uid}"))
            }
            fn chat_sessions(&self) -> Vec<gitterm_core::session::State> {
                Vec::new()
            }
        }
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let mut mirror = hello();
        mirror.task_mcp_url.clear();
        mirror.task_mcp_token.clear();
        mirror.browser_mcp_url.clear();
        mirror.browser_mcp_token.clear();
        host.install_tasks(Some(super::super::mcp_proxy::OwnedTasks {
            url: "http://127.0.0.1:9/mcp".into(),
            token: "agent-tasks".into(),
            callers: Arc::new(NoCallers),
            proxy_admissions: Default::default(),
        }));
        host.install_browser(Some((
            "http://127.0.0.1:10/mcp".into(),
            "agent-browser".into(),
        )));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(mirror, tx).unwrap();
        host.snapshot();
        let Some(task_host_event::Message::ReplayDone(replay)) =
            rx.try_recv().unwrap().unwrap().message
        else {
            panic!("first event must be replay completed");
        };
        assert!(!replay.link_generation.is_empty());
        assert!(
            rx.try_recv().is_err(),
            "credentials must remain inside the agent"
        );
        host.ready().unwrap();
    }

    #[tokio::test]
    async fn stage6_installing_endpoints_after_replay_does_not_publish_credentials() {
        struct NoCallers;
        impl gitterm_core::task_host::exec::CallerFacts for NoCallers {
            fn caller(&self, _: &str) -> Result<gitterm_core::delegation_state::Caller, String> {
                Err("no caller".into())
            }
            fn chat_sessions(&self) -> Vec<gitterm_core::session::State> {
                vec![]
            }
        }
        for tasks_first in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let state = Arc::new(Mutex::new(Spawned::default()));
            let chats = registry(&state);
            let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let _guard = host.register(TaskHostHello::default(), tx).unwrap();
            host.snapshot();
            assert!(matches!(
                rx.recv().await.unwrap().unwrap().message,
                Some(task_host_event::Message::ReplayDone(_))
            ));
            let tasks = Some(super::super::mcp_proxy::OwnedTasks {
                url: "tasks-endpoint".into(),
                token: "tasks-token".into(),
                callers: Arc::new(NoCallers),
                proxy_admissions: Default::default(),
            });
            let browser = Some(("browser-endpoint".into(), "browser-token".into()));
            if tasks_first {
                host.install_tasks(tasks);
                assert!(rx.try_recv().is_err(), "partial endpoints must wait");
                host.install_browser(browser);
            } else {
                host.install_browser(browser);
                assert!(rx.try_recv().is_err());
                host.install_tasks(tasks);
            }
            assert!(
                rx.try_recv().is_err(),
                "installing endpoints must not send credentials"
            );
            host.ready().unwrap();
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn replay_ready_and_dynamic_ack_gate_launch_and_reject_strips_tools() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(hello(), tx).unwrap();
        assert!(host.ready().is_err());
        host.snapshot();
        assert!(matches!(
            rx.recv().await.unwrap().unwrap().message,
            Some(task_host_event::Message::ReplayDone(_))
        ));
        host.ready().unwrap();
        let attachment = host.start(start(root.path()), None, true).unwrap();
        assert!(
            state.lock().unwrap().configs.is_empty(),
            "Claude waits for caller acknowledgement"
        );
        let registered = rx.recv().await.unwrap().unwrap().message.unwrap();
        assert!(
            matches!(registered, task_host_event::Message::ChatRegistered(info) if info.agent_chat_id == attachment.opened.chat_id && info.claude_session_id.is_none())
        );
        host.reject("10000000-0000-4000-8000-000000000001", "pane collision")
            .unwrap();
        assert!(state.lock().unwrap().configs[0].mcp_servers.is_empty());
        assert!(!host
            .app
            .state
            .lock()
            .unwrap()
            .accepted
            .contains("10000000-0000-4000-8000-000000000001"));
        let (tx, mut replay) = mpsc::unbounded_channel();
        drop(_guard);
        let _next = host.register(hello(), tx).unwrap();
        host.snapshot();
        assert!(
            matches!(
                replay.recv().await.unwrap().unwrap().message,
                Some(task_host_event::Message::ReplayDone(_))
            ),
            "rejected/non-tools chats are not registered"
        );
    }

    #[tokio::test]
    async fn reject_keeps_saved_tools_and_restart_launches_with_tools() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = host.register(hello(), tx).unwrap();
        host.snapshot();
        assert!(matches!(
            rx.recv().await.unwrap().unwrap().message,
            Some(task_host_event::Message::ReplayDone(_))
        ));
        host.ready().unwrap();
        let attachment = host.start(start(root.path()), None, true).unwrap();
        let id = attachment.opened.chat_id.clone();
        host.reject("10000000-0000-4000-8000-000000000001", "pane collision")
            .unwrap();
        assert!(
            state.lock().unwrap().configs[0].mcp_servers.is_empty(),
            "the running session has no tools"
        );
        event(
            &state,
            HarnessEvent::Ready {
                session_id: None,
                permission_mode: None,
                models: vec![],
                modes: vec![],
                commands: vec![],
            },
        );
        event(
            &state,
            HarnessEvent::TurnStarted {
                session_id: Some("rejected-session".into()),
                model: None,
            },
        );
        settle().await;
        event(&state, turn_end());
        settle().await;
        drop(attachment);
        drop(guard);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("chats.json")).unwrap())
                .unwrap();
        assert_eq!(saved[0]["start"]["resume"], "rejected-session");
        assert_eq!(
            saved[0]["start"]["gitterm_tools"], true,
            "a rejection is never saved"
        );
        // A new registry/host models the agent restarting.
        let restarted_state = Arc::new(Mutex::new(Spawned::default()));
        let restarted_chats = registry(&restarted_state);
        let restarted_host =
            LocalHost::new(&restarted_chats, root.path(), "fixture".into()).unwrap();
        restarted_chats.add_watcher(restarted_host.clone());
        let _attached = restarted_chats.attach(&id, None).unwrap();
        let config = restarted_state.lock().unwrap().configs[0].clone();
        assert!(config.args().contains(&"--resume=rejected-session".into()));
        assert_eq!(
            config.mcp_servers[0].allowed_tools,
            ["mcp__gitterm_tasks__task_get"]
        );
    }

    /// Records saved tools-off by an earlier rejection get their tools back
    /// once; chats that never had tools keep none.
    #[tokio::test]
    async fn load_restores_tools_stripped_by_rejection_only() {
        let root = tempfile::tempdir().unwrap();
        // A durable launch refuses a cwd that is not its canonical path, and
        // macOS temp dirs sit behind the /var and /tmp symlinks.
        let dir = &root.path().canonicalize().unwrap();
        let workspace_uid = "30000000-0000-4000-8000-000000000001";
        // The shape a GPUI durable open saves, after an old rejection dropped
        // `gitterm_tools` (false is not serialized).
        let owner = json!({
            "chat_id": "owner-chat",
            "start": {"cwd": dir, "workspace": "Work", "workspace_uid": workspace_uid,
                "session_uid": "30000000-0000-4000-8000-000000000002", "persist": true,
                "allowed_tools": ["mcp__gitterm_tasks__task_get"], "model": "opus",
                "permission_mode": "default", "effort": null, "resume": "owner-conversation",
                "chrome": false},
            "confirmed": true,
            "allowed_tools_set": true,
        });
        let mut terminal_start = start(dir);
        terminal_start.session_uid = "30000000-0000-4000-8000-000000000003".into();
        terminal_start.resume = Some("terminal-conversation".into());
        let settings = ClaudeLaunchSettings {
            model: None,
            effort: None,
            permission_mode: "default".into(),
        };
        let terminal = Record {
            chat_id: "phone-chat".into(),
            start: terminal_start,
            confirmed: true,
            allowed_tools_set: true,
            legacy_pending: false,
            recovery_required: false,
            tools_rejected: false,
            acp: None,
            phone_start: Some(PhoneStartRecord {
                pairing: "fixture-pairing".into(),
                selection: StartSelection::Explicit(settings.clone()),
                settings,
                workspace_uid: None,
                terminal: false,
            }),
        }
        .phone_terminal()
        .unwrap();
        std::fs::write(
            dir.join("chats.json"),
            serde_json::to_vec(&json!([owner, terminal])).unwrap(),
        )
        .unwrap();
        let acp = |uid: &str, closed: bool| {
            json!({
                "chat_id": format!("acp-{uid}"),
                "start": {"cwd": dir, "workspace": "Work", "session_uid": uid, "persist": true,
                    "model": null, "permission_mode": "default", "effort": null,
                    "resume": format!("provider-{uid}"), "chrome": false},
                "confirmed": true,
                "acp": {"workspace_uid": workspace_uid, "agent": "antigravity", "unreaped": false,
                    "adopted_legacy": false, "closed": closed,
                    "closed_at": closed.then(close_time)},
            })
        };
        let open_acp = "30000000-0000-4000-8000-000000000004";
        let closed_acp = "30000000-0000-4000-8000-000000000005";
        std::fs::write(
            dir.join("acp-chats.json"),
            serde_json::to_vec(&json!([acp(open_acp, false), acp(closed_acp, true)])).unwrap(),
        )
        .unwrap();
        let tools = |file: &str| -> HashMap<String, bool> {
            let rows: Vec<serde_json::Value> =
                serde_json::from_slice(&std::fs::read(dir.join(file)).unwrap()).unwrap();
            rows.iter()
                .map(|row| {
                    (
                        row["chat_id"].as_str().unwrap().to_owned(),
                        row["start"]["gitterm_tools"] == true,
                    )
                })
                .collect()
        };

        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, dir, "fixture".into()).unwrap();
        let saved = tools("chats.json");
        assert!(saved["owner-chat"], "the owner's chat regains its tools");
        assert!(!saved["phone-chat"], "a phone terminal keeps none");
        let saved = tools("acp-chats.json");
        assert!(saved[&format!("acp-{open_acp}")]);
        assert!(
            !saved[&format!("acp-{closed_acp}")],
            "a closed ACP chat keeps none"
        );
        // The spawner runs inside request_launch.
        chats.get("owner-chat").unwrap().request_launch();
        assert_eq!(
            state.lock().unwrap().configs.len(),
            1,
            "the restored chat launched"
        );
        assert_eq!(
            state.lock().unwrap().configs[0].mcp_servers[0].allowed_tools,
            ["mcp__gitterm_tasks__task_get"],
            "the restored chat launches with tools"
        );
        drop(host);
        drop(chats);

        // Idempotent: a later load finds nothing to repair and leaves the
        // ACP registry as it is (written compactly here to detect a rewrite).
        let compact = serde_json::to_vec(
            &serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(dir.join("acp-chats.json")).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("acp-chats.json"), &compact).unwrap();
        let again = registry(&Arc::new(Mutex::new(Spawned::default())));
        let _host = LocalHost::new(&again, dir, "fixture".into()).unwrap();
        assert_eq!(std::fs::read(dir.join("acp-chats.json")).unwrap(), compact);
        assert!(tools("chats.json")["owner-chat"]);
    }

    /// The isolated Claude Preview agent starts its chat without tools; its
    /// record is never repaired.
    #[tokio::test]
    async fn preview_agent_load_keeps_its_chat_without_tools() {
        let root = tempfile::tempdir().unwrap();
        let mut preview = start(root.path());
        preview.workspace = "Preview".into();
        preview.workspace_uid = Some("30000000-0000-4000-8000-000000000006".into());
        preview.gitterm_tools = false;
        preview.allowed_tools = vec![];
        let record = Record {
            chat_id: "preview-chat".into(),
            start: preview,
            confirmed: false,
            allowed_tools_set: true,
            legacy_pending: false,
            recovery_required: false,
            tools_rejected: false,
            acp: None,
            phone_start: None,
        };
        std::fs::write(
            root.path().join("chats.json"),
            serde_json::to_vec(&vec![record]).unwrap(),
        )
        .unwrap();
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        let host =
            LocalHost::new_with_workspace_root(&chats, root.path(), "fixture".into(), None, false)
                .unwrap();
        assert!(
            !host.records.lock().unwrap()["preview-chat"]
                .start
                .gitterm_tools
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("chats.json")).unwrap())
                .unwrap();
        assert_eq!(saved[0]["chat_id"], "preview-chat");
        assert!(saved[0]["start"].get("gitterm_tools").is_none());
    }

    #[tokio::test]
    async fn invalid_provider_identity_does_not_mark_an_unconfirmed_row_for_recovery() {
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let mut start = start(&root.path().canonicalize().unwrap());
        start.workspace_uid = Some("10000000-0000-4000-8000-000000000002".into());
        let attachment = host
            .open_durable(start, None, None, false, root.path(), true)
            .unwrap();
        let id = &attachment.opened.chat_id;
        assert!(host.confirm_identity(id, "../invalid", false).is_err());
        assert!(!host.records.lock().unwrap()[id].recovery_required);
        host.observe(id, &HarnessEvent::ProcessExited { code: None });
        assert!(!host.records.lock().unwrap().contains_key(id));
    }

    #[tokio::test]
    async fn durable_identity_only_changes_on_reset_and_cannot_claim_another_record() {
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::default());
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let mut first = start(&root.path().canonicalize().unwrap());
        first.workspace_uid = Some("10000000-0000-4000-8000-000000000002".into());
        first.resume = Some("first-id".into());
        let mut second = first.clone();
        second.session_uid = "gpui-123-2".into();
        second.resume = Some("second-id".into());
        let first = host
            .open_durable(first, None, None, false, root.path(), true)
            .unwrap();
        let _second = host
            .open_durable(second, None, None, false, root.path(), true)
            .unwrap();
        let id = &first.opened.chat_id;
        assert!(host.confirm_identity(id, "unexpected-id", false).is_err());
        assert!(host.confirm_identity(id, "second-id", true).is_err());
        assert_eq!(
            host.durable_start(id).unwrap().resume.as_deref(),
            Some("first-id")
        );
    }

    #[tokio::test]
    async fn a_result_restores_a_missing_agent_chat_and_writes_once() {
        use crate::agentd::task_host::AgentDeliverySink;
        use gitterm_core::task_host::exec::{DeliveryRequest, DeliverySink, DeliveryStatus};

        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let mut start = start(&root.path().canonicalize().unwrap());
        start.workspace_uid = Some("10000000-0000-4000-8000-000000000002".into());
        start.resume = Some("saved-id".into());
        let request = DeliveryRequest {
            id: uuid::Uuid::new_v4().to_string(),
            session_uid: start.session_uid.clone(),
            prompt: "worker result".into(),
        };
        let iced = StateLock::acquire(root.path()).unwrap();
        let blocked = host
            .open_durable(start.clone(), None, None, true, root.path(), true)
            .unwrap();
        let id = blocked.opened.chat_id.clone();
        let sink = AgentDeliverySink(Arc::downgrade(&host));
        assert!(sink.chat_state(&request.session_uid).unwrap().is_none());
        assert_eq!(
            sink.deliver(request.clone()).await.unwrap(),
            DeliveryStatus::Held
        );
        assert!(sink.receipt(&request.id).unwrap().is_none());
        assert!(state.lock().unwrap().configs.is_empty());
        drop(iced);
        host.admit_legacy_resume(&id, root.path()).unwrap();
        blocked.chat.send(HarnessCommand::Shutdown).unwrap();
        drop(blocked);
        tokio::time::timeout(Duration::from_secs(2), async {
            while chats.get(&id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(state.lock().unwrap().configs.is_empty());
        assert!(!sink.chat_state(&request.session_uid).unwrap().unwrap().busy);

        sink.deliver(request.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while sink.receipt(&request.id).unwrap() != Some(DeliveryStatus::Delivered) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            sink.deliver(request.clone()).await.unwrap(),
            DeliveryStatus::Delivered
        );
        let state = state.lock().unwrap();
        assert_eq!(state.configs.len(), 1);
        assert_eq!(state.configs[0].resume.as_deref(), Some("saved-id"));
        assert!(
            matches!(&state.commands[..], [HarnessCommand::SendUserMessage(prompt)] if prompt.id.as_ref() == Some(&request.id))
        );
    }

    #[tokio::test]
    async fn delivered_ids_survive_restart_and_unknown_ids_are_never_resubmitted() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let mut start = start(&root.path().canonicalize().unwrap());
        start.session_uid = "gpui-100-1".into();
        start.workspace_uid = Some("10000000-0000-4000-8000-000000000002".into());
        let session_uid = start.session_uid.clone();
        let _chat = host
            .open_durable(start, None, None, true, root.path(), true)
            .unwrap();
        event(
            &state,
            HarnessEvent::Ready {
                session_id: Some("resume-id".into()),
                permission_mode: None,
                models: vec![],
                modes: vec![],
                commands: vec![],
            },
        );
        settle().await;
        let request = TaskHostDeliver {
            id: "30000000-0000-4000-8000-000000000001".into(),
            session_uid,
            prompt: "result".into(),
        };
        host.deliver(request.clone()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while host.link.lock().unwrap().deliveries[&request.id].status == "held" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("delivery did not get a terminal receipt");
        assert_eq!(
            host.link.lock().unwrap().deliveries[&request.id].status,
            "delivered"
        );
        let unknown = TaskHostDeliver {
            id: "30000000-0000-4000-8000-000000000002".into(),
            ..request.clone()
        };
        // Model a crash after the durable intent, before a terminal receipt.
        {
            let mut link = host.link.lock().unwrap();
            link.deliveries.insert(
                unknown.id.clone(),
                LoggedDelivery {
                    id: unknown.id.clone(),
                    session_uid: unknown.session_uid.clone(),
                    prompt: unknown.prompt.clone(),
                    status: "held".into(),
                    detail: "intent".into(),
                },
            );
            host.save_deliveries(&link).unwrap();
        }
        let restarted_state = Arc::new(Mutex::new(Spawned::default()));
        let restarted = registry(&restarted_state);
        let restored = LocalHost::new(&restarted, root.path(), "fixture".into()).unwrap();
        restarted.add_watcher(restored.clone());
        restored.deliver(request.clone()).unwrap();
        restored.deliver(unknown.clone()).unwrap();
        settle().await;
        assert!(
            restarted_state.lock().unwrap().configs.is_empty(),
            "duplicate IDs never launch or submit"
        );
        let log = restored.link.lock().unwrap();
        assert_eq!(log.deliveries[&request.id].status, "delivered");
        assert_eq!(log.deliveries[&unknown.id].status, "held");
        assert!(log.deliveries[&unknown.id].detail.contains("unknown"));
    }

    #[tokio::test]
    async fn restoring_non_tools_chat_never_waits_for_app_ack() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let mut options = start(root.path());
        options.gitterm_tools = false;
        let first = host.start(options, None, true).unwrap();
        let id = first.opened.chat_id.clone();
        event(
            &state,
            HarnessEvent::Ready {
                session_id: Some("no-tools".into()),
                permission_mode: None,
                models: vec![],
                modes: vec![],
                commands: vec![],
            },
        );
        settle().await;
        event(&state, HarnessEvent::ProcessExited { code: Some(0) });
        settle().await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(hello(), tx).unwrap();
        host.snapshot();
        host.ready().unwrap();
        assert!(chats.get(&id).is_none());
        let mut opening = start(root.path());
        opening.resume = Some("no-tools".into());
        let second = host
            .start_anonymous(opening.into_config(root.path().into()), None)
            .unwrap();
        assert_eq!(second.opened.chat_id, id);
        assert_eq!(state.lock().unwrap().configs.len(), 2);
        assert!(state.lock().unwrap().configs[1].mcp_servers.is_empty());
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).all(|event| !matches!(
                event.unwrap().message,
                Some(task_host_event::Message::ChatRegistered(_))
            ))
        );
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn live_chat_events_update_task_progress_over_watch_tasks() {
        use crate::agentd::{
            protocol::v6::{SubsystemStatus, WatchTasksRequest},
            sessions::SessionManager,
            task_host::{progress::tests::fixture, AgentTaskHost},
        };
        use gitterm_core::{
            chat::types::{ItemKind, RuntimeRequestKind, TurnStatus},
            tasks::TaskStore,
        };
        use tokio_stream::StreamExt;

        let desktop = tempfile::tempdir().unwrap();
        let lease = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let local = LocalHost::new(&chats, lease.path(), "fixture".into()).unwrap();
        let task_id = "fixture-chat-task";
        let chat_start = start(desktop.path());
        let path = lease.path().join("tasks.json");
        let mut store = TaskStore::load(&path).unwrap();
        fixture(&mut store, task_id, &chat_start.session_uid);
        let mut remote_start = chat_start.clone();
        remote_start.session_uid = "10000000-0000-4000-8000-000000000002".into();
        fixture(&mut store, "fixture-remote-task", &remote_start.session_uid);
        drop(store);
        let owner = AgentTaskHost::start(
            desktop.path(),
            lease.path(),
            Arc::new(SessionManager::default()),
            &local,
        )
        .unwrap();
        chats.add_watcher(local.clone());
        // The RPC passes false for a remote principal, even for a validated tools start.
        let remote = local.start(remote_start, None, false).unwrap();
        let attachment = local.start(chat_start, None, true).unwrap();
        let (_phone, phone) = tokio::sync::watch::channel(SubsystemStatus::default());
        let options = WatchTasksRequest {
            pr_deltas: true,
            progress: true,
            presence: None,
        };
        let mut watch = owner.watch(options.clone(), phone.clone(), None);
        let initial = watch.next().await.unwrap().unwrap();
        assert!(initial.task_progress.unwrap().rows.is_empty());
        let bytes = std::fs::read(&path).unwrap();
        remote
            .chat
            .ingest(&HarnessEvent::TextDelta("Remote text".into()));
        remote
            .chat
            .ingest(&HarnessEvent::ThinkingDelta("Remote thinking".into()));

        let events = [
            (
                HarnessEvent::ThinkingDelta("Thinking text".into()),
                Some("Thinking"),
                None,
            ),
            (
                HarnessEvent::ItemStarted {
                    id: "tool-1".into(),
                    kind: ItemKind::ToolCall {
                        name: "Bash".into(),
                        input: json!({}),
                    },
                },
                Some("Running Bash"),
                None,
            ),
            (
                HarnessEvent::TextDelta("\n  Latest".into()),
                Some("Responding"),
                Some("Latest"),
            ),
            (
                HarnessEvent::TextDelta(" line  \n ignored".into()),
                Some("Responding"),
                Some("Latest line"),
            ),
            (
                HarnessEvent::RuntimeRequest {
                    request_id: "request-1".into(),
                    tool_use_id: "tool-1".into(),
                    kind: RuntimeRequestKind::Question {
                        questions: json!([]),
                    },
                },
                Some("Waiting for approval"),
                Some("Latest line"),
            ),
            (
                HarnessEvent::RuntimeRequestResolved {
                    request_id: "request-1".into(),
                },
                None,
                Some("Latest line"),
            ),
            (
                HarnessEvent::TurnStarted {
                    session_id: None,
                    model: None,
                },
                None,
                Some("Latest line"),
            ),
            (
                HarnessEvent::TextDelta("New reply".into()),
                Some("Responding"),
                Some("New reply"),
            ),
            (
                HarnessEvent::TurnCompleted {
                    status: TurnStatus::Completed,
                    usage: json!({}),
                    cost_usd: None,
                    rate_limit: None,
                },
                None,
                Some("New reply"),
            ),
        ];
        for (input, phase, line) in events {
            match input {
                HarnessEvent::TextDelta(_) => {
                    std::thread::scope(|scope| {
                        let (tx, rx) = std::sync::mpsc::channel();
                        let records = local.records.lock().unwrap();
                        let chat = &attachment.chat;
                        scope.spawn(move || {
                            chat.ingest(&input);
                            let _ = tx.send(());
                        });
                        let read = rx.recv_timeout(Duration::from_secs(2));
                        drop(records);
                        read.expect("task text delta waited for the registry lock");
                    });
                }
                HarnessEvent::TurnStarted { .. } => {
                    attachment.chat.ingest(&input);
                    // Resetting message assembly doesn't change the visible row.
                    continue;
                }
                _ => event(&state, input),
            }
            let row = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let batch = watch.next().await.unwrap().unwrap();
                    if let Some(progress) = batch.task_progress {
                        assert_eq!(batch.revision, 0);
                        assert_eq!(batch.store_revision, 0);
                        assert!(batch.store_path.is_empty() && batch.workers.is_empty());
                        assert_eq!(
                            progress.rows.len(),
                            1,
                            "remote chat must not publish task progress"
                        );
                        break progress.rows.into_iter().next().unwrap();
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(row.task_id, task_id);
            assert_eq!(row.phase.as_deref(), phase);
            assert_eq!(row.line.as_deref(), line);
            assert!(row
                .last_activity_at
                .as_ref()
                .unwrap()
                .ends_with(":00+00:00"));
        }
        assert_eq!(bytes, std::fs::read(&path).unwrap());
        let mut reconnected = owner.watch(options, phone, None);
        let replay = reconnected
            .next()
            .await
            .unwrap()
            .unwrap()
            .task_progress
            .unwrap();
        assert!(replay.replace);
        assert_eq!(replay.rows.len(), 1);
        assert_eq!(replay.rows[0].phase, None);
        assert_eq!(replay.rows[0].line.as_deref(), Some("New reply"));
        owner.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    struct ProgressFixture {
        desktop: tempfile::TempDir,
        lease: tempfile::TempDir,
        chats: Arc<ClaudeChatRegistry>,
        local: Arc<LocalHost>,
    }

    #[cfg(unix)]
    impl ProgressFixture {
        fn new() -> Self {
            let desktop = tempfile::tempdir().unwrap();
            let lease = tempfile::tempdir().unwrap();
            let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
            let local = LocalHost::new(&chats, lease.path(), "fixture".into()).unwrap();
            chats.add_watcher(local.clone());
            Self {
                desktop,
                lease,
                chats,
                local,
            }
        }

        fn start_owner(&self) -> Arc<crate::agentd::task_host::AgentTaskHost> {
            crate::agentd::task_host::AgentTaskHost::start(
                self.desktop.path(),
                self.lease.path(),
                Arc::new(crate::agentd::sessions::SessionManager::default()),
                &self.local,
            )
            .unwrap()
        }

        fn start_chat(&self, uid: &str) -> ChatAttachment {
            let mut request = start(self.desktop.path());
            request.session_uid = uid.into();
            self.local.start(request, None, true).unwrap()
        }
    }

    #[cfg(unix)]
    async fn task_progress_stream(
        owner: &crate::agentd::task_host::AgentTaskHost,
    ) -> tokio_stream::wrappers::ReceiverStream<
        Result<crate::agentd::protocol::v6::WatchTasksEvent, Status>,
    > {
        use crate::agentd::protocol::v6::{SubsystemStatus, WatchTasksRequest};
        use tokio_stream::StreamExt;
        let (_, phone) = tokio::sync::watch::channel(SubsystemStatus::default());
        let mut watch = owner.watch(
            WatchTasksRequest {
                pr_deltas: true,
                progress: true,
                presence: None,
            },
            phone,
            None,
        );
        let initial = watch.next().await.unwrap().unwrap().task_progress.unwrap();
        assert!(initial.replace && initial.rows.is_empty());
        watch
    }

    #[cfg(unix)]
    async fn next_task_progress(
        watch: &mut (impl tokio_stream::Stream<
            Item = Result<crate::agentd::protocol::v6::WatchTasksEvent, Status>,
        > + Unpin),
    ) -> crate::agentd::protocol::v6::TaskProgressUpdate {
        use tokio_stream::StreamExt;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(update) = watch.next().await.unwrap().unwrap().task_progress {
                    return update;
                }
            }
        })
        .await
        .expect("task progress event")
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn task_progress_binds_early_chat_and_rebinds_it_on_a_new_attempt() {
        use crate::agentd::task_host::progress::tests::fixture;
        use gitterm_core::tasks::TaskLifecycle;

        let f = ProgressFixture::new();
        let owner = f.start_owner();
        let mut watch = task_progress_stream(&owner).await;
        let task = "fixture-task";
        let uid = "fixture-session";
        let chat = f.start_chat(uid);
        let first_attempt = owner
            .update_test_task_store(|store| {
                fixture(store, task, uid);
                store.get(task).unwrap().active_attempt_id.clone().unwrap()
            })
            .await;
        chat.chat
            .ingest(&HarnessEvent::TextDelta("First attempt".into()));
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].task_id, task);
        assert_eq!(update.rows[0].line.as_deref(), Some("First attempt"));

        owner
            .update_test_task_store(|store| {
                store
                    .record_lifecycle_signal(
                        task,
                        TaskLifecycle::Stopped,
                        None,
                        "2026-01-02T00:00:00Z",
                    )
                    .unwrap();
            })
            .await;
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.removed_task_ids, [task]);
        assert!(f.chats.get(&chat.opened.chat_id).is_some());
        let new_attempt = owner
            .update_test_task_store(|store| {
                store
                    .record_lifecycle_signal(
                        task,
                        TaskLifecycle::Running,
                        None,
                        "2026-01-03T00:00:00Z",
                    )
                    .unwrap();
                store.get(task).unwrap().active_attempt_id.clone().unwrap()
            })
            .await;
        assert_ne!(new_attempt, first_attempt);
        chat.chat
            .ingest(&HarnessEvent::TextDelta("Second attempt".into()));
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].task_id, task);
        assert_eq!(update.rows[0].line.as_deref(), Some("Second attempt"));
        owner.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn task_progress_binds_when_the_host_starts_after_the_chat() {
        use crate::agentd::task_host::progress::tests::fixture;
        use gitterm_core::tasks::TaskStore;

        let f = ProgressFixture::new();
        let task = "fixture-late-host-task";
        let uid = "fixture-late-host-session";
        let mut store = TaskStore::load(f.lease.path().join("tasks.json")).unwrap();
        fixture(&mut store, task, uid);
        drop(store);
        let chat = f.start_chat(uid);
        let owner = f.start_owner();
        let mut watch = task_progress_stream(&owner).await;
        chat.chat
            .ingest(&HarnessEvent::TextDelta("Host is ready".into()));
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].task_id, task);
        assert_eq!(update.rows[0].line.as_deref(), Some("Host is ready"));
        owner.shutdown().await.unwrap();
        drop(owner);

        let restarted = f.start_owner();
        let mut watch = task_progress_stream(&restarted).await;
        chat.chat
            .ingest(&HarnessEvent::TextDelta("Host restarted".into()));
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].task_id, task);
        assert_eq!(update.rows[0].line.as_deref(), Some("Host restarted"));
        restarted.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn task_progress_forgets_chats_closed_rejected_or_failed_before_registration() {
        use crate::agentd::task_host::progress::tests::fixture;
        use gitterm_core::chat::types::HarnessCommand;

        let f = ProgressFixture::new();
        let owner = f.start_owner();
        let mut watch = task_progress_stream(&owner).await;
        let closed = f.start_chat("fixture-closed");
        let rejected = f.start_chat("fixture-rejected");
        let failed = f.start_chat("fixture-failed");
        let open = f.start_chat("fixture-open");
        for chat in [&closed, &rejected, &failed, &open] {
            assert!(f
                .local
                .task_progress
                .test_chat_is_admitted(&chat.opened.chat_id));
        }
        closed.chat.send(HarnessCommand::CloseTab).unwrap();
        f.local
            .reject("fixture-rejected", "fixture rejection")
            .unwrap();
        failed
            .chat
            .ingest(&HarnessEvent::ProcessExited { code: Some(1) });
        for chat in [&closed, &rejected, &failed] {
            assert!(!f
                .local
                .task_progress
                .test_chat_is_admitted(&chat.opened.chat_id));
        }
        owner
            .update_test_task_store(|store| {
                for uid in [
                    "fixture-closed",
                    "fixture-rejected",
                    "fixture-failed",
                    "fixture-open",
                ] {
                    fixture(store, uid, uid);
                }
            })
            .await;
        for chat in [&closed, &rejected, &failed, &open] {
            chat.chat
                .ingest(&HarnessEvent::TextDelta("Late text".into()));
        }
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].task_id, "fixture-open");
        owner.shutdown().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(start_paused = true)]
    async fn task_progress_binds_catalog_adoptions_and_excludes_remote_starts() {
        use crate::agentd::task_host::progress::tests::fixture;
        use gitterm_core::remote::catalog::{DesktopTab, Mutation};

        const WORKSPACE: &str = "10000000-0000-4000-8000-000000000011";
        const REMOTE_CHAT: &str = "10000000-0000-4000-8000-000000000031";
        const REMOTE_SESSION: &str = "10000000-0000-4000-8000-000000000032";
        let f = ProgressFixture::new();
        let cwd = f.desktop.path().canonicalize().unwrap();
        let saved_tabs = [
            (
                "10000000-0000-4000-8000-000000000021",
                "fixture-adopted-chat",
                Some("fixture-adopted-task"),
            ),
            (
                "10000000-0000-4000-8000-000000000022",
                "fixture-open-chat",
                None,
            ),
            (
                "10000000-0000-4000-8000-000000000023",
                REMOTE_CHAT,
                Some("fixture-remote-task"),
            ),
        ]
        .map(|(catalog_tab_id, uid, task)| DesktopTab {
            catalog_tab_id: catalog_tab_id.into(),
            dir: cwd.to_str().unwrap().into(),
            repo_dir: None,
            tab_kind: Some("agent".into()),
            session_uid: Some(uid.into()),
            chat_session_id: None,
            task_id: task.map(str::to_owned),
            task_session_id: if uid == REMOTE_CHAT {
                Some(REMOTE_SESSION.into())
            } else {
                task.map(str::to_owned)
            },
            terminal_session: None,
        });
        let document = json!({
            "active_workspace": 0,
            "workspaces": [{
                "workspace_uid": WORKSPACE, "name": "fixture", "abbrev": "fx",
                "dir": cwd, "color": "Blue", "tabs": saved_tabs
            }]
        });
        std::fs::write(
            f.desktop.path().join("workspaces.json"),
            document.to_string(),
        )
        .unwrap();
        f.local
            .install_catalog_fixture(f.desktop.path(), f.lease.path());
        let owner = f.start_owner();
        owner
            .update_test_task_store(|store| {
                for (task, session) in [
                    ("fixture-adopted-task", "fixture-adopted-task"),
                    ("fixture-open-task", "fixture-open-task"),
                    ("fixture-remote-task", REMOTE_SESSION),
                ] {
                    fixture(store, task, session);
                }
            })
            .await;
        let mut watch = task_progress_stream(&owner).await;
        let open = |uid: &str, local: bool| {
            let mut request = start(&cwd);
            request.workspace_uid = Some(WORKSPACE.into());
            request.session_uid = uid.into();
            f.local
                .open_durable(request, None, None, true, f.desktop.path(), local)
                .unwrap()
        };
        let adopted = open("fixture-adopted-chat", true);
        let late = open("fixture-open-chat", true);
        let remote_alias = open(REMOTE_CHAT, false);
        let remote_session = open(REMOTE_SESSION, false);
        for remote in [&remote_alias, &remote_session] {
            remote
                .chat
                .ingest(&HarnessEvent::TextDelta("Remote text".into()));
        }
        late.chat
            .ingest(&HarnessEvent::TextDelta("Before adoption".into()));
        adopted
            .chat
            .ingest(&HarnessEvent::TextDelta("Saved adoption".into()));
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].task_id, "fixture-adopted-task");
        assert_eq!(update.rows[0].line.as_deref(), Some("Saved adoption"));

        let mut tab = saved_tabs[1].clone();
        tab.task_id = Some("fixture-open-task".into());
        tab.task_session_id = Some("fixture-open-task".into());
        let writer = f.local.workspace_catalog().unwrap();
        let before = writer.snapshot().unwrap();
        writer
            .mutate(
                Some(before.catalog_id.clone()),
                "local-owner".into(),
                "adopt-fixture-chat".into(),
                before.revision,
                Mutation::EditDesktopTabs {
                    workspace_uid: WORKSPACE.into(),
                    upsert: vec![tab],
                    remove: vec![],
                    order: None,
                },
            )
            .await
            .unwrap();
        assert!(f.chats.get(&late.opened.chat_id).is_some());
        late.chat
            .ingest(&HarnessEvent::TextDelta("Adopted while open".into()));
        let update = next_task_progress(&mut watch).await;
        assert_eq!(update.rows.len(), 1);
        assert_eq!(update.rows[0].task_id, "fixture-open-task");
        assert_eq!(update.rows[0].line.as_deref(), Some("Adopted while open"));
        owner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn chat_state_passes_rate_limit_json_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        let attachment = host.start(start(root.path()), None, true).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = host.register(hello(), tx).unwrap();
        host.snapshot();
        host.ready().unwrap();
        while rx.try_recv().is_ok() {}
        let reading = gitterm_core::chat::types::RateLimitReading {
            observed_at: 1234,
            info: json!({"status":"allowed","future_field":42}),
        };
        host.observe(
            &attachment.opened.chat_id,
            &HarnessEvent::TurnCompleted {
                status: gitterm_core::chat::types::TurnStatus::Completed,
                usage: json!({}),
                cost_usd: None,
                rate_limit: Some(reading.clone()),
            },
        );
        let Some(task_host_event::Message::ChatState(message)) =
            rx.recv().await.unwrap().unwrap().message
        else {
            panic!("expected chat state");
        };
        assert!(message.turn_ended);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&message.rate_limit_json.unwrap()).unwrap(),
            serde_json::to_value(reading).unwrap()
        );
    }

    #[tokio::test]
    async fn unavailable_saved_cwd_does_not_block_agent_or_other_chats() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("unmounted");
        let mut options = start(&missing);
        options.resume = Some("resume-id".into());
        std::fs::write(
            root.path().join("chats.json"),
            serde_json::to_vec(&vec![Record {
                chat_id: uuid::Uuid::new_v4().to_string(),
                start: options,
                confirmed: true,
                allowed_tools_set: true,
                acp: None,
                legacy_pending: false,
                recovery_required: false,
                tools_rejected: false,
                phone_start: None,
            }])
            .unwrap(),
        )
        .unwrap();
        let state = Arc::new(Mutex::new(Spawned::default()));
        let chats = registry(&state);
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        chats.add_watcher(host.clone());
        assert_eq!(chats.list().len(), 1);
        assert!(state.lock().unwrap().configs.is_empty());
        let id = chats.list()[0].chat_id.clone();
        let attachment = chats.attach(&id, None).unwrap();
        settle().await;
        assert!(state.lock().unwrap().configs.is_empty());
        assert!(attachment
            .chat
            .events_after(0)
            .unwrap()
            .iter()
            .any(|event| event.json.contains("resume chat in")));
        assert!(
            host.records.lock().unwrap().contains_key(&id),
            "unavailable entries remain resumable"
        );
    }

    #[tokio::test]
    async fn malformed_registry_is_reported_and_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chats.json");
        std::fs::write(&path, "malformed registry").unwrap();
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        assert!(LocalHost::new(&chats, root.path(), "fixture".into())
            .map(drop)
            .unwrap_err()
            .contains("invalid JSON"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "malformed registry");
    }

    #[test]
    fn pane_caller_identity_accepts_gpui_and_uuid_without_accepting_arbitrary_keys() {
        assert!(valid_task_host_uid(&uuid::Uuid::new_v4().to_string()));
        assert!(valid_task_host_uid("gpui-42-7"));
        for invalid in [
            "",
            "caller",
            "gpui-0-7",
            "gpui-42-0",
            "gpui-42-7-extra",
            "gpui-+42-7",
            "gpui-42-7\n",
            "gpui-999999999999-7",
        ] {
            assert!(!valid_task_host_uid(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn token_is_private_and_stable() {
        let root = tempfile::tempdir().unwrap();
        let first = own_token(root.path()).unwrap();
        assert_eq!(own_token(root.path()).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(root.path().join("token"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn stage6_pane_delivery_rejected() {
        let root = tempfile::tempdir().unwrap();
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let error = host
            .pane_delivery_result(super::super::protocol::v6::PaneDeliveryResult {
                id: uuid::Uuid::new_v4().to_string(),
                status: "delivered".into(),
                detail: String::new(),
            })
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            "Pane delivery is retired; results go to the agent chat"
        );
    }

    #[cfg(target_os = "macos")]
    fn legacy_pane_log(agent: &Path, id: &str) {
        std::fs::write(
            agent.join("deliveries.json"),
            serde_json::to_vec(&[LoggedDelivery {
                id: id.into(),
                session_uid: "gpui-123-1".into(),
                prompt: "worker result".into(),
                status: "held".into(),
                detail: "awaiting pane receipt".into(),
            }])
            .unwrap(),
        )
        .unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn stage6_import_q_no_resend() {
        use super::super::{
            stage4::{
                floor::Stage4Floor,
                host::{DesktopSource, Stage4Host},
            },
            stage6::pane,
            task_host::AgentDeliverySink,
        };
        use gitterm_core::task_host::exec::{DeliveryRequest, DeliverySink, DeliveryStatus};
        let root = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let source_root = root.path().canonicalize().unwrap();
        let source = DesktopSource {
            identity: crate::agentd::state_handoff::source_identity(&source_root).unwrap(),
            root: source_root,
        };
        let id = uuid::Uuid::new_v4().to_string();
        let unknown = uuid::Uuid::new_v4().to_string();
        let ledger = source.root.join("pane-deliveries.json");
        std::fs::write(
            &ledger,
            serde_json::to_vec(&serde_json::json!({
                id.clone(): {"id": id, "status": "delivered", "detail": "legacy ack"},
                unknown.clone(): {"id": unknown, "status": "failed", "detail": "unknown delivery"},
            }))
            .unwrap(),
        )
        .unwrap();
        legacy_pane_log(agent.path(), &id);
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        let host = LocalHost::new(&chats, agent.path(), "fixture".into()).unwrap();
        let floor = Arc::new(Stage4Floor::load(agent.path()));
        let stage4 = Stage4Host::open(agent.path(), floor.clone()).unwrap();
        let result = pane::activate(stage4.clone(), source.clone(), host.clone())
            .await
            .unwrap();
        assert_eq!(
            result.extra["unknown_pane_receipts"][&unknown]["status"],
            "failed"
        );
        assert!(ledger.exists() && floor.is_active("q"));
        assert_eq!(
            pane::activate(stage4, source, host.clone())
                .await
                .unwrap()
                .id,
            result.id
        );
        let sink = AgentDeliverySink(Arc::downgrade(&host));
        assert_eq!(
            sink.deliver(DeliveryRequest {
                id: id.clone(),
                session_uid: "gpui-123-1".into(),
                prompt: "worker result".into(),
            })
            .await
            .unwrap(),
            DeliveryStatus::Delivered
        );
        let stored: Vec<LoggedDelivery> =
            serde_json::from_slice(&std::fs::read(agent.path().join("deliveries.json")).unwrap())
                .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].detail, "legacy ack");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn stage6_q_fence_waits_for_results() {
        use super::super::protocol::v6::PaneDeliveryResult;
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        legacy_pane_log(root.path(), &id);
        let chats = registry(&Arc::new(Mutex::new(Spawned::default())));
        let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
        let (send, _events) = mpsc::unbounded_channel();
        let _link = host.register(hello(), send).unwrap();
        host.snapshot();
        host.ready().unwrap();
        let acknowledgement = PaneDeliveryResult {
            id: id.clone(),
            status: "delivered".into(),
            detail: "before the fence".into(),
        };
        tokio::join!(host.drain_pane_receipts(Duration::from_secs(1)), async {
            tokio::task::yield_now().await;
            host.pane_delivery_result(acknowledgement.clone()).unwrap();
        });
        assert_eq!(host.delivery_receipt(&id).unwrap().status, "delivered");
        assert_eq!(
            host.pane_delivery_result(acknowledgement)
                .unwrap_err()
                .message(),
            PANE_DELIVERY_RETIRED
        );
    }
}
