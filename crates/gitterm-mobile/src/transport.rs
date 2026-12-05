use crate::*;
use hyper::{body::to_bytes, Body, Request};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls;
use url::Url;

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Stream = Box<dyn Io>;
struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) type Socket = tokio_tungstenite::WebSocketStream<Stream>;
pub(crate) struct Transport {
    base: Url,
    token: String,
}
pub(crate) struct Catalog {
    pub entries: Vec<CatalogEntry>,
    pub workspaces: Vec<WorkspaceDescriptor>,
}
pub(crate) struct WorkspaceDescriptor {
    pub id: String,
    pub name: String,
}
pub(crate) struct CatalogEntry {
    pub summary: ChatSummary,
    pub running: bool,
    pub session: Option<String>,
    pub workspace: Option<(String, String)>,
}
fn connection(_: impl std::fmt::Display) -> MobileError {
    MobileError::Connection {
        message: "could not reach the phone server or verify its TLS certificate".into(),
    }
}
impl Transport {
    pub fn new(address: &str, token: String) -> Result<Self> {
        let base = Url::parse(address).map_err(|_| MobileError::InvalidInput {
            message: "address must be an HTTP or HTTPS origin".into(),
        })?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || !matches!(base.path(), "" | "/")
        {
            return Err(MobileError::InvalidInput { message: "address must be an HTTP or HTTPS origin without credentials, path, query or fragment".into() });
        }
        Ok(Self { base, token })
    }
    pub fn url(&self, path: &str) -> Result<Url> {
        self.base
            .join(path)
            .map_err(|_| protocol("invalid API path"))
    }
    async fn stream(&self) -> Result<Stream> {
        let host = self
            .base
            .host_str()
            .ok_or_else(|| protocol("missing host"))?;
        let tcp = tokio::net::TcpStream::connect((
            host,
            self.base
                .port_or_known_default()
                .ok_or_else(|| protocol("missing port"))?,
        ))
        .await
        .map_err(connection)?;
        if self.base.scheme() == "http" {
            return Ok(Box::new(tcp));
        }
        let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(connection)?;
        #[cfg(any(target_os = "ios", target_os = "macos"))]
        let config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(crate::apple_tls::AppleVerifier))
            .with_no_client_auth();
        #[cfg(not(any(target_os = "ios", target_os = "macos")))]
        let config = {
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                roots.add(cert).map_err(connection)?;
            }
            if roots.is_empty() {
                return Err(connection("no trusted certificates"));
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        };
        let name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(connection)?;
        let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .map_err(connection)?;
        Ok(Box::new(stream))
    }
    pub async fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        self.request_url(method, self.url(path)?, body).await
    }
    pub async fn request_url(&self, method: &str, url: Url, body: Option<Value>) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(20), async {
            let (mut sender, connection_task) =
                hyper::client::conn::handshake(self.stream().await?)
                    .await
                    .map_err(connection)?;
            let task = tokio::spawn(async move {
                let _ = connection_task.await;
            });
            let _connection = AbortOnDrop(task.abort_handle());
            let result = async {
                let mut request = Request::builder()
                    .method(method)
                    .uri(&url[url::Position::BeforePath..])
                    .header(
                        "host",
                        &url[url::Position::BeforeHost..url::Position::AfterPort],
                    )
                    .header("content-type", "application/json");
                if !self.token.is_empty() {
                    let mut auth =
                        hyper::header::HeaderValue::from_str(&format!("Bearer {}", self.token))
                            .map_err(|_| MobileError::InvalidInput {
                                message: "invalid token".into(),
                            })?;
                    auth.set_sensitive(true);
                    request = request.header("authorization", auth);
                }
                let request = request
                    .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                    .map_err(|_| protocol("invalid HTTP request"))?;
                let response = sender.send_request(request).await.map_err(connection)?;
                let status = response.status();
                let bytes = to_bytes(response.into_body()).await.map_err(connection)?;
                if !status.is_success() {
                    return Err(MobileError::Server {
                        status: status.as_u16(),
                        message: status.canonical_reason().unwrap_or("request failed").into(),
                    });
                }
                serde_json::from_slice(&bytes).map_err(|_| protocol("invalid HTTP response JSON"))
            }
            .await;
            result
        })
        .await
        .map_err(|_| connection("request timed out"))?
    }
    pub async fn catalog(&self) -> Result<Catalog> {
        let value = self.request("GET", "api/chats", None).await?;
        parse_catalog(&value)
    }
}

#[cfg(test)]
pub(crate) fn catalog_from_json(value: &Value) -> Result<Catalog> {
    parse_catalog(value)
}

fn parse_catalog(value: &Value) -> Result<Catalog> {
    check_protocol(value)?;
    Scope::parse(&value["phone"]["scope"])?;
    let workspaces = match value.get("workspaces") {
        None | Some(Value::Null) => Vec::new(),
        Some(items) => items
            .as_array()
            .ok_or_else(|| protocol("workspaces is not an array"))?
            .iter()
            .map(|item| {
                Ok(WorkspaceDescriptor {
                    id: workspace_id(item)?,
                    name: string(item, "name")?,
                })
            })
            .collect::<Result<Vec<_>>>()?,
    };
    let mut entries = Vec::new();
    for row in value["running"]
        .as_array()
        .ok_or_else(|| protocol("missing running chats"))?
    {
        let state = match row["state"].as_str() {
            Some("idle") => ChatState::Idle,
            Some("turn_running") => ChatState::Working,
            Some("awaiting_input") => ChatState::NeedsYou,
            _ => return Err(protocol("unknown chat activity")),
        };
        entries.push(CatalogEntry {
            summary: ChatSummary {
                id: string(row, "chat_id")?,
                title: row["title"].as_str().unwrap_or("Untitled chat").into(),
                repo: string(row, "repo")?,
                state,
                last_activity_unix: row["last_activity_unix_secs"]
                    .as_u64()
                    .ok_or_else(|| protocol("missing last activity"))?,
            },
            running: true,
            session: row["claude_session_id"].as_str().map(str::to_owned),
            workspace: parse_workspace(row)?,
        });
    }
    for row in value["recent"]
        .as_array()
        .ok_or_else(|| protocol("missing recent chats"))?
    {
        if row["running_chat_id"].as_str().is_some() {
            continue;
        }
        let id = string(row, "session_id")?;
        entries.push(CatalogEntry {
            summary: ChatSummary {
                id: id.clone(),
                title: string(row, "title")?,
                repo: string(row, "repo")?,
                state: ChatState::Stopped,
                last_activity_unix: row["mtime_unix_secs"]
                    .as_u64()
                    .ok_or_else(|| protocol("missing history activity"))?,
            },
            running: false,
            session: Some(id),
            workspace: parse_workspace(row)?,
        });
    }
    Ok(Catalog {
        entries,
        workspaces,
    })
}

fn parse_workspace(row: &Value) -> Result<Option<(String, String)>> {
    if row.get("workspace").is_none_or(Value::is_null) {
        return Ok(None);
    }
    let workspace = &row["workspace"];
    Ok(Some((workspace_id(workspace)?, string(workspace, "name")?)))
}

/// GPUI sends workspace ids as numbers (docs/PHONE_PROTOCOL.md); accept a
/// string too so fixtures and other hosts keep working.
fn workspace_id(workspace: &Value) -> Result<String> {
    match &workspace["id"] {
        Value::String(id) => Ok(id.clone()),
        Value::Number(id) if id.is_u64() => Ok(id.to_string()),
        _ => Err(protocol("missing workspace id")),
    }
}

impl Transport {
    pub async fn action(&self, id: &str, action: &str, body: Value) -> Result<()> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| protocol("invalid server origin"))?
            .extend(["api", "chats", id, action]);
        let result = self.request_url("POST", url, Some(body)).await?;
        if result["ok"] != true {
            return Err(protocol("action was not acknowledged"));
        }
        Ok(())
    }
    pub async fn connect(&self, id: &str, after_seq: Option<u64>) -> Result<(Socket, Value)> {
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut url = self.url("api/ws")?;
            url.set_scheme(if self.base.scheme() == "https" { "wss" } else { "ws" }).map_err(|_| protocol("invalid WebSocket URL"))?;
            let (mut socket, _) = tokio_tungstenite::client_async(url.as_str(), self.stream().await?).await.map_err(connection)?;
            socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type":"hello", "token":self.token, "chat_id":id, "after_seq":after_seq}).to_string())).await.map_err(connection)?;
            let frame = socket.next().await.ok_or_else(|| connection("missing opened frame"))?.map_err(connection)?;
            let value: Value = serde_json::from_str(frame.to_text().map_err(connection)?).map_err(|_| protocol("invalid opened JSON"))?;
            if value["type"] != "opened" { return Err(protocol("server refused this chat attachment")); }
            check_protocol(&value)?;
            if value["gap"].as_bool().is_none() || value["head_seq"].as_u64().is_none() {
                return Err(protocol("opened frame is missing its resume position"));
            }
            if value["chat_id"] != id { return Err(protocol("server opened a different chat")); }
            Ok((socket, value))
        }).await.map_err(|_| connection("socket timed out"))?
    }
}
