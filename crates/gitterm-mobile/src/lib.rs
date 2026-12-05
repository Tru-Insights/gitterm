//! UniFFI DTOs and phone protocol wiring. Chat state and rows belong to core.
#[cfg(any(target_os = "ios", target_os = "macos"))]
mod apple_tls;
mod projection;
mod transport;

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
#[uniffi(flat_error)]
pub enum MobileError {
    #[error("Invalid input: {message}")]
    InvalidInput { message: String },
    #[error("Connection failed: {message}")]
    Connection { message: String },
    #[error("Phone protocol error: {message}")]
    Protocol { message: String },
    #[error("Server refused the request (HTTP {status}): {message}")]
    Server { status: u16, message: String },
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum RowKind {
    User,
    Assistant,
    Thinking,
    Tool,
    Subagent,
    Notice,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct RowView {
    pub id: u64,
    pub kind: RowKind,
    pub markdown: String,
    pub title: Option<String>,
    pub detail: Option<String>,
    pub folded: bool,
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
    pub rows: Vec<RowView>,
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
}
#[uniffi::export(async_runtime = "tokio")]
impl Client {
    #[uniffi::constructor]
    pub fn new(address: String, token: String) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            transport: Arc::new(Transport::new(&address, token)?),
        }))
    }
    pub async fn list_chats(&self) -> Result<Vec<ChatSummary>> {
        self.transport
            .catalog()
            .await
            .map(|c| c.entries.into_iter().map(|e| e.summary).collect())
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
        let (socket, opened) = self.transport.connect(&id, None).await?;
        projection.opened(&opened, true)?;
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
            receive(transport, id, state, listener, socket).await;
        });
        *handle.task.lock().expect("task lock") = Some(task.abort_handle());
        Ok(handle)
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
            match transport.connect(&id, Some(cursor)).await {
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
