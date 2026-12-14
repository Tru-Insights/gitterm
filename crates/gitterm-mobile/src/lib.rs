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
use projection::Projection;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::Mutex;
use transport::{Socket, Transport};

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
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
        let listener: Arc<dyn ChatListener> = listener.into();
        if !entry.running {
            let session = entry
                .session
                .ok_or_else(|| protocol("stopped chat has no session id"))?;
            let mut url = self.transport.url("api/history")?;
            url.query_pairs_mut().append_pair("session", &session);
            let history = self.transport.request_url("GET", url, None).await?;
            projection.history(&history["events"])?;
            projection.stopped = true;
            listener.on_update(projection.snapshot());
            return Ok(Arc::new(ChatHandle {
                transport: self.transport.clone(),
                id,
                projection: Arc::new(Mutex::new(projection)),
                listener: listener.clone(),
                closed: AtomicBool::new(false),
                task: std::sync::Mutex::new(None),
            }));
        }
        let capabilities = catalog.capabilities;
        let (socket, opened) = self.transport.connect(&id, None, capabilities).await?;
        projection.opened(&opened, true)?;
        if capabilities.chat_settings {
            listener.on_settings(projection.settings.clone());
        }
        let handle = Arc::new(ChatHandle {
            transport: self.transport.clone(),
            id: id.clone(),
            projection: Arc::new(Mutex::new(projection)),
            listener: listener.clone(),
            closed: AtomicBool::new(false),
            task: std::sync::Mutex::new(None),
        });
        let state = handle.projection.clone();
        let transport = self.transport.clone();
        let task = tokio::spawn(async move {
            receive(transport, id, state, listener, socket, capabilities).await;
        });
        *handle.task.lock().expect("task lock") = Some(task.abort_handle());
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
    closed: AtomicBool,
    listener: Arc<dyn ChatListener>,
    task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
}
impl ChatHandle {
    async fn writable(&self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(MobileError::Closed);
        }
        if !self.projection.lock().await.can_reply() {
            return Err(MobileError::ReadOnly);
        }
        Ok(())
    }
}
#[uniffi::export(async_runtime = "tokio")]
impl ChatHandle {
    pub async fn download_recording(&self, id: String) -> Result<String> {
        if self.closed.load(Ordering::Acquire) {
            return Err(MobileError::Closed);
        }
        self.transport.download_recording(&id).await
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
        self.writable().await?;
        let decision = self
            .projection
            .lock()
            .await
            .decision(&request_id, decision)?;
        let Some(decision) = decision else {
            let snapshot = self.projection.lock().await.snapshot();
            self.listener.on_update(snapshot);
            return Ok(());
        };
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
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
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

async fn receive(
    transport: Arc<Transport>,
    id: String,
    state: Arc<Mutex<Projection>>,
    listener: Arc<dyn ChatListener>,
    mut socket: Socket,
    capabilities: PhoneCapabilities,
) {
    let mut fresh = true;
    let mut delay = 250;
    loop {
        let outcome: Result<bool> = async {
            while let Some(message) = socket.next().await {
                let message = message.map_err(|_| MobileError::Connection {
                    message: "socket disconnected".into(),
                })?;
                if message.is_ping() {
                    socket
                        .send(tokio_tungstenite::tungstenite::Message::Pong(
                            message.into_data(),
                        ))
                        .await
                        .map_err(|_| MobileError::Connection {
                            message: "socket disconnected".into(),
                        })?;
                    continue;
                }
                if message.is_close() {
                    break;
                }
                if !message.is_text() {
                    continue;
                }
                let value: Value = serde_json::from_str(
                    message
                        .to_text()
                        .map_err(|_| protocol("invalid socket text"))?,
                )
                .map_err(|_| protocol("invalid socket JSON"))?;
                if value["type"] == "settings" && capabilities.chat_settings {
                    let mut model = state.lock().await;
                    let changed = model.update_settings(&value, "seq")?;
                    let settings = changed.then(|| model.settings.clone());
                    drop(model);
                    if let Some(settings) = settings {
                        listener.on_settings(settings);
                    }
                    continue;
                }
                let (snapshot, terminal) = {
                    let mut model = state.lock().await;
                    match value["type"].as_str() {
                        Some("history") => {
                            model.history(&value["events"])?;
                            model.connected = true;
                        }
                        Some("event") => model.event(&value, fresh)?,
                        Some("exited" | "revoked" | "not_running" | "unauthorized") => {
                            model.stopped = true;
                            model.connected = false;
                        }
                        Some("gap") => break,
                        Some("ping" | "pong") => continue,
                        Some("error" | "invalid") => {
                            return Err(protocol(
                                value["message"]
                                    .as_str()
                                    .unwrap_or("server rejected socket"),
                            ))
                        }
                        _ => return Err(protocol("unknown socket frame")),
                    }
                    (model.snapshot(), model.stopped)
                };
                listener.on_update(snapshot);
                if terminal {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        .await;
        if matches!(outcome, Ok(true)) {
            return;
        }
        let snapshot = {
            let mut model = state.lock().await;
            model.connected = false;
            if let Err(MobileError::Protocol { message }) = &outcome {
                model.model.push_warning(message);
                model.stopped = true;
            }
            model.snapshot()
        };
        listener.on_update(snapshot);
        if matches!(outcome, Err(MobileError::Protocol { .. })) {
            return;
        }
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            delay = (delay * 2).min(5000);
            let cursor = state.lock().await.cursor;
            match transport.connect(&id, Some(cursor), capabilities).await {
                Ok((next, opened)) => {
                    let mut model = state.lock().await;
                    fresh = opened["gap"].as_bool().unwrap_or(false);
                    if let Err(error) = model.opened(&opened, fresh) {
                        model.model.push_warning(&error.to_string());
                        model.stopped = true;
                        let snapshot = model.snapshot();
                        drop(model);
                        listener.on_update(snapshot);
                        return;
                    }
                    let settings = model.settings.clone();
                    drop(model);
                    if capabilities.chat_settings {
                        listener.on_settings(settings);
                    }
                    socket = next;
                    delay = 250;
                    break;
                }
                Err(MobileError::Protocol { message }) => {
                    let snapshot = {
                        let mut model = state.lock().await;
                        model.model.push_warning(&message);
                        model.stopped = true;
                        model.snapshot()
                    };
                    listener.on_update(snapshot);
                    return;
                }
                Err(_) => {}
            }
        }
    }
}
