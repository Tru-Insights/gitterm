use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use gitterm_core::remote::{
    catalog::{HostWorkspace, Mutation},
    protocol::v6::{
        catalog_watch_event::Event, workspace_catalog_server::WorkspaceCatalog,
        CatalogActivateRequest, CatalogAdmission, CatalogAdmissionRequest, CatalogDesktopTabs,
        CatalogDesktopTabsRequest, CatalogDocument, CatalogHostRows, CatalogHostRowsRequest,
        CatalogHostWorkspace, CatalogMutationReceipt, CatalogMutationRequest,
        CatalogResolveCheckoutRequest, CatalogSnapshotRequest, CatalogWatchEvent,
    },
};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use crate::{
    agentd::{phones::PhoneRegistry, server::is_authorized_metadata, task_host::AgentTaskHost},
    iced_retirement::CatalogDrain,
};

use super::{
    admission, import::ImportPaths, projection, CatalogError, CatalogWriter, Delta, Snapshot,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DesktopPrincipal {
    LocalOwner,
    Shared,
}

impl DesktopPrincipal {
    fn receipt_namespace(self) -> &'static str {
        match self {
            Self::LocalOwner => "local-owner",
            Self::Shared => "desktop-shared",
        }
    }

    fn can_mutate(self, operation: &Mutation) -> bool {
        self == Self::LocalOwner
            || match operation {
                Mutation::CreateWorkspace { initial_tab, .. } => initial_tab.is_none(),
                Mutation::OpenFolder {
                    name, initial_tab, ..
                } => name.is_some() && initial_tab.is_none(),
                Mutation::Reorder { .. } => true,
                Mutation::EditDesktopTabs { .. } | Mutation::MoveTab { .. } => true,
                Mutation::PatchWorkspace { fields, .. } => {
                    !fields.is_empty()
                        && fields.keys().all(|key| {
                            matches!(key.as_str(), "name" | "color" | "abbrev" | "run_command")
                        })
                }
                _ => false,
            }
    }
}

struct ReadAccess {
    full: bool,
    revoked: CancellationToken,
}

type TaskHost = dyn Fn() -> Option<Arc<AgentTaskHost>> + Send + Sync;

const LEGACY_WRITER_REFRESH: Duration = Duration::from_secs(30);

#[derive(Default)]
struct LegacyWriters {
    holders: Vec<(u32, Option<i64>)>,
    desktops: HashMap<u32, i64>,
}

impl LegacyWriters {
    fn refresh(state: &Mutex<Self>, source: &Path) {
        use gitterm_core::worker_process::macos::{info, recorded_launch_info};

        let desktops = state.lock().unwrap().desktops.clone();
        let gone: Vec<_> = desktops
            .into_iter()
            .filter(|&(pid, start)| match recorded_launch_info(pid) {
                Ok(process) => process.is_none_or(|process| process.start_us != start),
                Err(error) => {
                    eprintln!("[workspace catalog] recheck desktop process: {error}");
                    false
                }
            })
            .collect();
        let holders = crate::iced_retirement::legacy_writer_pids(source).map(|pids| {
            pids.into_iter()
                // From Stage 4 handoff D the agent itself fences the desktop
                // root with this lock; it is never a legacy writer.
                .filter(|pid| {
                    *pid != std::process::id()
                        || !crate::agentd::state_handoff::agent_fences(source)
                })
                .filter_map(|pid| match info(pid) {
                    Ok(process) => process.map(|process| (pid, Some(process.start_us))),
                    Err(error) => {
                        eprintln!("[workspace catalog] inspect historical lock holder: {error}");
                        Some((pid, None))
                    }
                })
                .collect()
        });
        let mut state = state.lock().unwrap();
        for (pid, start) in gone {
            if state.desktops.get(&pid) == Some(&start) {
                state.desktops.remove(&pid);
            }
        }
        match holders {
            Ok(holders) => state.holders = holders,
            Err(error) => eprintln!("[workspace catalog] {error}"),
        }
    }

    fn unidentified_holders(&self) -> Vec<(u32, Option<i64>)> {
        self.holders
            .iter()
            .filter(|(pid, start)| start.is_none_or(|start| self.desktops.get(pid) != Some(&start)))
            .copied()
            .collect()
    }
}

#[derive(Clone)]
pub struct CatalogService {
    writer: Arc<CatalogWriter>,
    paths: Arc<ImportPaths>,
    local_token: Arc<String>,
    remote_token: Arc<String>,
    task_host: Option<Arc<TaskHost>>,
    phones: Option<Arc<PhoneRegistry>>,
    legacy_writers: Arc<Mutex<LegacyWriters>>,
}

impl CatalogService {
    /// A dedicated loopback credential gates owner catalog operations. The
    /// shared bearer retains the existing agent runtime and file permissions.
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
        let writer = Arc::new(CatalogWriter::start(paths.agent.clone()).await?);
        let legacy_writers = Arc::new(Mutex::new(LegacyWriters::default()));
        if let Ok(snapshot) = writer.snapshot() {
            let state = legacy_writers.clone();
            tokio::task::spawn_blocking(move || {
                LegacyWriters::refresh(&state, &snapshot.activation.source);
            })
            .await
            .map_err(|error| {
                CatalogError::Io(format!("inspect legacy workspace writer: {error}"))
            })?;
        }
        let monitor = Arc::downgrade(&legacy_writers);
        let monitored_writer = Arc::downgrade(&writer);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval_at(
                tokio::time::Instant::now() + LEGACY_WRITER_REFRESH,
                LEGACY_WRITER_REFRESH,
            );
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(state) = monitor.upgrade() else {
                    break;
                };
                let Some(writer) = monitored_writer.upgrade() else {
                    break;
                };
                let Ok(snapshot) = writer.snapshot() else {
                    continue;
                };
                drop(writer);
                if let Err(error) = tokio::task::spawn_blocking(move || {
                    LegacyWriters::refresh(&state, &snapshot.activation.source);
                })
                .await
                {
                    eprintln!("[workspace catalog] refresh historical lock holders: {error}");
                }
            }
        });
        Ok(Self {
            writer,
            paths: Arc::new(paths),
            local_token,
            remote_token,
            task_host: task_host.map(|host| Arc::new(move || Some(host.clone())) as _),
            phones: None,
            legacy_writers,
        })
    }

    pub(crate) async fn for_agent(
        agent_root: &std::path::Path,
        source_root: &std::path::Path,
        expected: Arc<String>,
        tasks: Option<Arc<AgentTaskHost>>,
        phones: Option<Arc<PhoneRegistry>>,
    ) -> super::Result<Self> {
        use gitterm_core::remote::catalog::OWNER_TOKEN_FILE;

        let root = agent_root.to_path_buf();
        let local_token = tokio::task::spawn_blocking(move || {
            crate::agentd::local_host::host_token(&root, OWNER_TOKEN_FILE)
        })
        .await
        .map_err(|error| {
            CatalogError::Io(format!("start workspace catalog authorization: {error}"))
        })?
        .map_err(CatalogError::Io)?;
        let mut service = Self::start(
            ImportPaths::for_agent(agent_root, source_root)?,
            Arc::new(local_token),
            expected,
            tasks,
        )
        .await?;
        if let Some(phones) = phones {
            service = service.with_phones(phones);
        }
        Ok(service)
    }

    pub(crate) fn writer(&self) -> CatalogWriter {
        (*self.writer).clone()
    }

    pub(crate) fn with_task_host(
        mut self,
        task_host: impl Fn() -> Option<Arc<AgentTaskHost>> + Send + Sync + 'static,
    ) -> Self {
        self.task_host = Some(Arc::new(task_host));
        self
    }

    pub fn with_phones(mut self, phones: Arc<PhoneRegistry>) -> Self {
        self.phones = Some(phones);
        self
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn phone_rows(
        &self,
    ) -> Result<Arc<[gitterm_core::workspace_config::WorkspaceConfig<String>]>, Status> {
        self.writer
            .snapshot()
            .map_err(status)?
            .phone_rows
            .clone()
            .map_err(status)
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn host_rows(
        &self,
    ) -> Result<Vec<gitterm_core::remote::catalog::HostWorkspace>, Status> {
        let snapshot = self.writer.snapshot().map_err(status)?;
        projection::rows(&snapshot).map_err(status)
    }

    pub(crate) fn phone_allows_auto(&self) -> Option<bool> {
        self.writer
            .snapshot()
            .ok()?
            .document
            .get("phone_allow_auto_mode")?
            .as_bool()
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn require_workspace_client(&self, supported: bool) -> Result<(), Status> {
        self.writer.snapshot().map_err(status)?;
        if !supported {
            return Err(Status::failed_precondition(
                "Update GitTerm to open workspaces from this host.",
            ));
        }
        Ok(())
    }

    pub async fn source_notices(&self, desktop_pid: Option<u32>) -> Vec<String> {
        use gitterm_core::remote::catalog::{LEGACY_WRITER_PRESENT, SOURCE_CHANGED};
        use gitterm_core::worker_process::macos::info;
        let snapshot = self.writer.snapshot().ok();
        if snapshot.is_none() && desktop_pid.is_none() {
            return vec![];
        }
        let writers = self.legacy_writers.clone();
        tokio::task::spawn_blocking(move || {
            let desktop = desktop_pid
                .filter(|pid| (1..=i32::MAX as u32).contains(pid))
                .and_then(|pid| match info(pid) {
                    Ok(process) => process,
                    Err(error) => {
                        eprintln!("[workspace catalog] inspect local desktop: {error}");
                        None
                    }
                });
            let holders = {
                let mut writers = writers.lock().unwrap();
                if let Some(process) = desktop {
                    writers.desktops.insert(process.pid, process.start_us);
                }
                writers.unidentified_holders()
            };
            let mut notices = Vec::new();
            if let Some(snapshot) = snapshot {
                if super::import::source_changed(&snapshot.activation) {
                    notices.push(SOURCE_CHANGED.into());
                }
                // Only the timer inventories the lock. A cached holder may
                // have exited since that scan, especially during a relaunch.
                if holders.into_iter().any(|(pid, start)| match info(pid) {
                    Ok(process) => process
                        .is_some_and(|process| start.is_none_or(|start| process.start_us == start)),
                    Err(error) => {
                        eprintln!("[workspace catalog] recheck historical lock holder: {error}");
                        true
                    }
                }) {
                    notices.push(LEGACY_WRITER_PRESENT.into());
                }
            }
            notices
        })
        .await
        .unwrap_or_else(|error| {
            eprintln!("[workspace catalog] source notice check failed: {error}");
            vec![]
        })
    }

    fn desktop<T>(&self, request: &Request<T>) -> Option<DesktopPrincipal> {
        if request
            .remote_addr()
            .is_some_and(|address| address.ip().is_loopback())
            && is_authorized_metadata(request.metadata(), &self.local_token)
        {
            Some(DesktopPrincipal::LocalOwner)
        } else if is_authorized_metadata(request.metadata(), &self.remote_token) {
            Some(DesktopPrincipal::Shared)
        } else {
            None
        }
    }

    #[allow(clippy::result_large_err)]
    fn require_owner<T>(&self, request: &Request<T>) -> Result<(), Status> {
        if self.desktop(request) == Some(DesktopPrincipal::LocalOwner) {
            Ok(())
        } else {
            Err(Status::permission_denied(
                "workspace catalog administration requires the owning host's local token",
            ))
        }
    }

    #[allow(clippy::result_large_err)] // Tonic handlers return Status by value.
    async fn read_access<T: Sync>(&self, request: &Request<T>) -> Result<ReadAccess, Status> {
        if let Some(principal) = self.desktop(request) {
            return Ok(ReadAccess {
                full: principal == DesktopPrincipal::LocalOwner,
                revoked: CancellationToken::new(),
            });
        }
        let token = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|header| header.strip_prefix("Bearer "))
            .map(str::to_owned);
        let denied = || {
            Status::permission_denied(
                "workspace catalog requires a valid owning host or phone credential",
            )
        };
        let (phones, token) = self.phones.clone().zip(token).ok_or_else(denied)?;
        let revoked = tokio::task::spawn_blocking(move || {
            phones
                .authenticate(&token)
                .map(|phone| phones.revocation(&phone.id))
        })
        .await
        .map_err(|_| Status::internal("workspace catalog phone authorization failed"))?
        .filter(|revoked| !revoked.is_cancelled())
        .ok_or_else(denied)?;
        Ok(ReadAccess {
            full: false,
            revoked,
        })
    }
}

#[tonic::async_trait]
impl WorkspaceCatalog for CatalogService {
    async fn activate(
        &self,
        request: Request<CatalogActivateRequest>,
    ) -> Result<Response<CatalogDocument>, Status> {
        self.require_owner(&request)?;
        let request = request.into_inner();
        if std::path::Path::new(&request.source_root) != self.paths.source {
            return Err(Status::failed_precondition(
                "workspace catalog source does not match the owning host's canonical root",
            ));
        }
        let agent_workers = match self.task_host.as_ref().and_then(|owner| owner()) {
            Some(task_host) => task_host.catalog_worker_identities().await,
            None => Default::default(),
        };
        let snapshot = self
            .writer
            .activate(
                self.paths.clone(),
                CatalogDrain {
                    accept_unflushed_iced: request.accept_unflushed_iced,
                    accept_unflushed_gpui: request.accept_unflushed_gpui,
                    agent_workers,
                },
                request.replace_catalog_id,
            )
            .await
            .map_err(status)?;
        encode_snapshot(Arc::new(snapshot), true)
            .await
            .map(Response::new)
            .map_err(status)
    }

    async fn snapshot(
        &self,
        request: Request<CatalogSnapshotRequest>,
    ) -> Result<Response<CatalogDocument>, Status> {
        let access = self.read_access(&request).await?;
        encode_snapshot(self.writer.snapshot().map_err(status)?, access.full)
            .await
            .map(Response::new)
            .map_err(status)
    }

    type WatchStream = ReceiverStream<Result<CatalogWatchEvent, Status>>;

    async fn watch(
        &self,
        request: Request<CatalogSnapshotRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let access = self.read_access(&request).await?;
        let mut changes = self.writer.subscribe();
        let initial = encode_snapshot(self.writer.snapshot().map_err(status)?, access.full)
            .await
            .map_err(status)?;
        let mut projection = (!access.full)
            .then(|| WatchProjection::new(&initial.document_json))
            .transpose()
            .map_err(status)?;
        let (send, stream) = mpsc::channel(4);
        tokio::spawn(async move {
            let mut revision = initial.revision;
            let mut sent_revision = revision;
            let catalog_id = initial.catalog_id.clone();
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
                    () = access.revoked.cancelled() => break,
                };
                let result = match next {
                    Ok(delta) if delta.catalog_id == catalog_id && delta.revision <= revision => {
                        continue
                    }
                    Ok(delta)
                        if delta.catalog_id == catalog_id && delta.from_revision == revision =>
                    {
                        revision = delta.revision;
                        let delta = if let Some(projection) = &mut projection {
                            match projection.filter(&delta, sent_revision) {
                                Ok(Some(delta)) => Arc::new(delta),
                                Ok(None) => continue,
                                Err(error) => {
                                    let _ = send.send(Err(status(error))).await;
                                    break;
                                }
                            }
                        } else {
                            delta
                        };
                        sent_revision = revision;
                        match tokio::task::spawn_blocking(move || encode_delta(&delta)).await {
                            Ok(encoded) => encoded
                                .map(|delta| CatalogWatchEvent {
                                    event: Some(Event::DeltaJson(delta)),
                                })
                                .map_err(status),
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
                tokio::select! {
                    sent = send.send(result) => if sent.is_err() { break; },
                    () = access.revoked.cancelled() => break,
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(stream)))
    }

    async fn mutate(
        &self,
        request: Request<CatalogMutationRequest>,
    ) -> Result<Response<CatalogMutationReceipt>, Status> {
        let principal = self.desktop(&request).ok_or_else(|| {
            Status::permission_denied("workspace catalog mutations require a desktop credential")
        })?;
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
        if !principal.can_mutate(&operation) {
            return Err(Status::permission_denied(
                "this operation requires the owning host’s local credential",
            ));
        }
        let (receipt, delta) = self
            .writer
            .mutate_with_delta(
                Some(catalog_id),
                principal.receipt_namespace().into(),
                intent_id,
                revision,
                operation,
            )
            .await
            .map_err(status)?;
        let delta_json = match delta.filter(|_| principal == DesktopPrincipal::LocalOwner) {
            Some(delta) => tokio::task::spawn_blocking(move || encode_delta(&delta))
                .await
                .map_err(|error| Status::internal(error.to_string()))?
                .map_err(status)?,
            None => Vec::new(),
        };
        Ok(Response::new(CatalogMutationReceipt {
            catalog_id: receipt.catalog_id,
            revision: receipt.revision,
            workspace_uid: receipt.workspace_uid.unwrap_or_default(),
            initial_session_uid: receipt.initial_session_uid,
            delta_json,
        }))
    }

    async fn list_host_rows(
        &self,
        request: Request<CatalogHostRowsRequest>,
    ) -> Result<Response<CatalogHostRows>, Status> {
        self.read_access(&request).await?;
        let snapshot = self.writer.snapshot().map_err(status)?;
        let catalog_id = snapshot.catalog_id.clone();
        let revision = snapshot.revision;
        let rows = tokio::task::spawn_blocking(move || projection::rows(&snapshot))
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .map_err(status)?;
        let rows = rows
            .into_iter()
            .map(|row| CatalogHostWorkspace {
                workspace_uid: row.workspace_uid,
                name: row.name,
                root: row.dir,
                repos: row.repos,
                color: row.color,
                state: row.state,
            })
            .collect();
        Ok(Response::new(CatalogHostRows {
            catalog_id,
            revision,
            rows,
        }))
    }

    async fn list_desktop_tabs(
        &self,
        request: Request<CatalogDesktopTabsRequest>,
    ) -> Result<Response<CatalogDesktopTabs>, Status> {
        self.desktop(&request).ok_or_else(|| {
            Status::permission_denied("workspace tabs require a desktop credential")
        })?;
        let uids = request.into_inner().workspace_uids;
        if uids.len() > 128 || uids.iter().any(String::is_empty) {
            return Err(Status::invalid_argument(
                "request up to 128 stable workspace UIDs",
            ));
        }
        let snapshot = self.writer.snapshot().map_err(status)?;
        tokio::task::spawn_blocking(move || {
            let rows = super::tabs::project(&snapshot, uids)?;
            Ok(CatalogDesktopTabs {
                catalog_id: snapshot.catalog_id.clone(),
                revision: snapshot.revision,
                rows_json: serde_json::to_vec(&rows).map_err(encoding_error)?,
            })
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map(Response::new)
        .map_err(status)
    }

    async fn admit(
        &self,
        request: Request<CatalogAdmissionRequest>,
    ) -> Result<Response<CatalogAdmission>, Status> {
        self.desktop(&request).ok_or_else(|| {
            Status::permission_denied("workspace admission requires a desktop credential")
        })?;
        let CatalogAdmissionRequest {
            catalog_id,
            workspace_uid,
            cwd,
        } = request.into_inner();
        let snapshot = self.writer.snapshot().map_err(status)?;
        let revision = snapshot.revision;
        let (catalog_id, workspace, cwd) = tokio::task::spawn_blocking(move || {
            admission::admit(&snapshot, &catalog_id, &workspace_uid, &cwd)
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

    async fn resolve_checkout(
        &self,
        request: Request<CatalogResolveCheckoutRequest>,
    ) -> Result<Response<CatalogAdmission>, Status> {
        self.desktop(&request).ok_or_else(|| {
            Status::permission_denied("workspace resolution requires a desktop credential")
        })?;
        let CatalogResolveCheckoutRequest { catalog_id, cwd } = request.into_inner();
        let snapshot = self.writer.snapshot().map_err(status)?;
        let revision = snapshot.revision;
        let (catalog_id, workspace, cwd) = tokio::task::spawn_blocking(move || {
            admission::resolve_checkout(&snapshot, &catalog_id, &cwd)
                .map(|(row, cwd)| (catalog_id, row, cwd))
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(status)?;
        Ok(Response::new(CatalogAdmission {
            catalog_id,
            revision,
            workspace_uid: workspace.workspace_uid.expect("resolved workspace UID"),
            workspace_name: workspace.name,
            cwd,
        }))
    }
}

async fn encode_snapshot(snapshot: Arc<Snapshot>, full: bool) -> super::Result<CatalogDocument> {
    tokio::task::spawn_blocking(move || {
        let (document_json, activation_json) = if full {
            (
                serde_json::to_vec(&snapshot.document).map_err(encoding_error)?,
                serde_json::to_vec(&snapshot.activation).map_err(encoding_error)?,
            )
        } else {
            let workspaces = projection::rows(&snapshot)?;
            (
                serde_json::to_vec(&serde_json::json!({ "workspaces": workspaces }))
                    .map_err(encoding_error)?,
                vec![],
            )
        };
        Ok(CatalogDocument {
            catalog_id: snapshot.catalog_id.clone(),
            revision: snapshot.revision,
            document_json,
            activation_json,
        })
    })
    .await
    .map_err(|error| CatalogError::Io(format!("encode workspace catalog snapshot: {error}")))?
}

struct WatchProjection {
    rows: HashMap<String, HostWorkspace>,
    order: Vec<String>,
}

impl WatchProjection {
    fn new(document: &[u8]) -> super::Result<Self> {
        #[derive(serde::Deserialize)]
        struct Projection {
            workspaces: Vec<HostWorkspace>,
        }
        let projection: Projection = serde_json::from_slice(document).map_err(encoding_error)?;
        let order = projection
            .workspaces
            .iter()
            .map(|row| row.workspace_uid.clone())
            .collect();
        let rows = projection
            .workspaces
            .into_iter()
            .map(|row| (row.workspace_uid.clone(), row))
            .collect();
        Ok(Self { rows, order })
    }

    fn filter(&mut self, delta: &Delta, from_revision: u64) -> super::Result<Option<Delta>> {
        let mut removed: Vec<_> = delta
            .removed
            .iter()
            .filter(|uid| self.rows.remove(*uid).is_some())
            .cloned()
            .collect();
        let mut rows = Vec::new();
        let mut added = Vec::new();
        for change in &delta.rows {
            if !projection::visible(&change.row) {
                if self.rows.remove(&change.workspace_uid).is_some() {
                    removed.push(change.workspace_uid.clone());
                }
                continue;
            }
            let row = projection::row(&change.row)?;
            if self.rows.get(&change.workspace_uid) == Some(&row) {
                continue;
            }
            let row_json = serde_json::to_value(&row).map_err(encoding_error)?;
            if self
                .rows
                .insert(change.workspace_uid.clone(), row)
                .is_none()
            {
                added.push(change.workspace_uid.clone());
            }
            rows.push(super::ChangedRow {
                workspace_uid: change.workspace_uid.clone(),
                row: row_json,
            });
        }
        let order = if let Some(order) = &delta.order {
            let order: Vec<_> = order
                .iter()
                .filter(|uid| self.rows.contains_key(*uid))
                .cloned()
                .collect();
            if order == self.order {
                None
            } else {
                self.order.clone_from(&order);
                Some(order)
            }
        } else if !removed.is_empty() {
            self.order.retain(|uid| self.rows.contains_key(uid));
            self.order.extend(added);
            Some(self.order.clone())
        } else {
            self.order.extend(added);
            None
        };
        Ok(
            (!rows.is_empty() || !removed.is_empty() || order.is_some()).then(|| Delta {
                catalog_id: delta.catalog_id.clone(),
                from_revision,
                revision: delta.revision,
                rows,
                removed,
                order,
                active_workspace: None,
                phone_allow_auto_mode: None,
                repo: None,
                owner: None,
            }),
        )
    }
}

fn encode_delta(delta: &Delta) -> super::Result<Vec<u8>> {
    serde_json::to_vec(delta).map_err(encoding_error)
}

fn encoding_error(error: serde_json::Error) -> CatalogError {
    CatalogError::Io(format!("encode workspace catalog response: {error}"))
}

fn status(error: CatalogError) -> Status {
    match error {
        CatalogError::Inactive => {
            Status::with_details(
                tonic::Code::FailedPrecondition,
                "Catalog not activated. Open or update GitTerm on the owning Mac to move its workspaces.",
                gitterm_core::remote::catalog::INACTIVE_STATUS.as_bytes().into(),
            )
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
mod tests;
