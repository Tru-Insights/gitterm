//! Relay the remote service allowlist on the proven local
//! listener. HTTP bodies and trailers flow through the two HTTP/2 streams.
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use gitterm_core::remote::metadata::{self, AUTHORIZATION, CONNECTION};
use http_body::Frame;
use tokio::sync::OnceCell;
use tonic::body::{boxed, BoxBody};
use tonic::codegen::{http, Body, BoxFuture, Bytes, Context, Pin, Poll, Service};
use tonic::server::NamedService;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Request, Status};

use super::connection_credentials::REENTER;
use super::connections::{ConnectionsStore, Target};
use crate::agentd::{protocol::v6 as pb, stage7_stream::Journal};

mod compat;
mod health;
use super::rpc::Stage4Services;
use crate::agentd::device_identity::DeviceSignal;
use crate::agentd::local_owner_server::owner_proof;
pub(in crate::agentd) use health::{HostsRpc, CAPABILITY as HOSTS_CAPABILITY};

pub const STREAM_LIMIT: usize = 256;

pub struct Relay {
    channels: Mutex<HashMap<String, ChannelEntry>>,
    health: Arc<Mutex<Journal<String, pb::HostConnectionHealth>>>,
    epoch: String,
    compat: compat::Feeds,
    monitors: health::Monitors,
    streams: Arc<Mutex<HashMap<String, (usize, bool)>>>,
}

impl Default for Relay {
    fn default() -> Self {
        Self {
            channels: Mutex::default(),
            health: Arc::default(),
            epoch: uuid::Uuid::new_v4().to_string(),
            compat: compat::Feeds::default(),
            monitors: health::Monitors::default(),
            streams: Arc::default(),
        }
    }
}

struct ChannelEntry {
    link: Arc<health::Link>,
    config: Arc<OnceCell<Result<Endpoint, &'static str>>>,
    current: Weak<Transport>,
    // Keep Stage 4's existing transport lifetime for its callers. Stage 7
    // alone holds the same channel only through its active stream leases.
    legacy: Option<Arc<Transport>>,
    retain: bool,
}

struct Transport {
    channel: Channel,
    link: Arc<health::Link>,
}

#[derive(Clone)]
struct Remote {
    transport: Arc<Transport>,
    bearer: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
    header: http::HeaderValue,
    token: String,
}

impl Remote {
    async fn verify_if_needed(&self) {
        if let Some(probe) = self.transport.link.try_probe(false) {
            let _ = probe.run(self).await;
        }
    }

    fn probe(&self) {
        let link = &self.transport.link;
        if let Some(probe) = link.try_probe(false) {
            let remote = self.clone();
            tokio::spawn(async move {
                let link = &remote.transport.link;
                tokio::select! {
                    biased;
                    _ = link.changed.cancelled() => {},
                    _ = probe.run(&remote) => {},
                }
            });
        }
    }

    #[allow(clippy::result_large_err)] // Keep the relay's typed gRPC errors.
    async fn forward(
        &self,
        request: http::Request<BoxBody>,
    ) -> Result<http::Response<BoxBody>, Status> {
        let link = &self.transport.link;
        let socket = link.socket_opened.notified();
        let mut channel = self.transport.channel.clone();
        let call = async {
            std::future::poll_fn(|cx| channel.poll_ready(cx))
                .await
                .map_err(|_| unavailable())?;
            channel.call(request).await.map_err(|_| unavailable())
        };
        tokio::pin!(socket, call);
        loop {
            tokio::select! {
                biased;
                _ = &mut socket => {
                    socket.set(link.socket_opened.notified());
                    self.probe();
                }
                response = &mut call => {
                    if response.as_ref().is_ok_and(|response| response.status().is_success()
                        && Status::from_header_map(response.headers())
                            .is_none_or(|status| status.code() == tonic::Code::Ok))
                    {
                        self.probe();
                    }
                    return response;
                }
            }
        }
    }

    fn agent(&self) -> pb::git_term_agent_client::GitTermAgentClient<Channel> {
        pb::git_term_agent_client::GitTermAgentClient::new(self.transport.channel.clone())
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        let metadata = request.metadata_mut();
        metadata.insert(AUTHORIZATION, self.bearer.clone());
        metadata.insert(
            metadata::WORKSPACE_CAPABILITY,
            gitterm_core::remote::catalog::CAPABILITY
                .parse()
                .expect("static capability"),
        );
        metadata.insert(metadata::STAGE7_CAPABILITY, "v1".parse().unwrap());
        request.set_timeout(Duration::from_secs(10));
        request
    }
}

struct Slot {
    streams: Arc<Mutex<HashMap<String, (usize, bool)>>>,
    device: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut streams = self.streams.lock().expect("relay stream count poisoned");
        let count = streams.get_mut(&self.device).expect("slot has a counter");
        count.0 -= 1;
        count.1 = false;
        if count.0 == 0 {
            streams.remove(&self.device);
        }
    }
}

fn unavailable() -> Status {
    Status::unavailable("Remote agent is unavailable")
}

fn next_retry(delay: &mut Duration) -> Duration {
    let wait = *delay;
    *delay = (wait * 2).min(Duration::from_secs(60));
    wait
}

#[allow(clippy::result_large_err)]
impl Relay {
    fn entry<'a>(
        &self,
        channels: &'a mut HashMap<String, ChannelEntry>,
        id: &str,
        target: &Target,
    ) -> Result<&'a mut ChannelEntry, Status> {
        if target.changed.is_cancelled() {
            return Err(changed_connection());
        }
        if channels
            .get(id)
            .is_none_or(|entry| !Arc::ptr_eq(&entry.link.changed, &target.changed))
        {
            let retain = channels.get(id).is_some_and(|entry| entry.retain);
            channels.insert(
                id.to_owned(),
                ChannelEntry {
                    link: Arc::new(health::Link::new(
                        id.into(),
                        self.health.clone(),
                        target.changed.clone(),
                    )),
                    config: Arc::default(),
                    current: Weak::new(),
                    legacy: None,
                    retain,
                },
            );
        }
        Ok(channels.get_mut(id).unwrap())
    }

    async fn link(
        &self,
        id: &str,
        target: &Target,
        retain: bool,
    ) -> Result<Arc<Transport>, Status> {
        let config = {
            let mut channels = self.channels.lock().expect("relay channels poisoned");
            let entry = self.entry(&mut channels, id, target)?;
            entry.retain |= retain;
            if let Some(transport) = entry.current.upgrade() {
                if entry.retain && entry.legacy.is_none() {
                    entry.legacy = Some(transport.clone());
                }
                return Ok(transport);
            }
            entry.config.clone()
        };
        let config = config
            .get_or_init(|| async {
                let endpoint = target.endpoint.clone();
                if endpoint.starts_with("https://") {
                    tokio::task::spawn_blocking(move || {
                        Self::endpoint(endpoint, ClientTlsConfig::new().with_enabled_roots())
                    })
                    .await
                    .unwrap_or(Err("Remote TLS setup stopped"))
                } else {
                    Self::endpoint(endpoint, ClientTlsConfig::new())
                }
            })
            .await;
        let mut channels = self.channels.lock().expect("relay channels poisoned");
        let entry = self.entry(&mut channels, id, target)?;
        if let Some(transport) = entry.current.upgrade() {
            return Ok(transport);
        }
        let config = match config {
            Ok(config) => config,
            Err(error) => {
                entry.link.lost(error);
                return Err(unavailable());
            }
        };
        let channel = config.connect_with_connector_lazy(health::Connector::new(&entry.link));
        entry.link.connecting();
        let transport = Arc::new(Transport {
            channel,
            link: entry.link.clone(),
        });
        entry.current = Arc::downgrade(&transport);
        if entry.retain {
            entry.legacy = Some(transport.clone());
        }
        Ok(transport)
    }

    fn endpoint(endpoint: String, tls: ClientTlsConfig) -> Result<Endpoint, &'static str> {
        let mut config =
            Endpoint::from_shared(endpoint.clone()).map_err(|_| "Invalid remote endpoint")?;
        if endpoint.starts_with("https://") {
            config = config
                .tls_config(tls)
                .map_err(|_| "Invalid remote TLS configuration")?;
        }
        Ok(config
            .connect_timeout(Duration::from_secs(5))
            .initial_connection_window_size(metadata::RELAY_CONNECTION_WINDOW)
            .initial_stream_window_size(metadata::RELAY_STREAM_WINDOW)
            .http2_keep_alive_interval(Duration::from_secs(20))
            .keep_alive_timeout(Duration::from_secs(20))
            .keep_alive_while_idle(true))
    }

    fn remote<'a>(
        &'a self,
        store: &'a ConnectionsStore,
        id: &'a str,
        retain: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Remote, Status>> + Send + 'a>> {
        Box::pin(async move {
            let target = store
                .target(id)
                .ok_or_else(|| Status::not_found("Connection is unavailable"))?;
            self.resolve(store, id, target, retain).await
        })
    }

    async fn resolve(
        &self,
        store: &ConnectionsStore,
        id: &str,
        target: Target,
        retain: bool,
    ) -> Result<Remote, Status> {
        let transport = self.link(id, &target, retain).await?;
        let token = tokio::select! {
            biased;
            _ = target.changed.cancelled() => return Err(changed_connection()),
            token = target.credential.resolve(store.root()) => token,
        };
        let Some(token) = token else {
            transport.link.lost(REENTER);
            if !target.credential_failed {
                let id = id.to_owned();
                let store = store.clone();
                store
                    .jobs
                    .clone()
                    .run(move || store.record_test(&id, target.revision, None, true))
                    .await
                    .map_err(super::rpc::writer_status)?
                    .map_err(super::rpc::handoff_status)?;
            }
            return Err(Status::failed_precondition(REENTER));
        };
        let mut bearer = format!("Bearer {token}")
            .parse::<tonic::metadata::MetadataValue<_>>()
            .map_err(|_| Status::failed_precondition(REENTER))?;
        bearer.set_sensitive(true);
        let mut header = http::HeaderValue::from_bytes(bearer.as_bytes())
            .map_err(|_| Status::failed_precondition(REENTER))?;
        header.set_sensitive(true);
        Ok(Remote {
            transport,
            bearer,
            header,
            token,
        })
    }

    pub(super) async fn test_connection(
        &self,
        store: &ConnectionsStore,
        id: &str,
    ) -> Result<(String, String), Status> {
        let remote = self.remote(store, id, true).await?;
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            remote
                .agent()
                .handshake(remote.request(pb::HandshakeRequest {
                    protocol_version: gitterm_core::remote::client::PROTOCOL_VERSION,
                    client_name: "GitTerm V6 desktop".into(),
                    client_version: env!("CARGO_PKG_VERSION").into(),
                })),
        )
        .await
        .map_err(|_| unavailable())??
        .into_inner();
        remote.transport.link.accept_hello(&response, &remote.token);
        Ok((
            response.agent_name.replace(&remote.token, "[redacted]"),
            response.agent_version.replace(&remote.token, "[redacted]"),
        ))
    }

    #[cfg(test)]
    pub(super) fn has_transport(&self, id: &str) -> bool {
        self.channels
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|entry| entry.current.strong_count() != 0)
    }

    fn slot(&self, device: &str) -> Result<Slot, Status> {
        let mut streams = self.streams.lock().expect("relay stream count poisoned");
        let (count, logged) = streams.entry(device.to_owned()).or_default();
        if *count == STREAM_LIMIT {
            if !*logged {
                eprintln!("[agent] relay stream limit reached");
                *logged = true;
            }
            return Err(Status::resource_exhausted("relay stream limit"));
        }
        *count += 1;
        Ok(Slot {
            streams: self.streams.clone(),
            device: device.into(),
        })
    }
}

#[derive(Clone)]
pub struct Relayed<S> {
    inner: S,
    services: Option<Arc<Stage4Services>>,
}

impl<S> Relayed<S> {
    pub fn new(inner: S, services: Option<Arc<Stage4Services>>) -> Self {
        Self { inner, services }
    }
}

impl<S: NamedService> NamedService for Relayed<S> {
    const NAME: &'static str = S::NAME;
}

impl<S> Service<http::Request<BoxBody>> for Relayed<S>
where
    S: Service<http::Request<BoxBody>, Response = http::Response<BoxBody>, Error = Infallible>,
    S::Future: Send + 'static,
{
    type Response = http::Response<BoxBody>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
        if !request.headers().contains_key(CONNECTION) {
            return Box::pin(self.inner.call(request));
        }
        let services = self.services.clone();
        Box::pin(async move {
            Ok(match services {
                Some(services) => forward(services, request)
                    .await
                    .unwrap_or_else(Status::into_http),
                None => Status::unavailable("Connection relay is unavailable").into_http(),
            })
        })
    }
}

pub const AGENT_SERVICE: &str = "gitterm.agent.v6.GitTermAgent";
const ARTIFACTS_SERVICE: &str = "gitterm.agent.v6.Artifacts";
pub const CATALOG_SERVICE: &str = "gitterm.agent.v6.WorkspaceCatalog";
const ATTENTION_SERVICE: &str = "gitterm.agent.v6.Attention";
const REPO_SERVICE: &str = "gitterm.agent.v6.Repo";
const FIND_SERVICE: &str = "gitterm.agent.v6.Find";
const MARKS_SERVICE: &str = "gitterm.agent.v6.ReviewMarks";

/// Classify allowlisted remote methods for stream accounting.
fn is_stream(path: &str) -> Option<bool> {
    let (service, method) = path.strip_prefix('/')?.split_once('/')?;
    if method.is_empty() || method.contains('/') {
        return None;
    }
    match service {
        AGENT_SERVICE => match method {
            "WatchTasks"
            | "WatchWorkerSummaries"
            | "ReadFile"
            | "AttachTerminal"
            | "ClaudeChat"
            | "AcpChat" => Some(true),
            "Handshake"
            | "ListWorkspaces"
            | "ListWorkerSummaries"
            | "ListDir"
            | "ListDocuments"
            | "GitStatus"
            | "GitDiff"
            | "ListSessions"
            | "StartSession"
            | "StopSession"
            | "ListChats"
            | "ChatPreview"
            | "StopAcpChat"
            | "ClaudeChatHistory"
            | "ListClaudeChats"
            | "CreatePhonePairing"
            | "ListPhones"
            | "RevokePhone" => Some(false),
            _ => None,
        },
        ARTIFACTS_SERVICE if method == "PrepareImage" => Some(false),
        ATTENTION_SERVICE => match method {
            "Watch" => Some(true),
            "SetFront" | "SetNotify" | "Visit" | "Ack" => Some(false),
            _ => None,
        },
        REPO_SERVICE => match method {
            "WatchCheckout" | "WatchBranches" | "Review" => Some(true),
            "SetDemand" | "GetDiff" | "AggregateReview" | "ReviewContext" | "ListBranches" => {
                Some(false)
            }
            _ => None,
        },
        FIND_SERVICE => match method {
            "Query" => Some(false),
            "Watch" | "WatchOverview" => Some(true),
            _ => None,
        },
        MARKS_SERVICE => match method {
            "Watch" => Some(true),
            "Get" | "Patch" => Some(false),
            _ => None,
        },
        CATALOG_SERVICE => match method {
            "Watch" => Some(true),
            "Snapshot" | "Mutate" | "ListHostRows" | "ListDesktopTabs" | "Admit"
            | "ResolveCheckout" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

#[allow(clippy::result_large_err)] // Preserve gRPC status codes from device authentication.
pub async fn watch_device<T: Send>(
    services: &Stage4Services,
    request: Request<T>,
) -> Result<(String, tokio::sync::watch::Receiver<DeviceSignal>, T), Status> {
    if owner_proof(&request).is_none() {
        return Err(Status::permission_denied("local owner proof required"));
    }
    let proof = request
        .metadata()
        .get(metadata::DEVICE_METADATA)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| Status::permission_denied("a verified desktop device is required"))?
        .to_owned();
    let identity = services
        .identity
        .clone()
        .ok_or_else(|| Status::unavailable("desktop identity is unavailable"))?;
    let (device, watch) = tokio::task::spawn_blocking(move || identity.watch(Some(&proof)))
        .await
        .map_err(|_| Status::unavailable("desktop identity is unavailable"))??;
    Ok((device.device_id, watch, request.into_inner()))
}

#[allow(clippy::result_large_err)] // Preserve gRPC status codes across the relay boundary.
fn forward(
    services: Arc<Stage4Services>,
    request: http::Request<BoxBody>,
) -> BoxFuture<http::Response<BoxBody>, Status> {
    Box::pin(forward_request(services, request))
}

#[allow(clippy::result_large_err)] // Preserve gRPC status codes across the relay boundary.
async fn forward_request(
    services: Arc<Stage4Services>,
    request: http::Request<BoxBody>,
) -> Result<http::Response<BoxBody>, Status> {
    let stream = is_stream(request.uri().path())
        .ok_or_else(|| Status::permission_denied("service cannot be relayed"))?;
    let (mut parts, body) = request.into_parts();
    let mut auth = http::Request::new(());
    std::mem::swap(auth.extensions_mut(), &mut parts.extensions);
    for key in [
        metadata::DEVICE_METADATA,
        metadata::STORES_HEADER,
        metadata::GPUI_INSTANCE,
        metadata::GPUI_ROOT,
        metadata::LOCAL_DESKTOP_PID,
    ] {
        if let Some(value) = parts.headers.get(key) {
            auth.headers_mut().insert(key, value.clone());
        }
    }
    let auth = Request::from_http(auth);
    if let Some(connection) = auth
        .extensions()
        .get::<crate::agentd::local_owner_server::LocalOwnerConnection>()
    {
        services.host.floor().check(auth.metadata())?;
        connection.stores.note(auth.metadata());
    }
    let (device, mut revocation, _) = watch_device(&services, auth).await?;
    let mut selectors = parts.headers.get_all(CONNECTION).iter();
    let id = selectors
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Status::invalid_argument("missing connection ID"))?;
    if selectors.next().is_some() {
        return Err(Status::invalid_argument("expected one connection ID"));
    }
    let id = metadata::connection_id(id)
        .ok_or_else(|| Status::invalid_argument("invalid connection ID"))?;
    let store = services
        .host
        .connections()
        .ok_or_else(|| Status::unavailable("Connections have not moved"))?;
    let slot = if stream {
        Some(services.relay.slot(&device)?)
    } else {
        None
    };
    let opted_in = parts
        .headers
        .get(metadata::STAGE7_CAPABILITY)
        .map(http::HeaderValue::as_bytes)
        == Some(b"v1");
    let method = compat::Method::from_path(parts.uri.path())
        .filter(|method| opted_in || method.requires_metadata());
    let mut device_ended = Box::pin(async move {
        let _ = revocation.changed().await;
    });
    let remote = tokio::select! {
        biased;
        _ = &mut device_ended => return Err(revoked()),
        remote = services.relay.remote(&store, id.as_ref(), method.is_none()) => remote?,
    };
    let target = remote
        .transport
        .link
        .changed
        .as_ref()
        .clone()
        .cancelled_owned();
    let mut attention_source = method
        .as_ref()
        .filter(|method| method.is_attention_watch())
        .map(|_| remote.transport.link.native_attention.subscribe());
    let mut ended: Pin<Box<dyn std::future::Future<Output = Status> + Send>> =
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = &mut device_ended => revoked(),
                _ = target => changed_connection(),
            }
        });
    let fallback = if let Some(method) = method {
        if method.requires_metadata() && !opted_in {
            return Err(Status::failed_precondition(
                "Stage 7 requires gitterm-stage7: v1",
            ));
        }
        let hello = tokio::select! {
            biased;
            status = &mut ended => return Err(status),
            hello = remote.transport.link.hello(&remote) => hello?,
        };
        method.fallback(&hello)?
    } else {
        None
    };
    if let Some(source) = attention_source.as_mut() {
        if *source.borrow_and_update() != fallback.is_none() {
            return Err(Status::unavailable("Remote Attention source changed"));
        }
    }
    if let Some(mut source) = attention_source {
        ended = Box::pin(async move {
            tokio::select! {
                status = ended => status,
                _ = source.changed() => Status::unavailable("Remote Attention source changed"),
            }
        });
    }
    let mut headers = http::HeaderMap::new();
    for (name, value) in &parts.headers {
        if metadata::FORWARD.contains(&name.as_str()) {
            headers.append(name.clone(), value.clone());
        }
    }
    headers.insert(AUTHORIZATION, remote.header.clone());
    parts.headers = headers;
    let cancellation = tokio_util::sync::CancellationToken::new();
    let cancel = cancellation.clone().drop_guard();
    let body = if stream {
        boxed(RequestBody {
            body,
            cancelled: Box::pin(cancellation.cancelled_owned()),
        })
    } else {
        body
    };
    let mut response = tokio::select! {
        status = &mut ended => return Err(status),
        response = async {
            if let Some(fallback) = fallback {
                return Ok::<_, Status>(services.relay.compat.serve(fallback, device, remote.clone(), http::Request::from_parts(parts, body)).await);
            }
            remote.forward(http::Request::from_parts(parts, body)).await
        } => response?,
    };
    let token = remote.token;
    redact_headers(response.headers_mut(), token.as_bytes());
    Ok(response.map(|body| {
        boxed(RelayBody {
            body,
            ended: Some(ended),
            slot,
            token,
            cancel: Some(cancel),
            transport: Some(remote.transport),
        })
    }))
}

fn changed_connection() -> Status {
    Status::unavailable("Remote connection credentials changed")
}

fn revoked() -> Status {
    Status::unauthenticated("Desktop device authorization changed")
}

fn contains_token(bytes: &[u8], token: &[u8]) -> bool {
    !token.is_empty() && bytes.windows(token.len()).any(|window| window == token)
}

fn redact_headers(headers: &mut http::HeaderMap, token: &[u8]) {
    for header in metadata::STRIP {
        headers.remove(*header);
    }
    if let Some(status) = Status::from_header_map(headers) {
        if contains_token(status.message().as_bytes(), token)
            || contains_token(status.details(), token)
        {
            headers.remove("grpc-message");
            headers.remove("grpc-status-details-bin");
            let _ = Status::new(status.code(), "Remote agent request failed").add_header(headers);
        }
    }
    let private = headers
        .keys()
        .filter(|name| {
            !matches!(
                name.as_str(),
                "grpc-status" | "grpc-message" | "grpc-status-details-bin"
            ) && headers
                .get_all(*name)
                .iter()
                .any(|value| contains_token(value.as_bytes(), token))
        })
        .cloned()
        .collect::<Vec<_>>();
    for header in private {
        headers.remove(header);
    }
}

struct RequestBody {
    body: BoxBody,
    cancelled: Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
}

impl Body for RequestBody {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Pin::new(&mut self.body).poll_frame(cx)
    }
}

struct RelayBody {
    body: BoxBody,
    ended: Option<Pin<Box<dyn std::future::Future<Output = Status> + Send>>>,
    slot: Option<Slot>,
    token: String,
    cancel: Option<tokio_util::sync::DropGuard>,
    transport: Option<Arc<Transport>>,
}

impl Body for RelayBody {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        let Some(ended) = self.ended.as_mut() else {
            return Poll::Ready(None);
        };
        if let Poll::Ready(status) = ended.as_mut().poll(cx) {
            self.ended = None;
            self.body = tonic::body::empty_body();
            self.slot.take();
            self.cancel.take();
            self.transport.take();
            let mut trailers = http::HeaderMap::new();
            return Poll::Ready(Some(
                status
                    .add_header(&mut trailers)
                    .map(|()| Frame::trailers(trailers)),
            ));
        }
        match Pin::new(&mut self.body).poll_frame(cx) {
            Poll::Ready(Some(Ok(mut frame))) => {
                if let Some(trailers) = frame.trailers_mut() {
                    redact_headers(trailers, self.token.as_bytes());
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(status))) => {
                let status = if contains_token(status.message().as_bytes(), self.token.as_bytes()) {
                    Status::new(status.code(), "Remote agent request failed")
                } else {
                    status
                };
                Poll::Ready(Some(Err(status)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
}

#[cfg(test)]
mod tests {
    use super::super::relay_tests::{serve_tls_fixture, REMOTE_TOKEN};
    use super::*;
    use tonic::transport::{Certificate, Identity};

    #[tokio::test]
    async fn https_relay_connector_reuses_config_across_channels() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let identity = Identity::from_pem(
            include_bytes!("../../../tests/fixtures/stage7-relay-tls/server.pem"),
            include_bytes!("../../../tests/fixtures/stage7-relay-tls/server-key.pem"),
        );
        let _server = serve_tls_fixture(listener, identity);
        let relay = Relay::default();
        let target = Target {
            endpoint: format!("https://{address}"),
            credential: Default::default(),
            revision: 1,
            credential_failed: false,
            changed: Arc::default(),
        };
        let root = Certificate::from_pem(include_bytes!(
            "../../../tests/fixtures/stage7-relay-tls/ca.pem"
        ));
        let config = Relay::endpoint(
            target.endpoint.clone(),
            ClientTlsConfig::new().ca_certificate(root),
        )
        .unwrap();
        relay
            .entry(&mut relay.channels.lock().unwrap(), "fixture", &target)
            .unwrap()
            .config
            .set(Ok(config))
            .unwrap();
        for _ in 0..2 {
            let transport = relay.link("fixture", &target, false).await.unwrap();
            let bearer = format!("Bearer {REMOTE_TOKEN}");
            let remote = Remote {
                transport,
                bearer: bearer.parse().unwrap(),
                header: bearer.parse().unwrap(),
                token: REMOTE_TOKEN.into(),
            };
            let hello = remote.transport.link.hello(&remote).await.unwrap();
            assert!(hello.has("worker_summaries"));
            drop(remote);
            assert!(!relay.has_transport("fixture"));
        }
    }

    #[test]
    fn https_relay_uses_system_roots() {
        const CHILD: &str = "GITTERM_TEST_RELAY_SYSTEM_ROOTS";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let ca = dir.path().join("ca.pem");
            std::fs::write(
                &ca,
                include_bytes!("../../../tests/fixtures/stage7-relay-tls/ca.pem"),
            )
            .unwrap();
            let (_, module) = module_path!().split_once("::").unwrap();
            let test = format!("{module}::https_relay_uses_system_roots");
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env(CHILD, "1")
                .env("SSL_CERT_FILE", ca)
                .env_remove("SSL_CERT_DIR")
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{}
{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            );
            return;
        }

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let identity = Identity::from_pem(
                    include_bytes!("../../../tests/fixtures/stage7-relay-tls/server.pem"),
                    include_bytes!("../../../tests/fixtures/stage7-relay-tls/server-key.pem"),
                );
                let _server = serve_tls_fixture(listener, identity);
                let relay = Relay::default();
                let target = Target {
                    endpoint: format!("https://{address}"),
                    credential: Default::default(),
                    revision: 1,
                    credential_failed: false,
                    changed: Arc::default(),
                };
                let bearer = format!("Bearer {REMOTE_TOKEN}");
                let remote = Remote {
                    transport: relay.link("fixture", &target, false).await.unwrap(),
                    bearer: bearer.parse().unwrap(),
                    header: bearer.parse().unwrap(),
                    token: REMOTE_TOKEN.into(),
                };
                assert!(remote
                    .transport
                    .link
                    .hello(&remote)
                    .await
                    .unwrap()
                    .has("worker_summaries"));
            });
    }

    #[tokio::test]
    async fn stage7_transport_is_released_without_losing_host_identity() {
        let relay = Relay::default();
        let target = Target {
            endpoint: "http://127.0.0.1:1".into(),
            credential: Default::default(),
            revision: 1,
            credential_failed: false,
            changed: Arc::default(),
        };
        let first = relay.link("fixture", &target, false).await.unwrap();
        let second = relay.link("fixture", &target, false).await.unwrap();
        let weak = Arc::downgrade(&first);
        let generation = first.link.generation;
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        assert!(weak.upgrade().is_some());
        drop(second);
        assert!(weak.upgrade().is_none());
        let legacy = relay.link("fixture", &target, true).await.unwrap();
        assert_eq!(legacy.link.generation, generation);
        let weak = Arc::downgrade(&legacy);
        drop(legacy);
        assert!(weak.upgrade().is_some());
    }
}
