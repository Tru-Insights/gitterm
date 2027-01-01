//! UniFFI DTOs and phone protocol wiring. Chat state and rows belong to core.
#[cfg(any(target_os = "ios", target_os = "macos"))]
mod apple_tls;
mod blocks;
mod pairing;
mod projection;
mod settings;
pub use blocks::*;
pub use pairing::*;
pub use settings::*;
mod transport;
mod voice;
pub use voice::*;

use futures_util::{SinkExt, StreamExt};
use projection::{HistoryPage, PageReplay, Projection, RebuiltPage, ReconnectProgress};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio::time::{sleep, sleep_until, timeout_at, Instant};
use tokio_tungstenite::tungstenite::Message;
use transport::{socket_disconnected, socket_error, Socket, Transport, CHAT_PAGES, CHAT_READY};

uniffi::setup_scaffolding!();

#[derive(Debug, Clone, thiserror::Error, uniffi::Error)]
pub enum MobileError {
    #[error("Invalid input: {message}")]
    InvalidInput { message: String },
    #[error("Connection failed: {message}")]
    Connection { message: String },
    #[error("Phone protocol error: {message}")]
    Protocol { message: String },
    #[error("Server refused the request (HTTP {status}): {message}")]
    Server { status: u16, message: String },
    #[error("Recording file error: {message}")]
    Storage { message: String },
    #[error("This chat is read-only or disconnected")]
    ReadOnly,
    #[error("This chat handle is closed")]
    Closed,
}
type Result<T> = std::result::Result<T, MobileError>;
fn protocol(message: impl Into<String>) -> MobileError {
    MobileError::Protocol {
        message: message.into(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Scope {
    View,
    Act,
    Full,
}
impl Scope {
    fn parse(value: &Value) -> Result<Self> {
        match value.as_str() {
            Some("view") => Ok(Self::View),
            Some("act") => Ok(Self::Act),
            Some("full") => Ok(Self::Full),
            _ => Err(protocol("missing or unknown pairing scope")),
        }
    }
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct Pairing {
    pub agent_name: String,
    pub scope: Scope,
    pub token: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ChatState {
    Idle,
    Working,
    NeedsYou,
    Stopped,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct ChatSummary {
    pub id: String,
    pub title: String,
    pub repo: String,
    pub state: ChatState,
    pub last_activity_unix: u64,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct WorkspaceGroup {
    pub id: String,
    pub name: String,
    pub needs_you_count: u32,
    pub open: Vec<ChatSummary>,
    pub recent: Vec<ChatSummary>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RowKind {
    User,
    Assistant,
    Thinking,
    Tool,
    Subagent,
    Notice,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RowSide {
    Incoming,
    Agent,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct RowView {
    pub id: u64,
    pub kind: RowKind,
    pub side: RowSide,
    pub sender: Option<String>,
    pub markdown: String,
    pub blocks: Vec<MessageBlock>,
    pub recording: Option<RecordingRef>,
    pub title: Option<String>,
    pub detail: Option<String>,
    pub folded: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FoldKind {
    Turn,
    ToolRun,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct FoldView {
    pub id: String,
    pub kind: FoldKind,
    pub label: String,
    pub failed_count: u32,
    pub items: Vec<ChatItem>,
}
#[derive(Debug, Clone, uniffi::Enum)]
pub enum ChatItem {
    Row { row: RowView },
    Fold { fold: FoldView },
}
#[derive(Debug, Clone, uniffi::Enum)]
pub enum PromptKind {
    Permission {
        tool_name: String,
        summary: String,
    },
    Question {
        question: String,
        options: Vec<String>,
    },
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct PromptView {
    pub request_id: String,
    pub kind: PromptKind,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct ChatSnapshot {
    pub reply_speech: Option<SpeechView>,
    pub prompt_speech: Option<String>,
    /// GPUI's status line above the reply box; None while it hides it.
    pub status: Option<String>,
    pub rows: Vec<RowView>,
    pub items: Vec<ChatItem>,
    pub prompt: Option<PromptView>,
    pub state: ChatState,
    pub can_reply: bool,
    pub reconnecting: bool,
    #[uniffi(default = false)]
    pub has_earlier: bool,
}
#[derive(Debug, Clone, uniffi::Enum)]
pub enum Decision {
    Allow,
    Deny,
    Choose(String),
}
#[uniffi::export(callback_interface)]
pub trait ChatListener: Send + Sync {
    fn on_update(&self, snapshot: ChatSnapshot);
    fn on_settings(&self, settings: Option<LiveClaudeSettings>);
}

#[uniffi::export(async_runtime = "tokio")]
pub async fn pair(address: String, code: String, device_name: String) -> Result<Pairing> {
    let transport = Transport::new(&address, String::new())?;
    let code = code.trim();
    let code = if code.contains('#') {
        url::Url::parse(code)
            .map_err(|_| MobileError::InvalidInput {
                message: "invalid pairing URL".into(),
            })?
            .fragment()
            .unwrap_or("")
            .to_owned()
    } else {
        code.to_owned()
    };
    if code.is_empty() {
        return Err(MobileError::InvalidInput {
            message: "pairing code is empty".into(),
        });
    }
    let value = transport
        .request(
            "POST",
            "api/pair",
            Some(json!({"code":code,"device_name":device_name})),
        )
        .await?;
    check_protocol(&value)?;
    Ok(Pairing {
        agent_name: string(&value, "agent")?,
        scope: Scope::parse(&value["phone"]["scope"])?,
        token: string(&value, "token")?,
    })
}
fn string(value: &Value, field: &str) -> Result<String> {
    value[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| protocol(format!("missing string field {field}")))
}
fn check_protocol(value: &Value) -> Result<()> {
    if value["protocol"].as_u64() != Some(1) {
        return Err(protocol("this client requires phone protocol 1"));
    }
    Ok(())
}

#[derive(uniffi::Object)]
pub struct Client {
    transport: Arc<Transport>,
    agent_name: String,
}
#[uniffi::export(async_runtime = "tokio")]
impl Client {
    #[uniffi::constructor]
    pub fn new(address: String, token: String) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            transport: Arc::new(Transport::new(&address, token)?),
            agent_name: "This agent".into(),
        }))
    }
    /// Construct a client with the agent name returned by `pair`.
    #[uniffi::constructor]
    pub fn with_agent_name(
        address: String,
        token: String,
        agent_name: String,
    ) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            transport: Arc::new(Transport::new(&address, token)?),
            agent_name: if agent_name.is_empty() {
                "This agent".into()
            } else {
                agent_name
            },
        }))
    }
    pub async fn download_recording(&self, id: String) -> Result<String> {
        self.transport.download_recording(&id).await
    }
    pub async fn list_chats(&self) -> Result<Vec<ChatSummary>> {
        self.transport
            .catalog()
            .await
            .map(|c| c.entries.into_iter().map(|e| e.summary).collect())
    }
    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceGroup>> {
        let catalog = self.transport.catalog().await?;
        Ok(workspace_groups(catalog, &self.agent_name))
    }

    /// Resume a saved Claude session and return its running chat id.
    pub async fn continue_claude(&self, session_id: String) -> Result<String> {
        let url = self
            .transport
            .endpoint(&["api", "chats", &session_id, "continue"])?;
        let response = self
            .transport
            .request_with_capabilities(
                "POST",
                url,
                Some(json!({"target":"session"})),
                PhoneCapabilities {
                    chat_continue: true,
                    ..Default::default()
                },
            )
            .await?;
        response["chat_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| protocol("missing continued chat id"))
    }

    pub async fn open_chat(
        &self,
        id: String,
        listener: Box<dyn ChatListener>,
    ) -> Result<Arc<ChatHandle>> {
        let catalog = self.transport.catalog().await?;
        let entry = catalog
            .entries
            .into_iter()
            .find(|e| e.summary.id == id)
            .ok_or_else(|| MobileError::InvalidInput {
                message: "unknown chat id".into(),
            })?;
        let mut projection = Projection::default();
        let publication = Arc::new(Publication::new(listener.into()));
        let capabilities = catalog.capabilities;
        let (check, checks) = if entry.running {
            let (tx, rx) = mpsc::channel(1);
            (Some(tx), Some(rx))
        } else {
            let session = entry
                .session
                .ok_or_else(|| protocol("stopped chat has no session id"))?;
            let history = self.transport.history(&session, None).await?;
            projection.show_history(history);
            projection.session = Some(session);
            projection.stopped = true;
            let _publication = publication.lock.lock().await;
            let snapshot = projection.snapshot();
            publication.publish(|listener| listener.on_update(snapshot))?;
            (None, None)
        };
        let handle = Arc::new(ChatHandle {
            transport: self.transport.clone(),
            id: id.clone(),
            projection: Arc::new(Mutex::new(projection)),
            publication: publication.clone(),
            task: std::sync::Mutex::new(None),
            check,
            paging: Mutex::new(()),
        });
        let Some(checks) = checks else {
            return Ok(handle);
        };
        let state = handle.projection.clone();
        let transport = self.transport.clone();
        let (first, shown) = oneshot::channel();
        let task = tokio::spawn(async move {
            receive(
                transport,
                id,
                state,
                publication,
                (checks, first),
                capabilities,
                CHAT_IDLE_TIMEOUT,
            )
            .await;
        });
        *handle.task.lock().expect("task lock") = Some(task.abort_handle());
        shown.await.map_err(|_| MobileError::Closed)??;
        Ok(handle)
    }
}

fn workspace_groups(catalog: transport::Catalog, agent_name: &str) -> Vec<WorkspaceGroup> {
    let mut groups: Vec<WorkspaceGroup> = catalog
        .workspaces
        .into_iter()
        .map(|workspace| WorkspaceGroup {
            id: workspace.id,
            name: workspace.name,
            needs_you_count: 0,
            open: Vec::new(),
            recent: Vec::new(),
        })
        .collect();
    for entry in catalog.entries {
        let (id, name) = entry
            .workspace
            .unwrap_or_else(|| (String::new(), agent_name.to_owned()));
        let index = groups
            .iter()
            .position(|group| group.id == id)
            .unwrap_or_else(|| {
                groups.push(WorkspaceGroup {
                    id: id.clone(),
                    name,
                    needs_you_count: 0,
                    open: Vec::new(),
                    recent: Vec::new(),
                });
                groups.len() - 1
            });
        if entry.running {
            if entry.summary.state == ChatState::NeedsYou {
                groups[index].needs_you_count += 1;
            }
            groups[index].open.push(entry.summary);
        } else {
            groups[index].recent.push(entry.summary);
        }
    }
    groups
}

#[cfg(test)]
mod workspace_tests {
    use super::*;

    fn catalog(fixture: &str) -> transport::Catalog {
        let value: Value = serde_json::from_str(fixture).unwrap();
        transport::catalog_from_json(&value).unwrap()
    }

    #[test]
    fn workspace_order_keeps_empty_groups_and_appends_unknown_groups_first_seen() {
        let groups = workspace_groups(
            catalog(include_str!("../tests/fixtures/chats/workspaces.json")),
            "Fixture agent",
        );
        assert_eq!(
            groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
            ["w2", "empty", "w1", "unknown-b", "unknown-a"]
        );
        assert_eq!(groups[1].name, "Empty workspace");
        assert_eq!(
            groups[0]
                .open
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            ["running-w2"]
        );
        assert_eq!(
            groups[2]
                .open
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            ["running-w1"]
        );
        assert_eq!(groups[2].needs_you_count, 1);
        assert_eq!(groups[3].open[0].id, "running-unknown-b");
        assert_eq!(groups[3].recent[0].id, "recent-unknown-b");
        assert_eq!(groups[4].open[0].id, "running-unknown-a");
    }

    #[test]
    fn gpui_numeric_workspace_ids_are_accepted() {
        // The exact shape GPUI's phone server sends (numeric ids).
        let value = serde_json::json!({
            "protocol": 1, "phone": {"scope": "full"},
            "workspaces": [{"id": 2, "name": "Example"}, {"id": 5, "name": "Empty"}],
            "running": [{"chat_id": "c1", "title": "Chat", "repo": "repo", "state": "idle",
                         "last_activity_unix_secs": 1, "workspace": {"id": 2, "name": "Example"}}],
            "recent": [{"session_id": "s1", "title": "Old", "repo": "repo", "mtime_unix_secs": 1,
                        "running_chat_id": null, "workspace": {"id": 2, "name": "Example"}}],
        });
        let groups = workspace_groups(transport::catalog_from_json(&value).unwrap(), "Agent");
        assert_eq!(
            groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
            ["2", "5"]
        );
        assert_eq!(groups[0].open[0].id, "c1");
        assert_eq!(groups[0].recent[0].id, "s1");
        let bad = serde_json::json!({"protocol": 1, "phone": {"scope": "full"},
            "workspaces": [{"id": true, "name": "X"}], "running": [], "recent": []});
        assert!(transport::catalog_from_json(&bad).is_err());
    }

    #[test]
    fn gpui_phone_listing_fixture_projects_workspace_groups_and_chats() {
        let value: Value =
            serde_json::from_str(include_str!("../tests/fixtures/gpui/chats.json")).unwrap();
        let groups = workspace_groups(transport::catalog_from_json(&value).unwrap(), "Agent");
        assert_eq!(
            groups
                .iter()
                .map(|group| (group.id.as_str(), group.name.as_str()))
                .collect::<Vec<_>>(),
            [("1", "Product"), ("2", "Archive")]
        );
        assert_eq!(groups[0].open.len(), 1);
        assert_eq!(groups[0].open[0].id, "fixture-chat");
        assert_eq!(groups[0].open[0].title, "Running fixture");
        assert_eq!(groups[0].open[0].repo, "product");
        assert_eq!(groups[1].recent.len(), 1);
        assert_eq!(groups[1].recent[0].id, "recent-session");
        assert_eq!(groups[1].recent[0].title, "Recent fixture");
        assert_eq!(groups[1].recent[0].state, ChatState::Stopped);
    }

    #[test]
    fn mini_without_workspace_fields_uses_the_paired_agent_name() {
        let groups = workspace_groups(
            catalog(include_str!("../tests/fixtures/chats/mini.json")),
            "Mini agent",
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "");
        assert_eq!(groups[0].name, "Mini agent");
        assert_eq!(groups[0].open.len(), 1);
        assert_eq!(groups[0].recent.len(), 1);
    }

    #[test]
    fn old_payload_without_workspace_fields_still_parses() {
        let groups = workspace_groups(
            catalog(include_str!("../tests/fixtures/chats/legacy.json")),
            "This agent",
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "This agent");
        assert_eq!(groups[0].needs_you_count, 1);
    }

    #[test]
    fn empty_paired_agent_name_uses_the_default_label() {
        let client =
            Client::with_agent_name("http://127.0.0.1".into(), "token".into(), String::new())
                .unwrap();
        assert_eq!(client.agent_name, "This agent");
    }
}

#[derive(uniffi::Object)]
pub struct ChatHandle {
    transport: Arc<Transport>,
    id: String,
    projection: Arc<Mutex<Projection>>,
    publication: Arc<Publication>,
    task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    check: Option<mpsc::Sender<()>>,
    paging: Mutex<()>,
}

struct Publication {
    lock: Mutex<()>,
    closed: AtomicBool,
    closed_signal: Notify,
    listener: Arc<dyn ChatListener>,
}

impl Publication {
    fn new(listener: Arc<dyn ChatListener>) -> Self {
        Self {
            lock: Mutex::new(()),
            closed: AtomicBool::new(false),
            closed_signal: Notify::new(),
            listener,
        }
    }

    fn check_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(MobileError::Closed);
        }
        Ok(())
    }

    // Callers hold the publication lock and have released the projection.
    fn publish(&self, callback: impl FnOnce(&dyn ChatListener)) -> Result<()> {
        self.check_open()?;
        callback(self.listener.as_ref());
        Ok(())
    }
}

impl ChatHandle {
    fn check_history_generation(&self, model: &Projection, generation: u64) -> Result<()> {
        self.publication.check_open()?;
        if model.history_generation != generation {
            return Err(protocol("The chat was reloaded while requesting history"));
        }
        Ok(())
    }

    fn check_page(&self, model: &Projection, generation: u64, before: &str) -> Result<()> {
        self.check_history_generation(model, generation)?;
        if model.reload_required || model.before.as_deref() != Some(before) {
            return Err(protocol("The history cursor changed while loading"));
        }
        Ok(())
    }

    async fn prepend_page(
        &self,
        page: HistoryPage,
        generation: u64,
        before: &str,
        rebuild: impl FnOnce(PageReplay) -> RebuiltPage + Send + 'static,
    ) -> Result<()> {
        let replay = {
            let model = self.projection.lock().await;
            self.check_page(&model, generation, before)?;
            model.page_replay(page)?
        };
        let rebuilt = tokio::task::spawn_blocking(move || rebuild(replay))
            .await
            .map_err(|_| protocol("Could not rebuild the chat transcript"))?;
        let publication = self.publication.lock.lock().await;
        let mut model = self.projection.lock().await;
        self.check_page(&model, generation, before)?;
        let previous = model.install_page(rebuilt);
        let snapshot = model.snapshot();
        drop(model);
        let result = self
            .publication
            .publish(|listener| listener.on_update(snapshot));
        drop(publication);
        tokio::task::spawn_blocking(move || drop(previous));
        result
    }

    async fn reload_history(&self, session: &str, generation: u64) -> Result<()> {
        {
            let mut model = self.projection.lock().await;
            self.check_history_generation(&model, generation)?;
            if !model.stopped {
                let check = self.check.as_ref().ok_or(MobileError::Closed)?;
                let changed = !model.reconnecting;
                // Refuse replies at once, before waiting for an update being shown.
                let ready = model.require_reload();
                drop(model);
                let _ = check.try_send(());
                if changed {
                    let _publication = self.publication.lock.lock().await;
                    let snapshot = self.projection.lock().await.snapshot();
                    self.publication
                        .publish(|listener| listener.on_update(snapshot))?;
                }
                let closed = self.publication.closed_signal.notified();
                self.publication.check_open()?;
                return tokio::select! {
                    _ = closed => Err(MobileError::Closed),
                    result = ready => result.map_err(|_| socket_disconnected())?,
                };
            }
        }
        let page = self.transport.history(session, None).await?;
        let mut staged = Projection::default();
        staged.session = Some(session.to_owned());
        staged.show_history(page);
        let _publication = self.publication.lock.lock().await;
        let mut model = self.projection.lock().await;
        self.check_history_generation(&model, generation)?;
        if staged.lost_history_of(&model) {
            return Err(protocol("The chat history could not be reloaded"));
        }
        model.show_history_from_stopped(staged);
        model.history_generation = generation.wrapping_add(1);
        let snapshot = model.snapshot();
        drop(model);
        self.publication
            .publish(|listener| listener.on_update(snapshot))
    }

    async fn writable(&self) -> Result<()> {
        self.publication.check_open()?;
        if !self.projection.lock().await.can_reply() {
            return Err(MobileError::ReadOnly);
        }
        Ok(())
    }
}
#[uniffi::export(async_runtime = "tokio")]
impl ChatHandle {
    pub async fn download_recording(&self, id: String) -> Result<String> {
        self.publication.check_open()?;
        self.transport.download_recording(&id).await
    }

    /// Add one page to the visible transcript, including for a stopped chat.
    pub async fn load_earlier(&self) -> Result<()> {
        self.publication.check_open()?;
        let _paging = self
            .paging
            .try_lock()
            .map_err(|_| MobileError::InvalidInput {
                message: "An earlier page is already loading".into(),
            })?;
        let (session, before, generation) = {
            let model = self.projection.lock().await;
            self.publication.check_open()?;
            let before = model
                .before
                .clone()
                .ok_or_else(|| MobileError::InvalidInput {
                    message: "There is no earlier page".into(),
                })?;
            self.check_page(&model, model.history_generation, &before)?;
            let session = model
                .session
                .clone()
                .ok_or_else(|| protocol("missing history session"))?;
            (session, before, model.history_generation)
        };
        let response = self.transport.history(&session, Some(&before)).await;
        {
            let model = self.projection.lock().await;
            self.check_page(&model, generation, &before)?;
        }
        let result = match response {
            Ok(page) => {
                self.prepend_page(page, generation, &before, PageReplay::build)
                    .await
            }
            Err(MobileError::Server {
                status: 409,
                message,
            }) if message == "history_changed" => self
                .reload_history(&session, generation)
                .await
                .and(Err(MobileError::Server {
                    status: 409,
                    message,
                })),
            Err(error) => Err(error),
        };
        self.publication.check_open()?;
        result
    }
    pub async fn send(&self, text: String) -> Result<()> {
        self.writable().await?;
        if text.trim().is_empty() || text.len() > 64 * 1024 {
            return Err(MobileError::InvalidInput {
                message: "message must be nonblank and at most 64 KiB".into(),
            });
        }
        self.transport
            .action(&self.id, "send", json!({"text":text}))
            .await
    }
    pub async fn interrupt(&self) -> Result<()> {
        self.writable().await?;
        self.transport
            .action(&self.id, "interrupt", json!({}))
            .await
    }
    pub async fn answer(&self, request_id: String, decision: Decision) -> Result<()> {
        let publication = self.publication.lock.lock().await;
        self.publication.check_open()?;
        let mut model = self.projection.lock().await;
        if !model.can_reply() {
            return Err(MobileError::ReadOnly);
        }
        let decision = model.decision(&request_id, decision)?;
        let Some(decision) = decision else {
            let snapshot = model.snapshot();
            drop(model);
            return self
                .publication
                .publish(|listener| listener.on_update(snapshot));
        };
        drop(model);
        drop(publication);
        self.transport
            .action(
                &self.id,
                "answer",
                json!({"request_id":request_id,"decision":decision}),
            )
            .await
    }
    /// The status line recomputed now, so the elapsed time ticks between events.
    pub async fn status_line(&self) -> Option<String> {
        self.projection.lock().await.status_line()
    }
    /// Ask the live socket task to verify that the peer still responds.
    pub fn check_connection(&self) {
        if let Some(check) = &self.check {
            let _ = check.try_send(());
        }
    }
    pub fn close(&self) {
        self.publication.closed.store(true, Ordering::Release);
        self.publication.closed_signal.notify_waiters();
        if let Some(task) = self.task.lock().expect("task lock").take() {
            task.abort();
        }
    }
}
impl Drop for ChatHandle {
    fn drop(&mut self) {
        self.close();
    }
}

const CHAT_IDLE_TIMEOUT: Duration = Duration::from_secs(70);
const CHAT_PONG_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_OPEN_ATTEMPTS: u8 = 3;
const MIN_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

async fn next_frame(socket: &mut Socket) -> Result<Message> {
    let message = socket
        .next()
        .await
        .ok_or_else(socket_disconnected)?
        .map_err(socket_error)?;
    if message.is_close() {
        return Err(socket_disconnected());
    }
    Ok(message)
}

fn frame_json(message: &Message) -> Result<Value> {
    serde_json::from_str(
        message
            .to_text()
            .map_err(|_| protocol("invalid socket text"))?,
    )
    .map_err(|_| protocol("invalid socket JSON"))
}

fn rejected_frame(value: &Value) -> MobileError {
    protocol(
        value["message"]
            .as_str()
            .unwrap_or("Server rejected the chat attachment"),
    )
}

struct Opening {
    idle_timeout: Duration,
    chat_settings: bool,
    reloading: bool,
}

async fn attach(
    (mut socket, opened): (Socket, Value),
    state: &Mutex<Projection>,
    after_seq: &mut Option<u64>,
    progress: &mut ReconnectProgress,
    publication: &Publication,
    options: Opening,
) -> Result<Option<Socket>> {
    if opened["gap"] == true {
        *after_seq = None;
    }
    let fresh = after_seq.is_none();
    let supports = |capability: &str| {
        opened["capabilities"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == capability))
    };
    let ready = supports(CHAT_READY);
    let pages = supports(CHAT_PAGES);
    let received = socket.get_ref().received.clone();
    let mut staged = fresh.then(Projection::default);
    let mut standing = Vec::new();
    if let Some(model) = &mut staged {
        model.opened(&opened, true)?;
    }
    if fresh || ready {
        let opening = async {
            let mut got_history = !fresh;
            loop {
                let message = next_frame(&mut socket).await?;
                if message.is_ping() {
                    socket.flush().await.map_err(socket_error)?;
                }
                if !message.is_text() {
                    continue;
                }
                let value = frame_json(&message)?;
                match value["type"].as_str() {
                    Some("history") if !got_history => {
                        let model = staged.as_mut().expect("fresh open");
                        let history = if pages {
                            if value["before"].is_string() && model.session.is_none() {
                                return Err(protocol("missing history session"));
                            }
                            HistoryPage::decode(&value, true)?
                        } else {
                            HistoryPage::legacy(&value["events"])?
                        };
                        model.show_history(history);
                        got_history = true;
                        if !ready {
                            return Ok(());
                        }
                    }
                    Some("event") if got_history && ready && value["redelivered"] == true => {
                        if let Some(model) = &mut staged {
                            model.event(&value)?;
                        } else {
                            standing.push(value);
                        }
                    }
                    Some("ready") if got_history && ready => return Ok(()),
                    Some("gap") => {
                        *after_seq = None;
                        return Err(socket_disconnected());
                    }
                    Some("ping" | "pong") => {}
                    Some(
                        "error" | "invalid" | "exited" | "revoked" | "not_running" | "unauthorized",
                    ) => {
                        return Err(rejected_frame(&value));
                    }
                    _ => return Err(protocol("Unexpected frame while opening chat")),
                }
            }
        };
        tokio::pin!(opening);
        loop {
            let before = received.load(Ordering::Relaxed);
            tokio::select! {
                result = &mut opening => break result?,
                _ = sleep(options.idle_timeout) => {
                    if received.load(Ordering::Relaxed) == before {
                        return Err(socket_disconnected());
                    }
                }
            }
        }
    }
    let _publication = publication.lock.lock().await;
    let mut model = state.lock().await;
    if model.reload_required && !options.reloading {
        // This opening transaction began before the cursor was invalidated.
        return Ok(None);
    }
    let mut reload_reply = None;
    if let Some(mut staged) = staged {
        if staged.lost_history_of(&model) {
            return Err(protocol("The chat history could not be reloaded"));
        }
        model.save_progress(progress);
        reload_reply = model.take_reload_reply();
        staged.history_generation = model.history_generation.wrapping_add(1);
        *model = staged;
    } else {
        model.opened(&opened, false)?;
        for event in standing {
            model.event(&event)?;
        }
    }
    model.restore_progress(progress);
    if ready {
        *progress = ReconnectProgress::default();
    }
    model.connected = true;
    model.reconnecting = false;
    let settings = options.chat_settings.then(|| model.settings.clone());
    let snapshot = model.snapshot();
    drop(model);
    if let Some(settings) = settings {
        publication.publish(|listener| listener.on_settings(settings))?;
    }
    publication.publish(|listener| listener.on_update(snapshot))?;
    if let Some(reply) = reload_reply {
        let _ = reply.send(Ok(()));
    }
    Ok(Some(socket))
}

enum SocketEnd {
    Disconnected,
    Gap,
    Stopped,
    Reload,
}

async fn watch_socket(
    mut socket: Socket,
    state: &Mutex<Projection>,
    publication: &Publication,
    checks: &mut mpsc::Receiver<()>,
    progress: &mut ReconnectProgress,
    idle_timeout: Duration,
    chat_settings: bool,
) -> Result<SocketEnd> {
    let mut idle = Instant::now() + idle_timeout;
    let mut probe = None;
    let mut ping_id = 0_u64;
    loop {
        let deadline = probe.map_or(idle, |(_, deadline)| idle.min(deadline));
        let frame = tokio::select! {
            biased;
            _ = sleep_until(deadline) => return Ok(SocketEnd::Disconnected),
            Some(()) = checks.recv() => {
                if state.lock().await.reload_required {
                    return Ok(SocketEnd::Reload);
                }
                if probe.is_none() {
                    ping_id = ping_id.wrapping_add(1);
                    let bytes = ping_id.to_be_bytes();
                    let due = Instant::now() + CHAT_PONG_TIMEOUT;
                    timeout_at(deadline.min(due), socket.send(Message::Ping(bytes.to_vec())))
                        .await
                        .map_err(|_| socket_disconnected())?
                        .map_err(socket_error)?;
                    probe = Some((bytes, due));
                }
                continue;
            }
            result = next_frame(&mut socket) => result?,
        };
        idle = Instant::now() + idle_timeout;
        if frame.is_ping() {
            let deadline = probe.map_or(idle, |(_, deadline)| idle.min(deadline));
            timeout_at(deadline, socket.flush())
                .await
                .map_err(|_| socket_disconnected())?
                .map_err(socket_error)?;
        }
        if frame.is_pong() {
            if probe.is_some_and(|(bytes, _)| frame.into_data() == bytes) {
                probe = None;
            }
            continue;
        }
        if !frame.is_text() {
            continue;
        }
        let decoded = frame_json(&frame);
        let _publication = publication.lock.lock().await;
        let mut model = state.lock().await;
        if model.reload_required {
            return Ok(SocketEnd::Reload);
        }
        let value = decoded?;
        match value["type"].as_str() {
            Some("settings") if chat_settings => {
                if model.update_settings(&value, "seq")? {
                    let settings = model.settings.clone();
                    drop(model);
                    publication.publish(|listener| listener.on_settings(settings))?;
                }
                continue;
            }
            Some("event") => {
                if value["redelivered"] == false {
                    *progress = ReconnectProgress::default();
                }
                let changed = model.event(&value)?;
                let restored = model.restore_progress(progress);
                if !changed && !restored {
                    continue;
                }
            }
            Some("exited" | "revoked" | "not_running" | "unauthorized") => {
                model.stopped = true;
                model.connected = false;
            }
            Some("gap") => return Ok(SocketEnd::Gap),
            Some("ping" | "pong") => continue,
            Some("error" | "invalid") => return Err(rejected_frame(&value)),
            _ => return Err(protocol("unknown socket frame")),
        }
        let stopped = model.stopped;
        let snapshot = model.snapshot();
        drop(model);
        publication.publish(|listener| listener.on_update(snapshot))?;
        if stopped {
            return Ok(SocketEnd::Stopped);
        }
    }
}

async fn receive(
    transport: Arc<Transport>,
    id: String,
    state: Arc<Mutex<Projection>>,
    publication: Arc<Publication>,
    (mut checks, first): (mpsc::Receiver<()>, oneshot::Sender<Result<()>>),
    capabilities: PhoneCapabilities,
    idle_timeout: Duration,
) {
    let mut after_seq = None;
    let mut attempts = 0;
    let mut progress = ReconnectProgress::default();
    let mut delay = MIN_BACKOFF;
    // Answers `open_chat` once: the chat is on screen, or it could not be opened.
    let mut first = Some(first);
    let mut was_reloading = false;
    let failure = loop {
        let reloading = state.lock().await.reload_required;
        if reloading {
            after_seq = None;
            if !was_reloading {
                attempts = 0;
            }
        }
        was_reloading = reloading;
        let mut reached = false;
        let attached = match transport
            .connect(&id, after_seq, capabilities, &mut reached)
            .await
        {
            Ok(opened) => {
                attach(
                    opened,
                    &state,
                    &mut after_seq,
                    &mut progress,
                    &publication,
                    Opening {
                        idle_timeout,
                        chat_settings: capabilities.chat_settings,
                        reloading,
                    },
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = &attached {
            if !reloading && state.lock().await.reload_required {
                continue;
            }
            if reloading {
                if let Some(shown) = state.lock().await.take_reload_reply() {
                    let _ = shown.send(Err(error.clone()));
                }
            }
        }
        match attached {
            Ok(None) => continue,
            Ok(Some(socket)) => {
                if let Some(shown) = first.take() {
                    let _ = shown.send(Ok(()));
                }
                attempts = 0;
                let (since, cursor) = (Instant::now(), state.lock().await.cursor);
                let outcome = watch_socket(
                    socket,
                    &state,
                    &publication,
                    &mut checks,
                    &mut progress,
                    idle_timeout,
                    capabilities.chat_settings,
                )
                .await;
                let retry_now = matches!(outcome, Ok(SocketEnd::Disconnected | SocketEnd::Reload));
                let fresh = match outcome {
                    Ok(SocketEnd::Stopped) | Err(MobileError::Closed) => return,
                    Err(error @ MobileError::Protocol { .. }) => break error,
                    Ok(SocketEnd::Reload | SocketEnd::Gap) => true,
                    _ => false,
                };
                // A connection that keeps dropping at once must still back off.
                if since.elapsed() >= MAX_BACKOFF || state.lock().await.cursor > cursor {
                    delay = MIN_BACKOFF;
                }
                {
                    let _publication = publication.lock.lock().await;
                    let mut model = state.lock().await;
                    after_seq = (!(fresh || model.reload_required)).then_some(model.cursor);
                    model.connected = false;
                    if !model.reconnecting {
                        model.reconnecting = true;
                        let snapshot = model.snapshot();
                        drop(model);
                        if publication
                            .publish(|listener| listener.on_update(snapshot))
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                if retry_now {
                    continue;
                }
            }
            Err(MobileError::Closed) => return,
            Err(error @ MobileError::Protocol { .. }) => break error,
            Err(error) if !reached && first.is_some() => break error,
            Err(_) if reached && after_seq.is_none() => {
                attempts += 1;
                if attempts == MAX_OPEN_ATTEMPTS {
                    break protocol("Could not open chat after three attempts");
                }
            }
            Err(_) => {}
        }
        // Returning to the app retries now rather than after the backoff.
        tokio::select! {
            _ = sleep(delay) => {}
            Some(()) = checks.recv() => {}
        }
        delay = (delay * 2).min(MAX_BACKOFF);
    };
    if let Some(first) = first {
        let _ = first.send(Err(failure));
        return;
    }
    let _publication = publication.lock.lock().await;
    let mut model = state.lock().await;
    model.connected = false;
    model.reconnecting = false;
    model.stopped = true;
    if let Some(shown) = model.take_reload_reply() {
        let _ = shown.send(Err(failure.clone()));
    }
    model.fail(failure.to_string());
    let snapshot = model.snapshot();
    drop(model);
    let _ = publication.publish(|listener| listener.on_update(snapshot));
}

#[cfg(test)]
mod connection_tests {
    use super::*;
    use tokio::time::timeout;

    struct Updates(mpsc::UnboundedSender<ChatSnapshot>);
    impl ChatListener for Updates {
        fn on_update(&self, snapshot: ChatSnapshot) {
            self.0.send(snapshot).unwrap();
        }
        fn on_settings(&self, _: Option<LiveClaudeSettings>) {}
    }

    #[tokio::test]
    async fn live_event_is_published_while_background_page_rebuild_is_in_progress() {
        let (updates, mut snapshots) = mpsc::unbounded_channel();
        let mut model = Projection::default();
        let page = |start, before, text| {
            HistoryPage::decode(
            &json!({"start":start,"before":before,"events":[{"type":"user_prompt","text":text}]}),
            true,
        ).unwrap()
        };
        model.show_history(page(1, Some("earlier"), "new"));
        let delta = |seq, text: &str| {
            json!({"seq":seq,"redelivered":false,"event":{
                "kind":"harness","event":{"type":"text_delta","data":text}
            }})
        };
        model.event(&delta(1, "in ")).unwrap();
        let handle = Arc::new(ChatHandle {
            transport: Arc::new(Transport::new("http://127.0.0.1", "fixture".into()).unwrap()),
            id: "fixture".into(),
            projection: Arc::new(Mutex::new(model)),
            publication: Arc::new(Publication::new(Arc::new(Updates(updates)))),
            task: std::sync::Mutex::new(None),
            check: None,
            paging: Mutex::new(()),
        });
        let (begun, started) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let loading = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle
                    .prepend_page(page(0, None, "old"), 0, "earlier", move |replay| {
                        begun.send(()).unwrap();
                        blocked.recv_timeout(Duration::from_secs(3)).unwrap();
                        replay.build()
                    })
                    .await
            }
        });
        timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        let live = timeout(Duration::from_secs(1), async {
            let _publication = handle.publication.lock.lock().await;
            let mut model = handle.projection.lock().await;
            model.event(&delta(2, "flight")).unwrap();
            let snapshot = model.snapshot();
            drop(model);
            handle
                .publication
                .publish(|listener| listener.on_update(snapshot))
                .unwrap();
            snapshots.recv().await.unwrap()
        })
        .await;
        release.send(()).unwrap();
        let live = live.expect("the live event is published before releasing the page worker");
        loading.await.unwrap().unwrap();
        let rebuilt = snapshots.try_recv().unwrap();
        let reply = rebuilt.rows.last().unwrap();
        assert_eq!(reply.markdown, "in flight");
        assert_eq!(reply.id, live.rows.last().unwrap().id);
        assert_eq!(rebuilt.rows[0].markdown, "old");
    }

    #[test]
    fn a_closed_publication_drops_a_snapshot_already_taken() {
        let (updates, mut snapshots) = mpsc::unbounded_channel();
        let publication = Publication::new(Arc::new(Updates(updates)));
        let snapshot = Projection::default().snapshot();
        publication.closed.store(true, Ordering::Release);
        assert!(matches!(
            publication.publish(|listener| listener.on_update(snapshot)),
            Err(MobileError::Closed)
        ));
        assert!(snapshots.try_recv().is_err());
    }

    #[tokio::test]
    async fn silence_reconnects_from_cursor_but_pings_alone_keep_socket_open() {
        use tokio::net::{TcpListener, TcpStream};
        use tokio_tungstenite::{accept_async, WebSocketStream};

        async fn open(listener: &TcpListener, after: Option<u64>) -> WebSocketStream<TcpStream> {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let hello = frame_json(&socket.next().await.unwrap().unwrap()).unwrap();
            assert_eq!(hello["after_seq"], json!(after));
            socket.send(Message::Text(json!({
                "type":"opened","protocol":1,"chat_id":"chat-1","head_seq":9,"gap":false,"scope":"act"
            }).to_string())).await.unwrap();
            socket
        }

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = Transport::new(
            &format!("http://{}", server.local_addr().unwrap()),
            "fixture".into(),
        )
        .unwrap();
        struct CheckLocks {
            state: Arc<Mutex<Projection>>,
            tx: Updates,
        }
        impl ChatListener for CheckLocks {
            fn on_update(&self, snapshot: ChatSnapshot) {
                assert!(
                    self.state.try_lock().is_ok(),
                    "listener called with the projection locked"
                );
                self.tx.on_update(snapshot);
            }
            fn on_settings(&self, _: Option<LiveClaudeSettings>) {}
        }

        let (updates, mut snapshots) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(Projection::default()));
        let publication = Arc::new(Publication::new(Arc::new(CheckLocks {
            state: state.clone(),
            tx: Updates(updates),
        })));
        let (_check, checks) = mpsc::channel(1);
        let idle = Duration::from_millis(300);
        let phone = tokio::spawn(receive(
            Arc::new(transport),
            "chat-1".into(),
            state,
            publication,
            (checks, oneshot::channel().0),
            PhoneCapabilities::default(),
            idle,
        ));
        timeout(Duration::from_secs(5), async {
            let mut socket = open(&server, None).await;
            socket
                .send(Message::Text(
                    json!({
                        "type":"history","events":[{"type":"user_prompt","text":"kept on screen"}]
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
            let opened = snapshots.recv().await.unwrap();
            assert!(opened.can_reply);
            socket
                .send(Message::Text(
                    json!({
                        "type":"event","seq":10,"redelivered":false,"event":{
                            "kind":"harness","event":{"type":"text_delta","data":"live fixture"}
                        }
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(
                snapshots
                    .recv()
                    .await
                    .unwrap()
                    .rows
                    .last()
                    .unwrap()
                    .markdown,
                "live fixture"
            );
            for counter in 0..4 {
                sleep(idle / 2).await;
                socket.send(Message::Ping(vec![counter])).await.unwrap();
                let pong = timeout(idle / 2, socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(pong, Message::Pong(vec![counter]));
                assert!(snapshots.try_recv().is_err());
            }
            let reconnecting = timeout(idle * 2, snapshots.recv()).await.unwrap().unwrap();
            assert!(reconnecting.reconnecting);
            assert_eq!(reconnecting.rows[0].id, opened.rows[0].id);
            let _next = open(&server, Some(10)).await;
            let resumed = snapshots.recv().await.unwrap();
            assert!(resumed.can_reply && !resumed.reconnecting);
            assert_eq!(resumed.rows[0].markdown, "kept on screen");
        })
        .await
        .expect("chat responds to pings and reconnects after silence");
        phone.abort();
    }

    #[tokio::test]
    async fn being_offline_during_a_reload_keeps_retrying_a_chat_on_screen() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        async fn open(listener: &TcpListener, history: bool) -> impl Sized {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let hello = frame_json(&socket.next().await.unwrap().unwrap()).unwrap();
            assert!(hello["after_seq"].is_null(), "{hello}");
            let opened = json!({
                "type":"opened","protocol":1,"chat_id":"chat-1","head_seq":9,"gap":false,"scope":"act"
            });
            socket
                .send(Message::Text(opened.to_string()))
                .await
                .unwrap();
            if history {
                let frame =
                    json!({"type":"history","events":[{"type":"user_prompt","text":"kept"}]});
                socket.send(Message::Text(frame.to_string())).await.unwrap();
            }
            socket
        }

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let transport = Transport::new(&format!("http://{address}"), "fixture".into()).unwrap();
        let (updates, mut snapshots) = mpsc::unbounded_channel();
        let (check, checks) = mpsc::channel(1);
        let state = Arc::new(Mutex::new(Projection::default()));
        let phone = tokio::spawn(receive(
            Arc::new(transport),
            "chat-1".into(),
            state.clone(),
            Arc::new(Publication::new(Arc::new(Updates(updates)))),
            (checks, oneshot::channel().0),
            PhoneCapabilities::default(),
            CHAT_IDLE_TIMEOUT,
        ));
        timeout(Duration::from_secs(10), async {
            let _socket = open(&server, true).await;
            assert!(snapshots.recv().await.unwrap().can_reply);
            let first_failure = {
                let mut model = state.lock().await;
                let first_failure = model.require_reload();
                assert!(!model.can_reply() && model.reconnecting);
                first_failure
            };
            check.try_send(()).unwrap();
            // The first fresh open reaches the agent and drops. Then the
            // network is offline across several fresh retries.
            drop(open(&server, false).await);
            drop(server);
            assert!(matches!(
                first_failure.await.unwrap(),
                Err(MobileError::Connection { .. })
            ));
            sleep(Duration::from_millis(2500)).await;
            assert!(snapshots.try_recv().is_err(), "the chat was given up");
            let server = TcpListener::bind(address).await.unwrap();
            let _replacement = open(&server, true).await;
            let resumed = snapshots.recv().await.unwrap();
            assert!(resumed.can_reply && !resumed.reconnecting);
            assert_eq!(resumed.rows[0].markdown, "kept");
        })
        .await
        .expect("the chat resumes once the network is back");
        phone.abort();
    }

    #[tokio::test]
    async fn a_history_still_arriving_is_not_a_silent_connection() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let transport = Transport::new(&format!("http://{address}"), "fixture".into()).unwrap();
        let (updates, mut snapshots) = mpsc::unbounded_channel();
        let (_check, checks) = mpsc::channel(1);
        let idle = Duration::from_millis(300);
        let phone = tokio::spawn(receive(
            Arc::new(transport),
            "chat-1".into(),
            Arc::new(Mutex::new(Projection::default())),
            Arc::new(Publication::new(Arc::new(Updates(updates)))),
            (checks, oneshot::channel().0),
            PhoneCapabilities::default(),
            idle,
        ));
        let (stream, _) = server.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        socket.next().await.unwrap().unwrap();
        let opened = json!({
            "type":"opened","protocol":1,"chat_id":"chat-1","head_seq":9,"gap":false,"scope":"act"
        });
        socket
            .send(Message::Text(opened.to_string()))
            .await
            .unwrap();
        let history =
            json!({"type":"history","events":[{"type":"user_prompt","text":"x".repeat(900)}]})
                .to_string();
        // One text frame, in pieces, over four times the silence limit.
        let mut frame = vec![0x81, 126];
        frame.extend((history.len() as u16).to_be_bytes());
        frame.extend(history.as_bytes());
        for piece in frame.chunks(frame.len() / 12) {
            sleep(idle / 3).await;
            socket.get_mut().write_all(piece).await.unwrap();
        }
        let snapshot = timeout(Duration::from_secs(5), snapshots.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(snapshot.can_reply);
        assert_eq!(snapshot.rows[0].markdown.len(), 900);
        phone.abort();
    }

    #[tokio::test]
    async fn a_connection_that_drops_at_once_backs_off() {
        use tokio::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let transport = Transport::new(&format!("http://{address}"), "fixture".into()).unwrap();
        let (updates, _snapshots) = mpsc::unbounded_channel();
        let (_check, checks) = mpsc::channel(1);
        let phone = tokio::spawn(receive(
            Arc::new(transport),
            "chat-1".into(),
            Arc::new(Mutex::new(Projection::default())),
            Arc::new(Publication::new(Arc::new(Updates(updates)))),
            (checks, oneshot::channel().0),
            PhoneCapabilities::default(),
            CHAT_IDLE_TIMEOUT,
        ));
        let mut opens = 0;
        let _ = timeout(Duration::from_secs(3), async {
            loop {
                let (stream, _) = server.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let hello = frame_json(&socket.next().await.unwrap().unwrap()).unwrap();
                let opened = json!({
                    "type":"opened","protocol":1,"chat_id":"chat-1","head_seq":9,"gap":false,"scope":"act"
                });
                socket.send(Message::Text(opened.to_string())).await.unwrap();
                if hello["after_seq"].is_null() {
                    let history = json!({"type":"history","events":[]}).to_string();
                    socket.send(Message::Text(history)).await.unwrap();
                }
                opens += 1;
            }
        })
        .await;
        // At 0, 0.25, 0.75 and 1.75 s; without backoff there would be about twelve.
        assert!((3..=5).contains(&opens), "{opens} connections in 3 s");
        phone.abort();
    }
}
