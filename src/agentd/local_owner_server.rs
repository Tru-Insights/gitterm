//! The agent's local-owner listener (TRU-150): loopback only, admitted by
//! the mutual owner-token proof in `gitterm_core::remote::local_owner`,
//! serving `GitTermAgent` (as the local owner) and `DesktopIdentity`.
//!
//! The legacy listener is unchanged: older clients keep its bearer
//! admission, and device credentials are never accepted there.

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

/// Connection info of a stream that completed the local owner proof. Only
/// this listener produces it; request extensions never come from the wire.
#[derive(Debug, Clone)]
pub struct LocalOwnerConnection {
    pub peer: SocketAddr,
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
}

impl Connected for LocalOwnerIo {
    type ConnectInfo = LocalOwnerConnection;
    fn connect_info(&self) -> Self::ConnectInfo {
        LocalOwnerConnection { peer: self.peer }
    }
}

impl AsyncRead for LocalOwnerIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalOwnerIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Serve the local-owner listener on `listener` until it fails.
pub async fn serve(
    service: GitTermAgentService,
    identity: Arc<DesktopIdentity>,
    owner_token: Arc<String>,
    listener: tokio::net::TcpListener,
) -> Result<(), String> {
    let tls = Arc::new(ServerIdentity::generate().map_err(|e| e.to_string())?);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<LocalOwnerIo, std::io::Error>>(8);
    let pending = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_PROOFS));
    let accepting = identity.clone();
    let acceptor = async move {
        loop {
            let (tcp, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    eprintln!("[agent] local owner accept: {error}");
                    continue;
                }
            };
            let Ok(permit) = pending.clone().try_acquire_owned() else {
                // Too many unfinished proofs: refuse rather than queue.
                continue;
            };
            let (tls, token, identity, tx) = (
                tls.clone(),
                owner_token.clone(),
                accepting.clone(),
                tx.clone(),
            );
            tokio::spawn(async move {
                let _permit = permit;
                let installation =
                    match tokio::task::spawn_blocking(move || identity.status()).await {
                        Ok(super::device_identity::InstallationStatus::Verified(id)) => id,
                        Ok(_) => String::new(),
                        Err(_) => return,
                    };
                match local_owner::accept(tcp, &tls, &token, &installation).await {
                    Ok(stream) => {
                        let _ = tx.send(Ok(LocalOwnerIo { stream, peer })).await;
                    }
                    // A failed proof closes the connection; nothing else.
                    Err(error) => eprintln!("[agent] local owner proof from {peer}: {error}"),
                }
            });
        }
    };
    #[allow(clippy::result_large_err)] // Tonic's interceptor signature.
    let owner_only = |request: Request<()>| {
        if request.extensions().get::<LocalOwnerConnection>().is_some() {
            Ok(request)
        } else {
            Err(Status::unauthenticated("local owner proof required"))
        }
    };
    let server = Server::builder()
        .http2_keepalive_interval(Some(super::server::KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(super::server::KEEPALIVE_TIMEOUT))
        .add_service(GitTermAgentServer::with_interceptor(service, owner_only))
        .add_service(DesktopIdentityServer::with_interceptor(
            DesktopIdentityService { identity },
            owner_only,
        ))
        .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(rx));
    tokio::select! {
        result = server => result.map_err(|e| e.to_string()),
        () = acceptor => unreachable!("the local owner acceptor loops forever"),
    }
}

/// Bind the loopback listener and publish its address in the agent root.
pub async fn bind(root: &Path) -> Result<tokio::net::TcpListener, String> {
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
    Ok(listener)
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
