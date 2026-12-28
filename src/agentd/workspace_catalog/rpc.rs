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
    connection_snapshot: bool,
    revoked: CancellationToken,
}

type TaskHost = dyn Fn() -> Option<Arc<AgentTaskHost>> + Send + Sync;

const LEGACY_WRITER_REFRESH: Duration = Duration::from_secs(30);

#[derive(Default)]
struct LegacyWriters {
    holders: Vec<(u32, i64)>,
}

impl LegacyWriters {
    async fn refresh(state: Arc<Mutex<Self>>, source: &Path) -> Result<(), String> {
        let pids: Vec<u32> = crate::iced_retirement::legacy_writer_pids(source)
            .await?
            .into_iter()
            // From Stage 4 handoff D the agent itself fences the desktop
            // root with this lock; it is never a legacy writer.
            .filter(|pid| {
                *pid != std::process::id() || !crate::agentd::state_handoff::agent_fences(source)
            })
            .collect();
        if pids.is_empty() {
            state.lock().unwrap().holders.clear();
            return Ok(());
        }
        tokio::task::spawn_blocking(move || {
            let holders = pids
                .into_iter()
                .filter_map(|pid| match crate::iced_retirement::iced_writer_start(pid) {
                    Ok(start) => start.map(|start| (pid, start)),
                    Err(error) => {
                        eprintln!("[workspace catalog] inspect historical lock holder: {error}");
                        None
                    }
                })
                .collect();
            state.lock().unwrap().holders = holders;
        })
        .await
        .map_err(|error| format!("inspect historical lock holders: {error}"))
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
        let monitor = Arc::downgrade(&legacy_writers);
        let monitored_writer = Arc::downgrade(&writer);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(LEGACY_WRITER_REFRESH);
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
                if let Err(error) = LegacyWriters::refresh(state, &snapshot.activation.source).await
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

    pub async fn source_notices(&self) -> Vec<String> {
        use gitterm_core::remote::catalog::{LEGACY_WRITER_PRESENT, SOURCE_CHANGED};
        let Ok(snapshot) = self.writer.snapshot() else {
            return Vec::new();
        };
        let writers = self.legacy_writers.clone();
        tokio::task::spawn_blocking(move || {
            let holders = writers.lock().unwrap().holders.clone();
            let mut notices = Vec::new();
            if super::import::source_changed(&snapshot.activation) {
                notices.push(SOURCE_CHANGED.into());
            }
            // A scanned holder can exit before the next handshake.
            if holders.into_iter().any(|(pid, start)| {
                match crate::iced_retirement::iced_writer_start(pid) {
                    Ok(current) => current == Some(start),
                    Err(error) => {
                        eprintln!("[workspace catalog] recheck historical lock holder: {error}");
                        false
                    }
                }
            }) {
                notices.push(LEGACY_WRITER_PRESENT.into());
            }
            notices
        })
        .await
        .unwrap_or_else(|error| {
            eprintln!("[workspace catalog] source notice check failed: {error}");
            vec![]
        })
    }

    pub(crate) fn is_legacy_owner<T>(&self, request: &Request<T>) -> bool {
        request
            .remote_addr()
            .is_some_and(|address| address.ip().is_loopback())
            && is_authorized_metadata(request.metadata(), &self.local_token)
    }

    fn desktop<T>(&self, request: &Request<T>) -> Option<DesktopPrincipal> {
        if request
            .metadata()
            .contains_key(gitterm_core::remote::metadata::CONNECTION)
        {
            return None;
        }
        if crate::agentd::local_owner_server::owner_proof(request).is_some()
            || self.is_legacy_owner(request)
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
        if request
            .metadata()
            .contains_key(gitterm_core::remote::metadata::CONNECTION)
        {
            return Err(Status::permission_denied(
                "connection relay requires the local owner listener",
            ));
        }
        if let Some(principal) = self.desktop(request) {
            return Ok(ReadAccess {
                full: principal == DesktopPrincipal::LocalOwner,
                connection_snapshot: crate::agentd::local_owner_server::owner_proof(request)
                    .is_some(),
                revoked: CancellationToken::new(),
            });
        }
        let token = request
            .metadata()
            .get(gitterm_core::remote::metadata::AUTHORIZATION)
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
            connection_snapshot: false,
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
        let connection_snapshot =
            crate::agentd::local_owner_server::owner_proof(&request).is_some();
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
        encode_snapshot(Arc::new(snapshot), true, connection_snapshot)
            .await
            .map(Response::new)
            .map_err(status)
    }

    async fn snapshot(
        &self,
        request: Request<CatalogSnapshotRequest>,
    ) -> Result<Response<CatalogDocument>, Status> {
        let access = self.read_access(&request).await?;
        encode_snapshot(
            self.writer.snapshot().map_err(status)?,
            access.full,
            access.connection_snapshot,
        )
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
        let writer = self.writer.clone();
        let mut current = writer.snapshot().map_err(status)?;
        let wants_keys = request.get_ref().repo_keys && access.full;
        let mut initial = encode_snapshot(current.clone(), access.full, access.connection_snapshot)
            .await
            .map_err(status)?;
        initial.repo_keys_follow = wants_keys;
        let mut projection = (!access.full)
            .then(|| WatchProjection::new(&initial.document_json))
            .transpose()
            .map_err(status)?;
        let (send, stream) = mpsc::channel(4);
        tokio::spawn(async move {
            let mut revision = initial.revision;
            let mut sent_revision = revision;
            let mut keys: Option<(super::repo_keys::Feed, super::repo_keys::Frames)> = None;
            let mut keys_error = None;
            let mut keys_retry = wants_keys.then(tokio::time::Instant::now);
            let mut keys_delay = std::time::Duration::from_secs(1);
            let mut pending_keys: Option<gitterm_core::remote::protocol::v6::CatalogRepoKeys> =
                None;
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
                if pending_keys
                    .as_ref()
                    .is_some_and(|update| update.revision <= revision)
                {
                    let event =
                        Event::RepoKeys(pending_keys.take().expect("ready repo keys update"));
                    if send
                        .send(Ok(CatalogWatchEvent { event: Some(event) }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                if let Some(error) = keys_error.take() {
                    keys_retry = Some(tokio::time::Instant::now() + keys_delay);
                    keys_delay = (keys_delay * 2).min(std::time::Duration::from_secs(30));
                    let event =
                        Event::RepoKeys(gitterm_core::remote::protocol::v6::CatalogRepoKeys {
                            revision,
                            error: Some(format!("Watch repo settings paths: {error}")),
                            ..Default::default()
                        });
                    if send
                        .send(Ok(CatalogWatchEvent { event: Some(event) }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                let next = tokio::select! {
                    result = changes.recv() => result,
                    () = send.closed() => break,
                    () = access.revoked.cancelled() => break,
                    () = async { tokio::time::sleep_until(keys_retry.expect("repo keys retry")).await }, if keys_retry.is_some() => {
                        keys_retry = None;
                        match super::repo_keys::Feed::open(current.clone()) {
                            Ok(feed) => keys = Some(feed),
                            Err(error) => keys_error = Some(error.to_string()),
                        }
                        continue;
                    }
                    result = async { keys.as_mut().expect("repo keys watch").1.recv().await }, if keys.is_some() && pending_keys.is_none() => {
                        match result {
                            Some(Ok(update)) => {
                                keys_delay = std::time::Duration::from_secs(1);
                                pending_keys = Some(update);
                            }
                            Some(Err(error)) => {
                                keys_error = Some(error.to_string());
                                keys = None;
                            }
                            None => {
                                keys_error = Some("Repo keys worker closed".into());
                                keys = None;
                            }
                        }
                        continue;
                    }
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
                        if wants_keys {
                            if let Ok(new) = writer.snapshot() {
                                let changed = new.revision != delta.revision
                                    || current.revision != delta.from_revision
                                    || delta.repo.is_some()
                                    || delta
                                        .owner
                                        .as_ref()
                                        .is_some_and(|owner| owner.repos.is_some())
                                    || !delta.removed.is_empty()
                                    || delta.rows.iter().any(|row| {
                                        current.workspace_row(&row.workspace_uid).is_none_or(
                                            |prior| {
                                                [
                                                    "active",
                                                    "dir",
                                                    "home",
                                                    "repos",
                                                    "location",
                                                    "remote_session",
                                                ]
                                                .into_iter()
                                                .any(|field| prior.get(field) != row.row.get(field))
                                            },
                                        )
                                    });
                                if let Some((feed, _)) = keys.as_ref().filter(|_| changed) {
                                    if let Err(error) = feed.catalog(new.clone()) {
                                        keys_error = Some(error.to_string());
                                        keys = None;
                                    }
                                }
                                current = new;
                            }
                        }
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

async fn encode_snapshot(
    snapshot: Arc<Snapshot>,
    full: bool,
    connection_snapshot: bool,
) -> super::Result<CatalogDocument> {
    tokio::task::spawn_blocking(move || {
        let (document_json, activation_json) = if full {
            (
                if connection_snapshot {
                    // Proven clients read Connections. The agent's original catalog
                    // retains these rows as historical input for handoff N.
                    let document: std::collections::BTreeMap<_, _> = snapshot
                        .document
                        .iter()
                        .filter(|(key, _)| key.as_str() != "remote_agents")
                        .collect();
                    serde_json::to_vec(&document).map_err(encoding_error)?
                } else {
                    serde_json::to_vec(&snapshot.document).map_err(encoding_error)?
                },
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
            repo_keys_follow: false,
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

pub(in crate::agentd) fn status(error: CatalogError) -> Status {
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
