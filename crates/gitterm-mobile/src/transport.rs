use crate::projection::HistoryPage;
use crate::*;
use hyper::{
    body::{to_bytes, HttpBody},
    Body, Request,
};
use std::{
    pin::Pin,
    sync::atomic::AtomicU64,
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::rustls;
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Error as WebSocketError};
use url::Url;

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Stream = Box<dyn Io>;
struct AbortOnDrop(tokio::task::AbortHandle);
// Remove incomplete downloads on failure, timeout, or cancellation. Renaming a
// completed file makes this cleanup a harmless NotFound.
struct PartialRecording(std::path::PathBuf);
impl Drop for PartialRecording {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A socket's transport that counts received bytes, so a large frame that is
/// still arriving is not mistaken for a silent connection.
pub(crate) struct Counted {
    io: Stream,
    pub received: Arc<AtomicU64>,
}
impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.io).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        self.received.fetch_add(read as u64, Ordering::Relaxed);
        result
    }
}
impl AsyncWrite for Counted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

const CHAT_SOCKET_LIMIT: usize = 64 * 1024 * 1024;

pub(crate) const CHAT_READY: &str = "chat_ready_v1";
pub(crate) const CHAT_PAGES: &str = "chat_pages_v1";

pub(crate) fn socket_disconnected() -> MobileError {
    MobileError::Connection {
        message: "chat socket disconnected".into(),
    }
}

pub(crate) fn socket_error(error: WebSocketError) -> MobileError {
    if matches!(
        error,
        WebSocketError::Capacity(
            tokio_tungstenite::tungstenite::error::CapacityError::MessageTooLong { .. }
        )
    ) {
        protocol("Chat data exceeds the 64 MiB WebSocket limit")
    } else {
        socket_disconnected()
    }
}

pub(crate) type Socket = tokio_tungstenite::WebSocketStream<Counted>;
pub(crate) struct Transport {
    base: Url,
    token: String,
    download_lock: Mutex<()>,
    capabilities: Mutex<Option<PhoneCapabilities>>,
}
pub(crate) struct Catalog {
    pub entries: Vec<CatalogEntry>,
    pub workspaces: Vec<WorkspaceDescriptor>,
    pub capabilities: PhoneCapabilities,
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
        let origin =
            normalize_agent_address(address.into()).map_err(|e| MobileError::InvalidInput {
                message: e.to_string(),
            })?;
        // Constructors accept origins only, rather than silently discarding a
        // supplied pairing path or fragment before sending credentials.
        let input = address.trim();
        let rest = input.split_once("://").map(|(_, rest)| rest).unwrap_or("");
        let tail = rest.find(['/', '?', '#']).map(|i| &rest[i..]).unwrap_or("");
        if !matches!(tail, "" | "/") {
            return Err(MobileError::InvalidInput {
                message: "address must be a normalized agent origin".into(),
            });
        }
        let base = Url::parse(&origin).map_err(|_| MobileError::InvalidInput {
            message: "address must be an HTTP or HTTPS origin".into(),
        })?;
        Ok(Self {
            base,
            token,
            download_lock: Mutex::new(()),
            capabilities: Mutex::new(None),
        })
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
        self.request_with_capabilities(method, url, body, PhoneCapabilities::default())
            .await
    }

    pub async fn request_with_capabilities(
        &self,
        method: &str,
        url: Url,
        body: Option<Value>,
        capabilities: PhoneCapabilities,
    ) -> Result<Value> {
        self.request_with_offer(method, url, body, capabilities.ids())
            .await
    }

    pub async fn history(&self, session: &str, before: Option<&str>) -> Result<HistoryPage> {
        let mut url = self.url("api/history")?;
        url.query_pairs_mut().append_pair("session", session);
        if let Some(before) = before {
            url.query_pairs_mut().append_pair("before", before);
        }
        let frame = self
            .request_with_offer("GET", url, None, vec![CHAT_PAGES])
            .await?;
        if frame["session_id"] != session {
            return Err(protocol("server returned history for another session"));
        }
        let required = before.is_some();
        tokio::task::spawn_blocking(move || HistoryPage::decode(&frame, required))
            .await
            .map_err(|_| protocol("history decode failed"))?
    }

    async fn request_with_offer(
        &self,
        method: &str,
        url: Url,
        body: Option<Value>,
        offered: Vec<&str>,
    ) -> Result<Value> {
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
                if !offered.is_empty() {
                    request = request.header("x-gitterm-phone-capabilities", offered.join(", "));
                }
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
                        message: serde_json::from_slice::<Value>(&bytes)
                            .ok()
                            .and_then(|body| body["error"].as_str().map(str::to_owned))
                            .unwrap_or_else(|| {
                                status.canonical_reason().unwrap_or("request failed").into()
                            }),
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
    pub async fn download_recording(&self, id: &str) -> Result<String> {
        let cache = dirs::cache_dir().ok_or_else(|| MobileError::Storage {
            message: "app caches directory unavailable".into(),
        })?;
        self.download_recording_to(id, &cache).await
    }
    async fn download_recording_to(&self, id: &str, cache: &std::path::Path) -> Result<String> {
        use tokio::io::AsyncWriteExt;
        if !gitterm_core::chat::transcript_model::recording::valid_id(id) {
            return Err(MobileError::InvalidInput {
                message: "invalid recording id".into(),
            });
        }
        // Recordings are immutable. Isolate cached bytes by origin AND credential,
        // so repairing with another host/device never exposes an earlier session.
        let digest = ring::digest::digest(
            &ring::digest::SHA256,
            format!("{}\n{}", self.base, self.token).as_bytes(),
        );
        let namespace: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let dir = cache.join("gitterm-recordings").join(namespace);
        let path = dir.join(format!("{id}.mp4"));
        let _lock = self.download_lock.lock().await;
        let storage = |e: std::io::Error| MobileError::Storage {
            message: format!("{}: {e}", path.display()),
        };
        match tokio::fs::metadata(&path).await {
            Ok(m) if m.is_file() && m.len() > 0 => return Ok(path.to_string_lossy().into_owned()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(storage(e)),
        }
        tokio::fs::create_dir_all(&dir).await.map_err(storage)?;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let partial = dir.join(format!(
            "{id}.{}-{}.part",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _cleanup = PartialRecording(partial.clone());
        tokio::time::timeout(Duration::from_secs(180), async {
            let (mut sender, connection_task) =
                hyper::client::conn::handshake(self.stream().await?)
                    .await
                    .map_err(connection)?;
            let task = tokio::spawn(async move {
                let _ = connection_task.await;
            });
            let _connection = AbortOnDrop(task.abort_handle());
            let url = self.url(&format!("api/recordings/{id}"))?;
            let mut auth = hyper::header::HeaderValue::from_str(&format!("Bearer {}", self.token))
                .map_err(|_| MobileError::InvalidInput {
                    message: "invalid token".into(),
                })?;
            auth.set_sensitive(true);
            let request = Request::builder()
                .method("GET")
                .uri(&url[url::Position::BeforePath..])
                .header(
                    "host",
                    &url[url::Position::BeforeHost..url::Position::AfterPort],
                )
                .header("authorization", auth)
                .body(Body::empty())
                .map_err(|_| protocol("invalid recording request"))?;
            let response = sender.send_request(request).await.map_err(connection)?;
            if response.status() != hyper::StatusCode::OK {
                return Err(MobileError::Server {
                    status: response.status().as_u16(),
                    message: "recording download failed".into(),
                });
            }
            if response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                != Some("video/mp4")
            {
                return Err(protocol("recording response is not video/mp4"));
            }
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&partial)
                .await
                .map_err(storage)?;
            let mut body = response.into_body();
            let mut size = 0u64;
            while let Some(chunk) = body.data().await {
                let chunk = chunk.map_err(connection)?;
                size += chunk.len() as u64;
                file.write_all(&chunk).await.map_err(storage)?;
            }
            if size == 0 {
                return Err(protocol("empty recording"));
            }
            file.flush().await.map_err(storage)?;
            drop(file);
            tokio::fs::rename(&partial, &path).await.map_err(storage)?;
            Ok(path.to_string_lossy().into_owned())
        })
        .await
        .map_err(|_| connection("recording download timed out"))?
    }
    pub async fn catalog(&self) -> Result<Catalog> {
        let catalog = self.fetch_catalog().await?;
        *self.capabilities.lock().await = Some(catalog.capabilities);
        Ok(catalog)
    }

    pub async fn capabilities(&self) -> Result<PhoneCapabilities> {
        let mut cached = self.capabilities.lock().await;
        if let Some(capabilities) = *cached {
            return Ok(capabilities);
        }
        let capabilities = self.fetch_catalog().await?.capabilities;
        *cached = Some(capabilities);
        Ok(capabilities)
    }

    async fn fetch_catalog(&self) -> Result<Catalog> {
        let value = self
            .request_with_capabilities(
                "GET",
                self.url("api/chats")?,
                None,
                PhoneCapabilities::all(),
            )
            .await?;
        parse_catalog(&value)
    }

    pub fn endpoint(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| protocol("invalid server origin"))?
            .extend(segments);
        Ok(url)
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
        capabilities: PhoneCapabilities::from_json(&value["capabilities"]),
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
    pub async fn connect(
        &self,
        id: &str,
        after_seq: Option<u64>,
        capabilities: PhoneCapabilities,
        reached: &mut bool,
    ) -> Result<(Socket, Value)> {
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut url = self.url("api/ws")?;
            url.set_scheme(if self.base.scheme() == "https" {
                "wss"
            } else {
                "ws"
            })
            .map_err(|_| protocol("invalid WebSocket URL"))?;
            let config = WebSocketConfig {
                max_frame_size: Some(CHAT_SOCKET_LIMIT),
                max_message_size: Some(CHAT_SOCKET_LIMIT),
                ..WebSocketConfig::default()
            };
            let io = self.stream().await?;
            *reached = true;
            let (mut socket, _) = tokio_tungstenite::client_async_with_config(
                url.as_str(),
                Counted {
                    io,
                    received: Arc::default(),
                },
                Some(config),
            )
            .await
            .map_err(connection)?;
            let mut hello =
                json!({"type":"hello", "token":self.token, "chat_id":id, "after_seq":after_seq});
            // Agents confirm these optional offers in `opened.capabilities`.
            let mut offered = capabilities.ids();
            offered.extend([CHAT_READY, CHAT_PAGES]);
            hello["capabilities"] = json!(offered);
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    hello.to_string(),
                ))
                .await
                .map_err(connection)?;
            let frame = socket
                .next()
                .await
                .ok_or_else(|| connection("missing opened frame"))?
                .map_err(socket_error)?;
            if frame.is_close() {
                return Err(socket_disconnected());
            }
            let value: Value = serde_json::from_str(frame.to_text().map_err(connection)?)
                .map_err(|_| protocol("invalid opened JSON"))?;
            if value["type"] != "opened" {
                return Err(protocol("server refused this chat attachment"));
            }
            check_protocol(&value)?;
            if value["gap"].as_bool().is_none() || value["head_seq"].as_u64().is_none() {
                return Err(protocol("opened frame is missing its resume position"));
            }
            if value["chat_id"] != id {
                return Err(protocol("server opened a different chat"));
            }
            Ok((socket, value))
        })
        .await
        .map_err(|_| connection("socket timed out"))?
    }
}

#[cfg(test)]
mod recording_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use warp::Filter;

    #[tokio::test]
    async fn downloads_authenticated_recordings_atomically_and_reuses_only_own_cache() {
        let cache = tempfile::tempdir().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let route = warp::path!("api" / "recordings" / String)
            .and(warp::header::<String>("authorization"))
            .map(move |id: String, auth: String| {
                count.fetch_add(1, Ordering::Relaxed);
                assert!(auth == "Bearer phone-a" || auth == "Bearer phone-b");
                let (status, mime, body) = match id.as_str() {
                    "0123456789abcdef" => (200, "video/mp4", "movie bytes"),
                    "1111111111111111" => (200, "text/html", "invalid"),
                    "2222222222222222" => (200, "video/mp4", ""),
                    _ => (404, "application/json", "{}"),
                };
                hyper::Response::builder()
                    .status(status)
                    .header("content-type", mime)
                    .body(body)
                    .unwrap()
            });
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (address, server) =
            warp::serve(route).bind_with_graceful_shutdown(([127, 0, 0, 1], 0), async {
                let _ = stopped.await;
            });
        let task = tokio::spawn(server);
        let origin = format!("http://{address}");
        let a = Transport::new(&origin, "phone-a".into()).unwrap();
        let first = a
            .download_recording_to("0123456789abcdef", cache.path())
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&first).await.unwrap(), b"movie bytes");
        assert_eq!(
            a.download_recording_to("0123456789abcdef", cache.path())
                .await
                .unwrap(),
            first
        );
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        let b = Transport::new(&origin, "phone-b".into()).unwrap();
        let other = b
            .download_recording_to("0123456789abcdef", cache.path())
            .await
            .unwrap();
        assert_ne!(first, other);
        for id in [
            "1111111111111111",
            "2222222222222222",
            "ffffffffffffffff",
            "../etc/passwd",
        ] {
            assert!(a.download_recording_to(id, cache.path()).await.is_err());
        }
        let files: Vec<_> = std::fs::read_dir(std::path::Path::new(&first).parent().unwrap())
            .unwrap()
            .collect();
        assert_eq!(
            files.len(),
            1,
            "failed downloads must not leave complete or partial files"
        );
        stop.send(()).unwrap();
        task.await.unwrap();
        // Cached playback remains available when the server is offline.
        assert_eq!(
            a.download_recording_to("0123456789abcdef", cache.path())
                .await
                .unwrap(),
            first
        );
    }
}
