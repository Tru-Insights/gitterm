use std::sync::Arc;

use gitterm_core::remote::{
    catalog::Mutation,
    protocol::v6::{
        catalog_watch_event::Event, workspace_catalog_server::WorkspaceCatalog,
        CatalogActivateRequest, CatalogAdmission, CatalogAdmissionRequest, CatalogDocument,
        CatalogHostRows, CatalogHostRowsRequest, CatalogHostWorkspace, CatalogMutationReceipt,
        CatalogMutationRequest, CatalogSnapshotRequest, CatalogWatchEvent,
    },
};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::{
    agentd::{server::is_authorized_metadata, task_host::AgentTaskHost},
    iced_retirement::CatalogDrain,
};

use super::{admission, import::ImportPaths, CatalogError, CatalogWriter, Snapshot};

#[derive(Clone)]
pub struct CatalogService {
    writer: CatalogWriter,
    paths: Arc<ImportPaths>,
    local_token: Arc<String>,
    remote_token: Arc<String>,
    task_host: Option<Arc<AgentTaskHost>>,
}

impl CatalogService {
    /// Register this service only on a host whose runtime and file operations
    /// enforce the same principal boundary. Its loopback owner credential
    /// must be isolated from the remote shared bearer and its sessions.
    pub async fn start(
        paths: ImportPaths,
        local_token: Arc<String>,
        remote_token: Arc<String>,
        task_host: Option<Arc<AgentTaskHost>>,
    ) -> super::Result<Self> {
        if local_token.is_empty() || remote_token.is_empty() || local_token == remote_token {
            return Err(CatalogError::Invalid(
                "workspace catalog requires distinct local owner and shared remote credentials"
                    .into(),
            ));
        }
        let writer = CatalogWriter::start(paths.agent.clone()).await?;
        Ok(Self {
            writer,
            paths: Arc::new(paths),
            local_token,
            remote_token,
            task_host,
        })
    }

    #[allow(clippy::result_large_err)]
    fn check<T>(&self, request: &Request<T>, owner_only: bool) -> Result<(), Status> {
        let local = request
            .remote_addr()
            .is_some_and(|address| address.ip().is_loopback())
            && is_authorized_metadata(request.metadata(), &self.local_token);
        if local || (!owner_only && is_authorized_metadata(request.metadata(), &self.remote_token))
        {
            Ok(())
        } else {
            Err(Status::permission_denied(if owner_only {
                "workspace catalog administration requires the owning host's local token"
            } else {
                "workspace catalog requires a valid owning host credential"
            }))
        }
    }
}

#[tonic::async_trait]
impl WorkspaceCatalog for CatalogService {
    async fn activate(
        &self,
        request: Request<CatalogActivateRequest>,
    ) -> Result<Response<CatalogDocument>, Status> {
        self.check(&request, true)?;
        let agent_workers = match &self.task_host {
            Some(task_host) => task_host.catalog_worker_identities().await,
            None => Default::default(),
        };
        let snapshot = self
            .writer
            .activate(
                self.paths.clone(),
                CatalogDrain {
                    accept_unflushed_iced: request.into_inner().accept_unflushed_iced,
                    agent_workers,
                },
            )
            .await
            .map_err(status)?;
        encode_snapshot(snapshot)
            .await
            .map(Response::new)
            .map_err(status)
    }

    async fn snapshot(
        &self,
        request: Request<CatalogSnapshotRequest>,
    ) -> Result<Response<CatalogDocument>, Status> {
        self.check(&request, true)?;
        encode_snapshot(self.writer.snapshot().await.map_err(status)?)
            .await
            .map(Response::new)
            .map_err(status)
    }

    type WatchStream = ReceiverStream<Result<CatalogWatchEvent, Status>>;

    async fn watch(
        &self,
        request: Request<CatalogSnapshotRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        self.check(&request, true)?;
        let mut changes = self.writer.subscribe();
        let initial = encode_snapshot(self.writer.snapshot().await.map_err(status)?)
            .await
            .map_err(status)?;
        let (send, stream) = mpsc::channel(4);
        tokio::spawn(async move {
            let mut revision = initial.revision;
            if send
                .send(Ok(CatalogWatchEvent {
                    event: Some(Event::Snapshot(initial)),
                }))
                .await
                .is_err()
            {
                return;
            }
            loop {
                let next = tokio::select! {
                    result = changes.recv() => result,
                    () = send.closed() => break,
                };
                let result = match next {
                    Ok(delta) if delta.revision <= revision => continue,
                    Ok(delta) if delta.from_revision == revision => {
                        revision = delta.revision;
                        match tokio::task::spawn_blocking(move || serde_json::to_vec(&delta)).await
                        {
                            Ok(encoded) => encoded
                                .map(|delta| CatalogWatchEvent {
                                    event: Some(Event::DeltaJson(delta)),
                                })
                                .map_err(|error| status(encoding_error(error))),
                            Err(error) => Err(Status::internal(error.to_string())),
                        }
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = send
                            .send(Err(Status::aborted(
                                "workspace catalog revision gap; resubscribe for a snapshot",
                            )))
                            .await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if send.send(result).await.is_err() {
                    break;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn mutate(
        &self,
        request: Request<CatalogMutationRequest>,
    ) -> Result<Response<CatalogMutationReceipt>, Status> {
        self.check(&request, true)?;
        let CatalogMutationRequest {
            catalog_id,
            revision,
            intent_id,
            operation_json,
        } = request.into_inner();
        if catalog_id.is_empty() || uuid::Uuid::parse_str(&intent_id).is_err() {
            return Err(Status::invalid_argument(
                "catalog mutation requires an owning catalog ID and UUID intent ID",
            ));
        }
        let operation = serde_json::from_slice::<Mutation>(&operation_json)
            .map_err(|_| Status::invalid_argument("invalid workspace catalog operation"))?;
        let receipt = self
            .writer
            .mutate(
                Some(catalog_id),
                "local-owner".into(),
                intent_id,
                revision,
                operation,
            )
            .await
            .map_err(status)?;
        Ok(Response::new(CatalogMutationReceipt {
            catalog_id: receipt.catalog_id,
            revision: receipt.revision,
            workspace_uid: receipt
                .workspace_uid
                .ok_or_else(|| Status::internal("mutated workspace receipt has no UID"))?,
            initial_session_uid: receipt.initial_session_uid,
        }))
    }

    async fn list_host_rows(
        &self,
        request: Request<CatalogHostRowsRequest>,
    ) -> Result<Response<CatalogHostRows>, Status> {
        self.check(&request, false)?;
        let snapshot = self.writer.snapshot().await.map_err(status)?;
        let catalog_id = snapshot.catalog_id.clone();
        let revision = snapshot.revision;
        let rows = tokio::task::spawn_blocking(move || admission::owned_rows(snapshot))
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .map_err(status)?;
        let rows = rows
            .into_iter()
            .filter_map(|row| {
                Some(CatalogHostWorkspace {
                    workspace_uid: row.workspace_uid?,
                    name: row.name,
                    root: row.dir,
                    repos: row.repos,
                    color: row.color,
                })
            })
            .collect();
        Ok(Response::new(CatalogHostRows {
            catalog_id,
            revision,
            rows,
        }))
    }

    async fn admit(
        &self,
        request: Request<CatalogAdmissionRequest>,
    ) -> Result<Response<CatalogAdmission>, Status> {
        self.check(&request, false)?;
        let CatalogAdmissionRequest {
            catalog_id,
            workspace_uid,
            cwd,
        } = request.into_inner();
        let snapshot = self.writer.snapshot().await.map_err(status)?;
        let revision = snapshot.revision;
        let (catalog_id, workspace, cwd) = tokio::task::spawn_blocking(move || {
            admission::admit(snapshot, &catalog_id, &workspace_uid, &cwd)
                .map(|(row, cwd)| (catalog_id, row, cwd))
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(status)?;
        Ok(Response::new(CatalogAdmission {
            catalog_id,
            revision,
            workspace_uid: workspace.workspace_uid.expect("matched uid"),
            workspace_name: workspace.name,
            cwd,
        }))
    }
}

async fn encode_snapshot(snapshot: Snapshot) -> super::Result<CatalogDocument> {
    tokio::task::spawn_blocking(move || {
        Ok(CatalogDocument {
            catalog_id: snapshot.catalog_id,
            revision: snapshot.revision,
            document_json: serde_json::to_vec(&snapshot.document).map_err(encoding_error)?,
            activation_json: serde_json::to_vec(&snapshot.activation).map_err(encoding_error)?,
        })
    })
    .await
    .map_err(|error| CatalogError::Io(format!("encode workspace catalog snapshot: {error}")))?
}

fn encoding_error(error: serde_json::Error) -> CatalogError {
    CatalogError::Io(format!("encode workspace catalog response: {error}"))
}

fn status(error: CatalogError) -> Status {
    match error {
        CatalogError::Inactive => {
            Status::failed_precondition("workspace catalog activation is required")
        }
        CatalogError::Busy => {
            Status::resource_exhausted("workspace catalog writer is busy; retry the same intent")
        }
        CatalogError::Offline => Status::unavailable("workspace catalog writer is unavailable"),
        CatalogError::Target => Status::permission_denied(
            "workspace or checkout is missing, ambiguous or outside its owning host grant",
        ),
        CatalogError::Conflict { revision } => {
            Status::aborted(format!("workspace catalog revision is {revision}"))
        }
        CatalogError::Invalid(message) => Status::failed_precondition(message),
        CatalogError::Io(message) => Status::internal(message),
        CatalogError::Uncertain(message) => Status::unavailable(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentd::workspace_catalog::{
        initialize,
        tests::{activation, fixture},
    };
    use gitterm_core::remote::{
        catalog::SetOpen,
        protocol::v6::{
            workspace_catalog_client::WorkspaceCatalogClient,
            workspace_catalog_server::WorkspaceCatalogServer,
        },
    };
    use tonic::transport::{Channel, Server};

    fn authenticated<T>(token: &str, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    }

    async fn connect(address: std::net::SocketAddr) -> WorkspaceCatalogClient<Channel> {
        WorkspaceCatalogClient::connect(format!("http://{address}"))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn rejects_using_the_shared_token_as_the_installation_credential() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let shared = Arc::new(String::from("fixture-shared"));
        let result = CatalogService::start(
            ImportPaths {
                source: root.join("source"),
                agent: root.clone(),
                legacy_live_record: root.join("record"),
                backups: root.join("backups"),
            },
            shared.clone(),
            shared,
            None,
        )
        .await;
        assert!(
            matches!(result, Err(CatalogError::Invalid(message)) if message.contains("distinct"))
        );
    }

    #[tokio::test]
    async fn bearer_can_read_host_rows_but_cannot_watch_or_mutate_owner_document() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let catalog = initialize(&root, activation(&root), fixture()).unwrap();
        let service = CatalogService::start(
            ImportPaths {
                source: catalog.activation.source,
                agent: root.clone(),
                legacy_live_record: root.join("unused-record"),
                backups: root.join("unused-backups"),
            },
            Arc::new("fixture-owner".into()),
            Arc::new("fixture-shared".into()),
            None,
        )
        .await
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            Server::builder()
                .add_service(WorkspaceCatalogServer::new(service))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        let mut remote = connect(address).await;
        let listed = remote
            .list_host_rows(authenticated("fixture-shared", CatalogHostRowsRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(listed.rows.len(), 43);
        assert_eq!(listed.catalog_id, catalog.catalog_id);
        let error = remote
            .snapshot(authenticated("fixture-shared", CatalogSnapshotRequest {}))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        let intent_id = uuid::Uuid::new_v4().to_string();
        let operation_json = serde_json::to_vec(&Mutation::SetOpen(SetOpen {
            workspace_uid: "row-0".into(),
            active: false,
        }))
        .unwrap();
        let change = CatalogMutationRequest {
            catalog_id: catalog.catalog_id.clone(),
            revision: 1,
            intent_id,
            operation_json,
        };
        let error = remote
            .mutate(authenticated("fixture-shared", change.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::PermissionDenied);

        let mut owner = connect(address).await;
        let mut watch = owner
            .watch(authenticated("fixture-owner", CatalogSnapshotRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(
            watch.message().await.unwrap().unwrap().event,
            Some(Event::Snapshot(_))
        ));
        let mut wrong_host = change.clone();
        wrong_host.catalog_id = uuid::Uuid::new_v4().to_string();
        let error = owner
            .mutate(authenticated("fixture-owner", wrong_host))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        let receipt = owner
            .mutate(authenticated("fixture-owner", change.clone()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(receipt.revision, 2);
        assert_eq!(
            receipt,
            owner
                .mutate(authenticated("fixture-owner", change))
                .await
                .unwrap()
                .into_inner()
        );
        let event = watch.message().await.unwrap().unwrap().event.unwrap();
        let Event::DeltaJson(delta) = event else {
            panic!("expected catalog delta");
        };
        let delta: crate::agentd::workspace_catalog::Delta =
            serde_json::from_slice(&delta).unwrap();
        assert_eq!(delta.rows.len(), 1);
        assert_eq!(delta.rows[0].row["workspace_uid"], "row-0");
        assert_eq!(delta.rows[0].row["active"], false);

        handle.abort();
    }
}
