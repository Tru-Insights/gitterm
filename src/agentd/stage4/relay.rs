//! Relay the remote service allowlist on the proven local
//! listener. HTTP bodies and trailers flow through the two HTTP/2 streams.
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gitterm_core::remote::metadata::{self, AUTHORIZATION, CONNECTION};
use http_body::Frame;
use tonic::body::{boxed, BoxBody};
use tonic::codegen::{http, Body, BoxFuture, Bytes, Context, Pin, Poll, Service};
use tonic::server::NamedService;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Request, Status};

use super::connection_credentials::REENTER;
use super::rpc::Stage4Services;
use crate::agentd::device_identity::DeviceSignal;
use crate::agentd::local_owner_server::owner_proof;

pub const STREAM_LIMIT: usize = 256;

#[derive(Default)]
pub struct Relay {
    channels: Mutex<HashMap<String, (String, Channel)>>,
    streams: Arc<Mutex<HashMap<String, (usize, bool)>>>,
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

#[allow(clippy::result_large_err)]
impl Relay {
    pub fn channel(&self, id: &str, endpoint: &str) -> Result<Channel, Status> {
        let mut channels = self.channels.lock().expect("relay channels poisoned");
        if let Some((old, channel)) = channels.get(id) {
            if old == endpoint {
                return Ok(channel.clone());
            }
        }
        let config = Endpoint::from_shared(endpoint.to_owned())
            .map_err(|_| unavailable())?
            .connect_timeout(Duration::from_secs(5))
            .initial_connection_window_size(metadata::RELAY_CONNECTION_WINDOW)
            .initial_stream_window_size(metadata::RELAY_STREAM_WINDOW)
            .http2_keep_alive_interval(Duration::from_secs(20))
            .keep_alive_timeout(Duration::from_secs(20))
            .keep_alive_while_idle(true);
        let config = if endpoint.starts_with("https://") {
            config
                .tls_config(ClientTlsConfig::new().with_enabled_roots())
                .map_err(|_| unavailable())?
        } else {
            config
        };
        let channel = config.connect_lazy();
        channels.insert(id.into(), (endpoint.into(), channel.clone()));
        Ok(channel)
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
pub const CATALOG_SERVICE: &str = "gitterm.agent.v6.WorkspaceCatalog";
const ATTENTION_SERVICE: &str = "gitterm.agent.v6.Attention";
const FIND_SERVICE: &str = "gitterm.agent.v6.Find";
const MARKS_SERVICE: &str = "gitterm.agent.v6.ReviewMarks";
const REPO_SERVICE: &str = "gitterm.agent.v6.Repo";

/// Classify allowlisted remote methods for stream accounting.
fn is_stream(path: &str) -> Option<bool> {
    let (service, method) = path.strip_prefix('/')?.split_once('/')?;
    if method.is_empty() || method.contains('/') {
        return None;
    }
    match service {
        AGENT_SERVICE => match method {
            "WatchTasks" | "ReadFile" | "AttachTerminal" | "ClaudeChat" | "AcpChat" => Some(true),
            "Handshake"
            | "ListWorkspaces"
            | "ListWorkerSummaries"
            | "ListDir"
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
        ATTENTION_SERVICE => match method {
            "Watch" => Some(true),
            "SetFront" | "SetNotify" | "Visit" | "Ack" => Some(false),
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
        REPO_SERVICE => match method {
            "WatchCheckout" | "WatchBranches" | "Review" => Some(true),
            "SetDemand" | "GetDiff" | "AggregateReview" | "ListBranches" => Some(false),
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
async fn forward(
    services: Arc<Stage4Services>,
    request: http::Request<BoxBody>,
) -> Result<http::Response<BoxBody>, Status> {
    let stream = is_stream(request.uri().path())
        .ok_or_else(|| Status::permission_denied("service cannot be relayed"))?;
    let (mut parts, body) = request.into_parts();
    let mut auth = http::Request::new(());
    std::mem::swap(auth.extensions_mut(), &mut parts.extensions);
    for key in [metadata::DEVICE_METADATA, metadata::STORES_HEADER] {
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
    let (endpoint, credential, revision, credential_failed) = store
        .target(id.as_ref())
        .ok_or_else(|| Status::not_found("Connection is unavailable"))?;
    let mut channel = services.relay.channel(id.as_ref(), &endpoint)?;
    let slot = if stream {
        Some(services.relay.slot(&device)?)
    } else {
        None
    };
    let mut ended = Box::pin(async move {
        let _ = revocation.changed().await;
    });
    let token = tokio::select! {
        _ = &mut ended => return Err(revoked()),
        token = credential.resolve(store.root()) => token,
    };
    let Some(token) = token else {
        if !credential_failed {
            let id = id.into_owned();
            let jobs = store.jobs.clone();
            jobs.run(move || store.record_test(&id, revision, None, true))
                .await
                .map_err(super::rpc::writer_status)?
                .map_err(super::rpc::handoff_status)?;
        }
        return Err(Status::failed_precondition(REENTER));
    };
    let mut headers = http::HeaderMap::new();
    for (name, value) in &parts.headers {
        if metadata::FORWARD.contains(&name.as_str()) {
            headers.append(name.clone(), value.clone());
        }
    }
    let mut bearer = http::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Status::failed_precondition(REENTER))?;
    bearer.set_sensitive(true);
    headers.insert(AUTHORIZATION, bearer);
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
        _ = &mut ended => return Err(revoked()),
        response = async {
            std::future::poll_fn(|cx| channel.poll_ready(cx)).await.map_err(|_| unavailable())?;
            channel.call(http::Request::from_parts(parts, body)).await.map_err(|_| unavailable())
        } => response?,
    };
    redact_headers(response.headers_mut(), token.as_bytes());
    Ok(response.map(|body| {
        boxed(RelayBody {
            body,
            ended,
            _slot: slot,
            token,
            _cancel: cancel,
        })
    }))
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
    ended: Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    _slot: Option<Slot>,
    token: String,
    _cancel: tokio_util::sync::DropGuard,
}

impl Body for RelayBody {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        if self.ended.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Err(revoked())));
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
