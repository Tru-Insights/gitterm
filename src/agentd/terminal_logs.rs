//! Request-driven terminal pages on one owner-only loopback capability URL.
mod page;
pub(super) mod render;
#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    convert::Infallible,
    future::Future,
    io,
    net::{SocketAddr, TcpListener},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hyper::{
    header::{self, HeaderValue},
    server::conn::AddrStream,
    service::{make_service_fn, service_fn},
    Body, Method, Request, Response, Server, StatusCode,
};
use ring::rand::{SecureRandom, SystemRandom};
use tokio::sync::{broadcast, watch, Semaphore};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{
    protocol::v6::{
        terminal_logs_server::TerminalLogs, OpenTerminalLogsRequest, OpenTerminalLogsResponse,
    },
    server::GitTermAgentService,
    sessions::{SessionHandle, SessionManager},
    stage4::host_settings::HostSettingsStore,
};
use gitterm_core::remote::{
    metadata::{CONNECTION, HOST},
    phone::phones::constant_time_eq,
};

pub(super) const CAPABILITY: &str = "logs_v1";
const DEFAULT_HISTORY: usize = 10_000;
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct State {
    token: [u8; 32],
    url: RwLock<Option<String>>,
    sessions: Arc<SessionManager>,
    scrollback: AtomicUsize,
    renders: Arc<Semaphore>,
    waiting: Semaphore,
    csp: HeaderValue,
    #[cfg(test)]
    rendered: AtomicUsize,
}

impl State {
    pub(super) fn new(sessions: Arc<SessionManager>) -> io::Result<Arc<Self>> {
        let mut token = [0; 32];
        SystemRandom::new()
            .fill(&mut token)
            .map_err(|_| io::Error::other("generate terminal-log token"))?;
        Ok(Arc::new(Self {
            token,
            url: RwLock::new(None),
            sessions,
            scrollback: AtomicUsize::new(DEFAULT_HISTORY),
            renders: Arc::new(Semaphore::new(2)),
            waiting: Semaphore::new(8),
            csp: page::csp(),
            #[cfg(test)]
            rendered: AtomicUsize::new(0),
        }))
    }

    pub(super) async fn run(
        self: Arc<Self>,
        mut activated: watch::Receiver<Option<Arc<HostSettingsStore>>>,
        stopping: CancellationToken,
    ) {
        let mut listener = None;
        loop {
            let store = activated.borrow_and_update().clone();
            if let Some(store) = store {
                let mut events = store.subscribe();
                loop {
                    let settings = store.snapshot();
                    let enabled = settings.settings.terminal_log_mirroring_enabled;
                    let scrollback = if settings
                        .groups
                        .iter()
                        .any(|key| key.name == "scrollback_lines")
                    {
                        settings.settings.scrollback_lines
                    } else {
                        DEFAULT_HISTORY
                    };
                    self.scrollback.store(scrollback, Ordering::Relaxed);
                    match (enabled, &listener) {
                        (true, None) => match self.listen().await {
                            Ok(started) => listener = Some(started),
                            Err(error) => eprintln!("[terminal logs] listen: {error}"),
                        },
                        (false, Some(_)) => self.stop(&mut listener).await,
                        _ => {}
                    }
                    tokio::select! {
                        biased;
                        () = stopping.cancelled() => {
                            self.stop(&mut listener).await;
                            return;
                        }
                        changed = activated.changed() => {
                            if changed.is_err() {
                                self.stop(&mut listener).await;
                                return;
                            }
                            break;
                        }
                        changed = async {
                            loop {
                                match events.recv().await {
                                    Ok(group) if !matches!(group.name.as_str(),
                                        "terminal_log_mirroring_enabled" | "scrollback_lines") => {}
                                    changed => break changed,
                                }
                            }
                        } => match changed {
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            } else {
                self.stop(&mut listener).await;
                tokio::select! {
                    () = stopping.cancelled() => return,
                    changed = activated.changed() => if changed.is_err() { return; }
                }
            }
        }
    }

    async fn listen(self: &Arc<Self>) -> io::Result<Listener> {
        let (socket, addr) = tokio::task::spawn_blocking(|| {
            let socket = TcpListener::bind(("127.0.0.1", 0))?;
            let addr = socket.local_addr()?;
            socket.set_nonblocking(true)?;
            Ok::<_, io::Error>((socket, addr))
        })
        .await
        .map_err(io::Error::other)??;

        let stopping = CancellationToken::new();
        let aborting = CancellationToken::new();
        let state = self.clone();
        let signal = stopping.clone();
        let hosts = Arc::new([
            format!("127.0.0.1:{}", addr.port()),
            format!("localhost:{}", addr.port()),
        ]);
        let service = make_service_fn(move |io: &AddrStream| {
            let remote = io.remote_addr();
            let state = state.clone();
            let signal = signal.clone();
            let hosts = hosts.clone();
            std::future::ready(Ok::<_, Infallible>(service_fn(move |request| {
                let state = state.clone();
                let signal = signal.clone();
                let hosts = hosts.clone();
                async move { Ok::<_, Infallible>(state.respond(request, remote, &hosts, &signal).await) }
            })))
        });
        let server = Server::from_tcp(socket)
            .map_err(io::Error::other)?
            .executor(Connections(aborting.clone()))
            .http1_keepalive(false)
            .http1_header_read_timeout(Duration::from_secs(5))
            .serve(service)
            .with_graceful_shutdown(stopping.clone().cancelled_owned());
        let sessions = self.sessions.clone();
        tokio::task::spawn_blocking(move || sessions.set_log_mirroring(true))
            .await
            .map_err(io::Error::other)?;
        *self.url.write().expect("terminal log URL poisoned") = Some(format!(
            "http://{addr}/{}/",
            URL_SAFE_NO_PAD.encode(self.token),
        ));
        let state = self.clone();
        let cancelled = stopping.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = server.await {
                eprintln!("[terminal logs] HTTP listener: {error}");
            }
            if !cancelled.is_cancelled() {
                state.clear_url();
                state.trim_buffers().await;
            }
        });
        Ok(Listener {
            stopping,
            aborting,
            task,
        })
    }

    fn clear_url(&self) {
        *self.url.write().expect("terminal log URL poisoned") = None;
    }

    async fn trim_buffers(&self) {
        let sessions = self.sessions.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || sessions.set_log_mirroring(false)).await
        {
            eprintln!("[terminal logs] trim session buffers: {error}");
        }
    }

    async fn stop(&self, listener: &mut Option<Listener>) {
        if let Some(mut listener) = listener.take() {
            self.clear_url();
            listener.stopping.cancel();
            let drain = async {
                match tokio::time::timeout(STOP_TIMEOUT, &mut listener.task).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => eprintln!("[terminal logs] stop listener: {error}"),
                    Err(_) => {
                        listener.aborting.cancel();
                        listener.task.abort();
                    }
                }
            };
            tokio::join!(drain, self.trim_buffers());
        }
    }

    async fn respond(
        &self,
        request: Request<Body>,
        remote: SocketAddr,
        hosts: &[String; 2],
        stopping: &CancellationToken,
    ) -> Response<Body> {
        let route = || {
            if stopping.is_cancelled()
                || !remote.ip().is_loopback()
                || !request.headers().get(HOST).is_some_and(|value| {
                    hosts.iter().any(|host| value.as_bytes() == host.as_bytes())
                })
                || request.headers().get_all(HOST).iter().count() != 1
            {
                return None;
            }
            let (token, path) = request.uri().path().strip_prefix('/')?.split_once('/')?;
            // Base64url without padding is 43 bytes for a 32-byte token.
            if token.len() != 43 {
                return None;
            }
            let mut decoded = [0; 32];
            if URL_SAFE_NO_PAD.decode_slice(token, &mut decoded).ok()? != decoded.len()
                || !constant_time_eq(&self.token, &decoded)
            {
                return None;
            }
            if path.is_empty() {
                Some(Route::Index)
            } else {
                let segment = path.strip_prefix("s/")?;
                if segment.contains(['/', '+', '&', '=']) {
                    return None;
                }
                let (id, _) = url::form_urlencoded::parse(segment.as_bytes()).next()?;
                self.sessions
                    .log_session(&id)
                    .map(|session| Route::Session(id, session))
            }
        };
        let Some(route) = route() else {
            return self.response(StatusCode::NOT_FOUND, String::new(), false);
        };
        let head = *request.method() == Method::HEAD;
        if !head && *request.method() != Method::GET {
            let mut response = self.response(StatusCode::METHOD_NOT_ALLOWED, String::new(), false);
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return response;
        }
        match self.render(route, stopping).await {
            Ok(page) if !stopping.is_cancelled() => self.response(StatusCode::OK, page, head),
            Err(status) if !stopping.is_cancelled() => self.response(status, String::new(), head),
            _ => self.response(StatusCode::NOT_FOUND, String::new(), head),
        }
    }

    async fn render(
        &self,
        route: Route<'_>,
        stopping: &CancellationToken,
    ) -> Result<String, StatusCode> {
        let (id, session) = match route {
            Route::Index => (None, None),
            Route::Session(id, handle) => (Some(id), Some(handle)),
        };
        let session_lane = session.as_ref().map(|session| session.log_render_lane());
        let permits = async {
            let immediate = match &session_lane {
                Some(lane) => lane.clone().try_acquire_owned().ok().map(Some),
                None => Some(None),
            };
            if let Some(one) = immediate {
                if let Ok(total) = self.renders.clone().try_acquire_owned() {
                    return Ok::<_, StatusCode>((one, total));
                }
            }
            let _waiting = self
                .waiting
                .try_acquire()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let one = match session_lane {
                Some(lane) => Some(lane.acquire_owned().await.expect("render lane is open")),
                None => None,
            };
            let total = self
                .renders
                .clone()
                .acquire_owned()
                .await
                .expect("render lane is open");
            Ok((one, total))
        };
        let permits = tokio::select! {
            biased;
            () = stopping.cancelled() => return Err(StatusCode::NOT_FOUND),
            permits = permits => permits?,
        };
        let scrollback = self.scrollback.load(Ordering::Relaxed);
        let signal = stopping.clone();
        let sessions = self.sessions.clone();
        #[cfg(test)]
        if session.is_some() {
            self.rendered.fetch_add(1, Ordering::Relaxed);
        }
        let job = tokio::task::spawn_blocking(move || {
            let _permits = permits;
            if signal.is_cancelled() {
                return None;
            }
            match session {
                Some(session) => {
                    let (title, replay) = session.log_replay()?;
                    Some(page::session(&title, replay.render(scrollback)))
                }
                None => Some(page::index(sessions.log_index())),
            }
        });
        tokio::select! {
            () = stopping.cancelled() => Err(StatusCode::NOT_FOUND),
            result = job => match result {
                Ok(Some(page)) => Ok(page),
                Ok(None) => Err(StatusCode::NOT_FOUND),
                Err(error) => {
                    match id {
                        Some(id) => eprintln!("[terminal logs] render session {id}: {error}"),
                        None => eprintln!("[terminal logs] render index: {error}"),
                    }
                    Err(StatusCode::INTERNAL_SERVER_ERROR)
                }
            }
        }
    }

    fn response(&self, status: StatusCode, html: String, head: bool) -> Response<Body> {
        let length = html.len();
        let mut response = Response::new(if head {
            Body::empty()
        } else {
            Body::from(html)
        });
        *response.status_mut() = status;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        headers.insert(header::CONTENT_LENGTH, length.into());
        headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        headers.insert(header::CONTENT_SECURITY_POLICY, self.csp.clone());
        response
    }
}

struct Listener {
    stopping: CancellationToken,
    aborting: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

// Hyper runs each connection separately from the listener. Close those
// sockets as well if their graceful shutdown deadline expires.
#[derive(Clone)]
struct Connections(CancellationToken);

impl<F: Future<Output = ()> + Send + 'static> hyper::rt::Executor<F> for Connections {
    fn execute(&self, connection: F) {
        let aborting = self.0.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = aborting.cancelled() => {}
                () = connection => {}
            }
        });
    }
}

enum Route<'a> {
    Index,
    Session(Cow<'a, str>, Arc<SessionHandle>),
}

pub(super) struct LogsService {
    pub(super) state: Arc<State>,
    pub(super) agent: GitTermAgentService,
    pub(super) distinct_legacy_owner: bool,
}

#[tonic::async_trait]
impl TerminalLogs for LogsService {
    async fn open_terminal_logs(
        &self,
        request: tonic::Request<OpenTerminalLogsRequest>,
    ) -> Result<tonic::Response<OpenTerminalLogsResponse>, Status> {
        if request.metadata().contains_key(CONNECTION)
            || !(super::local_owner_server::owner_proof(&request).is_some()
                || self.distinct_legacy_owner && self.agent.is_local(&request))
        {
            return Err(Status::permission_denied("local owner required"));
        }
        let url = self
            .state
            .url
            .read()
            .expect("terminal log URL poisoned")
            .clone()
            .ok_or_else(|| Status::failed_precondition("terminal log listener is unavailable"))?;
        Ok(tonic::Response::new(OpenTerminalLogsResponse { url }))
    }
}
