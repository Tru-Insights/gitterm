//! The agent's phone web app (TRU-151).
//!
//! A small HTTP server beside the gRPC one, on the agent's host at the
//! configured address (`phone_addr: "app"` reuses the desktop listener,
//! `off` or unset disables). Plain HTTP:
//! the tailnet's WireGuard already encrypts it, and every URL the pages use
//! is relative, so `tailscale serve` can front it with HTTPS later.
//!
//! Reachable without a device token: the three pages (`/`, `/pair`,
//! `/chat`, which carry no data), what installs the app on a home screen
//! (`/manifest.webmanifest` and the icons it names), and `POST /api/pair` (which needs a valid
//! one-time code, the long one from the QR link or the short one typed
//! into the home-screen app). Everything else needs `Authorization: Bearer <device
//! token>`, or, on the WebSocket, the token in the first message (browsers
//! cannot set headers on a WebSocket, and a token in the URL would be
//! logged by proxies).
//!
//! Protocol 1, native actions, push registration and manual HTTPS setup are
//! documented in `docs/PHONE_PROTOCOL.md`.
//!
//! Live chats travel over a WebSocket rather than server-sent events: it
//! carries the token in its first frame instead of the URL, and a phone's
//! commands ride the same socket the way the desktop's gRPC stream carries
//! them. After its hello, a phone paired with act scope may send exactly
//! three commands (`PhoneCommand`): a message, an answer to a permission
//! prompt or question, and an interrupt. New chats and setting changes
//! use separately negotiated HTTP capabilities with agent-side admission.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use warp::http::{header, Response, StatusCode};
use warp::hyper::Body;
use warp::ws::{Message, WebSocket};
use warp::Filter;

use super::claude_chats::{Chat, ChatActivity, ChatAttachment, Gap, SeqEvent};
use super::phones::{PairError, PhoneInfo, PhoneRegistry, Throttle};
use super::settings::{
    self, CAPABILITIES_HEADER, PAGES_CAPABILITY, READY_CAPABILITY, SETTINGS_CAPABILITY,
    START_CAPABILITY,
};
use crate::chat::types::{HarnessCommand, RuntimeDecision, UserPrompt};

/// Where the phone server listens and keeps its paired phones.
#[derive(Debug, Clone)]
pub struct PhoneServerConfig {
    pub bind_addr: SocketAddr,
    /// The agent's config dir; `phones.json` lives here.
    pub store_dir: PathBuf,
    /// Legacy startup hint retained for callers. Opted-in agent hosts now retry
    /// bind failures regardless of this value.
    pub required: bool,
    pub apns: Option<super::ApnsConfig>,
    /// Cut over the desktop listener using its enabled flag and Tailscale port.
    /// When set, bind_addr is ignored.
    pub app_config_root: Option<PathBuf>,
}

/// Recent conversations listed beside the running chats.
pub(super) const RECENT_CHATS: usize = 30;
/// A socket must say hello this soon after it opens.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Pings keep mobile networks from dropping an idle socket and find
/// phones that went away without closing it.
const SOCKET_PING_INTERVAL: Duration = Duration::from_secs(30);
/// Longest message text a phone may send, in bytes.
const MAX_PHONE_PROMPT_BYTES: usize = 64 * 1024;
/// Largest socket message: room for a prompt at its cap once JSON-escaped,
/// or an answer carrying an edited tool input. Anything larger fails the
/// socket.
const MAX_SOCKET_MESSAGE_BYTES: usize = 256 * 1024;
/// Longest runtime request id a phone may name.
const MAX_REQUEST_ID_CHARS: usize = 256;
const MAX_PAIR_BODY_BYTES: u64 = 4 * 1024;

/// WebSocket close codes the pages act on.
const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_REVOKED: u16 = 4403;
const CLOSE_NOT_RUNNING: u16 = 4404;
const CLOSE_GAP: u16 = 4409;
const CLOSE_THROTTLED: u16 = 4429;

const INDEX_HTML: &str = include_str!("../../../../../assets/phone/index.html");
const PAIR_HTML: &str = include_str!("../../../../../assets/phone/pair.html");
const CHAT_HEAD: &str = include_str!("../../../../../assets/phone/chat_head.html");
const CHAT_SHIM: &str = include_str!("../../../../../assets/phone/chat_shim.html");
/// Home-screen icons, made once from `assets/icon.png` with `sips`:
/// the macOS icon's margin cropped (`sips -c 1600 1600`), then scaled.
const ICON_180: &[u8] = include_bytes!("../../../../../assets/phone/icon-180.png");
const ICON_192: &[u8] = include_bytes!("../../../../../assets/phone/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../../../../../assets/phone/icon-512.png");
/// The pages' background (Catppuccin Mocha base), also the app's theme
/// and splash colour.
const APP_BACKGROUND: &str = "#1e1e2e";

/// The desktop chat page made a phone page: a viewport and mobile styles
/// in its head, and the socket shim that feeds `__appendEvent` before its
/// closing body tag.
fn phone_page() -> String {
    use crate::content::bar_hint::{bar_hint_script, BAR_HINT_SLOT};
    include_str!("../../../../../assets/agent_chat.html")
        .replacen(
            "/*__VENDOR_JS__*/",
            &[
                include_str!("../../../../../assets/vendor/marked.min.js"),
                include_str!("../../../../../assets/vendor/highlight.min.js"),
                crate::content::html_render::RENDER_JS,
            ]
            .join("\n;\n"),
            1,
        )
        .replacen(BAR_HINT_SLOT, &bar_hint_script("var(--fg)", "var(--bg)"), 1)
}

pub fn phone_chat_html() -> Result<String, String> {
    let page = phone_page();
    let head = page
        .find("</head>")
        .ok_or("the chat page has no </head> to add the phone styles to")?;
    let body = page
        .rfind("</body>")
        .ok_or("the chat page has no </body> to add the phone shim to")?;
    let mut html = String::with_capacity(page.len() + CHAT_HEAD.len() + CHAT_SHIM.len());
    html.push_str(&page[..head]);
    html.push_str(CHAT_HEAD);
    html.push_str(&page[head..body]);
    html.push_str(CHAT_SHIM);
    html.push_str(&page[body..]);
    Ok(html)
}

#[derive(Clone)]
pub struct PhoneState {
    agent_name: String,
    phones: Arc<PhoneRegistry>,
    host: Arc<dyn super::PhoneHost>,
    shutdown: tokio_util::sync::CancellationToken,
    throttle: Arc<Mutex<Throttle>>,
    chat_html: warp::hyper::body::Bytes,
}

impl PhoneState {
    pub fn new(
        agent_name: String,
        phones: Arc<PhoneRegistry>,
        host: Arc<dyn super::PhoneHost>,
    ) -> Result<Self, String> {
        Ok(Self {
            agent_name,
            phones,
            host,
            shutdown: tokio_util::sync::CancellationToken::new(),
            throttle: Arc::new(Mutex::new(Throttle::default())),
            chat_html: phone_chat_html()?.into(),
        })
    }

    fn throttle(&self) -> std::sync::MutexGuard<'_, Throttle> {
        self.throttle.lock().expect("phone throttle poisoned")
    }

    /// `Err(wait)` while `ip` is held back for earlier failures.
    fn throttled(&self, ip: IpAddr) -> Result<(), Duration> {
        self.throttle().check(ip, Instant::now())
    }

    fn failed(&self, ip: IpAddr) {
        self.throttle().record_failure(ip, Instant::now());
    }

    fn succeeded(&self, ip: IpAddr) {
        self.throttle().record_success(ip);
    }

    /// The phone a request's bearer token belongs to.
    fn authorize(&self, authorization: Option<&str>, ip: IpAddr) -> Result<PhoneInfo, ApiError> {
        if self.shutdown.is_cancelled() {
            return Err(ApiError::Unauthorized("Phone access stopped"));
        }
        if let Err(wait) = self.throttled(ip) {
            return Err(ApiError::Throttled(wait));
        }
        let Some(token) = authorization.and_then(|value| value.strip_prefix("Bearer ")) else {
            return Err(ApiError::Unauthorized("this phone is not paired"));
        };
        self.check_token(token, ip).ok_or(ApiError::Unauthorized(
            "this phone is not paired (or was revoked)",
        ))
    }

    fn check_token(&self, token: &str, ip: IpAddr) -> Option<PhoneInfo> {
        match self.phones.authenticate(token) {
            Some(phone) => {
                self.succeeded(ip);
                Some(phone)
            }
            None => {
                eprintln!("[phone] {ip}: a request carried an unknown device token");
                self.failed(ip);
                None
            }
        }
    }
}

enum ApiError {
    Unauthorized(&'static str),
    Throttled(Duration),
    BadRequest(String),
    NotFound(String),
    Internal(String),
    Forbidden(String),
    Conflict(String),
}

impl ApiError {
    fn into_response(self) -> Response<Body> {
        match self {
            Self::Unauthorized(message) => {
                json_response(StatusCode::UNAUTHORIZED, &json!({ "error": message }))
            }
            Self::Throttled(wait) => {
                let secs = wait.as_secs().max(1);
                let mut response = json_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    &json!({ "error": format!("too many failed attempts; try again in {secs}s") }),
                );
                if let Ok(value) = secs.to_string().parse() {
                    response.headers_mut().insert(header::RETRY_AFTER, value);
                }
                response
            }
            Self::Forbidden(message) => {
                json_response(StatusCode::FORBIDDEN, &json!({"error": message}))
            }
            Self::Conflict(message) => {
                json_response(StatusCode::CONFLICT, &json!({"error": message}))
            }
            Self::BadRequest(message) => {
                json_response(StatusCode::BAD_REQUEST, &json!({ "error": message }))
            }
            Self::NotFound(message) => {
                json_response(StatusCode::NOT_FOUND, &json!({ "error": message }))
            }
            Self::Internal(message) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": message }),
            ),
        }
    }
}

/// Headers every response carries: no caching of data, no framing, no
/// sniffing, no referrers, and a CSP that keeps rendered agent output from
/// loading anything off the page.
fn secure(mut response: Response<Body>) -> Response<Body> {
    let headers = response.headers_mut();
    let pairs = [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             img-src data: 'self'; manifest-src 'self'; connect-src 'self' ws: wss:; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    ];
    for (name, value) in pairs {
        headers.insert(name, header::HeaderValue::from_static(value));
    }
    response
}

fn json_response(status: StatusCode, value: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(value.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    secure(response)
}

fn html_response(html: impl Into<Body>) -> Response<Body> {
    let mut response = Response::new(html.into());
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    secure(response)
}

fn bytes_response(content_type: &'static str, body: impl Into<Body>) -> Response<Body> {
    let mut response = Response::new(body.into());
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    secure(response)
}

/// The web app manifest that lets a phone add the app to its home screen
/// and open it full screen. Every URL in it is relative to the manifest,
/// like the pages' own.
fn manifest_json(agent_name: &str) -> Value {
    let icon = |size: u32| {
        json!({
            "src": format!("icon-{size}.png"),
            "sizes": format!("{size}x{size}"),
            "type": "image/png",
        })
    };
    json!({
        "name": format!("GitTerm {agent_name}"),
        "short_name": "GitTerm",
        "start_url": "./",
        "scope": "./",
        "display": "standalone",
        "theme_color": APP_BACKGROUND,
        "background_color": APP_BACKGROUND,
        "icons": [icon(180), icon(192), icon(512)],
    })
}

fn client_ip(remote: Option<SocketAddr>) -> IpAddr {
    remote
        .map(|addr| addr.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Every route of the phone server.
pub fn routes(
    state: PhoneState,
) -> impl Filter<Extract = (Response<Body>,), Error = warp::Rejection> + Clone {
    routes_with_remote(state, warp::addr::remote())
}

fn routes_with_remote(
    state: PhoneState,
    remote: impl Filter<Extract = (Option<SocketAddr>,), Error = Infallible>
        + Clone
        + Send
        + Sync
        + 'static,
) -> impl Filter<Extract = (Response<Body>,), Error = warp::Rejection> + Clone {
    let with_state = warp::any().map(move || state.clone());
    let auth = warp::header::optional::<String>("authorization");
    let capabilities = warp::header::optional::<String>(CAPABILITIES_HEADER);

    let index = warp::get()
        .and(warp::path::end())
        .map(|| html_response(INDEX_HTML));
    let pair_page = warp::get()
        .and(warp::path!("pair"))
        .map(|| html_response(PAIR_HTML));
    let chat_page = warp::get()
        .and(warp::path!("chat"))
        .and(with_state.clone())
        .map(|state: PhoneState| html_response(state.chat_html));
    let manifest = warp::get()
        .and(warp::path!("manifest.webmanifest"))
        .and(with_state.clone())
        .map(|state: PhoneState| {
            bytes_response(
                "application/manifest+json",
                manifest_json(&state.agent_name).to_string(),
            )
        });
    let icon = |name: &'static str, png: &'static [u8]| {
        warp::get()
            .and(warp::path(name))
            .and(warp::path::end())
            .map(move || bytes_response("image/png", png))
    };
    let icons = icon("icon-180.png", ICON_180)
        .or(icon("icon-192.png", ICON_192))
        .unify()
        .or(icon("icon-512.png", ICON_512))
        .unify();

    let pair = warp::post()
        .and(warp::path!("api" / "pair"))
        .and(warp::body::content_length_limit(MAX_PAIR_BODY_BYTES))
        .and(warp::body::bytes())
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_pair);
    let status = warp::get()
        .and(warp::path!("api" / "status"))
        .and(auth)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_status);
    let chats = warp::get()
        .and(warp::path!("api" / "chats"))
        .and(auth)
        .and(capabilities)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_chats);
    let options = warp::get()
        .and(warp::path!("api" / "workspaces" / String / "chat-options"))
        .and(auth)
        .and(capabilities)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_launch_options);
    let start_chat = warp::post()
        .and(warp::path!("api" / "workspaces" / String / "chats"))
        .and(warp::body::content_length_limit(MAX_PAIR_BODY_BYTES))
        .and(warp::body::bytes())
        .and(auth)
        .and(capabilities)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_start_chat)
        .boxed();
    let history = warp::get()
        .and(warp::path!("api" / "history"))
        .and(warp::query::<HistoryQuery>())
        .and(auth)
        .and(capabilities)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_history);
    let recording = warp::get()
        .and(warp::path!("api" / "recordings" / String))
        .and(warp::header::optional::<String>("range"))
        .and(auth)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_recording);
    let push = warp::post()
        .and(warp::path!("api" / "devices" / "push"))
        .and(warp::body::content_length_limit(MAX_PAIR_BODY_BYTES))
        .and(warp::body::bytes())
        .and(auth)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_push);
    let action = warp::post()
        .and(warp::path!("api" / "chats" / String / String))
        .and(warp::body::content_length_limit(
            MAX_SOCKET_MESSAGE_BYTES as u64,
        ))
        .and(warp::body::bytes())
        .and(auth)
        .and(capabilities)
        .and(remote.clone())
        .and(with_state.clone())
        .and_then(handle_action);
    let socket = warp::path!("api" / "ws")
        .and(warp::ws())
        .and(remote)
        .and(with_state)
        .map(
            |ws: warp::ws::Ws, remote: Option<SocketAddr>, state: PhoneState| {
                let ip = client_ip(remote);
                ws.max_message_size(MAX_SOCKET_MESSAGE_BYTES)
                    .max_frame_size(MAX_SOCKET_MESSAGE_BYTES)
                    .on_upgrade(move |socket| phone_socket(state, socket, ip))
            },
        )
        .map(warp::reply::Reply::into_response);

    let pages = index
        .or(pair_page)
        .unify()
        .or(chat_page)
        .unify()
        .or(manifest)
        .unify()
        .or(icons)
        .unify()
        .boxed();
    pages
        .or(pair)
        .unify()
        .or(status)
        .unify()
        .or(chats)
        .unify()
        .or(options)
        .unify()
        .or(start_chat)
        .unify()
        .boxed()
        .or(history)
        .unify()
        .or(recording)
        .unify()
        .or(push)
        .unify()
        .or(action)
        .unify()
        .boxed()
        .or(socket)
        .unify()
}

/// Bind the phone server and run it on its own task. Returns the address
/// it listens on.
pub fn spawn(state: PhoneState, bind_addr: SocketAddr) -> Result<SocketAddr, String> {
    let (addr, server) = warp::serve(routes(state))
        .try_bind_ephemeral(bind_addr)
        .map_err(|err| format!("could not listen on {bind_addr}: {err}"))?;
    tokio::spawn(server);
    Ok(addr)
}

/// Owned by a desktop host; dropping stops the listener and every phone socket.
pub struct Server {
    pub address: SocketAddr,
    shutdown: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.task.abort();
    }
}
pub fn spawn_owned(state: PhoneState, bind_addr: SocketAddr) -> Result<Server, String> {
    let listener = std::net::TcpListener::bind(bind_addr)
        .map_err(|error| format!("could not listen on {bind_addr}: {error}"))?;
    spawn_owned_on_listener(state, listener)
}

/// The caller may finalize credentials after acquiring the port, before serving.
pub fn spawn_owned_on_listener(
    state: PhoneState,
    listener: std::net::TcpListener,
) -> Result<Server, String> {
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let shutdown = state.shutdown.clone();
    let service = warp::hyper::service::make_service_fn(
        move |connection: &warp::hyper::server::conn::AddrStream| {
            let remote = connection.remote_addr();
            let service = warp::service(routes_with_remote(
                state.clone(),
                warp::any().map(move || Some(remote)),
            ));
            async move { Ok::<_, Infallible>(service) }
        },
    );
    let server = warp::hyper::Server::from_tcp(listener)
        .map_err(|error| format!("could not listen on {address}: {error}"))?
        .executor(PhoneExecutor(shutdown.clone()))
        .serve(service);
    Ok(Server {
        address,
        shutdown,
        task: tokio::spawn(async move {
            if let Err(error) = server.await {
                eprintln!("[phone] HTTP server stopped: {error}");
            }
        }),
    })
}

#[derive(Clone)]
struct PhoneExecutor(tokio_util::sync::CancellationToken);
impl<F> warp::hyper::rt::Executor<F> for PhoneExecutor
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    fn execute(&self, future: F) {
        let shutdown = self.0.clone();
        tokio::spawn(async move {
            // Hyper otherwise detaches accepted HTTP keep-alive connections from
            // the listener, letting the old registry survive an ownership handoff.
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {},
                _ = future => {},
            }
        });
    }
}

async fn handle_push(
    body: warp::hyper::body::Bytes,
    authorization: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let result = (|| {
        let phone = state.authorize(authorization.as_deref(), client_ip(remote))?;
        let push: super::phones::PushRegistration = serde_json::from_slice(&body)
            .map_err(|_| ApiError::BadRequest("invalid push registration".into()))?;
        push.validate().map_err(ApiError::BadRequest)?;
        if !state
            .phones
            .register_push(&phone.id, push)
            .map_err(ApiError::Internal)?
        {
            return Err(ApiError::Unauthorized("this phone was revoked"));
        }
        Ok(json_response(StatusCode::OK, &json!({"ok": true})))
    })();
    Ok(result.unwrap_or_else(ApiError::into_response))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinueBody {
    target: super::agent_host::ContinueTarget,
}

async fn handle_action(
    chat_id: String,
    action: String,
    body: warp::hyper::body::Bytes,
    authorization: Option<String>,
    capabilities: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let result = (async {
        let phone = state.authorize(authorization.as_deref(), client_ip(remote))?;
        if action == "continue" {
            require_capability(&state, capabilities.as_deref(), super::agent_host::CONTINUE_CAPABILITY)?;
            let request: ContinueBody = serde_json::from_slice(&body)
                .map_err(|error| ApiError::BadRequest(format!("invalid chat continuation: {error}")))?;
            let continued = tokio::task::spawn_blocking(move || {
                if state.shutdown.is_cancelled() {
                    return Err(Box::new(tonic::Status::unauthenticated("Phone access stopped")));
                }
                state.host.continue_chat(&state.phones, &phone.id, &chat_id, request.target)
                    .map_err(Box::new)
            }).await.map_err(|error| ApiError::Internal(format!("continue chat: {error}")))?;
            return Ok(match continued {
                Ok(chat_id) => json_response(StatusCode::OK, &json!({"chat_id": chat_id})),
                Err(status) => status_response(*status),
            });
        }
        if action == "change_setting" {
            require_capability(&state, capabilities.as_deref(), SETTINGS_CAPABILITY)?;
            return change_setting(state, phone, chat_id, &body).await;
        }
        phone
            .scope
            .may_send_commands()
            .map_err(|s| ApiError::Forbidden(s.into()))?;
        if !matches!(action.as_str(), "send" | "answer") {
            return Err(ApiError::NotFound("unknown phone action".into()));
        }
        let mut command: Value = serde_json::from_slice(&body)
            .map_err(|_| ApiError::BadRequest("a command must be a JSON object".into()))?;
        let object = command
            .as_object_mut()
            .ok_or_else(|| ApiError::BadRequest("a command must be a JSON object".into()))?;
        if object.contains_key("permission_mode") {
            return Err(ApiError::BadRequest(
                "permission_mode is unavailable when opening an existing chat".into(),
            ));
        }
        let attachment = state
            .host
            .attach_for_command(&chat_id)
            .ok_or_else(|| ApiError::NotFound("chat is not running".into()))?;
        object.insert("type".into(), json!(action));
        if action == "send" {
            object.insert("id".into(), json!(uuid::Uuid::new_v4().to_string()));
        }
        let message = Message::text(command.to_string());
        let revoked = state.phones.revocation(&phone.id);
        let reply = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => return Err(ApiError::Conflict("Phone access stopped".into())),
            _ = revoked.cancelled() => return Err(ApiError::Unauthorized("this phone was revoked")),
            reply = act_device(&phone, &attachment.chat, &message, state.host.as_ref(), Some(&state.phones)) => reply,
        };
        match reply {
            None => Ok(json_response(StatusCode::OK, &json!({"ok": true}))),
            Some(frame) => {
                let message = frame["message"]
                    .as_str()
                    .unwrap_or("command failed")
                    .to_string();
                match frame["type"].as_str() {
                    Some("not_running") => Err(ApiError::NotFound("chat is not running".into())),
                    Some("refused") if action == "answer" => Err(ApiError::Conflict(message)),
                    Some("refused") => Err(ApiError::Forbidden(message)),
                    Some("invalid") => Err(ApiError::BadRequest(message)),
                    _ => Err(ApiError::Internal(message)),
                }
            }
        }
    })
    .await;
    Ok(result.unwrap_or_else(ApiError::into_response))
}

fn requested_capabilities(header: Option<&str>) -> impl Iterator<Item = &str> {
    header
        .into_iter()
        .flat_map(|header| header.split(',').map(str::trim))
}

fn require_capability(state: &PhoneState, header: Option<&str>, key: &str) -> Result<(), ApiError> {
    if state.host.capabilities().contains(&key)
        && requested_capabilities(header).any(|id| id == key)
    {
        Ok(())
    } else {
        Err(ApiError::NotFound("phone capability is unavailable".into()))
    }
}

/// warp hands over path segments still percent-encoded; a workspace id is a
/// catalog uid or, from older clients, a name, so clients encode spaces and
/// non-ASCII. Malformed escapes or non-UTF-8 bytes are a 400, never passed
/// through raw.
fn decode_path_segment(segment: &str) -> Result<String, ApiError> {
    let bytes = segment.as_bytes();
    let malformed = bytes.iter().enumerate().any(|(i, b)| {
        *b == b'%'
            && !matches!(bytes.get(i + 1..i + 3), Some([a, b]) if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
    });
    if malformed {
        return Err(ApiError::BadRequest(
            "invalid percent-encoding in path".into(),
        ));
    }
    percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| ApiError::BadRequest("path is not valid UTF-8".into()))
}

fn status_response(status: tonic::Status) -> Response<Body> {
    use tonic::Code;
    let code = match status.code() {
        Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        Code::PermissionDenied => StatusCode::FORBIDDEN,
        Code::InvalidArgument => StatusCode::BAD_REQUEST,
        Code::AlreadyExists => StatusCode::CONFLICT,
        Code::NotFound | Code::Unimplemented => StatusCode::NOT_FOUND,
        Code::Unknown | Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    json_response(code, &json!({"error":status.message()}))
}

async fn change_setting(
    state: PhoneState,
    phone: PhoneInfo,
    chat_id: String,
    body: &[u8],
) -> Result<Response<Body>, ApiError> {
    let request: settings::ChangeRequest = serde_json::from_slice(body)
        .map_err(|e| ApiError::BadRequest(format!("invalid setting request: {e}")))?;
    let request_id = request.request_id.to_string();
    let pending = tokio::task::spawn_blocking(move || {
        let phone = state
            .phones
            .get(&phone.id)
            .ok_or_else(|| "this phone was revoked".to_owned())?;
        let chat = state
            .host
            .running_chat(&chat_id)
            .ok_or_else(|| "chat is not running".to_owned())?;
        let change = request.change();
        phone.scope.may_send_commands()?;
        if let crate::chat::types::SettingChange::Mode(mode) = &change {
            settings::admit_mode(&phone, mode, mode == "auto" && state.host.allow_auto_mode())?;
        }
        if state.shutdown.is_cancelled() || state.phones.get(&phone.id).is_none() {
            return Err("this phone can no longer act".into());
        }
        chat.change_setting(change).inspect_err(|e| {
            eprintln!("[phone] change setting on {chat_id}: {e}");
        })
    })
    .await
    .map_err(|e| ApiError::Internal(format!("dispatch setting: {e}")))?;
    use crate::chat::types::DeliveryOutcome;
    let (status, reason) = match pending {
        Err(reason) => ("refused", Some(reason)),
        Ok(reply) => match tokio::time::timeout(Duration::from_secs(10), reply).await {
            Ok(Ok(DeliveryOutcome::Written)) => ("applied", None),
            Ok(Ok(DeliveryOutcome::Rejected(reason))) => ("refused", Some(reason)),
            Ok(Ok(DeliveryOutcome::Uncertain(reason))) => ("uncertain", Some(reason)),
            _ => (
                "uncertain",
                Some("Claude has not confirmed this change".into()),
            ),
        },
    };
    Ok(json_response(
        StatusCode::OK,
        &json!({"request_id":request_id, "status":status, "reason":reason}),
    ))
}

async fn settings_frame(
    state: &PhoneState,
    phone: &PhoneInfo,
    snapshot: Arc<super::claude_chats::ChatSettings>,
) -> Result<Value, String> {
    let phone = phone.clone();
    let host = state.host.clone();
    tokio::task::spawn_blocking(move || snapshot.phone_view(&phone, host.allow_auto_mode()))
        .await
        .map_err(|err| format!("read phone setting options: {err}"))
}

async fn handle_launch_options(
    workspace: String,
    authorization: Option<String>,
    capabilities: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let result = async {
        let phone = state.authorize(authorization.as_deref(), client_ip(remote))?;
        require_capability(&state, capabilities.as_deref(), START_CAPABILITY)?;
        let workspace = decode_path_segment(&workspace)?;
        let options = tokio::task::spawn_blocking(move || {
            state
                .host
                .launch_options(&phone, &workspace)
                .map_err(Box::new)
        })
        .await
        .map_err(|e| ApiError::Internal(format!("load launch options: {e}")))?;
        Ok(match options {
            Ok(value) => json_response(StatusCode::OK, &value),
            Err(status) => status_response(*status),
        })
    }
    .await;
    Ok(result.unwrap_or_else(ApiError::into_response))
}

async fn handle_start_chat(
    workspace: String,
    body: warp::hyper::body::Bytes,
    authorization: Option<String>,
    capabilities: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let result = async {
        let phone = state.authorize(authorization.as_deref(), client_ip(remote))?;
        require_capability(&state, capabilities.as_deref(), START_CAPABILITY)?;
        let workspace = decode_path_segment(&workspace)?;
        let request = serde_json::from_slice(&body)
            .map_err(|e| ApiError::BadRequest(format!("invalid chat start: {e}")))?;
        let receipt = tokio::task::spawn_blocking(move || {
            if state.shutdown.is_cancelled() {
                return Err(Box::new(tonic::Status::unauthenticated(
                    "Phone access stopped",
                )));
            }
            state
                .host
                .start_chat(&state.phones, &phone.id, &workspace, request)
                .map_err(Box::new)
        })
        .await
        .map_err(|e| ApiError::Internal(format!("start chat: {e}")))?;
        Ok(match receipt {
            Ok(receipt) => json_response(StatusCode::OK, &json!(receipt)),
            Err(status) => status_response(*status),
        })
    }
    .await;
    Ok(result.unwrap_or_else(ApiError::into_response))
}

#[derive(Deserialize)]
struct PairBody {
    code: String,
}

async fn handle_pair(
    body: warp::hyper::body::Bytes,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let ip = client_ip(remote);
    if let Err(wait) = state.throttled(ip) {
        return Ok(ApiError::Throttled(wait).into_response());
    }
    let Ok(body) = serde_json::from_slice::<PairBody>(&body) else {
        return Ok(ApiError::BadRequest("expected {\"code\": \"...\"}".into()).into_response());
    };
    match state.phones.redeem(body.code.trim()) {
        Ok(paired) => {
            state.succeeded(ip);
            eprintln!(
                "[phone] {ip}: paired phone {:?} ({}, {})",
                paired.phone.name,
                paired.phone.id,
                paired.phone.scope.label()
            );
            Ok(json_response(
                StatusCode::OK,
                &json!({
                    "token": paired.token,
                    "phone": phone_json(&paired.phone),
                    "protocol": 1,
                "agent": state.agent_name,
                }),
            ))
        }
        Err(PairError::InvalidCode) => {
            eprintln!("[phone] {ip}: a pairing attempt named no valid code");
            state.failed(ip);
            Ok(ApiError::Unauthorized(
                "this pairing code is not valid; it may have been used or expired",
            )
            .into_response())
        }
        Err(PairError::Storage(err)) => {
            eprintln!("[phone] {ip}: a pairing could not be saved: {err}");
            Ok(
                ApiError::Internal(format!("the agent could not save the pairing: {err}"))
                    .into_response(),
            )
        }
    }
}

fn phone_json(phone: &PhoneInfo) -> Value {
    json!({
        "id": phone.id,
        "name": phone.name,
        "scope": phone.scope.label(),
    })
}

fn activity_label(activity: ChatActivity) -> &'static str {
    match activity {
        ChatActivity::Idle => "idle",
        ChatActivity::TurnRunning => "turn_running",
        ChatActivity::AwaitingInput => "awaiting_input",
    }
}

fn unix_secs(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn handle_status(
    authorization: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let result = state
        .authorize(authorization.as_deref(), client_ip(remote))
        .map(|_| json_response(StatusCode::OK, &json!({"ready": true, "reason": "ready"})));
    Ok(result.unwrap_or_else(ApiError::into_response))
}

async fn handle_chats(
    authorization: Option<String>,
    capabilities: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let ip = client_ip(remote);
    let phone = match state.authorize(authorization.as_deref(), ip) {
        Ok(phone) => phone,
        Err(err) => return Ok(err.into_response()),
    };
    let host = state.host.clone();
    let listing = tokio::task::spawn_blocking(move || host.listing()).await;
    match listing {
        Ok(Ok(mut listing)) => {
            let negotiated: Vec<_> = state
                .host
                .capabilities()
                .iter()
                .copied()
                .filter(|capability| {
                    requested_capabilities(capabilities.as_deref())
                        .any(|asked| asked == *capability)
                })
                .collect();
            if capabilities.is_some() && !state.host.capabilities().is_empty() {
                listing["capabilities"] = json!(negotiated);
            }
            listing["protocol"] = json!(1);
            listing["agent"] = json!(state.agent_name);
            listing["phone"] = phone_json(&phone);
            Ok(json_response(StatusCode::OK, &listing))
        }
        Ok(Err(err)) => Ok(ApiError::Internal(err).into_response()),
        Err(err) => {
            eprintln!("[phone] {}: the chat listing failed: {err}", phone.id);
            Ok(ApiError::Internal(format!("the chat listing failed: {err}")).into_response())
        }
    }
}

/// The running chats (newest activity first) with titles and repos from the
/// chats index, and the most recent Claude conversations. Blocking.
pub fn chats_listing(
    running: Vec<super::claude_chats::ChatInfo>,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let index =
        crate::find::shared_local_index(&dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
            .refresh()?
            .entries
            .as_ref()
            .clone();
    Ok(chats_listing_from_index(running, &index))
}

/// Project a host-authorized index, without broadening its history scope.
pub fn chats_listing_from_index(
    running: Vec<super::claude_chats::ChatInfo>,
    index: &[crate::chats::ChatIndexEntry],
) -> (Vec<Value>, Vec<Value>) {
    chats_listing_with_repo(running, index, repo_name_for)
}

pub(super) fn chats_listing_with_repo(
    running: Vec<super::claude_chats::ChatInfo>,
    index: &[crate::chats::ChatIndexEntry],
    repo_name: impl Fn(&std::path::Path) -> String,
) -> (Vec<Value>, Vec<Value>) {
    let by_session = |session: &str| index.iter().find(|entry| entry.id == session);
    let mut running_rows: Vec<(u64, Value)> = running
        .into_iter()
        .map(|chat| {
            let session = chat.phone_claude_session_id();
            let entry = session.and_then(by_session);
            let repo = match entry {
                Some(entry) => entry.group_name(),
                None => repo_name(std::path::Path::new(&chat.cwd)),
            };
            let row = json!({
                "backend": if chat.is_acp { "acp" } else { "claude" },
                "chat_id": chat.chat_id,
                "claude_session_id": session,
                "state": activity_label(chat.activity),
                "cwd": chat.cwd,
                "repo": repo,
                "title": entry.map(|entry| entry.title.clone()),
                "created_unix_secs": chat.created_unix_secs,
                "last_activity_unix_secs": chat.last_activity_unix_secs,
                "attached_clients": chat.attached_clients,
            });
            (chat.last_activity_unix_secs, row)
        })
        .collect();
    running_rows.sort_by_key(|(last, _)| std::cmp::Reverse(*last));
    let running_ids: Vec<Option<(String, String)>> = running_rows
        .iter()
        .map(|(_, row)| {
            Some((
                row["claude_session_id"].as_str()?.to_string(),
                row["chat_id"].as_str()?.to_string(),
            ))
        })
        .collect();
    let recent = index
        .iter()
        .filter(|entry| entry.backend == crate::chats::ChatBackend::Claude)
        .take(RECENT_CHATS)
        .map(|entry| {
            let running_chat = running_ids
                .iter()
                .flatten()
                .find(|(session, _)| *session == entry.id)
                .map(|(_, chat)| chat.clone());
            json!({
                "backend": "claude",
                "session_id": entry.id,
                "title": entry.title,
                "cwd": entry.cwd.to_string_lossy(),
                "repo": entry.group_name(),
                "branch": entry.branch,
                "mtime_unix_secs": unix_secs(entry.mtime),
                "running_chat_id": running_chat,
            })
        })
        .collect();
    (
        running_rows.into_iter().map(|(_, row)| row).collect(),
        recent,
    )
}

/// The repo a cwd belongs to (its main checkout's name), or the cwd's own
/// name when it is not in one.
fn repo_name_for(cwd: &std::path::Path) -> String {
    let root = crate::find::resolve_repo_root(cwd).map(|(root, _)| root);
    let named = root.as_deref().unwrap_or(cwd);
    named
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| named.to_string_lossy().into_owned())
}

#[derive(Deserialize)]
struct HistoryQuery {
    session: String,
    before: Option<String>,
}

/// A Claude session id names a transcript file: plain characters only.
fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A single byte range, including open-ended and suffix ranges. Invalid or
/// multipart ranges are refused rather than sending an ambiguous partial file.
fn recording_range(range: &str, len: u64) -> Option<(u64, u64)> {
    let (start, end) = range.strip_prefix("bytes=")?.split_once('-')?;
    if len == 0 {
        return None;
    }
    if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        return (suffix > 0).then(|| (len.saturating_sub(suffix), len - 1));
    }
    let start: u64 = start.parse().ok()?;
    let end: u64 = if end.is_empty() {
        len - 1
    } else {
        end.parse().ok()?
    };
    (start < len && start <= end).then(|| (start, end.min(len - 1)))
}
async fn handle_recording(
    id: String,
    range: Option<String>,
    authorization: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    if let Err(err) = state.authorize(authorization.as_deref(), client_ip(remote)) {
        return Ok(err.into_response());
    }
    if !crate::chat::transcript_model::recording::valid_id(&id) {
        return Ok(ApiError::BadRequest("invalid recording id".into()).into_response());
    }
    let Some(dir) = state.host.recordings_dir() else {
        return Ok(ApiError::NotFound("recording not found".into()).into_response());
    };
    let result = async {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let root = tokio::fs::canonicalize(&dir).await?;
        let path = tokio::fs::canonicalize(dir.join(format!("{id}.mp4"))).await?;
        if path.parent() != Some(root.as_path()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "recording outside host directory",
            ));
        }
        let mut file = tokio::fs::File::open(path).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let len = metadata.len();
        let selected = range.as_deref().map(|range| recording_range(range, len));
        if selected == Some(None) {
            return Ok(Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::empty())
                .unwrap());
        }
        let (start, count) = selected
            .flatten()
            .map_or((0, len), |(start, end)| (start, end - start + 1));
        file.seek(std::io::SeekFrom::Start(start)).await?;
        let stream = futures_util::stream::try_unfold(file.take(count), |mut reader| async move {
            let mut buffer = vec![0; 64 * 1024];
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            buffer.truncate(n);
            Ok(Some((buffer, reader)))
        });
        let mut response = Response::builder()
            .status(if range.is_some() {
                StatusCode::PARTIAL_CONTENT
            } else {
                StatusCode::OK
            })
            .header(header::CONTENT_TYPE, "video/mp4")
            .header(header::CONTENT_LENGTH, count)
            .header(header::ACCEPT_RANGES, "bytes");
        if range.is_some() {
            response = response.header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{len}", start + count - 1),
            );
        }
        Ok(response.body(Body::wrap_stream(stream)).unwrap())
    }
    .await;
    Ok(secure(match result {
        Ok(response) => response,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            ApiError::NotFound("recording not found".into()).into_response()
        }
        Err(err) => {
            eprintln!("[phone] read recording {id}: {err}");
            ApiError::Internal("could not read recording".into()).into_response()
        }
    }))
}

async fn handle_history(
    query: HistoryQuery,
    authorization: Option<String>,
    capabilities: Option<String>,
    remote: Option<SocketAddr>,
    state: PhoneState,
) -> Result<Response<Body>, Infallible> {
    let ip = client_ip(remote);
    let phone = match state.authorize(authorization.as_deref(), ip) {
        Ok(phone) => phone,
        Err(err) => return Ok(err.into_response()),
    };
    if !valid_session_id(&query.session) {
        return Ok(ApiError::BadRequest("invalid session id".into()).into_response());
    }
    let session = query.session.clone();
    let host = state.host.clone();
    let paged = host.capabilities().contains(&PAGES_CAPABILITY)
        && requested_capabilities(capabilities.as_deref()).any(|id| id == PAGES_CAPABILITY);
    if query.before.is_some() && !paged {
        return Ok(ApiError::BadRequest("history paging is unavailable".into()).into_response());
    }
    if paged {
        let result = tokio::task::spawn_blocking(move || {
            match host.history_page(&session, query.before.as_deref()) {
                Ok(Some(page)) => {
                    let mut value = json!(page);
                    value["session_id"] = json!(session);
                    Ok(json_response(StatusCode::OK, &value))
                }
                Ok(None) if query.before.is_some() => Err(HistoryPageError::Changed),
                Ok(None) => Ok(ApiError::NotFound(format!(
                    "no transcript for Claude session {session}"
                ))
                .into_response()),
                Err(error) => Err(error),
            }
        })
        .await;
        return Ok(match result {
            Ok(Ok(response)) => response,
            Ok(Err(HistoryPageError::Changed)) => {
                json_response(StatusCode::CONFLICT, &json!({"error":"history_changed"}))
            }
            Ok(Err(HistoryPageError::Read(error))) => ApiError::Internal(error).into_response(),
            Err(error) => {
                ApiError::Internal(format!("history task failed: {error}")).into_response()
            }
        });
    }
    let loaded = tokio::task::spawn_blocking(move || host.history(&session)).await;
    match loaded {
        Ok(Ok(Some(events))) => Ok(json_response(
            StatusCode::OK,
            &json!({ "session_id": query.session, "events": events }),
        )),
        Ok(Ok(None)) => Ok(ApiError::NotFound(format!(
            "no transcript for Claude session {}",
            query.session
        ))
        .into_response()),
        Ok(Err(err)) => {
            eprintln!(
                "[phone] {}: history of {} failed: {err}",
                phone.id, query.session
            );
            Ok(ApiError::Internal(err).into_response())
        }
        Err(err) => {
            eprintln!(
                "[phone] {}: history task for {} failed: {err}",
                phone.id, query.session
            );
            Ok(ApiError::Internal(format!("history task failed: {err}")).into_response())
        }
    }
}

/// A Claude session's transcript as chat page payloads; `None` when this
/// machine has no transcript for it. Blocking.
pub fn history_events(session_id: &str) -> Result<Option<Vec<Value>>, String> {
    if !valid_session_id(session_id) {
        return Err("invalid session id".into());
    }
    let projects = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".claude/projects");
    let path = std::fs::read_dir(projects)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(format!("{session_id}.jsonl")))
        .find(|path| path.is_file());
    let Some(path) = path else {
        return Ok(None);
    };
    history_events_from_path(&path).map(Some)
}

pub(super) fn history_events_from_path(path: &std::path::Path) -> Result<Vec<Value>, String> {
    let entries = crate::chat::history::load_claude_history(path)
        .map_err(|err| format!("could not read transcript {}: {err}", path.display()))?;
    Ok(crate::chat::history::history_payloads(entries))
}

/// The absolute wire-event offset lets the phone keep row identity across prepends.
#[derive(Default, serde::Serialize)]
pub struct HistoryPage {
    events: Vec<Value>,
    start: usize,
    before: Option<String>,
}

#[derive(Debug)]
pub enum HistoryPageError {
    Read(String),
    Changed,
}

pub(super) fn history_page_from_path(
    path: &std::path::Path,
    session: &str,
    before: Option<&str>,
) -> Result<HistoryPage, HistoryPageError> {
    use crate::chat::history::{history_payloads, parse_claude_transcript_with_boundaries};
    let text = std::fs::read_to_string(path).map_err(|error| {
        if before.is_some() && error.kind() == std::io::ErrorKind::NotFound {
            HistoryPageError::Changed
        } else {
            HistoryPageError::Read(format!(
                "could not read transcript {}: {error}",
                path.display()
            ))
        }
    })?;
    let mut boundaries = vec![0];
    let entries = parse_claude_transcript_with_boundaries(&text, |at| {
        if at > *boundaries.last().unwrap() {
            boundaries.push(at);
        }
    });
    // Convert complete turns so expansion (such as subagent timestamps) counts
    // toward both the cursor offset and the page size.
    let mut turns = Vec::with_capacity(boundaries.len());
    let mut entries = entries.into_iter();
    let mut events = Vec::new();
    for (index, &start) in boundaries.iter().enumerate() {
        turns.push(events.len());
        let end = boundaries
            .get(index + 1)
            .copied()
            .unwrap_or(start + entries.len());
        events.extend(history_payloads(
            entries.by_ref().take(end - start).collect(),
        ));
    }
    let (end, source) = match before {
        None => (events.len(), text.as_bytes()),
        Some(cursor) => {
            let mut fields = cursor.split('.');
            let at = fields
                .next()
                .and_then(|index| index.parse::<usize>().ok())
                .filter(|at| *at > 0 && *at < events.len() && turns.binary_search(at).is_ok())
                .ok_or(HistoryPageError::Changed)?;
            let source = fields
                .next()
                .and_then(|length| length.parse::<usize>().ok())
                .and_then(|length| text.as_bytes().get(..length))
                .ok_or(HistoryPageError::Changed)?;
            if history_cursor(session, &events[at], at, source) != cursor {
                return Err(HistoryPageError::Changed);
            }
            (at, source)
        }
    };

    const MAX_EVENTS: usize = 400;
    const MAX_BYTES: usize = 1_000_000;
    let mut start = end;
    let mut bytes = 2; // JSON array brackets
    for turn in turns.into_iter().rev().filter(|turn| *turn < end) {
        let total = bytes
            + events[turn..start]
                .iter()
                .map(|event| event.to_string().len() + 1)
                .sum::<usize>();
        if start != end && (end - turn > MAX_EVENTS || total > MAX_BYTES) {
            break;
        }
        start = turn;
        bytes = total;
    }
    let before = (start > 0).then(|| history_cursor(session, &events[start], start, source));
    events.truncate(end);
    Ok(HistoryPage {
        events: events.split_off(start),
        start,
        before,
    })
}

fn history_cursor(session: &str, event: &Value, boundary: usize, source: &[u8]) -> String {
    use ring::digest::{Context, SHA256};
    use std::fmt::Write;
    let mut digest = Context::new(&SHA256);
    digest.update(session.as_bytes());
    digest.update(b"\n");
    digest.update(event.to_string().as_bytes());
    digest.update(b"\n");
    // The source prefix also detects replacements after the boundary.
    // Hash the original bytes so appended records and synthetic EOF events
    // cannot invalidate cursors into the earlier turns.
    digest.update(source);
    let mut cursor = format!("{boundary}.{}.", source.len());
    for byte in digest.finish().as_ref() {
        write!(cursor, "{byte:02x}").expect("writing to a String");
    }
    cursor
}

/// A socket's first message.
#[derive(Deserialize)]
struct SocketHello {
    #[serde(rename = "type")]
    kind: String,
    token: String,
    chat_id: String,
    /// The last seq this page saw of the chat (a reconnect).
    #[serde(default)]
    after_seq: Option<u64>,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    permission_mode: Option<String>,
}

type SocketSink = futures_util::stream::SplitSink<WebSocket, Message>;

async fn send_json(sink: &mut SocketSink, value: Value) -> Result<(), ()> {
    send(sink, Message::text(value.to_string())).await
}

/// Send one message; `Err` when the phone is gone.
async fn send(sink: &mut SocketSink, message: Message) -> Result<(), ()> {
    sink.send(message).await.map_err(|_| ())
}

async fn close_with(sink: &mut SocketSink, notice: Value, code: u16, reason: &'static str) {
    let _ = send_json(sink, notice).await;
    let _ = sink.send(Message::close_with(code, reason)).await;
    let _ = sink.close().await;
}

/// One relayed event as the page receives it: the seq, and the payload
/// `__appendEvent` takes. Built around the event's stored JSON so nothing
/// is decoded again.
fn event_frame(event: &SeqEvent, redelivered: bool) -> String {
    format!(
        r#"{{"type":"event","seq":{},"redelivered":{},"event":{{"kind":"harness","event":{}}}}}"#,
        event.seq,
        redelivered,
        event.phone_json.as_deref().unwrap_or(&event.json)
    )
}

/// A phone viewing a running chat: hello (token, chat, last seq seen),
/// then `opened`, the history when the page has none to continue from,
/// the redelivered standing events, any replay, and live events, until
/// the chat exits, the phone goes, or the phone is revoked.
async fn phone_socket(state: PhoneState, socket: WebSocket, ip: IpAddr) {
    let shutdown = state.shutdown.clone();
    // Warp detaches upgrades from the HTTP executor. Guard the entire lifecycle,
    // including hello, history/replay and pending sends, and drop without a notice.
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => {},
        _ = serve_phone_socket(state, socket, ip) => {},
    }
}

async fn serve_phone_socket(state: PhoneState, socket: WebSocket, ip: IpAddr) {
    let (mut sink, mut stream) = socket.split();

    let hello = match tokio::time::timeout(HELLO_TIMEOUT, stream.next()).await {
        Ok(Some(Ok(message))) if message.is_text() => {
            serde_json::from_slice::<SocketHello>(message.as_bytes()).ok()
        }
        Ok(Some(Ok(_))) | Ok(Some(Err(_))) | Ok(None) => None,
        Err(_) => {
            eprintln!("[phone] {ip}: a socket sent no hello within {HELLO_TIMEOUT:?}");
            None
        }
    };
    let Some(hello) = hello.filter(|hello| hello.kind == "hello") else {
        return close_with(
            &mut sink,
            json!({"type": "error", "message": "expected a hello first"}),
            CLOSE_UNAUTHORIZED,
            "no hello",
        )
        .await;
    };
    if let Err(wait) = state.throttled(ip) {
        return close_with(
            &mut sink,
            json!({"type": "error", "message": format!("too many failed attempts; try again in {}s", wait.as_secs().max(1))}),
            CLOSE_THROTTLED,
            "throttled",
        )
        .await;
    }
    let Some(phone) = state.check_token(&hello.token, ip) else {
        return close_with(
            &mut sink,
            json!({"type": "unauthorized", "message": "this phone is not paired (or was revoked)"}),
            CLOSE_UNAUTHORIZED,
            "unauthorized",
        )
        .await;
    };
    let revoked = state.phones.revocation(&phone.id);
    let who = format!("{} ({})", phone.name, phone.id);

    let attachment = if hello.permission_mode.is_none() && valid_session_id(&hello.chat_id) {
        state.host.attach(&hello.chat_id, hello.after_seq)
    } else {
        None
    };
    let Some(mut attachment) = attachment else {
        return close_with(
            &mut sink,
            json!({"type": "not_running", "chat_id": hello.chat_id}),
            CLOSE_NOT_RUNNING,
            "not running",
        )
        .await;
    };
    let chat_id = attachment.opened.chat_id.clone();
    eprintln!(
        "[phone] {who}: viewing chat {chat_id} from {ip} (after seq {:?})",
        hello.after_seq
    );

    match relay(
        &mut sink,
        &mut stream,
        &mut attachment,
        &revoked,
        &phone,
        &hello,
        &state,
    )
    .await
    {
        Ok(Ended::NotRunning) => {
            close_with(
                &mut sink,
                json!({"type": "not_running", "chat_id": chat_id}),
                CLOSE_NOT_RUNNING,
                "not running",
            )
            .await;
        }
        Ok(Ended::Exited) => {
            let _ = send_json(&mut sink, json!({"type": "exited"})).await;
            let _ = sink.send(Message::close_with(1000u16, "chat exited")).await;
            eprintln!("[phone] {who}: chat {chat_id} exited; socket closed");
        }
        Ok(Ended::Revoked) => {
            close_with(
                &mut sink,
                json!({"type": "revoked"}),
                CLOSE_REVOKED,
                "revoked",
            )
            .await;
            eprintln!("[phone] {who}: revoked; closed its socket on chat {chat_id}");
        }
        Ok(Ended::Gap) => {
            close_with(&mut sink, json!({"type": "gap"}), CLOSE_GAP, "gap").await;
            eprintln!(
                "[phone] {who}: fell behind chat {chat_id}'s buffer; closed so it reattaches"
            );
        }
        Ok(Ended::PhoneLeft) => {
            eprintln!("[phone] {who}: stopped viewing chat {chat_id}");
        }
        Err(why) => eprintln!("[phone] {who}: chat {chat_id}: {why}; detaching"),
    }
}

enum Ended {
    NotRunning,
    Exited,
    Revoked,
    Gap,
    PhoneLeft,
}

async fn relay(
    sink: &mut SocketSink,
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
    attachment: &mut ChatAttachment,
    revoked: &tokio_util::sync::CancellationToken,
    phone: &PhoneInfo,
    hello: &SocketHello,
    state: &PhoneState,
) -> Result<Ended, String> {
    let gone = |_| "the phone went away".to_string();
    let opened = attachment.opened.clone();
    if !state.host.chat_available(&attachment.chat) {
        return Ok(Ended::NotRunning);
    }
    let settings_enabled = state.host.capabilities().contains(&SETTINGS_CAPABILITY)
        && hello
            .capabilities
            .iter()
            .any(|capability| capability == SETTINGS_CAPABILITY);
    let ready_enabled = state.host.capabilities().contains(&READY_CAPABILITY)
        && hello.capabilities.iter().any(|id| id == READY_CAPABILITY);
    let pages_enabled = !attachment.chat.is_acp()
        && state.host.capabilities().contains(&PAGES_CAPABILITY)
        && hello.capabilities.iter().any(|id| id == PAGES_CAPABILITY);
    let mut frame = json!({
        "type": "opened",
        "protocol": 1,
        "chat_id": opened.chat_id,
        "claude_session_id": opened.claude_session_id,
        "head_seq": opened.head_seq,
        "gap": opened.gap,
        "scope": phone.scope.label(),
    });
    let mut capabilities = Vec::new();
    if ready_enabled {
        capabilities.push(READY_CAPABILITY);
        frame["runtime"] = json!(attachment.chat.run_id());
    }
    if pages_enabled {
        capabilities.push(PAGES_CAPABILITY);
    }
    if !capabilities.is_empty() {
        frame["capabilities"] = json!(capabilities);
    }
    if settings_enabled {
        if let Some(snapshot) = attachment.settings.as_ref() {
            frame["settings"] = settings_frame(state, phone, snapshot.clone()).await?;
        }
    }
    send_json(sink, frame).await.map_err(gone)?;

    // A page with nothing to continue from (a first view, or a gap) gets
    // the history; live events follow it.
    if (hello.after_seq.is_none() || opened.gap) && pages_enabled {
        let host = state.host.clone();
        let session = opened.claude_session_id.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let page = match session {
                Some(session) => host.history_page(&session, None)?.unwrap_or_default(),
                None => HistoryPage::default(),
            };
            let mut frame = json!(page);
            frame["type"] = json!("history");
            Ok::<_, HistoryPageError>(frame.to_string())
        })
        .await;
        if !state.host.chat_available(&attachment.chat) {
            return Ok(Ended::NotRunning);
        }
        match loaded {
            Ok(Ok(frame)) => send(sink, Message::text(frame)).await.map_err(gone)?,
            error => {
                send_json(
                    sink,
                    json!({"type":"error", "message":"Could not load chat history"}),
                )
                .await
                .map_err(gone)?;
                return Err(format!("paged history unavailable: {error:?}"));
            }
        }
    } else if hello.after_seq.is_none() || opened.gap {
        let history_host = state.host.clone();
        let events = if attachment.chat.is_acp() {
            let buffered = std::mem::take(&mut attachment.replay);
            tokio::task::spawn_blocking(move || acp_phone_history(buffered))
                .await
                .map_err(|error| format!("project ACP phone history: {error}"))
                .and_then(|result| result)
        } else if let Some(history) = attachment.history.take() {
            Ok(history)
        } else {
            match opened.claude_session_id.clone() {
                Some(session) => {
                    tokio::task::spawn_blocking(move || history_host.history(&session))
                        .await
                        .map_err(|error| format!("history task failed: {error}"))
                        .and_then(|result| result)
                        .map(Option::unwrap_or_default)
                }
                None => Ok(Vec::new()),
            }
        };
        if !state.host.chat_available(&attachment.chat) {
            return Ok(Ended::NotRunning);
        }
        let events = match events {
            Ok(events) => events,
            Err(error) if ready_enabled => {
                send_json(
                    sink,
                    json!({"type":"error", "message":"Could not load chat history"}),
                )
                .await
                .map_err(gone)?;
                return Err(error);
            }
            Err(error) if attachment.chat.is_acp() => return Err(error),
            Err(error) => {
                eprintln!(
                    "[phone] {}: chat {}: history unavailable: {error}",
                    phone.id, opened.chat_id
                );
                Vec::new()
            }
        };
        send_json(sink, json!({"type": "history", "events": events}))
            .await
            .map_err(gone)?;
    }

    for event in std::mem::take(&mut attachment.redelivered) {
        if !state.host.chat_available(&attachment.chat) {
            return Ok(Ended::NotRunning);
        }
        send(sink, Message::text(event_frame(&event, true)))
            .await
            .map_err(gone)?;
    }
    if ready_enabled {
        send_json(sink, json!({"type":"ready"}))
            .await
            .map_err(gone)?;
    }
    let mut position = 0;
    for event in std::mem::take(&mut attachment.replay) {
        if !state.host.chat_available(&attachment.chat) {
            return Ok(Ended::NotRunning);
        }
        position = event.seq;
        send(sink, Message::text(event_frame(&event, false)))
            .await
            .map_err(gone)?;
        if event.exited {
            return Ok(Ended::Exited);
        }
    }
    position = position.max(attachment.position);

    let mut ping = tokio::time::interval(SOCKET_PING_INTERVAL);
    ping.tick().await;
    loop {
        tokio::select! {
            _ = revoked.cancelled() => return Ok(Ended::Revoked),
            _ = ping.tick() => {
                if !state.host.chat_available(&attachment.chat) {
                    return Ok(Ended::NotRunning);
                }
                send(sink, Message::ping(Vec::new())).await.map_err(gone)?;
            }
            incoming = stream.next() => {
                let message = match incoming {
                    None => return Ok(Ended::PhoneLeft),
                    Some(Err(err)) => return Err(format!("socket failed ({err})")),
                    Some(Ok(message)) => message,
                };
                if message.is_close() {
                    return Ok(Ended::PhoneLeft);
                }
                if !state.host.chat_available(&attachment.chat) {
                    return Ok(Ended::NotRunning);
                }
                if message.is_ping() || message.is_pong() {
                    continue;
                }
                // Anything else is an attempt to act on the chat.
                let reply = tokio::select! {
                    biased;
                    _ = revoked.cancelled() => return Ok(Ended::Revoked),
                    reply = act_device(phone, &attachment.chat, &message, state.host.as_ref(), Some(&state.phones)) => reply,
                };
                if let Some(reply) = reply { send_json(sink, reply).await.map_err(gone)?; }
            }
            live = attachment.live.recv() => {
                if !state.host.chat_available(&attachment.chat) {
                    return Ok(Ended::NotRunning);
                }
                let events = match live {
                    Ok(event) => vec![event],
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        match attachment.chat.events_after(position) {
                            Ok(events) => events,
                            Err(Gap) => return Ok(Ended::Gap),
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Ok(Ended::Exited);
                    }
                };
                for event in events {
                    if event.seq <= position {
                        continue;
                    }
                    if !state.host.chat_available(&attachment.chat) {
                        return Ok(Ended::NotRunning);
                    }
                    position = event.seq;
                    send(sink, Message::text(event_frame(&event, false)))
                        .await
                        .map_err(gone)?;
                    if settings_enabled {
                        if let Some(snapshot) = &event.settings {
                            let settings = settings_frame(state, phone, snapshot.clone()).await?;
                            send_json(sink, json!({"type":"settings","seq":event.seq,"settings":settings})).await.map_err(gone)?;
                        }
                    }
                    if event.exited {
                        return Ok(Ended::Exited);
                    }
                }
            }
        }
    }
}

fn acp_phone_history(buffered: Vec<SeqEvent>) -> Result<Vec<Value>, String> {
    use crate::chat::{state::AgentEvent, types::HarnessEvent};
    use crate::harness::transcript::TranscriptEntry;

    let mut history = Vec::with_capacity(buffered.len());
    for event in buffered {
        let json = event.phone_json.as_deref().unwrap_or(&event.json);
        let event = serde_json::from_str::<HarnessEvent>(json)
            .map_err(|error| format!("decode ACP phone history: {error}"))?;
        match event {
            HarnessEvent::HistoryReplayed { entries } => {
                history.clear();
                history.extend(entries.into_iter().filter_map(|entry| match entry {
                    TranscriptEntry::UserPrompt(text) => {
                        Some(crate::chat::history::user_prompt_payload(&text))
                    }
                    TranscriptEntry::Harness(event) => history_payload(&AgentEvent::Harness(event)),
                }));
            }
            event => history.extend(history_payload(&AgentEvent::Harness(event))),
        }
    }
    Ok(history)
}

/// The commands an act-scope phone may send on its socket.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PhoneCommand {
    /// A user message. `id` (a UUID the page makes) becomes the message's
    /// `UserPrompt::id`, so the page knows its own echo.
    Send { id: String, text: String },
    /// An answer to a runtime request, in the chat page's own
    /// `RuntimeDecision` shape.
    Answer {
        request_id: String,
        decision: RuntimeDecision,
    },
    /// Stop the running turn (not the chat).
    Interrupt,
}

impl PhoneCommand {
    fn kind(&self) -> &'static str {
        match self {
            Self::Send { .. } => "send",
            Self::Answer { .. } => "answer",
            Self::Interrupt => "interrupt",
        }
    }
}

/// Why a phone's message did not reach Claude, as the frame the phone
/// gets: `refused` (not allowed), `invalid` (malformed or too large) or
/// `failed` (allowed, but the chat could not take it). Carries the
/// message's `id` or `request_id` when it had one.
fn rejection(kind: &str, message: impl Into<String>, about: Option<(&str, &str)>) -> Value {
    let mut frame = json!({"type": kind, "message": message.into()});
    if let Some((key, value)) = about {
        frame[key] = json!(value);
    }
    frame
}

/// Read and check one message from a phone: the command it asks for, or
/// the frame that turns it down. Never panics on any input.
fn phone_command(phone: &PhoneInfo, chat: &Chat, message: &Message) -> Result<PhoneCommand, Value> {
    if let Err(refusal) = phone.scope.may_send_commands() {
        return Err(rejection("refused", refusal, None));
    }
    let Ok(text) = message.to_str() else {
        return Err(rejection(
            "invalid",
            "commands are JSON text messages",
            None,
        ));
    };
    let value: Value = serde_json::from_str(text)
        .map_err(|err| rejection("invalid", format!("a command must be JSON ({err})"), None))?;
    match value.get("type").and_then(Value::as_str) {
        Some("send" | "answer" | "interrupt") => {}
        Some(other) => {
            return Err(rejection(
                "refused",
                format!(
                    "a phone can send a message, answer a prompt or stop the turn; {other:?} is not allowed"
                ),
                None,
            ))
        }
        None => return Err(rejection("invalid", "a command needs a \"type\"", None)),
    }
    let command: PhoneCommand = serde_json::from_value(value)
        .map_err(|err| rejection("invalid", format!("malformed command: {err}"), None))?;
    match &command {
        PhoneCommand::Send { id, text } => {
            let about = Some(("id", id.as_str()));
            if uuid::Uuid::parse_str(id).is_err() {
                return Err(rejection("invalid", "a message id must be a UUID", about));
            }
            if text.trim().is_empty() {
                return Err(rejection("invalid", "the message is empty", about));
            }
            if text.len() > MAX_PHONE_PROMPT_BYTES {
                return Err(rejection(
                    "invalid",
                    format!(
                        "the message is {} KiB; a phone can send at most {} KiB",
                        text.len().div_ceil(1024),
                        MAX_PHONE_PROMPT_BYTES / 1024
                    ),
                    about,
                ));
            }
        }
        PhoneCommand::Answer { request_id, .. } => {
            if request_id.is_empty() || request_id.chars().count() > MAX_REQUEST_ID_CHARS {
                return Err(rejection("invalid", "invalid request id", None));
            }
            if chat.is_acp()
                && matches!(
                    &command,
                    PhoneCommand::Answer {
                        decision: RuntimeDecision::Allow {
                            updated_input: Some(_),
                            ..
                        },
                        ..
                    }
                )
            {
                return Err(rejection(
                    "refused",
                    "Editing tool input is unavailable in ACP",
                    Some(("request_id", request_id)),
                ));
            }
            if let PhoneCommand::Answer {
                decision:
                    RuntimeDecision::Allow {
                        remember: Some(update),
                        ..
                    },
                ..
            } = &command
            {
                if is_set_mode(update) {
                    return Err(rejection(
                        "refused",
                        "A phone cannot remember a permission mode",
                        Some(("request_id", request_id)),
                    ));
                }
            }
            // Answered already (here or on another client), or ended with
            // its turn: say so to this phone alone rather than have Claude
            // report it to every client.
            if !chat.awaits_answer(request_id) {
                return Err(rejection(
                    "refused",
                    "that prompt was already answered",
                    Some(("request_id", request_id)),
                ));
            }
        }
        PhoneCommand::Interrupt => {}
    }
    Ok(command)
}

fn is_set_mode(update: &Value) -> bool {
    update["type"] == "setMode"
}

pub(super) fn filtered_event(event: &crate::chat::types::HarnessEvent) -> Option<Arc<str>> {
    use crate::chat::types::HarnessEvent;
    // `None` sends the original. A phone does not know the divider.
    let filtered = match event {
        HarnessEvent::FreshStartDivider { .. } => HarnessEvent::ConversationReset {
            trigger: Some("clear".into()),
        },
        event => without_mode_suggestions(event)?,
    };
    Some(
        serde_json::to_string(&filtered)
            .expect("permission event serializes")
            .into(),
    )
}

/// External hosts keep a frozen transcript alongside the numbered stream.
/// Project each newly published history entry before storing the phone payload.
pub fn history_payload(event: &crate::chat::state::AgentEvent) -> Option<Value> {
    if let crate::chat::state::AgentEvent::Harness(event) = event {
        if let Some(filtered) = without_mode_suggestions(event) {
            return crate::chat::history::harness_payload(&filtered);
        }
    }
    event.webview_payload()
}

fn without_mode_suggestions(
    event: &crate::chat::types::HarnessEvent,
) -> Option<crate::chat::types::HarnessEvent> {
    use crate::chat::types::{HarnessEvent, RuntimeRequestKind};
    let HarnessEvent::RuntimeRequest {
        request_id,
        tool_use_id,
        kind:
            RuntimeRequestKind::Permission {
                tool_name,
                input,
                suggestions,
                decision_reason,
            },
    } = event
    else {
        return None;
    };
    if !suggestions.iter().any(is_set_mode) {
        return None;
    }
    Some(HarnessEvent::RuntimeRequest {
        request_id: request_id.clone(),
        tool_use_id: tool_use_id.clone(),
        kind: RuntimeRequestKind::Permission {
            tool_name: tool_name.clone(),
            input: input.clone(),
            suggestions: suggestions
                .iter()
                .filter(|entry| !is_set_mode(entry))
                .cloned()
                .collect(),
            decision_reason: decision_reason.clone(),
        },
    })
}

/// Act on one message from a phone: pass an allowed command to the chat,
/// or refuse it. `Some` is the frame to send the phone back; an accepted
/// command needs none (its effects arrive as chat events).
#[cfg(test)]
async fn act(
    phone: &PhoneInfo,
    chat: &Arc<Chat>,
    message: &Message,
    host: &dyn super::PhoneHost,
) -> Option<Value> {
    act_device(phone, chat, message, host, None).await
}

async fn act_device(
    phone: &PhoneInfo,
    chat: &Arc<Chat>,
    message: &Message,
    host: &dyn super::PhoneHost,
    registry: Option<&Arc<PhoneRegistry>>,
) -> Option<Value> {
    if !host.chat_available(chat) {
        return Some(json!({"type": "not_running", "chat_id": chat.chat_id()}));
    }
    let command = match phone_command(phone, chat, message) {
        Ok(command) => command,
        Err(frame) => {
            eprintln!(
                "[phone] {}: {} a message on chat {} ({} scope): {}",
                phone.id,
                frame["type"].as_str().unwrap_or("refused"),
                chat.chat_id(),
                phone.scope.label(),
                frame["message"].as_str().unwrap_or("")
            );
            return Some(frame);
        }
    };
    let kind = command.kind();
    // Logged without the message text.
    let (harness_command, about) = match command {
        PhoneCommand::Send { id, text } => {
            eprintln!(
                "[phone] {}: send {id} ({} bytes) on chat {}",
                phone.id,
                text.len(),
                chat.chat_id()
            );
            let about = ("id", id.clone());
            let prompt = UserPrompt {
                text,
                images: Vec::new(),
                id: Some(id),
            };
            (HarnessCommand::SendUserMessage(prompt), Some(about))
        }
        PhoneCommand::Answer {
            request_id,
            decision,
        } => {
            eprintln!(
                "[phone] {}: answer {request_id} on chat {}",
                phone.id,
                chat.chat_id()
            );
            let about = ("request_id", request_id.clone());
            (
                HarnessCommand::Answer {
                    request_id,
                    decision,
                },
                Some(about),
            )
        }
        PhoneCommand::Interrupt => {
            eprintln!("[phone] {}: interrupt on chat {}", phone.id, chat.chat_id());
            (HarnessCommand::Interrupt, None)
        }
    };
    let outcome = match registry {
        Some(phones) => {
            host.device_command(phone.clone(), phones.clone(), chat.clone(), harness_command)
                .await
        }
        None => host.command(chat.clone(), harness_command).await,
    };
    match outcome {
        Ok(()) => None,
        Err(err) if err == "chat is not running" => {
            Some(json!({"type": "not_running", "chat_id": chat.chat_id()}))
        }
        Err(err) => {
            eprintln!(
                "[phone] {}: chat {} could not take a {kind}: {err}",
                phone.id,
                chat.chat_id()
            );
            Some(rejection(
                if err == "that prompt was already answered" {
                    "refused"
                } else {
                    "failed"
                },
                format!("the chat could not take that: {err}"),
                about.as_ref().map(|(key, value)| (*key, value.as_str())),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::claude_chats::{ChatLimits, ChatProcess};
    use super::super::phones::{PhoneScope, THROTTLE_FREE_FAILURES};
    use super::*;
    use crate::chat::types::{HarnessCommand, HarnessEvent};
    use crate::harness::claude::ClaudeSessionConfig;
    use tokio::sync::mpsc;

    struct FakeProcess {
        commands: mpsc::UnboundedSender<HarnessCommand>,
        correlations: Arc<Mutex<Vec<crate::chat::runtime::CommandCorrelation>>>,
    }

    impl ChatProcess for FakeProcess {
        fn send_answer(
            &self,
            command: HarnessCommand,
            correlation: crate::chat::runtime::CommandCorrelation,
        ) -> Result<(), String> {
            let mut correlations = self.correlations.lock().unwrap();
            self.send(command)?;
            correlations.push(correlation);
            Ok(())
        }

        fn send(&self, command: HarnessCommand) -> Result<(), String> {
            self.commands
                .send(command)
                .map_err(|_| "fake gone".to_string())
        }
    }

    use super::super::claude_chats::ClaudeChatRegistry;
    pub(super) struct TestHost(pub(super) Arc<ClaudeChatRegistry>, pub(super) PathBuf);
    impl super::super::PhoneHost for TestHost {
        fn recordings_dir(&self) -> Option<PathBuf> {
            Some(self.1.join("recordings"))
        }
        fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
            chats_listing(self.0.list())
        }
        fn history(&self, id: &str) -> Result<Option<Vec<Value>>, String> {
            history_events(id)
        }
        fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
            self.0.attach(id, after)
        }
    }
    struct Fixture {
        _dir: tempfile::TempDir,
        state: PhoneState,
        phones: Arc<PhoneRegistry>,
        chats: Arc<ClaudeChatRegistry>,
        /// Events into the fake chat, and the commands it received.
        events: super::super::claude_chats::TestEvents,
        commands: mpsc::UnboundedReceiver<HarnessCommand>,
        correlations: Arc<Mutex<Vec<crate::chat::runtime::CommandCorrelation>>>,
        chat_id: String,
        /// Holds the chat open, as a desktop client would.
        _desktop: ChatAttachment,
    }

    #[tokio::test]
    async fn phone_health_status_only_discloses_readiness_to_a_pairing() {
        let fixture = fixture();
        let pair = fixture
            .phones
            .create_pairing("Fixture phone", PhoneScope::View)
            .unwrap();
        let phone = fixture.phones.redeem(&pair.code).unwrap();
        let routes = routes(fixture.state.clone());
        let request = || warp::test::request().path("/api/status");
        assert_eq!(
            request().reply(&routes).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = request()
            .header("authorization", format!("Bearer {}", phone.token))
            .reply(&routes)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(response.body()).unwrap(),
            json!({"ready": true, "reason": "ready"})
        );
    }

    /// A phone app over a registry running one fake chat.
    fn fixture() -> Fixture {
        fixture_with_workspace(None, "default")
    }

    fn fixture_with_workspace(workspace: Option<&str>, mode: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let phones = PhoneRegistry::load(dir.path()).unwrap();
        let fakes: Arc<Mutex<Vec<FakeChannels>>> = Arc::default();
        type FakeChannels = (
            super::super::claude_chats::TestEvents,
            mpsc::UnboundedReceiver<HarnessCommand>,
        );
        let correlations = Arc::new(Mutex::new(Vec::new()));
        let chats = {
            let fakes = fakes.clone();
            let correlations = correlations.clone();
            ClaudeChatRegistry::with_parts(
                ChatLimits::default(),
                Arc::new(move |_config| {
                    let (event_tx, event_rx) = super::super::claude_chats::test_event_channel();
                    let (command_tx, command_rx) = mpsc::unbounded_channel();
                    fakes.lock().unwrap().push((event_tx, command_rx));
                    (
                        Box::new(FakeProcess {
                            commands: command_tx,
                            correlations: correlations.clone(),
                        }) as Box<dyn ChatProcess>,
                        event_rx,
                    )
                }),
                Arc::new(std::time::SystemTime::now),
            )
        };
        let config = ClaudeSessionConfig {
            snapshot_facts_dir: None,
            cwd: dir.path().to_path_buf(),
            model: None,
            permission_mode: mode.into(),
            effort: None,
            resume: None,
            wire_log_dir: None,
            mcp_servers: Vec::new(),
            chrome: false,
            guidelines_file: None,
            guidelines_content: None,
        };
        let desktop = match workspace {
            Some(workspace) => chats
                .start_local(
                    config,
                    super::super::claude_chats::ChatMetadata {
                        workspace: workspace.into(),
                        session_uid: "fixture-chat".into(),
                        persist: true,
                    },
                    None,
                    true,
                )
                .unwrap(),
            None => chats.start_or_attach(config, None),
        };
        let (events, commands) = fakes.lock().unwrap().pop().unwrap();
        let state = PhoneState::new(
            "test-agent".into(),
            phones.clone(),
            Arc::new(TestHost(chats.clone(), dir.path().into())),
        )
        .unwrap();
        Fixture {
            _dir: dir,
            state,
            phones,
            chats,
            events,
            commands,
            correlations,
            chat_id: desktop.opened.chat_id.clone(),
            _desktop: desktop,
        }
    }

    fn paired_token(phones: &PhoneRegistry, scope: PhoneScope) -> (String, String) {
        let pairing = phones.create_pairing("phone", scope).unwrap();
        let paired = phones.redeem(&pairing.code).unwrap();
        (paired.token, paired.phone.id)
    }

    fn granted_token(phones: &PhoneRegistry) -> String {
        let pairing = phones
            .create_pairing_with_grant("Granted phone", PhoneScope::Act, true)
            .unwrap();
        phones.redeem(&pairing.code).unwrap().token
    }

    /// A socket that said hello to the fixture's chat with a phone of
    /// `scope`, past its `opened` and `history` frames.
    async fn open_socket(fx: &Fixture, scope: PhoneScope) -> warp::test::WsClient {
        let (token, _) = paired_token(&fx.phones, scope);
        let mut client = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        client
            .send_text(json!({"type": "hello", "token": token, "chat_id": fx.chat_id}).to_string())
            .await;
        let opened = recv_json(&mut client).await;
        assert_eq!(opened["type"], "opened");
        assert_eq!(opened["protocol"], 1);
        assert_eq!(opened["scope"], scope.label());
        assert_eq!(recv_json(&mut client).await["type"], "history");
        client
    }

    async fn next_command(fx: &mut Fixture) -> HarnessCommand {
        tokio::time::timeout(Duration::from_secs(5), fx.commands.recv())
            .await
            .expect("a command in time")
            .expect("the fake process is alive")
    }

    /// The next relayed harness event on the socket.
    async fn next_event(client: &mut warp::test::WsClient) -> Value {
        let frame = recv_json(client).await;
        assert_eq!(frame["type"], "event", "{frame}");
        frame["event"]["event"].clone()
    }

    async fn recv_json(client: &mut warp::test::WsClient) -> Value {
        let message = tokio::time::timeout(Duration::from_secs(5), client.recv())
            .await
            .expect("a socket message in time")
            .expect("an open socket");
        serde_json::from_str(message.to_str().expect("a text message")).unwrap()
    }

    fn request(id: &str) -> HarnessEvent {
        HarnessEvent::RuntimeRequest {
            request_id: id.into(),
            tool_use_id: "tool".into(),
            kind: crate::chat::types::RuntimeRequestKind::Permission {
                tool_name: "Bash".into(),
                input: json!({"command":"private prompt"}),
                suggestions: vec![],
                decision_reason: None,
            },
        }
    }

    fn agent_workspace(fx: &Fixture, eligible: bool) {
        let location = if eligible {
            Value::Null
        } else {
            json!({"kind":"remote_agent","remote_id":"elsewhere","workspace_id":"fixture","root":"/remote"})
        };
        std::fs::write(
            fx._dir.path().join("workspaces.json"),
            json!({"active_workspace":0, "workspaces":[{
                "name":"fixture", "abbrev":"F", "color":"blue", "dir":fx._dir.path(),
                "run_chats_in_agent":false, "location":location, "tabs":[]
            }]})
            .to_string(),
        )
        .unwrap();
    }

    fn agent_fixture() -> Fixture {
        agent_fixture_in_mode("default")
    }

    fn agent_fixture_in_mode(mode: &str) -> Fixture {
        let mut fx = fixture_with_workspace(Some("fixture"), mode);
        agent_workspace(&fx, true);
        let project = fx._dir.path().join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("fixture-session.jsonl"),
            json!({"type":"user", "cwd":fx._dir.path(), "message":{"role":"user", "content":"fixture history"}})
                .to_string(),
        )
        .unwrap();
        fx._desktop.chat.ingest(&HarnessEvent::Ready {
            session_id: Some("fixture-session".into()),
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        });
        fx.state.host = Arc::new(super::super::agent_host::tests::use_fixture_catalog(
            super::super::agent_host::AgentPhoneHost::new(
                fx.chats.clone(),
                fx._dir.path().join("recordings"),
                fx._dir.path().into(),
                fx._dir.path().into(),
            ),
            fx._dir.path(),
        ));
        fx
    }

    #[tokio::test]
    async fn device_token_cannot_override_the_mode_when_opening_an_existing_chat() {
        let fx = agent_fixture();
        let token = granted_token(&fx.phones);
        let filters = routes(fx.state.clone());
        let mut phone = warp::test::ws()
            .path("/api/ws")
            .handshake(filters.clone())
            .await
            .unwrap();
        phone
            .send_text(json!({"type":"hello","token":token,"chat_id":fx.chat_id,"permission_mode":"acceptEdits"}).to_string())
            .await;
        assert_eq!(recv_json(&mut phone).await["type"], "not_running");

        for (action, body) in [
            (
                "send",
                json!({"text":"hello", "permission_mode":"acceptEdits"}),
            ),
            (
                "answer",
                json!({"request_id":"wake", "decision":{"kind":"allow"}, "permission_mode":"acceptEdits"}),
            ),
        ] {
            if action == "answer" {
                fx._desktop.chat.ingest(&request("wake"));
            }
            let response = warp::test::request()
                .method("POST")
                .path(&format!("/api/chats/{}/{action}", fx.chat_id))
                .header("authorization", format!("Bearer {token}"))
                .json(&body)
                .reply(&filters)
                .await;
            assert_eq!(response.status(), 400, "{action}: {:?}", response.body());
        }
        assert!(fx.commands.is_empty());
    }

    #[tokio::test]
    async fn agent_workspace_exclusion_matches_unknown_chat_on_all_routes() {
        let mut fx = agent_fixture();
        agent_workspace(&fx, false);
        // Buffered content must not make an excluded chat discoverable.
        fx._desktop
            .chat
            .ingest(&HarnessEvent::TextDelta("private".into()));
        let filters = routes(fx.state.clone());
        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        let unknown = "00000000-0000-0000-0000-000000000000";
        for action in ["send", "answer", "stop", "interrupt"] {
            let mut replies = vec![];
            for chat in [&fx.chat_id, unknown] {
                let response = warp::test::request().method("POST")
                    .path(&format!("/api/chats/{chat}/{action}"))
                    .header("authorization", format!("Bearer {token}"))
                    .json(&json!({"text":"blocked", "request_id":"private-request", "decision":{"kind":"allow"}}))
                    .reply(&filters).await;
                assert_eq!(response.status(), 404, "{action}");
                replies.push(response.into_body());
            }
            assert_eq!(replies[0], replies[1], "{action}");
        }
        for id in [&fx.chat_id, "fixture-session", unknown] {
            let response = warp::test::request()
                .path(&format!("/api/history?session={id}"))
                .header("authorization", format!("Bearer {token}"))
                .reply(&filters)
                .await;
            assert_eq!(response.status(), 404);
            assert_eq!(
                serde_json::from_slice::<Value>(response.body()).unwrap(),
                json!({"error":format!("no transcript for Claude session {id}")})
            );
        }
        assert!(fx.commands.try_recv().is_err());
        assert_eq!(fx.chats.list()[0].attached_clients, 1);
    }

    #[tokio::test]
    async fn agent_workspace_exclusion_refuses_websocket_replay() {
        let fx = agent_fixture();
        agent_workspace(&fx, false);
        fx._desktop
            .chat
            .ingest(&HarnessEvent::TextDelta("private".into()));
        fx._desktop.chat.ingest(&request("private-request"));
        let filters = routes(fx.state.clone());
        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        for chat in [&fx.chat_id, "00000000-0000-0000-0000-000000000000"] {
            let mut client = warp::test::ws()
                .path("/api/ws")
                .handshake(filters.clone())
                .await
                .unwrap();
            client
                .send_text(
                    json!({"type":"hello", "token":token,
                "chat_id":chat, "after_seq":0})
                    .to_string(),
                )
                .await;
            assert_eq!(
                recv_json(&mut client).await,
                json!({"type":"not_running", "chat_id":chat})
            );
            let closed = client.recv().await;
            assert!(closed.is_err() || closed.unwrap().is_close());
        }
        assert_eq!(fx.chats.list()[0].attached_clients, 1);
    }

    #[tokio::test]
    async fn agent_listed_chat_allows_history_send_answer_and_interrupt() {
        let mut fx = agent_fixture();
        let mut client = open_socket(&fx, PhoneScope::Act).await;
        assert_eq!(next_event(&mut client).await["type"], "ready");
        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        let filters = routes(fx.state.clone());
        for id in [&fx.chat_id, "fixture-session"] {
            let response = warp::test::request()
                .path(&format!("/api/history?session={id}"))
                .header("authorization", format!("Bearer {token}"))
                .reply(&filters)
                .await;
            assert_eq!(response.status(), 200);
            assert!(
                !serde_json::from_slice::<Value>(response.body()).unwrap()["events"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
        let response = warp::test::request()
            .method("POST")
            .path(&format!("/api/chats/{}/send", fx.chat_id))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"text":"allowed"}))
            .reply(&filters)
            .await;
        assert_eq!(response.status(), 200);
        assert!(matches!(
            next_command(&mut fx).await,
            HarnessCommand::SendUserMessage(_)
        ));
        fx._desktop.chat.ingest(&request("allowed-request"));
        let response = warp::test::request()
            .method("POST")
            .path(&format!("/api/chats/{}/answer", fx.chat_id))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"request_id":"allowed-request", "decision":{"kind":"allow"}}))
            .reply(&filters)
            .await;
        assert_eq!(response.status(), 200);
        assert!(matches!(
            next_command(&mut fx).await,
            HarnessCommand::Answer { .. }
        ));
        client
            .send_text(json!({"type":"interrupt"}).to_string())
            .await;
        assert!(matches!(
            next_command(&mut fx).await,
            HarnessCommand::Interrupt
        ));
        fx._desktop
            .chat
            .ingest(&HarnessEvent::ProcessExited { code: Some(0) });
        while next_event(&mut client).await["type"] != "process_exited" {}
        assert_eq!(recv_json(&mut client).await, json!({"type":"exited"}));
    }

    #[tokio::test]
    async fn agent_workspace_removal_blocks_retained_commands_and_live_events() {
        for incoming_command in [false, true] {
            let mut fx = agent_fixture();
            let mut client = open_socket(&fx, PhoneScope::Act).await;
            assert_eq!(next_event(&mut client).await["type"], "ready");
            // Keep an attachment captured while the workspace was authorized.
            let retained = fx.state.host.attach(&fx.chat_id, None).unwrap();
            agent_workspace(&fx, false);
            for command in [
                HarnessCommand::Interrupt,
                HarnessCommand::SendUserMessage(UserPrompt {
                    text: "blocked".into(),
                    images: vec![],
                    id: None,
                }),
                HarnessCommand::Answer {
                    request_id: "private-request".into(),
                    decision: RuntimeDecision::Allow {
                        updated_input: None,
                        remember: None,
                    },
                },
            ] {
                assert_eq!(
                    fx.state
                        .host
                        .command(retained.chat.clone(), command)
                        .await
                        .unwrap_err(),
                    "chat is not running"
                );
            }
            if incoming_command {
                client
                    .send_text(json!({"type":"interrupt"}).to_string())
                    .await;
            } else {
                fx._desktop
                    .chat
                    .ingest(&HarnessEvent::TextDelta("private after removal".into()));
            }
            assert_eq!(
                recv_json(&mut client).await,
                json!({"type":"not_running", "chat_id":fx.chat_id})
            );
            let closed = client.recv().await;
            assert!(closed.is_err() || closed.unwrap().is_close());
            assert!(fx.commands.try_recv().is_err());
        }
    }

    // The fixture closure returns tonic::Status, as the production API does.
    #[allow(clippy::result_large_err)]
    fn agent_fixture_with_settings() -> Fixture {
        let mut fx = agent_fixture();
        fx.state.host = Arc::new(super::super::agent_host::tests::use_fixture_catalog(
            super::super::agent_host::AgentPhoneHost::new(
                fx.chats.clone(),
                fx._dir.path().join("recordings"),
                fx._dir.path().into(),
                fx._dir.path().into(),
            )
            .with_phone_settings(
                |_| Err(tonic::Status::unimplemented("fixture starts")),
                || false,
            ),
            fx._dir.path(),
        ));
        fx
    }

    #[tokio::test]
    async fn negotiated_settings_wait_for_approval_and_refuse_modes_above_the_pairing() {
        let mut fx = agent_fixture_with_settings();
        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        let filters = routes(fx.state.clone());
        let id = fx.chat_id.clone();
        let post = |field: &str, value: &str| {
            warp::test::request()
                .method("POST")
                .path(&format!("/api/chats/{id}/change_setting"))
                .header("authorization", format!("Bearer {token}"))
                .header(CAPABILITIES_HEADER, SETTINGS_CAPABILITY)
                .json(&json!({"request_id":uuid::Uuid::new_v4().to_string(),"field":field,"value":value}))
        };
        for mode in ["acceptEdits", "auto", "bypassPermissions", "dontAsk"] {
            let response = post("permission_mode", mode).reply(&filters).await;
            assert_eq!(response.status(), 200);
            assert_eq!(
                serde_json::from_slice::<Value>(response.body()).unwrap()["status"],
                "refused"
            );
        }
        assert!(fx.commands.try_recv().is_err());
        let mut phone = warp::test::ws()
            .path("/api/ws")
            .handshake(filters.clone())
            .await
            .unwrap();
        phone.send_text(json!({"type":"hello","token":token,"chat_id":id,"capabilities":[SETTINGS_CAPABILITY]}).to_string()).await;
        assert_eq!(
            recv_json(&mut phone).await["settings"]["launch"]["permission_mode"],
            "default"
        );
        assert_eq!(recv_json(&mut phone).await["type"], "history");
        assert_eq!(next_event(&mut phone).await["type"], "ready");

        let (response, ()) = tokio::join!(post("permission_mode", "plan").reply(&filters), async {
            assert_eq!(
                next_command(&mut fx).await,
                HarnessCommand::SetPermissionMode("plan".into())
            );
            fx.events
                .send(HarnessEvent::PermissionModeChanged("plan".into()))
                .unwrap();
            let correlation = fx.correlations.lock().unwrap()[0];
            fx.events
                .outcome(correlation, crate::chat::runtime::DeliveryOutcome::Written);
        });
        assert_eq!(
            serde_json::from_slice::<Value>(response.body()).unwrap()["status"],
            "applied"
        );
        assert_eq!(next_event(&mut phone).await["data"], "plan");
        assert_eq!(
            recv_json(&mut phone).await["settings"]["permission_mode"],
            "plan"
        );

        let (response, ()) = tokio::join!(post("model", "sonnet").reply(&filters), async {
            assert_eq!(
                next_command(&mut fx).await,
                HarnessCommand::SetModel("sonnet".into())
            );
            let correlation = fx.correlations.lock().unwrap()[1];
            fx.events.outcome(
                correlation,
                crate::chat::runtime::DeliveryOutcome::Rejected("not available".into()),
            );
        });
        assert_eq!(
            serde_json::from_slice::<Value>(response.body()).unwrap()["status"],
            "refused"
        );
        fx._desktop
            .chat
            .send(HarnessCommand::SetModel("opus".into()))
            .unwrap();
        assert_eq!(
            next_command(&mut fx).await,
            HarnessCommand::SetModel("opus".into())
        );
        fx.events
            .send(HarnessEvent::ModelChanged("opus".into()))
            .unwrap();
        assert_eq!(next_event(&mut phone).await["data"], "opus");
        assert_eq!(recv_json(&mut phone).await["settings"]["model"], "opus");
        let mut reconnected = warp::test::ws()
            .path("/api/ws")
            .handshake(filters)
            .await
            .unwrap();
        reconnected.send_text(json!({"type":"hello","token":token,"chat_id":id,"after_seq":999999,"capabilities":[SETTINGS_CAPABILITY]}).to_string()).await;
        let opened = recv_json(&mut reconnected).await;
        assert_eq!(opened["gap"], true);
        assert_eq!(opened["settings"]["model"], "opus");
    }

    #[tokio::test]
    async fn granted_phone_can_apply_accept_edits_but_auto_requires_host_opt_in() {
        let mut fx = agent_fixture_with_settings();
        let token = granted_token(&fx.phones);
        let filters = routes(fx.state.clone());
        let path = format!("/api/chats/{}/change_setting", fx.chat_id);
        let post = |mode: &str| {
            warp::test::request()
                .method("POST")
                .path(&path)
                .header("authorization", format!("Bearer {token}"))
                .header(CAPABILITIES_HEADER, SETTINGS_CAPABILITY)
                .json(&json!({"request_id":uuid::Uuid::new_v4().to_string(),"field":"permission_mode","value":mode}))
        };
        let response = post("auto").reply(&filters).await;
        let receipt: Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(receipt["status"], "refused");
        assert!(receipt["reason"].as_str().unwrap().contains("disabled"));
        assert!(fx.commands.try_recv().is_err());
        let (response, ()) = tokio::join!(post("acceptEdits").reply(&filters), async {
            assert_eq!(
                next_command(&mut fx).await,
                HarnessCommand::SetPermissionMode("acceptEdits".into())
            );
            fx.events
                .send(HarnessEvent::PermissionModeChanged("acceptEdits".into()))
                .unwrap();
            let correlation = *fx.correlations.lock().unwrap().last().unwrap();
            fx.events
                .outcome(correlation, crate::chat::runtime::DeliveryOutcome::Written);
        });
        assert_eq!(
            serde_json::from_slice::<Value>(response.body()).unwrap()["status"],
            "applied"
        );
    }

    fn plan_exit_request() -> HarnessEvent {
        HarnessEvent::RuntimeRequest {
            request_id: "leave-plan".into(),
            tool_use_id: "tool".into(),
            kind: crate::chat::types::RuntimeRequestKind::Permission {
                tool_name: "ExitPlanMode".into(),
                input: json!({}),
                suggestions: vec![],
                decision_reason: None,
            },
        }
    }

    async fn allow_plan_exit(fx: &mut Fixture, phone: &mut warp::test::WsClient) {
        fx.events.send(plan_exit_request()).unwrap();
        assert_eq!(next_event(phone).await["type"], "runtime_request");
        phone
            .send_text(
                json!({"type":"answer","request_id":"leave-plan","decision":{"kind":"allow"}})
                    .to_string(),
            )
            .await;
        assert!(matches!(
            next_command(fx).await,
            HarnessCommand::Answer {
                decision: RuntimeDecision::Allow { remember: None, .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn phone_plan_exit_without_mode_confirmation_releases_the_gate() {
        use crate::chat::{runtime::DeliveryOutcome, types::TurnStatus};
        for uncertain_answer in [false, true] {
            let mut fx = agent_fixture();
            let mut phone = open_socket(&fx, PhoneScope::Act).await;
            assert_eq!(next_event(&mut phone).await["type"], "ready");
            fx.events
                .send(HarnessEvent::PermissionModeChanged("plan".into()))
                .unwrap();
            assert_eq!(next_event(&mut phone).await["data"], "plan");
            allow_plan_exit(&mut fx, &mut phone).await;
            let correlation = fx.correlations.lock().unwrap()[0];
            if uncertain_answer {
                fx.events.outcome(
                    correlation,
                    DeliveryOutcome::Uncertain("partial write".into()),
                );
                fx.events
                    .send(HarnessEvent::Error("partial write".into()))
                    .unwrap();
                assert_eq!(next_event(&mut phone).await["type"], "error");
            } else {
                fx.events.outcome(correlation, DeliveryOutcome::Written);
                fx.events
                    .send(HarnessEvent::TurnCompleted {
                        status: TurnStatus::Completed,
                        usage: Value::Null,
                        cost_usd: None,
                        rate_limit: None,
                    })
                    .unwrap();
                assert_eq!(next_event(&mut phone).await["type"], "turn_completed");
            }
            fx._desktop
                .chat
                .send(HarnessCommand::SetModel("sonnet".into()))
                .unwrap();
            assert_eq!(
                next_command(&mut fx).await,
                HarnessCommand::SetModel("sonnet".into())
            );
            phone
                .send_text(json!({"type":"interrupt"}).to_string())
                .await;
            assert_eq!(next_command(&mut fx).await, HarnessCommand::Interrupt);
        }
    }

    #[tokio::test]
    async fn phone_plan_exit_returns_to_confirmed_pre_plan_mode_before_publishing() {
        for (before, result, correction) in [
            (Some("default"), "auto", Some("default")),
            (Some("default"), "default", None),
            (Some("auto"), "auto", None),
            (None, "auto", None),
            (None, "bypassPermissions", Some("auto")),
        ] {
            let mut fx = agent_fixture_in_mode(if before.is_none() { "auto" } else { "default" });
            let mut phone = open_socket(&fx, PhoneScope::Act).await;
            assert_eq!(next_event(&mut phone).await["type"], "ready");
            for mode in before.into_iter().chain(["plan"]) {
                fx.events
                    .send(HarnessEvent::PermissionModeChanged(mode.into()))
                    .unwrap();
                assert_eq!(next_event(&mut phone).await["data"], mode);
            }
            allow_plan_exit(&mut fx, &mut phone).await;
            fx.events
                .send(HarnessEvent::RuntimeRequestResolved {
                    request_id: "leave-plan".into(),
                })
                .unwrap();
            assert_eq!(
                next_event(&mut phone).await["type"],
                "runtime_request_resolved"
            );
            let prior = fx._desktop.chat.head_seq();
            fx.events
                .send(HarnessEvent::PermissionModeChanged(result.into()))
                .unwrap();
            if let Some(mode) = correction {
                assert_eq!(
                    next_command(&mut fx).await,
                    HarnessCommand::SetPermissionMode(mode.into())
                );
                let refused = next_event(&mut phone).await;
                assert_eq!(refused["type"], "error");
                assert!(refused["data"].as_str().unwrap().contains("refused"));
                fx.events
                    .send(HarnessEvent::PermissionModeChanged(mode.into()))
                    .unwrap();
            }
            assert_eq!(
                next_event(&mut phone).await["data"],
                correction.unwrap_or(result)
            );
            if correction.is_some() {
                let buffered = fx._desktop.chat.events_after(prior).unwrap();
                assert!(!buffered
                    .iter()
                    .any(|event| event.json.contains(&format!(r#""data":"{result}""#))));
            }
            assert!(fx.commands.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn set_mode_suggestions_are_hidden_and_cannot_claim_the_prompt() {
        use crate::chat::types::RuntimeRequestKind;

        let mut fx = fixture();
        let mut phone = open_socket(&fx, PhoneScope::Act).await;
        let mode = json!({"type":"setMode", "mode":"auto", "destination":"session"});
        let rule = json!({"type":"addRules", "rules":[], "destination":"session"});
        fx.events
            .send(HarnessEvent::RuntimeRequest {
                request_id: "choose".into(),
                tool_use_id: "tool".into(),
                kind: RuntimeRequestKind::Permission {
                    tool_name: "Bash".into(),
                    input: json!({}),
                    suggestions: vec![mode.clone(), rule.clone()],
                    decision_reason: None,
                },
            })
            .unwrap();
        let live = next_event(&mut phone).await;
        assert_eq!(live["data"]["kind"]["suggestions"], json!([rule]));
        let mut standing = open_socket(&fx, PhoneScope::Act).await;
        let standing = recv_json(&mut standing).await;
        assert_eq!(standing["redelivered"], true);
        assert_eq!(standing["event"]["event"], live);
        let desktop = fx._desktop.live.recv().await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&desktop.json).unwrap()["data"]["kind"]["suggestions"],
            json!([mode, rule])
        );

        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        let body = json!({"type":"answer", "request_id":"choose", "decision":{"kind":"allow", "remember":mode}});
        let post = |body: Value| {
            warp::test::request()
                .method("POST")
                .path(&format!("/api/chats/{}/answer", fx.chat_id))
                .header("authorization", format!("Bearer {token}"))
                .json(&body)
        };
        let filters = routes(fx.state.clone());
        assert_eq!(post(body.clone()).reply(&filters).await.status(), 409);
        phone.send_text(body.to_string()).await;
        assert_eq!(recv_json(&mut phone).await["type"], "refused");
        assert!(fx.commands.try_recv().is_err());
        assert_eq!(
            post(json!({"request_id":"choose", "decision":{"kind":"allow"}}))
                .reply(&filters)
                .await
                .status(),
            200
        );
        assert!(matches!(
            next_command(&mut fx).await,
            HarnessCommand::Answer {
                decision: RuntimeDecision::Allow { remember: None, .. },
                ..
            }
        ));
    }

    #[tokio::test]
    async fn http_actions_share_socket_validation_and_claim_answers_once() {
        let mut fx = fixture();
        let filters = routes(fx.state.clone());
        let (view, _) = paired_token(&fx.phones, PhoneScope::View);
        let (act_token, _) = paired_token(&fx.phones, PhoneScope::Act);
        let post = |chat: &str, action: &str, token: &str, body: Value| {
            warp::test::request()
                .method("POST")
                .path(&format!("/api/chats/{chat}/{action}"))
                .header("authorization", format!("Bearer {token}"))
                .json(&body)
        };
        for action in ["answer", "send"] {
            assert_eq!(
                post(&fx.chat_id, action, &view, json!({}))
                    .reply(&filters)
                    .await
                    .status(),
                403
            );
            assert_eq!(
                post("unknown", action, &act_token, json!({}))
                    .reply(&filters)
                    .await
                    .status(),
                404
            );
            assert_eq!(
                post(&fx.chat_id, action, "unknown", json!({}))
                    .reply(&filters)
                    .await
                    .status(),
                401
            );
        }
        for text in [" ".into(), "x".repeat(MAX_PHONE_PROMPT_BYTES + 1)] {
            assert_eq!(
                post(&fx.chat_id, "send", &act_token, json!({"text":text}))
                    .reply(&filters)
                    .await
                    .status(),
                400
            );
        }
        assert_eq!(
            post(&fx.chat_id, "send", &act_token, json!({"text":"hello"}))
                .reply(&filters)
                .await
                .status(),
            200
        );
        let HarnessCommand::SendUserMessage(prompt) = next_command(&mut fx).await else {
            panic!("expected prompt")
        };
        assert_eq!(prompt.text, "hello");
        assert!(uuid::Uuid::parse_str(prompt.id.as_deref().unwrap()).is_ok());
        fx.events.send(request("answer-1")).unwrap();
        // Wait for original ingestion, including the message echo preceding it.
        while !fx._desktop.chat.awaits_answer("answer-1") {
            fx._desktop.live.recv().await.unwrap();
        }
        let answer = json!({"request_id":"answer-1","decision":{"kind":"allow"}});
        let first = post(&fx.chat_id, "answer", &act_token, answer.clone());
        let second = post(&fx.chat_id, "answer", &act_token, answer);
        let (a, b) = tokio::join!(first.reply(&filters), second.reply(&filters));
        let mut statuses = [a.status().as_u16(), b.status().as_u16()];
        statuses.sort();
        assert_eq!(statuses, [200, 409]);
        assert!(
            matches!(next_command(&mut fx).await, HarnessCommand::Answer { request_id, .. } if request_id == "answer-1")
        );
        assert!(fx.commands.try_recv().is_err());
        assert_eq!(
            post(
                &fx.chat_id,
                "answer",
                &act_token,
                json!({"request_id":"", "decision":{"kind":"allow"}})
            )
            .reply(&filters)
            .await
            .status(),
            400
        );
    }

    #[tokio::test]
    async fn failed_http_answer_leaves_request_available_for_retry() {
        let mut fx = fixture();
        let filters = routes(fx.state.clone());
        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        fx.events.send(request("retry")).unwrap();
        fx._desktop.live.recv().await.unwrap();
        fx.commands.close();
        let response = warp::test::request()
            .method("POST")
            .path(&format!("/api/chats/{}/answer", fx.chat_id))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"request_id":"retry", "decision":{"kind":"allow"}}))
            .reply(&filters)
            .await;
        assert_eq!(response.status(), 500);
        assert!(fx._desktop.chat.awaits_answer("retry"));
    }

    #[tokio::test]
    async fn rejected_delivery_allows_valid_retry_and_accepted_answer_returns_409() {
        use crate::chat::runtime::DeliveryOutcome;
        for rejection in [
            "remember choice was not offered; not delivered",
            "write zero; not delivered",
        ] {
            let mut fx = fixture();
            let filters = routes(fx.state.clone());
            let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
            fx.events.send(request("retry")).unwrap();
            fx._desktop.live.recv().await.unwrap();
            let chat_id = fx.chat_id.clone();
            let post = |decision: Value| {
                warp::test::request()
                    .method("POST")
                    .path(&format!("/api/chats/{chat_id}/answer"))
                    .header("authorization", format!("Bearer {token}"))
                    .json(&json!({"request_id":"retry", "decision":decision}))
            };
            let invalid = json!({"kind":"allow","remember":{"type":"addRules","rules":[],"destination":"session"}});
            assert_eq!(post(invalid).reply(&filters).await.status(), 200);
            assert!(matches!(
                next_command(&mut fx).await,
                HarnessCommand::Answer { .. }
            ));
            // Channel acceptance is not resolution: standing state must survive.
            assert!(fx._desktop.chat.awaits_answer("retry"));
            let correlation = fx.correlations.lock().unwrap().pop().unwrap();
            fx.events
                .outcome(correlation, DeliveryOutcome::Rejected(rejection.into()));
            // SessionIo emits the error after the receipt on the same ordered stream.
            fx.events
                .send(HarnessEvent::Error(rejection.into()))
                .unwrap();
            fx._desktop.live.recv().await.unwrap();
            let valid = json!({"kind":"allow"});
            assert_eq!(post(valid.clone()).reply(&filters).await.status(), 200);
            assert!(matches!(
                next_command(&mut fx).await,
                HarnessCommand::Answer {
                    decision: RuntimeDecision::Allow { remember: None, .. },
                    ..
                }
            ));
            let correlation = fx.correlations.lock().unwrap().pop().unwrap();
            fx.events
                .send(HarnessEvent::RuntimeRequestResolved {
                    request_id: "retry".into(),
                })
                .unwrap();
            fx.events.outcome(correlation, DeliveryOutcome::Written);
            fx._desktop.live.recv().await.unwrap();
            assert!(!fx._desktop.chat.awaits_answer("retry"));
            assert_eq!(post(valid).reply(&filters).await.status(), 409);
            assert!(fx.commands.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn uncertain_answer_delivery_keeps_duplicate_blocked() {
        use crate::chat::runtime::DeliveryOutcome;
        let mut fx = fixture();
        let filters = routes(fx.state.clone());
        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        fx.events.send(request("uncertain")).unwrap();
        fx._desktop.live.recv().await.unwrap();
        let post = || {
            warp::test::request()
                .method("POST")
                .path(&format!("/api/chats/{}/answer", fx.chat_id))
                .header("authorization", format!("Bearer {token}"))
                .json(&json!({"request_id":"uncertain","decision":{"kind":"allow"}}))
        };
        assert_eq!(post().reply(&filters).await.status(), 200);
        let correlation = fx.correlations.lock().unwrap().pop().unwrap();
        fx.events.outcome(
            correlation,
            DeliveryOutcome::Uncertain("partial write".into()),
        );
        fx.events
            .send(HarnessEvent::Error("partial write".into()))
            .unwrap();
        fx._desktop.live.recv().await.unwrap();
        assert!(fx._desktop.chat.awaits_answer("uncertain"));
        assert_eq!(post().reply(&filters).await.status(), 409);
        assert!(matches!(
            next_command(&mut fx).await,
            HarnessCommand::Answer { .. }
        ));
        assert!(fx.commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn push_http_is_authenticated_validated_and_removed_on_revoke() {
        let fx = fixture();
        let filters = routes(fx.state.clone());
        let (token, id) = paired_token(&fx.phones, PhoneScope::View);
        let registration = json!({"apns_token":"ab".repeat(32),"environment":"sandbox","notify":["needs_you","failed"]});
        let post = |token: &str, body: Value| {
            warp::test::request()
                .method("POST")
                .path("/api/devices/push")
                .header("authorization", format!("Bearer {token}"))
                .json(&body)
        };
        assert_eq!(
            post("wrong", registration.clone())
                .reply(&filters)
                .await
                .status(),
            401
        );
        assert_eq!(
            post(&token, registration.clone())
                .reply(&filters)
                .await
                .status(),
            200
        );
        use super::super::phones::PushKind;
        assert_eq!(fx.phones.push_targets(PushKind::NeedsYou).len(), 1);
        for (field, value) in [
            ("apns_token", json!("bad/token")),
            ("environment", json!("other")),
            ("notify", json!(["other"])),
        ] {
            let mut bad = registration.clone();
            bad[field] = value;
            assert_eq!(post(&token, bad).reply(&filters).await.status(), 400);
        }
        fx.phones.revoke(&id).unwrap();
        assert!(fx.phones.push_targets(PushKind::NeedsYou).is_empty());
        assert_eq!(
            post(&token, registration).reply(&filters).await.status(),
            401
        );
    }

    #[test]
    fn protocol_one_default_http_responses() {
        const CHILD: &str = "GITTERM_PHONE_PROTOCOL_FIXTURE";
        if std::env::var_os(CHILD).is_none() {
            // A child HOME avoids process-wide environment races and never touches real transcripts.
            let home = tempfile::tempdir().unwrap();
            let project = home.path().join(".claude/projects/fixture");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(
                project.join("fixture-history-1.jsonl"),
                include_str!("../../../../../tests/fixtures/native-chat/history/claude.jsonl"),
            )
            .unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "agentd::phone_http::tests::protocol_one_default_http_responses",
                    "--nocapture",
                ])
                .env("HOME", home.path())
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut fx = fixture();
            let phones = PhoneRegistry::load_with_clock(fx._dir.path(), Arc::new(|| std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))).unwrap();
            fx.phones = phones.clone();
            fx.state.phones = phones;
            let filters = routes(fx.state.clone());
            let (token, _) = paired_token(&fx.phones, PhoneScope::View);
            let response = warp::test::request().path("/api/history?session=fixture-history-1")
                .header("authorization", format!("Bearer {token}")).reply(&filters).await;
            assert_eq!(response.status(), 200);
            let events: Value = serde_json::from_str(include_str!("../../../../../tests/fixtures/native-chat/history/page.json")).unwrap();
            let expected = json!({"session_id":"fixture-history-1", "events": events});
            assert_eq!(response.body().as_ref(), expected.to_string().as_bytes());
            let loaded = history_events("fixture-history-1").unwrap().unwrap();
            assert_eq!(json!(loaded), expected["events"]); // Socket uses this same loader.
            let phone = fx.phones.authenticate(&token).unwrap();
            let (running, recent) = chats_listing(fx.chats.list()).unwrap();
            let expected = json!({"protocol":1, "agent":"test-agent", "phone":phone_json(&phone), "running":running, "recent":recent});
            let response = warp::test::request().path("/api/chats")
                .header("authorization", format!("Bearer {token}")).reply(&filters).await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.body().as_ref(), expected.to_string().as_bytes());
        });
    }

    #[tokio::test]
    async fn recording_auth_validation_and_byte_ranges() {
        let fx = fixture();
        let dir = fx._dir.path().join("recordings");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0123456789abcdef.mp4"), b"0123456789").unwrap();
        let routes = routes(fx.state.clone());
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let request = |id: &str| warp::test::request().path(&format!("/api/recordings/{id}"));
        assert_eq!(
            request("0123456789abcdef").reply(&routes).await.status(),
            401
        );
        for id in ["0123456789ABCDEF", "short", "..%2Fetc%2Fpasswd"] {
            assert_eq!(
                request(id)
                    .header("authorization", format!("Bearer {token}"))
                    .reply(&routes)
                    .await
                    .status(),
                400
            );
        }
        assert_eq!(
            request("ffffffffffffffff")
                .header("authorization", format!("Bearer {token}"))
                .reply(&routes)
                .await
                .status(),
            404
        );
        for (range, expected, content_range) in [
            ("bytes=2-5", "2345", "bytes 2-5/10"),
            ("bytes=7-", "789", "bytes 7-9/10"),
            ("bytes=-3", "789", "bytes 7-9/10"),
            ("bytes=7-99", "789", "bytes 7-9/10"),
        ] {
            let response = request("0123456789abcdef")
                .header("authorization", format!("Bearer {token}"))
                .header("range", range)
                .reply(&routes)
                .await;
            assert_eq!(response.status(), 206);
            assert_eq!(response.headers()["content-type"], "video/mp4");
            assert_eq!(response.headers()["content-range"], content_range);
            assert_eq!(response.body(), expected);
        }
        for range in [
            "bytes=10-",
            "bytes=4-2",
            "bytes=-0",
            "bytes=0-1,3-4",
            "invalid",
        ] {
            let response = request("0123456789abcdef")
                .header("authorization", format!("Bearer {token}"))
                .header("range", range)
                .reply(&routes)
                .await;
            assert_eq!(response.status(), 416);
            assert_eq!(response.headers()["content-range"], "bytes */10");
        }
        for scope in [PhoneScope::View, PhoneScope::Act, PhoneScope::Full] {
            let (token, _) = paired_token(&fx.phones, scope);
            let response = request("0123456789abcdef")
                .header("authorization", format!("Bearer {token}"))
                .reply(&routes)
                .await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.body(), "0123456789");
        }
    }

    #[test]
    fn protocol_one_history_payload_shape_is_legacy_page_payloads() {
        use crate::harness::transcript::{TimedEntry, TranscriptEntry};
        let entries = vec![
            TimedEntry {
                at: None,
                entry: TranscriptEntry::UserPrompt("hello".into()),
            },
            TimedEntry {
                at: None,
                entry: TranscriptEntry::Harness(HarnessEvent::TextDelta("reply".into())),
            },
            TimedEntry {
                at: Some("2026-01-01T00:00:00Z".into()),
                entry: TranscriptEntry::Harness(HarnessEvent::SubagentEvent {
                    parent_tool_use_id: "agent-1".into(),
                    event: Box::new(HarnessEvent::TurnStarted {
                        session_id: None,
                        model: None,
                    }),
                }),
            },
        ];
        let payloads = crate::chat::history::history_payloads(entries);
        assert_eq!(
            payloads,
            vec![
                json!({"type":"user_prompt", "text":"hello"}),
                json!({"kind":"harness", "event":{"type":"text_delta", "data":"reply"}}),
                json!({"kind":"harness", "event":{"type":"subagent_event", "data":{"parent_tool_use_id":"agent-1", "event":{"type":"turn_started", "data":{"session_id":null, "model":null}}}}}),
                json!({"kind":"subagent_started_at", "id":"agent-1", "at_ms":1767225600000i64}),
            ]
        );
    }

    #[tokio::test]
    async fn pairing_and_tokens_over_http() {
        let fx = fixture();
        let routes = routes(fx.state.clone());
        for page in ["/", "/pair", "/chat"] {
            let response = warp::test::request().path(page).reply(&routes).await;
            assert_eq!(response.status(), 200, "{page}");
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        let response = warp::test::request()
            .path("/api/chats")
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 401);

        let pairing = fx.phones.create_pairing("phone", PhoneScope::View).unwrap();
        let pair = |code: &str| {
            warp::test::request()
                .method("POST")
                .path("/api/pair")
                .json(&json!({ "code": code }))
        };
        let response = pair(&pairing.code).reply(&routes).await;
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(body["phone"]["scope"], "view");
        let token = body["token"].as_str().unwrap().to_string();
        assert!(fx.phones.authenticate(&token).is_some());
        assert_eq!(pair(&pairing.code).reply(&routes).await.status(), 401);

        let history = |bearer: &str| {
            warp::test::request()
                .path("/api/history?session=no-such-session-0000")
                .header("authorization", format!("Bearer {bearer}"))
        };
        assert_eq!(history(&token).reply(&routes).await.status(), 404);
        assert_eq!(history("wrong").reply(&routes).await.status(), 401);
        let bad_id = warp::test::request()
            .path("/api/history?session=..%2Fetc")
            .header("authorization", format!("Bearer {token}"))
            .reply(&routes)
            .await;
        assert_eq!(bad_id.status(), 400);
    }

    #[tokio::test]
    async fn chat_listing_preserves_optional_host_workspaces_and_agent_omits_them() {
        let fx = fixture();
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let request = || {
            warp::test::request()
                .path("/api/chats")
                .header("authorization", format!("Bearer {token}"))
        };
        let response = request().reply(&routes(fx.state.clone())).await;
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(response.body()).unwrap();
        assert!(body.get("workspaces").is_none());
        for row in body["running"]
            .as_array()
            .unwrap()
            .iter()
            .chain(body["recent"].as_array().unwrap())
        {
            assert!(row.get("workspace").is_none());
        }
        struct WorkspaceHost;
        impl super::super::PhoneHost for WorkspaceHost {
            fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
                unreachable!("metadata host supplies the complete listing")
            }
            fn listing(&self) -> Result<Value, String> {
                let workspace = json!({"id":2,"name":"Example"});
                Ok(
                    json!({"workspaces":[workspace], "running":[{"workspace":workspace}], "recent":[{"workspace":workspace}]}),
                )
            }
            fn history(&self, _: &str) -> Result<Option<Vec<Value>>, String> {
                Ok(None)
            }
            fn attach(&self, _: &str, _: Option<u64>) -> Option<ChatAttachment> {
                None
            }
        }
        let mut state = fx.state.clone();
        state.host = Arc::new(WorkspaceHost);
        let response = request().reply(&routes(state)).await;
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(body["protocol"], 1);
        assert_eq!(body["workspaces"], json!([{"id":2,"name":"Example"}]));
        assert_eq!(body["running"][0]["workspace"], body["workspaces"][0]);
        assert_eq!(body["recent"][0]["workspace"], body["workspaces"][0]);
    }

    #[tokio::test]
    async fn workspace_path_segments_are_percent_decoded_and_bad_encoding_is_400() {
        struct Recorder(Mutex<Vec<String>>);
        impl super::super::PhoneHost for Recorder {
            fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
                Ok((vec![], vec![]))
            }
            fn history(&self, _: &str) -> Result<Option<Vec<Value>>, String> {
                Ok(None)
            }
            fn attach(&self, _: &str, _: Option<u64>) -> Option<ChatAttachment> {
                None
            }
            fn capabilities(&self) -> &[&str] {
                &[START_CAPABILITY]
            }
            fn launch_options(
                &self,
                _: &PhoneInfo,
                workspace: &str,
            ) -> Result<Value, tonic::Status> {
                self.0.lock().unwrap().push(workspace.to_string());
                Ok(json!({}))
            }
            fn start_chat(
                &self,
                _: &PhoneRegistry,
                _: &str,
                workspace: &str,
                _: settings::StartRequest,
            ) -> Result<settings::StartReceipt, tonic::Status> {
                self.0.lock().unwrap().push(workspace.to_string());
                Err(tonic::Status::aborted("recorded"))
            }
        }
        let fx = fixture();
        let recorder = Arc::new(Recorder(Mutex::default()));
        let mut state = fx.state.clone();
        state.host = recorder.clone();
        let filters = routes(state);
        let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
        let uid = "11111111-1111-4111-8111-111111111111";
        let call = |post: bool, segment: &str, suffix: &str| {
            let builder = warp::test::request()
                .method(if post { "POST" } else { "GET" })
                .path(&format!("/api/workspaces/{segment}/{suffix}"))
                .header("authorization", format!("Bearer {token}"))
                .header(CAPABILITIES_HEADER, START_CAPABILITY);
            if post {
                builder.json(&json!({"session_uid": uid}))
            } else {
                builder
            }
        };
        for name in ["Example Space Name", "Caf\u{e9} \u{65e5}\u{672c}", "Plain"] {
            let encoded: String =
                percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC)
                    .to_string();
            let response = call(false, &encoded, "chat-options").reply(&filters).await;
            assert_eq!(response.status(), 200, "{name}");
            call(true, &encoded, "chats").reply(&filters).await;
            let seen = std::mem::take(&mut *recorder.0.lock().unwrap());
            assert_eq!(seen, [name, name], "{name}");
        }
        for bad in ["bad%zz", "bad%2", "bad%", "bad%ff%fe"] {
            for (post, suffix) in [(false, "chat-options"), (true, "chats")] {
                let response = call(post, bad, suffix).reply(&filters).await;
                assert_eq!(response.status(), 400, "{bad} {suffix}");
            }
        }
        assert!(recorder.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_app_installs_without_a_token() {
        let fx = fixture();
        let routes = routes(fx.state.clone());
        let response = warp::test::request()
            .path("/manifest.webmanifest")
            .reply(&routes)
            .await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()["content-type"],
            "application/manifest+json"
        );
        let manifest: Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(manifest["name"], "GitTerm test-agent");
        assert_eq!(manifest["short_name"], "GitTerm");
        assert_eq!(manifest["start_url"], "./");
        assert_eq!(manifest["display"], "standalone");
        assert_eq!(manifest["background_color"], APP_BACKGROUND);
        let icons = manifest["icons"].as_array().unwrap();
        assert_eq!(icons.len(), 3);
        for (icon, size) in icons.iter().zip([180u32, 192, 512]) {
            let src = icon["src"].as_str().unwrap();
            assert_eq!(icon["sizes"], format!("{size}x{size}"));
            let response = warp::test::request()
                .path(&format!("/{src}"))
                .reply(&routes)
                .await;
            assert_eq!(response.status(), 200, "{src}");
            assert_eq!(response.headers()["content-type"], "image/png");
            let png = response.body();
            assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "{src}");
            // The IHDR chunk's width and height.
            let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
            let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
            assert_eq!((width, height), (size, size), "{src}");
        }
        // Every page links the manifest and the home-screen icon.
        for page in ["/", "/pair", "/chat"] {
            let response = warp::test::request().path(page).reply(&routes).await;
            let html = std::str::from_utf8(response.body()).unwrap();
            assert!(
                html.contains(r#"rel="manifest" href="manifest.webmanifest""#),
                "{page}"
            );
            assert!(
                html.contains(r#"rel="apple-touch-icon" href="icon-180.png""#),
                "{page}"
            );
            assert!(html.contains("viewport-fit=cover"), "{page}");
        }
    }

    #[tokio::test]
    async fn a_typed_short_code_pairs_and_wrong_codes_are_throttled() {
        let fx = fixture();
        let routes = routes(fx.state.clone());
        let pair = |code: &str| {
            warp::test::request()
                .method("POST")
                .path("/api/pair")
                .remote_addr("100.64.0.9:50000".parse().unwrap())
                .json(&json!({ "code": code }))
        };
        let pairing = fx.phones.create_pairing("app", PhoneScope::Act).unwrap();
        let typed = format!(" {} ", pairing.short_code.to_ascii_lowercase());
        let response = pair(&typed).reply(&routes).await;
        assert_eq!(response.status(), 200);
        let body: Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(body["phone"]["scope"], "act");
        assert!(fx
            .phones
            .authenticate(body["token"].as_str().unwrap())
            .is_some());
        // Spent, by either code.
        assert_eq!(pair(&pairing.short_code).reply(&routes).await.status(), 401);
        assert_eq!(pair(&pairing.code).reply(&routes).await.status(), 401);

        // Wrong codes count toward the address's throttle (two failures
        // so far); once it holds the address back, even a good code waits.
        let good = fx.phones.create_pairing("app", PhoneScope::View).unwrap();
        for _ in 0..THROTTLE_FREE_FAILURES - 2 {
            assert_eq!(pair("ZZZZ-ZZZZ").reply(&routes).await.status(), 401);
        }
        let held = pair(&good.short_code).reply(&routes).await;
        assert_eq!(held.status(), 429);
        assert!(held.headers().contains_key("retry-after"));
        // The held-back attempt did not spend the pairing.
        assert!(fx.phones.redeem(&good.short_code).is_ok());
    }

    #[tokio::test]
    async fn a_viewing_socket_gets_events_and_cannot_send() {
        let mut fx = fixture();
        let (token, phone_id) = paired_token(&fx.phones, PhoneScope::View);
        fx.events
            .send(HarnessEvent::TextDelta("before".into()))
            .unwrap();
        assert_eq!(fx._desktop.live.recv().await.unwrap().seq, 1);
        let mut client = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        client
            .send_text(
                json!({"type": "hello", "token": token, "chat_id": fx.chat_id, "after_seq": null})
                    .to_string(),
            )
            .await;
        let opened = recv_json(&mut client).await;
        assert_eq!(opened["type"], "opened");
        assert_eq!(opened["protocol"], 1);
        assert_eq!(opened["scope"], "view");
        let history = recv_json(&mut client).await;
        assert_eq!(history["type"], "history");
        let mut canonical_opened = opened.clone();
        canonical_opened["chat_id"] = json!("<chat>");
        let mut wire = vec![canonical_opened, history];

        let head = fx.chats.list()[0].attached_clients;
        assert_eq!(head, 2, "the phone attaches like a desktop client");
        fx.events
            .send(HarnessEvent::TextDelta("live".into()))
            .unwrap();
        let live = recv_json(&mut client).await;
        assert_eq!(live["type"], "event");
        assert_eq!(live["event"]["kind"], "harness");
        assert_eq!(live["event"]["event"]["data"], "live");
        wire.push(live.clone());
        let first_seq = live["seq"].as_u64().unwrap();
        assert!(first_seq >= 1);

        // Anything the phone sends is refused and never reaches Claude,
        // the act commands included.
        for message in [
            json!({"type": "interrupt"}).to_string(),
            json!({"type": "send", "id": uuid::Uuid::new_v4().to_string(), "text": "hi"})
                .to_string(),
            json!({"type": "command", "command": {"type": "interrupt"}}).to_string(),
            "not even json".to_string(),
        ] {
            client.send_text(message).await;
            let refused = recv_json(&mut client).await;
            assert_eq!(refused["type"], "refused");
            wire.push(refused);
        }
        assert!(fx.commands.try_recv().is_err());

        // Revoking closes the socket.
        assert_eq!(fx.phones.revoke(&phone_id), Ok(true));
        let revoked = recv_json(&mut client).await;
        assert_eq!(revoked["type"], "revoked");
        wire.push(revoked);
        super::native_chat_tests::socket_golden(json!(wire));
        let closed = tokio::time::timeout(Duration::from_secs(5), client.recv())
            .await
            .unwrap();
        // A close frame, or the socket already gone.
        assert!(match closed {
            Ok(message) => message.is_close(),
            Err(_) => true,
        });
    }

    #[tokio::test]
    async fn an_acting_socket_sends_answers_and_interrupts() {
        for scope in [PhoneScope::Act, PhoneScope::Full] {
            let mut fx = fixture();
            let mut client = open_socket(&fx, scope).await;

            // A message reaches Claude with the page's id and no images, and
            // comes back to the phone as the chat's echo.
            let id = uuid::Uuid::new_v4().to_string();
            client
                .send_text(json!({"type": "send", "id": id, "text": "run the tests"}).to_string())
                .await;
            assert_eq!(
                next_command(&mut fx).await,
                HarnessCommand::SendUserMessage(UserPrompt {
                    text: "run the tests".into(),
                    images: Vec::new(),
                    id: Some(id.clone()),
                })
            );
            let echo = next_event(&mut client).await;
            assert_eq!(echo["type"], "user_message_echo");
            assert_eq!(echo["data"]["id"], id.as_str());
            assert_eq!(echo["data"]["text"], "run the tests");
            assert_eq!(echo["data"]["image_count"], 0);

            // An answer, in the chat page's decision shape, to a prompt that
            // is waiting.
            fx.events
                .send(crate::chat::types::HarnessEvent::RuntimeRequest {
                    request_id: "r1".into(),
                    tool_use_id: "t1".into(),
                    kind: crate::chat::types::RuntimeRequestKind::Permission {
                        tool_name: "Bash".into(),
                        input: json!({"command": "cargo test"}),
                        suggestions: Vec::new(),
                        decision_reason: None,
                    },
                })
                .unwrap();
            assert_eq!(next_event(&mut client).await["type"], "runtime_request");
            client
                .send_text(
                    json!({"type": "answer", "request_id": "r1", "decision": {"kind": "allow"}})
                        .to_string(),
                )
                .await;
            assert_eq!(
                next_command(&mut fx).await,
                HarnessCommand::Answer {
                    request_id: "r1".into(),
                    decision: RuntimeDecision::Allow {
                        updated_input: None,
                        remember: None,
                    },
                }
            );
            let deny = json!({"type": "answer", "request_id": "r1",
            "decision": {"kind": "deny", "message": "not now"}});
            client.send_text(deny.to_string()).await;
            assert_eq!(recv_json(&mut client).await["type"], "refused");
            assert!(fx.commands.try_recv().is_err());
            // Once resolved (by any client), a late answer goes no further.
            fx.events
                .send(crate::chat::types::HarnessEvent::RuntimeRequestResolved {
                    request_id: "r1".into(),
                })
                .unwrap();
            assert_eq!(
                next_event(&mut client).await["type"],
                "runtime_request_resolved"
            );
            client.send_text(deny.to_string()).await;
            let late = recv_json(&mut client).await;
            assert_eq!(late["type"], "refused");
            assert_eq!(late["request_id"], "r1");

            client
                .send_text(json!({"type": "interrupt"}).to_string())
                .await;
            assert_eq!(next_command(&mut fx).await, HarnessCommand::Interrupt);
            assert!(fx.commands.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn malformed_oversized_or_forbidden_commands_never_reach_claude() {
        let mut fx = fixture();
        let mut client = open_socket(&fx, PhoneScope::Act).await;
        let id = uuid::Uuid::new_v4().to_string();
        let cases = [
            ("not json".to_string(), "invalid"),
            (json!({"text": "no type"}).to_string(), "invalid"),
            (
                json!({"type": "send", "text": "no id"}).to_string(),
                "invalid",
            ),
            (json!({"type": "send", "id": id}).to_string(), "invalid"),
            (
                json!({"type": "send", "id": "not-a-uuid", "text": "hi"}).to_string(),
                "invalid",
            ),
            (
                json!({"type": "send", "id": id, "text": "  \n "}).to_string(),
                "invalid",
            ),
            (
                json!({"type": "send", "id": id, "text": "x".repeat(MAX_PHONE_PROMPT_BYTES + 1)})
                    .to_string(),
                "invalid",
            ),
            (
                json!({"type": "answer", "request_id": "r1", "decision": {"kind": "maybe"}})
                    .to_string(),
                "invalid",
            ),
            (
                json!({"type": "answer", "request_id": "nobody-asked",
                    "decision": {"kind": "allow"}})
                .to_string(),
                "refused",
            ),
            // Never from a phone: stopping the chat, its model or mode,
            // withdrawing, or a raw harness command.
            (json!({"type": "shutdown"}).to_string(), "refused"),
            (
                json!({"type": "set_model", "data": "opus"}).to_string(),
                "refused",
            ),
            (
                json!({"type": "set_permission_mode", "data": "bypassPermissions"}).to_string(),
                "refused",
            ),
            (
                json!({"type": "send_user_message", "data": {"text": "hi", "images": []}})
                    .to_string(),
                "refused",
            ),
        ];
        for (message, expected) in cases {
            client.send_text(message.clone()).await;
            let reply = recv_json(&mut client).await;
            assert_eq!(reply["type"], expected, "{message:.80}: {reply}");
            assert!(reply["message"].as_str().is_some_and(|m| !m.is_empty()));
        }
        // The oversized message is named by its id, so the page can mark
        // it unsent.
        client
            .send_text(
                json!({"type": "send", "id": id, "text": "x".repeat(MAX_PHONE_PROMPT_BYTES + 1)})
                    .to_string(),
            )
            .await;
        assert_eq!(recv_json(&mut client).await["id"], id.as_str());
        client.send(Message::binary(b"{}".to_vec())).await;
        assert_eq!(recv_json(&mut client).await["type"], "invalid");
        assert!(fx.commands.try_recv().is_err());

        // A message past the socket's cap ends the socket instead.
        client
            .send_text("x".repeat(MAX_SOCKET_MESSAGE_BYTES + 1))
            .await;
        let closed = tokio::time::timeout(Duration::from_secs(5), client.recv())
            .await
            .unwrap();
        assert!(match closed {
            Ok(message) => message.is_close(),
            Err(_) => true,
        });
        assert!(fx.commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn socket_uses_the_hosts_frozen_attachment_history() {
        struct SnapshotHost(Arc<ClaudeChatRegistry>);
        impl super::super::PhoneHost for SnapshotHost {
            fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
                Ok((vec![], vec![]))
            }
            fn history(&self, _: &str) -> Result<Option<Vec<Value>>, String> {
                panic!("an attach must not fetch newer history")
            }
            fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
                let mut attachment = self.0.attach(id, after)?;
                attachment.history = Some(vec![json!({"type":"user_prompt","text":"frozen"})]);
                Some(attachment)
            }
        }
        let mut fx = fixture();
        fx.state.host = Arc::new(SnapshotHost(fx.chats.clone()));
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let mut client = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        client
            .send_text(json!({"type":"hello","token":token,"chat_id":fx.chat_id}).to_string())
            .await;
        assert_eq!(recv_json(&mut client).await["type"], "opened");
        assert_eq!(recv_json(&mut client).await["events"][0]["text"], "frozen");
    }

    fn transcript_line(kind: &str, content: Value) -> String {
        format!("{}\n", json!({"type":kind, "message":{"content":content}}))
    }

    fn generated_turn(prompt: &str, text: &str, replies: usize) -> String {
        let mut turn = transcript_line("user", json!(prompt));
        for _ in 0..replies {
            turn.push_str(&transcript_line(
                "assistant",
                json!([{"type":"text","text":text}]),
            ));
        }
        turn
    }

    #[test]
    fn claude_pages_keep_whole_turns_and_accept_an_empty_transcript() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture.jsonl");
        let newest = |text: &str| {
            std::fs::write(&path, text).unwrap();
            history_page_from_path(&path, "fixture", None).unwrap()
        };
        let empty = newest("");
        assert_eq!(json!(empty), json!({"events":[],"start":0,"before":null}));
        let open = newest(&generated_turn("Only open turn", "running", 1));
        assert!(open.before.is_none());
        assert_eq!(open.events[0]["text"], "Only open turn");

        let prior = generated_turn("Earlier", "old", 1);
        let mut large = generated_turn("Large turn", "tool work", 399);
        large.push_str(&format!(
            "{}\n",
            json!({
                "type":"attachment", "attachment":{
                    "type":"queued_command", "commandMode":"prompt", "prompt":"Queued prompt"
                }
            })
        ));
        large.push_str(&transcript_line(
            "user",
            json!(
            "GitTerm delivery (not typed by the user):\nWorker done.\nGitTerm delegation: worker-1"
        ),
        ));
        large.push_str(&transcript_line(
            "assistant",
            json!([{"type":"text","text":"after delivery"}]),
        ));
        let page = newest(&(prior + &large));
        assert_eq!(page.events[0]["text"], "Large turn");
        assert!(page
            .events
            .iter()
            .any(|event| event["text"] == "Queued prompt"));
        assert!(page
            .events
            .iter()
            .any(|event| event.get("delivery").is_some()));
        assert!(page.events.len() > 400 && page.before.is_some());
        let earlier = history_page_from_path(&path, "fixture", page.before.as_deref()).unwrap();
        assert_eq!(earlier.events[0]["text"], "Earlier");
        assert!(earlier.before.is_none());

        let huge = "x".repeat(1_010_000);
        let by_bytes = newest(
            &(generated_turn("Small turn", "short", 1)
                + &generated_turn("Oversized by bytes", &huge, 1)),
        );
        assert_eq!(by_bytes.events[0]["text"], "Oversized by bytes");
        assert!(by_bytes.before.is_some() && json!(by_bytes).to_string().len() > 1_000_000);
    }

    #[tokio::test]
    async fn negotiated_claude_pages_keep_legacy_shapes_and_validate_a_growing_transcript() {
        struct PageHost {
            chats: Arc<ClaudeChatRegistry>,
            path: PathBuf,
        }
        impl super::super::PhoneHost for PageHost {
            fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
                Ok((vec![], vec![]))
            }
            fn history(&self, _: &str) -> Result<Option<Vec<Value>>, String> {
                history_events_from_path(&self.path).map(Some)
            }
            fn history_page(
                &self,
                session: &str,
                before: Option<&str>,
            ) -> Result<Option<HistoryPage>, HistoryPageError> {
                history_page_from_path(&self.path, session, before).map(Some)
            }
            fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
                let mut attachment = self.chats.attach(id, after)?;
                attachment.opened.claude_session_id = Some("fixture-session".into());
                Some(attachment)
            }
            fn capabilities(&self) -> &[&str] {
                &[PAGES_CAPABILITY, READY_CAPABILITY]
            }
        }

        let mut fx = fixture();
        let path = fx._dir.path().join("fixture.jsonl");
        let transcript: String = (0..2_500)
            .map(|turn| generated_turn(&format!("Prompt {turn}"), &"x".repeat(3_000), 2))
            .collect();
        std::fs::write(&path, &transcript).unwrap();
        fx.state.host = Arc::new(PageHost {
            chats: fx.chats.clone(),
            path: path.clone(),
        });
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let filters = routes(fx.state.clone());
        let mut legacy = warp::test::ws()
            .path("/api/ws")
            .handshake(filters.clone())
            .await
            .unwrap();
        legacy
            .send_text(json!({"type":"hello","token":token,"chat_id":fx.chat_id}).to_string())
            .await;
        assert!(recv_json(&mut legacy).await.get("capabilities").is_none());
        let legacy_history = recv_json(&mut legacy).await;
        assert_eq!(legacy_history["events"].as_array().unwrap().len(), 10_000);
        assert!(legacy_history.get("before").is_none());
        drop(legacy);

        let mut phone = warp::test::ws()
            .path("/api/ws")
            .handshake(filters.clone())
            .await
            .unwrap();
        phone
            .send_text(
                json!({"type":"hello","token":token,"chat_id":fx.chat_id,
            "capabilities":[READY_CAPABILITY,PAGES_CAPABILITY]})
                .to_string(),
            )
            .await;
        let opened = recv_json(&mut phone).await;
        assert_eq!(
            opened["capabilities"],
            json!([READY_CAPABILITY, PAGES_CAPABILITY])
        );
        let page = recv_json(&mut phone).await;
        assert_eq!(page["type"], "history");
        assert!(page.to_string().len() < 1_500_000);
        let events = page["events"].as_array().unwrap();
        assert!(events.len() <= 400);
        assert!(events.len() < 10_000);
        assert_eq!(events.len() % 4, 0);
        assert_eq!(events[0]["type"], "user_prompt");
        assert_eq!(recv_json(&mut phone).await["type"], "ready");

        let http = |session: &str, cursor: Option<&str>, paged: bool| {
            let path = match cursor {
                Some(cursor) => format!("/api/history?session={session}&before={cursor}"),
                None => format!("/api/history?session={session}"),
            };
            let request = warp::test::request()
                .path(&path)
                .header("authorization", format!("Bearer {token}"));
            if paged {
                request.header(CAPABILITIES_HEADER, PAGES_CAPABILITY)
            } else {
                request
            }
        };
        let http_legacy = http("fixture-session", None, false).reply(&filters).await;
        let body: Value = serde_json::from_slice(http_legacy.body()).unwrap();
        assert_eq!(
            body,
            json!({"session_id":"fixture-session","events":legacy_history["events"]})
        );
        let cursor = page["before"].as_str().unwrap();
        let before_growth = http("fixture-session", Some(cursor), true)
            .reply(&filters)
            .await;
        assert_eq!(before_growth.status(), StatusCode::OK);
        // Continue what was an open turn at EOF, then start a new one.
        let grown = transcript.clone()
            + &transcript_line("assistant", json!([{"type":"text","text":"continued"}]))
            + &generated_turn("New prompt", "new answer", 1);
        std::fs::write(&path, grown).unwrap();
        let after_growth = http("fixture-session", Some(cursor), true)
            .reply(&filters)
            .await;
        assert_eq!(before_growth.body(), after_growth.body());
        assert_eq!(
            http("other-session", Some(cursor), true)
                .reply(&filters)
                .await
                .status(),
            StatusCode::CONFLICT
        );

        std::fs::write(&path, transcript.replacen("Prompt 2499", "Edited 2499", 1)).unwrap();
        let changed = http("fixture-session", Some(cursor), true)
            .reply(&filters)
            .await;
        assert_eq!(changed.status(), StatusCode::CONFLICT);
        assert_eq!(
            serde_json::from_slice::<Value>(changed.body()).unwrap(),
            json!({"error":"history_changed"})
        );
        let fresh = http("fixture-session", None, true).reply(&filters).await;
        let fresh: Value = serde_json::from_slice(fresh.body()).unwrap();
        assert_ne!(fresh["before"], page["before"]);
    }

    #[tokio::test]
    async fn acp_socket_keeps_full_buffer_when_phone_offers_pages() {
        struct AcpHost(Arc<Chat>);
        impl super::super::PhoneHost for AcpHost {
            fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
                Ok((vec![], vec![]))
            }
            fn history(&self, _: &str) -> Result<Option<Vec<Value>>, String> {
                panic!("ACP uses its buffered events")
            }
            fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
                assert_eq!(id, self.0.chat_id());
                self.0.attach_acp_phone(after)
            }
            fn capabilities(&self) -> &[&str] {
                &[PAGES_CAPABILITY, READY_CAPABILITY]
            }
        }
        let mut fx = fixture();
        let acp = super::super::claude_chats::test_acp_chat();
        let id = acp.chat_id().to_owned();
        fx.state.host = Arc::new(AcpHost(acp));
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let mut phone = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        phone
            .send_text(
                json!({"type":"hello","token":token,"chat_id":id,
            "capabilities":[READY_CAPABILITY,PAGES_CAPABILITY]})
                .to_string(),
            )
            .await;
        let opened = recv_json(&mut phone).await;
        assert_eq!(opened["capabilities"], json!([READY_CAPABILITY]));
        let history = recv_json(&mut phone).await;
        assert!(history.get("before").is_none());
        assert_eq!(history["events"].as_array().unwrap().len(), 2);
        assert_eq!(
            history["events"][0]["event"]["data"],
            "First buffered event"
        );
        assert_eq!(history["events"][1]["event"]["data"], "Last buffered event");
        assert_eq!(recv_json(&mut phone).await["type"], "ready");
    }

    #[tokio::test]
    async fn chat_ready_negotiates_legacy_frames_and_reports_history_failure() {
        struct ReadyHost {
            chats: Arc<ClaudeChatRegistry>,
            fail: bool,
        }
        impl super::super::PhoneHost for ReadyHost {
            fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
                Ok((vec![], vec![]))
            }
            fn history(&self, _: &str) -> Result<Option<Vec<Value>>, String> {
                if self.fail {
                    Err("fixture read failure".into())
                } else {
                    Ok(Some(vec![json!({"type":"user_prompt","text":"fixture"})]))
                }
            }
            fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
                let mut attachment = self.chats.attach(id, after)?;
                attachment.opened.claude_session_id = Some("fixture-session".into());
                Some(attachment)
            }
            fn capabilities(&self) -> &[&str] {
                &[READY_CAPABILITY]
            }
        }

        for fail in [false, true] {
            let mut fx = fixture();
            fx.state.host = Arc::new(ReadyHost {
                chats: fx.chats.clone(),
                fail,
            });
            let turn = HarnessEvent::TurnStarted {
                session_id: None,
                model: None,
            };
            fx.events.send(turn.clone()).unwrap();
            let standing = fx._desktop.live.recv().await.unwrap();
            let (token, _) = paired_token(&fx.phones, PhoneScope::Act);
            for negotiated in [false, true] {
                let filters = routes(fx.state.clone());
                let mut client = warp::test::ws()
                    .path("/api/ws")
                    .handshake(filters)
                    .await
                    .unwrap();
                let mut hello = json!({"type":"hello","token":token,"chat_id":fx.chat_id});
                let mut opened = json!({"type":"opened","protocol":1,"chat_id":fx.chat_id,
                    "claude_session_id":"fixture-session","head_seq":fx._desktop.chat.head_seq(),"gap":false,"scope":"act"});
                if negotiated {
                    hello["capabilities"] = json!([READY_CAPABILITY]);
                    opened["capabilities"] = json!([READY_CAPABILITY]);
                    opened["runtime"] = json!(fx._desktop.chat.run_id());
                }
                client.send_text(hello.to_string()).await;
                assert_eq!(recv_json(&mut client).await, opened);
                if fail && negotiated {
                    assert_eq!(
                        recv_json(&mut client).await,
                        json!({"type":"error","message":"Could not load chat history"})
                    );
                    continue;
                }
                let events = if fail {
                    vec![]
                } else {
                    vec![json!({"type":"user_prompt","text":"fixture"})]
                };
                assert_eq!(
                    recv_json(&mut client).await,
                    json!({"type":"history","events":events})
                );
                assert_eq!(
                    recv_json(&mut client).await,
                    json!({"type":"event","seq":standing.seq,
                    "redelivered":true,"event":{"kind":"harness","event":turn}})
                );
                if negotiated {
                    assert_eq!(recv_json(&mut client).await, json!({"type":"ready"}));
                }
                fx.events
                    .send(HarnessEvent::TextDelta("live".into()))
                    .unwrap();
                assert_eq!(next_event(&mut client).await["data"], "live");
            }
        }
    }

    #[tokio::test]
    async fn handoff_closes_keep_alive_and_refuses_the_old_registry() {
        let fx = fixture();
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let server = spawn_owned(fx.state.clone(), SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let address = server.address;
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut sender, connection) = warp::hyper::client::conn::handshake(stream).await.unwrap();
        let connection = tokio::spawn(connection);
        let request = || {
            warp::hyper::Request::builder()
                .uri("/api/chats")
                .header("host", address.to_string())
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };
        let response = sender.send_request(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        warp::hyper::body::to_bytes(response.into_body())
            .await
            .unwrap();
        let listener = server.task.abort_handle();
        drop(server);
        let response = tokio::time::timeout(Duration::from_secs(5), sender.send_request(request()))
            .await
            .unwrap();
        assert!(response.is_err() || response.is_ok_and(|r| r.status() != StatusCode::OK));
        tokio::time::timeout(Duration::from_secs(5), connection)
            .await
            .unwrap()
            .unwrap()
            .ok();
        // Even a retained in-process route cannot authorize against the old list.
        assert!(fx
            .state
            .authorize(Some(&format!("Bearer {token}")), address.ip())
            .is_err());
        assert!(fx.phones.authenticate(&token).is_some());
        // Connection shutdown and listener-task teardown can complete on
        // different turns. Verify the port after the listener finishes.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !listener.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(std::net::TcpListener::bind(address).is_ok());
    }

    #[tokio::test]
    async fn handoff_closes_sockets_still_waiting_for_hello() {
        let fx = fixture();
        let server =
            spawn_owned(fx.state.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let mut client = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        drop(server);
        let closed = tokio::time::timeout(Duration::from_secs(5), client.recv())
            .await
            .expect("shutdown closes a socket before its hello timeout");
        assert!(closed.is_err() || closed.is_ok_and(|message| message.is_close()));
    }

    #[tokio::test]
    async fn handoff_during_history_sends_no_history_replay_or_live_frames() {
        struct PausedHistoryHost {
            chats: Arc<ClaudeChatRegistry>,
            started: tokio::sync::Notify,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl super::super::PhoneHost for PausedHistoryHost {
            fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
                Ok((vec![], vec![]))
            }
            fn history(&self, _: &str) -> Result<Option<Vec<Value>>, String> {
                self.started.notify_one();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                Ok(Some(vec![json!({"type":"user_prompt","text":"history"})]))
            }
            fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
                let mut attachment = self.chats.attach(id, after)?;
                attachment.opened.claude_session_id = Some("fixture-session".into());
                Some(attachment)
            }
        }
        let mut fx = fixture();
        let (release, receiver) = std::sync::mpsc::channel();
        let host = Arc::new(PausedHistoryHost {
            chats: fx.chats.clone(),
            started: tokio::sync::Notify::new(),
            release: Mutex::new(receiver),
        });
        fx.state.host = host.clone();
        fx.events
            .send(HarnessEvent::TextDelta("replay".into()))
            .unwrap();
        fx._desktop.live.recv().await.unwrap();
        let server =
            spawn_owned(fx.state.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let mut client = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        client
            .send_text(json!({"type":"hello","token":token,"chat_id":fx.chat_id}).to_string())
            .await;
        assert_eq!(recv_json(&mut client).await["type"], "opened");
        tokio::time::timeout(Duration::from_secs(5), host.started.notified())
            .await
            .unwrap();
        drop(server);
        fx.events
            .send(HarnessEvent::TextDelta("live".into()))
            .unwrap();
        release.send(()).unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), client.recv())
            .await
            .expect("shutdown closes a socket while history is loading");
        assert!(closed.is_err() || closed.is_ok_and(|message| message.is_close()));
    }

    #[tokio::test]
    async fn handoff_closes_live_sockets_without_sending_more_frames() {
        let fx = fixture();
        let server = spawn_owned(fx.state.clone(), SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let mut client = open_socket(&fx, PhoneScope::View).await;
        drop(server);
        fx.events
            .send(HarnessEvent::TextDelta("after shutdown".into()))
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), client.recv())
            .await
            .unwrap();
        assert!(closed.is_err() || closed.is_ok_and(|message| message.is_close()));
    }

    #[tokio::test]
    async fn a_socket_needs_a_valid_token_and_a_running_chat() {
        let fx = fixture();
        let (token, _) = paired_token(&fx.phones, PhoneScope::View);
        let hello = |token: &str, chat: &str| {
            json!({"type": "hello", "token": token, "chat_id": chat}).to_string()
        };

        let mut client = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        client.send_text(hello("wrong", &fx.chat_id)).await;
        assert_eq!(recv_json(&mut client).await["type"], "unauthorized");

        let mut client = warp::test::ws()
            .path("/api/ws")
            .handshake(routes(fx.state.clone()))
            .await
            .unwrap();
        client
            .send_text(hello(&token, "00000000-0000-0000-0000-000000000000"))
            .await;
        assert_eq!(recv_json(&mut client).await["type"], "not_running");
    }

    // Moved from the root chat_page tests when the Iced chat tab went
    // (stage 2(c)): the phone serves the same page.
    #[test]
    fn the_phone_chat_page_renders_edit_cards_and_inlines_its_renderers() {
        let html = phone_chat_html().unwrap();
        // Edit, MultiEdit and Write; the rest keep their JSON.
        assert!(html.contains("function lineDiff(a, b)"));
        assert!(html.contains("function editsOf(name, input)"));
        // Tool text only ever reaches the page as text.
        assert!(html.contains("el('span', 'ed-text', r.text === '' ? '\\u200b' : r.text)"));
        // The card's Open in review posts the absolute path to Rust.
        assert!(html.contains("postIpc({ type: 'open_review', path });"));
        assert!(!html.contains("/*__VENDOR_JS__*/"));
    }

    #[test]
    fn the_phone_chat_page_wraps_the_desktop_page() {
        let html = phone_chat_html().unwrap();
        assert!(html.contains("window.__appendEvent = function (event)"));
        assert!(html.contains(r#"name="viewport""#));
        // The shim comes after the page script that defines __appendEvent.
        let page_script = html.find("window.__appendEvent = function").unwrap();
        let shim = html.find("api/ws").unwrap();
        assert!(shim > page_script);
        assert!(html.trim_end().ends_with("</html>"));
    }

    #[test]
    fn event_frames_are_json_the_page_reads() {
        let frame = event_frame(
            &SeqEvent {
                seq: 7,
                json: r#"{"type":"text_delta","data":"hi"}"#.into(),
                exited: false,
                phone_json: None,
                fresh_divider: false,
                settings: None,
                plan_exit: false,
                checkout: None,
            },
            true,
        );
        let value: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(value["type"], "event");
        assert_eq!(value["seq"], 7);
        assert_eq!(value["redelivered"], true);
        assert_eq!(value["event"]["kind"], "harness");
        assert_eq!(value["event"]["event"]["data"], "hi");
    }

    #[test]
    fn session_ids_are_plain_names() {
        assert!(valid_session_id("0b9f-abc_1"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("../x"));
        assert!(!valid_session_id("a/b"));
    }
}

#[cfg(test)]
#[allow(clippy::duplicate_mod)] // Shared characterization sources are loaded by multiple focused test modules.
#[path = "../../../../../tests/native-chat/native_chat_phone.rs"]
mod native_chat_tests;
