//! The agent's local-owner listener (TRU-150): loopback only, admitted by
//! the mutual owner-token proof in `gitterm_core::remote::local_owner`,
//! serving `GitTermAgent` (as the local owner) and `DesktopIdentity`.
//!
//! The legacy listener is unchanged: older clients keep its bearer
//! admission, and device credentials are never accepted there.

use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use gitterm_core::remote::local_owner::{self, ServerIdentity, DEVICE_METADATA};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tonic::transport::server::Connected;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

use super::device_identity::{DesktopIdentity, OwnerProof};
use super::protocol::v6::desktop_identity_server::{self, DesktopIdentityServer};
use super::protocol::v6::git_term_agent_server::GitTermAgentServer;
use super::protocol::v6::{
    DeviceReceipt, DeviceStatus, EnrollDeviceRequest, InitializeInstallationRequest,
    InitializeInstallationResponse, ListRecoverableDevicesRequest, ListRecoverableDevicesResponse,
    RebindDeviceRequest, RevokeDeviceRequest, RevokeDeviceResponse, RotateDeviceRequest,
    WatchDeviceRequest,
};
use super::server::GitTermAgentService;

/// Bounds the proofs in progress; each also expires after `PROOF_TIMEOUT`.
const MAX_PENDING_PROOFS: usize = 16;
const PROOF_LIMIT_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// Pause after a failed accept (EMFILE and the like) instead of spinning.
const ACCEPT_ERROR_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Connection info of a stream that completed the local owner proof. Only
/// this listener produces it; request extensions never come from the wire.
#[derive(Debug, Clone)]
pub struct LocalOwnerConnection {
    pub peer: SocketAddr,
    /// The Stage 4 handoffs this connection's requests name.
    #[cfg(target_os = "macos")]
    pub stores: Arc<super::stage4::floor::SessionStores>,
}

/// A request on a connection that proved the local owner token.
pub fn owner_proof<T>(request: &Request<T>) -> Option<OwnerProof> {
    request
        .extensions()
        .get::<LocalOwnerConnection>()
        .map(|_| OwnerProof::from_local_owner_connection())
}

pub struct LocalOwnerIo {
    stream: local_owner::ServerStream,
    peer: SocketAddr,
    #[cfg(target_os = "macos")]
    stores: Arc<super::stage4::floor::SessionStores>,
    /// Resolves when a Stage 4 handoff this connection does not name
    /// activates; the connection then closes, ending all its streams.
    ended: Pin<Box<dyn Future<Output = ()> + Send>>,
    below: bool,
}

impl LocalOwnerIo {
    fn new(
        stream: local_owner::ServerStream,
        peer: SocketAddr,
        #[cfg(target_os = "macos")] floor: Option<&super::stage4::floor::Stage4Floor>,
        closing: tokio_util::sync::CancellationToken,
    ) -> Self {
        #[cfg(target_os = "macos")]
        let stores = Arc::<super::stage4::floor::SessionStores>::default();
        #[cfg(target_os = "macos")]
        let raised: Pin<Box<dyn Future<Output = ()> + Send>> = match floor {
            Some(floor) => Box::pin(floor.session_end(stores.clone())),
            None => Box::pin(std::future::pending()),
        };
        #[cfg(not(target_os = "macos"))]
        let raised = std::future::pending::<()>();
        Self {
            stream,
            peer,
            #[cfg(target_os = "macos")]
            stores,
            ended: Box::pin(async move {
                tokio::select! {
                    () = closing.cancelled() => {},
                    () = raised => {},
                }
            }),
            below: false,
        }
    }

    fn below_floor(&mut self, cx: &mut Context<'_>) -> bool {
        // The future is never polled again once it resolved.
        if !self.below && self.ended.as_mut().poll(cx).is_ready() {
            self.below = true;
        }
        self.below
    }
}

fn below_floor_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        gitterm_core::stage4::UPDATE_APP,
    )
}

impl Connected for LocalOwnerIo {
    type ConnectInfo = LocalOwnerConnection;
    fn connect_info(&self) -> Self::ConnectInfo {
        LocalOwnerConnection {
            peer: self.peer,
            #[cfg(target_os = "macos")]
            stores: self.stores.clone(),
        }
    }
}

impl AsyncRead for LocalOwnerIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.below_floor(cx) {
            return Poll::Ready(Err(below_floor_error()));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalOwnerIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.below_floor(cx) {
            return Poll::Ready(Err(below_floor_error()));
        }
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// A bound listener with its TLS identity, its address published.
pub struct Bound {
    listener: tokio::net::TcpListener,
    tls: Arc<ServerIdentity>,
}

impl Bound {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// Serve the local-owner listener until it fails.
pub async fn serve(
    service: GitTermAgentService,
    identity: Arc<DesktopIdentity>,
    owner_token: Arc<String>,
    bound: Bound,
) -> Result<(), String> {
    let endpoint = bound.local_addr().map_err(|error| error.to_string())?;
    let Bound { listener, tls } = bound;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<LocalOwnerIo, std::io::Error>>(8);
    let pending = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_PROOFS));
    let accepting = identity.clone();
    #[cfg(target_os = "macos")]
    let session_floor = service.stage4_floor();
    let closing = tokio_util::sync::CancellationToken::new();
    let _close_connections = closing.clone().drop_guard();
    let acceptor = async move {
        let mut last_limit_log: Option<tokio::time::Instant> = None;
        let mut proof_refusals = 0u64;
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    eprintln!("[agent] local owner accept: {error}");
                    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                    continue;
                }
            };
            let Ok(permit) = pending.clone().try_acquire_owned() else {
                // Too many unfinished proofs: refuse rather than queue.
                proof_refusals = proof_refusals.saturating_add(1);
                let now = tokio::time::Instant::now();
                if last_limit_log.is_none_or(|last| now - last >= PROOF_LIMIT_LOG_INTERVAL) {
                    eprintln!(
                        "[agent] local owner proof limit ({MAX_PENDING_PROOFS} pending): refused {proof_refusals} connection(s)"
                    );
                    last_limit_log = Some(now);
                    proof_refusals = 0;
                }
                continue;
            };
            #[cfg(target_os = "macos")]
            let floor = session_floor.clone();
            let (tls, token, identity, tx) = (
                tls.clone(),
                owner_token.clone(),
                accepting.clone(),
                tx.clone(),
            );
            let closing = closing.clone();
            tokio::spawn(async move {
                let _permit = permit;
                // A failed proof closes the connection; nothing else, and no
                // installation state is read before it.
                let proven = match local_owner::accept(tcp, &tls, &token).await {
                    Ok(proven) => proven,
                    Err(error) => {
                        eprintln!("[agent] local owner proof from {peer}: {error}");
                        return;
                    }
                };
                // The owner is proven: check the binding now (Keychain I/O,
                // rate limited while unavailable) and send the ID inside TLS.
                let installation =
                    match tokio::task::spawn_blocking(move || identity.status()).await {
                        Ok(super::device_identity::InstallationStatus::Verified(id)) => id,
                        Ok(_) => String::new(),
                        Err(_) => return,
                    };
                match proven.admit(&installation).await {
                    Ok(stream) => {
                        let io = LocalOwnerIo::new(
                            stream,
                            peer,
                            #[cfg(target_os = "macos")]
                            floor.as_deref(),
                            closing,
                        );
                        let _ = tx.send(Ok(io)).await;
                    }
                    Err(error) => eprintln!("[agent] local owner admission of {peer}: {error}"),
                }
            });
        }
    };
    #[cfg(target_os = "macos")]
    let floor = service.stage4_floor();
    #[allow(clippy::result_large_err)] // Tonic's interceptor signature.
    let owner_only = move |request: Request<()>| {
        if request
            .metadata()
            .contains_key(gitterm_core::remote::metadata::CONNECTION)
        {
            return Err(Status::permission_denied("service cannot be relayed"));
        }
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        let Some(connection) = request.extensions().get::<LocalOwnerConnection>() else {
            return Err(Status::unauthenticated("local owner proof required"));
        };
        #[cfg(target_os = "macos")]
        {
            if let Some(floor) = &floor {
                floor.check_stage9(request.metadata())?;
            }
            connection.stores.note(request.metadata());
        }
        Ok(request)
    };
    #[cfg(target_os = "macos")]
    let stage4 = service.stage4();
    #[cfg(target_os = "macos")]
    let repo = service.repo_service();
    #[cfg(target_os = "macos")]
    let worktree_changes = service.repo_feeds().worktree_changes.clone();
    #[cfg(target_os = "macos")]
    let find = service.find_service(false);
    #[cfg(target_os = "macos")]
    let attention = service.attention_service(false);
    let builder = Server::builder()
        // Leave receive capacity for other RPCs when one stream stops reading.
        .initial_connection_window_size(gitterm_core::remote::metadata::RELAY_CONNECTION_WINDOW)
        .initial_stream_window_size(gitterm_core::remote::metadata::RELAY_STREAM_WINDOW)
        .http2_keepalive_interval(Some(super::server::KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(super::server::KEEPALIVE_TIMEOUT));
    #[cfg(target_os = "macos")]
    let catalog = service.workspace_catalog_rpc();
    let health = service.health_service(Some(endpoint), false).map(|health| {
        super::protocol::v6::lifecycle_server::LifecycleServer::with_interceptor(
            health,
            owner_only.clone(),
        )
    });
    #[cfg(target_os = "macos")]
    let artifacts = service.artifact_service(false).map(|artifacts| {
        let server = super::protocol::v6::artifacts_server::ArtifactsServer::new(artifacts)
            .max_decoding_message_size(super::server::artifacts::MESSAGE_LIMIT);
        let server =
            tonic::service::interceptor::InterceptedService::new(server, owner_only.clone());
        super::stage4::relay::Relayed::new(server, stage4.clone())
    });
    #[cfg(target_os = "macos")]
    let logs = service.terminal_log_service(false).map(|logs| {
        super::protocol::v6::terminal_logs_server::TerminalLogsServer::with_interceptor(
            logs,
            owner_only.clone(),
        )
    });
    #[cfg(target_os = "macos")]
    let preview = service.preview_supervisor.clone().map(|preview| {
        super::protocol::v6::preview_server::PreviewServer::with_interceptor(
            preview,
            owner_only.clone(),
        )
    });
    #[cfg(all(target_os = "macos", feature = "stt"))]
    let dictation = service.dictation.clone().map(|dictation| {
        use super::protocol::v6::dictation_server::DictationServer;
        let server = DictationServer::new(super::dictation::Rpc(Some(dictation)))
            .max_decoding_message_size(super::dictation::MESSAGE_LIMIT);
        tonic::service::interceptor::InterceptedService::new(server, owner_only.clone())
    });
    let agent = GitTermAgentServer::with_interceptor(service, owner_only.clone());
    #[cfg(target_os = "macos")]
    let agent = super::stage4::relay::Relayed::new(agent, stage4.clone());
    let router = builder
        .initial_connection_window_size(gitterm_core::remote::metadata::RELAY_CONNECTION_WINDOW)
        .initial_stream_window_size(gitterm_core::remote::metadata::RELAY_STREAM_WINDOW)
        .add_service(agent)
        .add_optional_service(health)
        .add_service(DesktopIdentityServer::with_interceptor(
            DesktopIdentityService { identity },
            owner_only.clone(),
        ));
    #[cfg(target_os = "macos")]
    let router = router
        .add_optional_service(artifacts)
        .add_optional_service(logs)
        .add_optional_service(preview);
    #[cfg(all(target_os = "macos", feature = "stt"))]
    let router = router.add_optional_service(dictation);
    // Stage 4 services: owner-only, like everything on this listener.
    #[cfg(target_os = "macos")]
    let router = {
        use super::protocol::v6::{
            attention_server::AttentionServer, connections_server::ConnectionsServer,
            device_presentation_server::DevicePresentationServer, find_server::FindServer,
            host_settings_server::HostSettingsServer, hosts_server::HostsServer,
            repo_server::RepoServer, review_marks_server::ReviewMarksServer,
            stage4_activation_server::Stage4ActivationServer, work_server::WorkServer,
            workspace_catalog_server::WorkspaceCatalogServer,
        };
        use super::stage4::rpc::{DevicePresentationRpc, HostSettingsRpc, Stage4ActivationRpc};
        use super::stage4::{connections_rpc::ConnectionsRpc, relay::Relayed, work_rpc::WorkRpc};
        router
            .add_optional_service(repo.map(|repo| {
                Relayed::new(
                    RepoServer::with_interceptor(repo, owner_only.clone()),
                    stage4.clone(),
                )
            }))
            .add_optional_service(stage4.clone().map(|services| {
                HostsServer::with_interceptor(
                    super::stage4::relay::HostsRpc(services),
                    owner_only.clone(),
                )
            }))
            .add_optional_service(find.map(|find| {
                Relayed::new(
                    FindServer::with_interceptor(find, owner_only.clone()),
                    stage4.clone(),
                )
            }))
            .add_optional_service(attention.map(|attention| {
                Relayed::new(
                    AttentionServer::with_interceptor(attention, owner_only.clone()),
                    stage4.clone(),
                )
            }))
            .add_optional_service(stage4.clone().map(|services| {
                Relayed::new(
                    ReviewMarksServer::with_interceptor(
                        super::stage4::review_marks_rpc::ReviewMarksRpc {
                            services,
                            shared: false,
                        },
                        owner_only.clone(),
                    ),
                    stage4.clone(),
                )
            }))
            .add_optional_service(catalog.map(|catalog| {
                Relayed::new(
                    WorkspaceCatalogServer::with_interceptor(catalog, owner_only.clone()),
                    stage4.clone(),
                )
            }))
            .add_optional_service(stage4.clone().map(|services| {
                ConnectionsServer::with_interceptor(ConnectionsRpc(services), owner_only.clone())
            }))
            .add_optional_service(stage4.clone().map(|services| {
                HostSettingsServer::with_interceptor(HostSettingsRpc(services), owner_only.clone())
            }))
            .add_optional_service(stage4.clone().map(|services| {
                DevicePresentationServer::with_interceptor(
                    DevicePresentationRpc(services),
                    owner_only.clone(),
                )
            }))
            .add_optional_service(stage4.clone().map(|services| {
                WorkServer::with_interceptor(
                    WorkRpc(services, worktree_changes),
                    owner_only.clone(),
                )
            }))
            .add_optional_service(stage4.map(|services| {
                Stage4ActivationServer::with_interceptor(
                    Stage4ActivationRpc(services),
                    owner_only.clone(),
                )
            }))
    };
    let server = router.serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(rx));
    tokio::select! {
        result = server => result.map_err(|e| e.to_string()),
        () = acceptor => unreachable!("the local owner acceptor loops forever"),
    }
}

/// Make the TLS identity, bind the loopback listener and publish its
/// address in the agent root. On any failure no address file is left, so a
/// client never dials a stale port.
pub async fn bind(root: &Path) -> Result<Bound, String> {
    let result = async {
        let tls = Arc::new(
            ServerIdentity::generate().map_err(|e| format!("local owner TLS identity: {e}"))?,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("bind local owner listener: {e}"))?;
        let address = listener
            .local_addr()
            .map_err(|e| format!("local owner listener address: {e}"))?;
        super::device_identity::write_private(
            &root.join(local_owner::ADDRESS_FILE),
            address.to_string().as_bytes(),
        )?;
        Ok(Bound { listener, tls })
    }
    .await;
    if result.is_err() {
        remove_address(root);
    }
    result
}

/// Remove the published address (stale from an earlier run, or of a
/// listener that failed). A missing file is fine.
pub fn remove_address(root: &Path) {
    let path = root.join(local_owner::ADDRESS_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!("[agent] remove {}: {error}", path.display()),
    }
}

pub struct DesktopIdentityService {
    identity: Arc<DesktopIdentity>,
}

fn device_metadata<T>(request: &Request<T>) -> Option<String> {
    request
        .metadata()
        .get(DEVICE_METADATA)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

#[allow(clippy::result_large_err)]
fn require_owner<T>(request: &Request<T>) -> Result<OwnerProof, Status> {
    owner_proof(request).ok_or_else(|| Status::unauthenticated("local owner proof required"))
}

// Tonic handlers return Status by value.
#[allow(clippy::result_large_err)]
impl DesktopIdentityService {
    async fn blocking<R: Send + 'static>(
        &self,
        work: impl FnOnce(&DesktopIdentity) -> Result<R, Status> + Send + 'static,
    ) -> Result<R, Status> {
        let identity = self.identity.clone();
        tokio::task::spawn_blocking(move || work(&identity))
            .await
            .map_err(|e| Status::internal(format!("desktop identity task: {e}")))?
    }
}

#[allow(clippy::result_large_err)]
#[tonic::async_trait]
impl desktop_identity_server::DesktopIdentity for DesktopIdentityService {
    async fn enroll_device(
        &self,
        request: Request<EnrollDeviceRequest>,
    ) -> Result<Response<DeviceReceipt>, Status> {
        let owner = require_owner(&request)?;
        let request = request.into_inner();
        self.blocking(move |identity| {
            identity.enroll(&owner, &request.request_id, &request.secret, &request.label)
        })
        .await
        .map(Response::new)
    }

    async fn rotate_device(
        &self,
        request: Request<RotateDeviceRequest>,
    ) -> Result<Response<DeviceReceipt>, Status> {
        require_owner(&request)?;
        let proof = device_metadata(&request);
        let request = request.into_inner();
        self.blocking(move |identity| {
            identity.rotate(proof.as_deref(), &request.request_id, &request.new_secret)
        })
        .await
        .map(Response::new)
    }

    async fn revoke_device(
        &self,
        request: Request<RevokeDeviceRequest>,
    ) -> Result<Response<RevokeDeviceResponse>, Status> {
        let owner = require_owner(&request)?;
        let proof = device_metadata(&request);
        let device_id = request.into_inner().device_id;
        self.blocking(move |identity| identity.revoke(&owner, proof.as_deref(), &device_id))
            .await
            .map(|revoked| Response::new(RevokeDeviceResponse { revoked }))
    }

    async fn list_recoverable_devices(
        &self,
        request: Request<ListRecoverableDevicesRequest>,
    ) -> Result<Response<ListRecoverableDevicesResponse>, Status> {
        let owner = require_owner(&request)?;
        self.blocking(move |identity| identity.list_recoverable(&owner))
            .await
            .map(|devices| Response::new(ListRecoverableDevicesResponse { devices }))
    }

    async fn rebind_device(
        &self,
        request: Request<RebindDeviceRequest>,
    ) -> Result<Response<DeviceReceipt>, Status> {
        let owner = require_owner(&request)?;
        let request = request.into_inner();
        self.blocking(move |identity| {
            identity.rebind(
                &owner,
                &request.request_id,
                &request.device_id,
                request.generation,
                &request.new_secret,
                &request.label,
            )
        })
        .await
        .map(Response::new)
    }

    async fn initialize_installation(
        &self,
        request: Request<InitializeInstallationRequest>,
    ) -> Result<Response<InitializeInstallationResponse>, Status> {
        let owner = require_owner(&request)?;
        self.blocking(move |identity| identity.initialize(&owner))
            .await
            .map(|(installation_id, quarantined)| {
                Response::new(InitializeInstallationResponse {
                    installation_id,
                    quarantined,
                })
            })
    }

    type WatchDeviceStream = tokio_stream::wrappers::ReceiverStream<Result<DeviceStatus, Status>>;

    async fn watch_device(
        &self,
        request: Request<WatchDeviceRequest>,
    ) -> Result<Response<Self::WatchDeviceStream>, Status> {
        require_owner(&request)?;
        let proof = device_metadata(&request);
        let (status, mut signal) = self
            .blocking(move |identity| identity.watch(proof.as_deref()))
            .await?;
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let generation = status.generation;
        tokio::spawn(async move {
            if tx.send(Ok(status)).await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    () = tx.closed() => return,
                    changed = signal.changed() => {
                        let current = *signal.borrow();
                        if changed.is_err() || current.revoked || current.generation != generation {
                            let _ = tx
                                .send(Err(Status::unauthenticated(
                                    "device credential revoked or rotated",
                                )))
                                .await;
                            return;
                        }
                    }
                }
            }
        });
        Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
            rx,
        )))
    }
}
