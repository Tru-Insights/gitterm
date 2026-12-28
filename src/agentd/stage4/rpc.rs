//! Stage 4 services on the local-owner listener (plan §3): host settings,
//! device presentation and activation. Every call already passed the
//! listener's owner-only interceptor; settings and presentation writes also
//! need a verified desktop device (`settings_principals`).

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

use super::host::{DesktopSource, GpuiRoot, Stage4Host};
use super::host_settings::{ChatPick, HostSnapshot, Receipt};
use super::import_d::CatalogFolder;
use super::import_p::{AppliedTabs, LocalTabs};
use super::presentation::{DeviceSnapshot, PresentationStore, Shard, ShardReceipt};
use super::principal::LocalPrincipal;
use super::receipt::HandoffReceipt;
use super::store::{Group, GroupPatch, PatchError};
use super::writer::{StoreWriter, WriterError};
use crate::agentd::device_identity::DesktopIdentity;
use crate::agentd::protocol::v6 as pb;
use crate::agentd::state_handoff::{self, HandoffError};
use crate::agentd::task_host::AgentTaskHost;
use crate::agentd::workspace_catalog::{CatalogError, CatalogWriter};
use gitterm_core::remote::catalog::Mutation;
use gitterm_core::stage4 as names;

pub(super) type EventStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;
const WATCH_BUFFER: usize = 64;
const PRINCIPAL: &str = "stage4";
pub(crate) type TaskOwner = Arc<dyn Fn() -> Option<Arc<AgentTaskHost>> + Send + Sync>;

/// Everything the Stage 4 services share.
pub struct Stage4Services {
    pub host: Arc<Stage4Host>,
    pub presentation: Arc<PresentationStore>,
    pub presentation_jobs: StoreWriter,
    pub identity: Option<Arc<DesktopIdentity>>,
    pub catalog: CatalogWriter,
    pub relay: super::relay::Relay,
    /// GPUI's default root (`~/.config/gitterm-gpui` or its override).
    pub default_gpui_root: Option<PathBuf>,
    tasks: Option<TaskOwner>,
    pane_receipts_moved: AtomicBool,
    /// One activation at a time.
    activating: Arc<tokio::sync::Mutex<()>>,
    stopping: tokio_util::sync::CancellationToken,
}

#[allow(clippy::result_large_err)] // Tonic handlers return Status by value.
pub(super) fn handoff_status(error: HandoffError) -> Status {
    match error {
        HandoffError::Invalid(message) => Status::failed_precondition(message),
        HandoffError::Io(message) => Status::unavailable(message),
        HandoffError::Uncertain(message) => Status::unavailable(format!("{message}; retry")),
    }
}

fn patch_status(error: PatchError) -> Status {
    match error {
        PatchError::Conflict(groups) => Status::aborted(format!(
            "stale revision: {}",
            serde_json::to_string(
                &groups
                    .iter()
                    .map(|group| (&group.name, group.revision))
                    .collect::<Vec<_>>()
            )
            .unwrap_or_default()
        )),
        PatchError::Invalid(message) => Status::invalid_argument(message),
        PatchError::Store(error) => handoff_status(error),
    }
}

pub(super) fn writer_status(error: WriterError) -> Status {
    match error {
        WriterError::Full => Status::resource_exhausted("the settings writer is busy; retry"),
        WriterError::Stopped => Status::unavailable("the settings writer stopped"),
    }
}

fn group_message(group: &Group) -> pb::SettingsGroup {
    pb::SettingsGroup {
        name: group.name.clone(),
        revision: group.revision,
        json: group.value.to_string(),
    }
}

fn snapshot_message(snapshot: &HostSnapshot) -> pb::HostSettingsSnapshot {
    pb::HostSettingsSnapshot {
        revision: snapshot.revision,
        groups: snapshot.groups.iter().map(group_message).collect(),
    }
}

fn receipt_message(receipt: Receipt) -> pb::HostSettingsReceipt {
    pb::HostSettingsReceipt {
        request_id: receipt.request_id,
        revision: receipt.revision,
        groups: receipt.groups.iter().map(group_message).collect(),
    }
}

fn shard_message(shard: &Shard) -> pb::PresentationShard {
    pb::PresentationShard {
        key: shard.key.clone(),
        revision: shard.revision,
        json: Value::Object(shard.fields.clone()).to_string(),
    }
}

fn device_message(snapshot: &DeviceSnapshot) -> pb::PresentationSnapshot {
    pb::PresentationSnapshot {
        device_id: snapshot.device_id.clone(),
        shards: snapshot.shards.iter().map(shard_message).collect(),
        seeded: snapshot.seeded,
    }
}

fn handoff_message(receipt: &HandoffReceipt, message: String) -> pb::Stage4HandoffReceipt {
    pb::Stage4HandoffReceipt {
        handoff: receipt.handoff.clone(),
        id: receipt.id.clone(),
        state: receipt.state.label().into(),
        message,
    }
}

#[allow(clippy::result_large_err)] // Tonic handlers return Status by value.
impl Stage4Services {
    pub(crate) fn new(
        host: Arc<Stage4Host>,
        presentation: Arc<PresentationStore>,
        identity: Option<Arc<DesktopIdentity>>,
        catalog: CatalogWriter,
        default_gpui_root: Option<PathBuf>,
        tasks: Option<TaskOwner>,
    ) -> std::io::Result<Arc<Self>> {
        let pane_receipts_moved = crate::agentd::stage6::pane::is_active(host.root())
            .inspect_err(|error| eprintln!("[stage6] read pane receipt activation: {error}"))
            .unwrap_or(false);
        Ok(Arc::new(Self {
            host,
            presentation,
            presentation_jobs: StoreWriter::spawn("presentation")?,
            identity,
            catalog,
            relay: super::relay::Relay::default(),
            default_gpui_root,
            tasks,
            pane_receipts_moved: AtomicBool::new(pane_receipts_moved),
            activating: Arc::new(tokio::sync::Mutex::new(())),
            stopping: tokio_util::sync::CancellationToken::new(),
        }))
    }

    /// Capabilities for a handshake over the local-owner listener: each
    /// only while its store is active (plan §3.1).
    pub fn capabilities(&self) -> Vec<String> {
        let mut capabilities = vec![names::ACTIVATION_CAPABILITY.to_owned()];
        if self.host.host_settings().is_some() {
            capabilities.push(names::HOST_SETTINGS_CAPABILITY.to_owned());
        }
        if self.host.floor().is_active(names::HANDOFF_PRESENTATION) {
            capabilities.push(names::DEVICE_PRESENTATION_CAPABILITY.to_owned());
        }
        if self.host.connections().is_some() {
            capabilities.push(names::CONNECTIONS_CAPABILITY.to_owned());
            capabilities.push(names::CONNECTION_RELAY_CAPABILITY.to_owned());
        }
        if self.host.work().is_some() {
            capabilities.push(names::WORK_CAPABILITY.to_owned());
        }
        if self.review_marks_active() {
            capabilities.push(names::REVIEW_MARKS_CAPABILITY.to_owned());
        }
        if let Some(tasks) = &self.tasks {
            capabilities.push(names::STAGE6_TRANSFER_CAPABILITY.into());
            if let Some(tasks) = tasks() {
                let (work, browser) = tasks.stage6_progress(self.host.root());
                if work {
                    capabilities.push(names::WORK_DATA_MOVED_CAPABILITY.into());
                }
                if browser {
                    capabilities.push(names::BROWSER_DATA_MOVED_CAPABILITY.into());
                }
            }
        }
        if self.pane_receipts_moved.load(Ordering::Acquire) {
            capabilities.push(names::PANE_RECEIPTS_MOVED_CAPABILITY.into());
        }
        capabilities
    }

    pub(super) fn work_task_owner(&self) -> Option<Arc<AgentTaskHost>> {
        self.tasks.as_ref().and_then(|tasks| tasks())
    }

    pub(crate) fn review_marks_active(&self) -> bool {
        self.host.marks().is_some()
    }

    pub(super) async fn principal<T>(
        &self,
        request: &Request<T>,
    ) -> Result<LocalPrincipal, Status> {
        LocalPrincipal::extract(request, self.identity.as_ref())
            .await?
            .ok_or_else(|| Status::permission_denied("local owner proof required"))
    }

    fn source(
        &self,
    ) -> Result<
        (
            DesktopSource,
            Arc<crate::agentd::workspace_catalog::Snapshot>,
        ),
        Status,
    > {
        let snapshot = self
            .catalog
            .snapshot()
            .map_err(|_| Status::failed_precondition("the workspace catalog is not active"))?;
        Ok((DesktopSource::saved(&snapshot.activation), snapshot))
    }

    /// Serve the stores that were active before this start.
    pub async fn resume(self: &Arc<Self>) {
        let Ok((source, _)) = self.source() else {
            return;
        };
        let host = self.host.clone();
        match tokio::task::spawn_blocking(move || host.resume(&source)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("[stage4] resume settings: {error}"),
            Err(error) => eprintln!("[stage4] resume settings task: {error}"),
        }
    }

    pub async fn shutdown_work(&self) {
        self.stopping.cancel();
        let _running = self.activating.lock().await;
        if let Some(work) = self.host.work() {
            work.shutdown().await;
        }
    }

    async fn activate_work(&self) -> Result<pb::Stage4HandoffReceipt, Status> {
        let running = self.activating.clone().lock_owned().await;
        let (source, _) = self.source()?;
        let (_running, receipt) = self.activate_work_locked(running, source).await?;
        Ok(receipt)
    }

    async fn activate_work_locked(
        &self,
        running: tokio::sync::OwnedMutexGuard<()>,
        source: DesktopSource,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, pb::Stage4HandoffReceipt), Status> {
        if self.stopping.is_cancelled() {
            return Err(Status::unavailable("agent is stopping"));
        }
        let host = self.host.clone();
        let (running, receipt) = tokio::task::spawn_blocking(move || {
            let receipt = host.activate_k(&source, Duration::from_secs(30))?;
            Ok((running, receipt))
        })
        .await
        .map_err(|error| Status::internal(format!("Work move task: {error}")))?
        .map_err(handoff_status)?;
        Ok((running, handoff_message(&receipt, receipt.notes.join("; "))))
    }

    async fn activate_marks(&self) -> Result<pb::Stage4HandoffReceipt, Status> {
        let running = self.activating.clone().lock_owned().await;
        let (source, _) = self.source()?;
        let (_running, receipt) = self.activate_marks_locked(running, source).await?;
        Ok(receipt)
    }

    async fn activate_marks_locked(
        &self,
        running: tokio::sync::OwnedMutexGuard<()>,
        source: DesktopSource,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, pb::Stage4HandoffReceipt), Status> {
        if self.stopping.is_cancelled() {
            return Err(Status::unavailable("agent is stopping"));
        }
        let host = self.host.clone();
        let catalog = self.catalog.clone();
        let (running, receipt) = tokio::task::spawn_blocking(move || {
            let receipt =
                host.activate_v(&source, &catalog, Duration::from_secs(30), |timeout| {
                    inspect_old_writers(names::REVIEW_MARKS_CLIENT_LEASE, timeout)
                })?;
            Ok((running, receipt))
        })
        .await
        .map_err(|error| Status::internal(format!("review marks move task: {error}")))?
        .map_err(handoff_status)?;
        Ok((running, handoff_message(&receipt, receipt.notes.join("; "))))
    }

    /// D, then P with `gpui` (plan §2.4 "Triggers").
    pub async fn activate(
        self: &Arc<Self>,
        gpui: Option<GpuiRoot>,
        connections: bool,
    ) -> Result<Vec<pb::Stage4HandoffReceipt>, Status> {
        self.activate_selected(gpui, connections, false, false, false, false)
            .await
    }

    async fn activate_selected(
        self: &Arc<Self>,
        gpui: Option<GpuiRoot>,
        connections: bool,
        work: bool,
        marks: bool,
        stage6: bool,
        q: bool,
    ) -> Result<Vec<pb::Stage4HandoffReceipt>, Status> {
        let running = self.activating.clone().lock_owned().await;
        let (source, _) = self.source()?;
        let desktop_source = source.clone();
        let host = self.host.clone();
        let catalog = self.catalog.clone();
        let runtime = tokio::runtime::Handle::current();
        let (running, mut receipts, presentation_active) = tokio::task::spawn_blocking(move || {
            let source = desktop_source;
            let drain = if connections {
                host.drain_n(&source, Duration::from_secs(30), |timeout| {
                    inspect_old_writers(names::CONNECTIONS_CLIENT_LEASE, timeout)
                })?
            } else {
                None
            };
            let snapshot = catalog
                .snapshot()
                .map_err(|_| HandoffError::Invalid("the workspace catalog is not active".into()))?;
            if DesktopSource::saved(&snapshot.activation) != source {
                return Err(HandoffError::Invalid(
                    "the desktop source changed during activation; retry".into(),
                ));
            }
            let document = &snapshot.document;
            let d = host.activate_d(&source, &catalog_folders(document))?;
            let mut receipts = vec![handoff_message(&d, d.notes.join("; "))];
            let apply = |id: &str, tabs: &[LocalTabs]| {
                runtime.block_on(apply_catalog_tabs(&catalog, id, tabs))
            };
            let p = host.activate_p(&source, gpui.as_ref(), document, &apply)?;
            receipts.push(handoff_message(&p, p.notes.join("; ")));
            if connections {
                let n = host.activate_n(&source, document, drain)?;
                receipts.push(handoff_message(&n, n.notes.join("; ")));
            }
            Ok((
                running,
                receipts,
                p.state == super::receipt::ReceiptState::Active,
            ))
        })
        .await
        .map_err(|error| Status::internal(format!("desktop state move task: {error}")))?
        .map_err(handoff_status)?;
        if presentation_active {
            self.catalog.retire_presentation().await.map_err(|error| {
                Status::unavailable(format!("Remove frozen catalog presentation: {error:?}"))
            })?;
        }
        // Drain older Work and review-mark writers before the Stage 6 floor
        // can end their connections and remove them from the admission gates.
        let running = if work {
            let (running, receipt) = self.activate_work_locked(running, source.clone()).await?;
            receipts.push(receipt);
            running
        } else {
            running
        };
        let _running = if marks {
            let (running, receipt) = self.activate_marks_locked(running, source.clone()).await?;
            receipts.push(receipt);
            running
        } else {
            running
        };
        if stage6 && self.tasks.is_some() {
            receipts.push(self.activate_stage6("rfl", source.clone()).await?);
            receipts.push(
                self.activate_stage6("b", source.clone())
                    .await
                    .unwrap_or_else(|error| pb::Stage4HandoffReceipt {
                        handoff: "b".into(),
                        state: "pending".into(),
                        message: error.message().into(),
                        ..Default::default()
                    }),
            );
            if q {
                receipts.push(self.activate_stage6("q", source).await?);
            }
        }
        Ok(receipts)
    }

    async fn activate_stage6(
        &self,
        handoff: &str,
        source: DesktopSource,
    ) -> Result<pb::Stage4HandoffReceipt, Status> {
        let owner = self
            .tasks
            .as_ref()
            .and_then(|tasks| tasks())
            .filter(|owner| owner.owns_tasks())
            .ok_or_else(|| {
                Status::unavailable("Wait for the task owner before moving PR and browser data")
            })?;
        let host = self.host.clone();
        let result = match handoff {
            "rfl" => owner.activate_work(host, source).await,
            "b" => owner.activate_browser(host, source).await,
            "q" => owner.activate_pane_receipts(host, source).await,
            _ => {
                return Err(Status::unimplemented(format!(
                    "Unknown Stage 6 handoff {handoff}"
                )))
            }
        }
        .map_err(handoff_status)?;
        if handoff == "q" {
            self.pane_receipts_moved.store(true, Ordering::Release);
        }
        let message = match handoff {
            "rfl" => format!(
                "Edit GitHub account mappings in {}",
                self.host.root().join("github-accounts.json").display()
            ),
            "b" => format!(
                "Edit browser settings in {}",
                self.host.root().join("browser.json").display()
            ),
            _ => String::new(),
        };
        Ok(handoff_message(&result, message))
    }
}

fn inspect_old_writers(marker: &str, timeout: Duration) -> Result<bool, String> {
    #[cfg(not(test))]
    return crate::iced_retirement::old_stage4_writer(marker, timeout);
    #[cfg(test)]
    {
        let _ = (marker, timeout);
        Ok(false)
    }
}

fn names_store<T>(request: &Request<T>, handoff: &str) -> bool {
    request
        .metadata()
        .get(names::STORES_HEADER)
        .and_then(|header| header.to_str().ok())
        .map(names::parse_stores)
        .is_some_and(|stores| stores.contains(handoff))
}

fn names_stage6<T>(request: &Request<T>) -> bool {
    request
        .metadata()
        .get(names::STORES_HEADER)
        .and_then(|header| header.to_str().ok())
        .map(names::parse_stores)
        .is_some_and(|stores| {
            ["r", "f", "l", "b"]
                .iter()
                .all(|name| stores.contains(*name))
        })
}

fn catalog_folders(document: &Map<String, Value>) -> Vec<CatalogFolder> {
    document
        .get("workspaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(CatalogFolder {
                dir: PathBuf::from(row.get("dir")?.as_str()?),
                workspace_uid: row.get("workspace_uid")?.as_str()?.to_owned(),
            })
        })
        .collect()
}

/// P's local tab additions, one `ImportLegacyTabs` intent per workspace
/// with the handoff ID, so a resumed run applies each once.
async fn apply_catalog_tabs(
    catalog: &CatalogWriter,
    id: &str,
    tabs: &[LocalTabs],
) -> Result<AppliedTabs, HandoffError> {
    let mut applied = AppliedTabs::default();
    for workspace in tabs {
        let mut attempts = 0;
        loop {
            let snapshot = catalog
                .snapshot()
                .map_err(|error| HandoffError::Io(format!("workspace catalog: {error:?}")))?;
            let result = catalog
                .mutate(
                    Some(snapshot.catalog_id.clone()),
                    PRINCIPAL.into(),
                    format!("{id}:{}", workspace.workspace_uid),
                    snapshot.revision,
                    Mutation::ImportLegacyTabs {
                        workspace_uid: workspace.workspace_uid.clone(),
                        import_id: id.to_owned(),
                        settings: Map::new(),
                        tabs: workspace.tabs.clone(),
                        bottom_terminals: workspace.bottom_terminals.clone(),
                    },
                )
                .await;
            match result {
                Ok(receipt) => {
                    applied.catalog_receipt =
                        Some(format!("{}@{}", receipt.catalog_id, receipt.revision));
                    break;
                }
                Err(CatalogError::Conflict { .. }) if attempts < 3 => attempts += 1,
                // The workspace is gone or refuses these tabs: recovery.
                Err(error @ (CatalogError::Target | CatalogError::Invalid(_))) => {
                    applied
                        .rejected
                        .push((workspace.clone(), format!("{error:?}")));
                    break;
                }
                Err(error) => {
                    return Err(HandoffError::Invalid(format!(
                        "add the saved terminals of workspace {}: {error:?}",
                        workspace.workspace_uid
                    )))
                }
            }
        }
    }
    Ok(applied)
}

pub struct HostSettingsRpc(pub Arc<Stage4Services>);

#[allow(clippy::result_large_err)] // Tonic handlers return Status by value.
#[tonic::async_trait]
impl pb::host_settings_server::HostSettings for HostSettingsRpc {
    type WatchStream = EventStream<pb::HostSettingsEvent>;

    async fn get(
        &self,
        request: Request<pb::HostSettingsGetRequest>,
    ) -> Result<Response<pb::HostSettingsSnapshot>, Status> {
        // Plan §3.2: reads need the local owner plus a verified device too.
        self.0.principal(&request).await?.device()?;
        let store = self.0.host.host_settings().ok_or_else(inactive)?;
        Ok(Response::new(snapshot_message(&store.snapshot())))
    }

    async fn patch(
        &self,
        request: Request<pb::HostSettingsPatchRequest>,
    ) -> Result<Response<pb::HostSettingsReceipt>, Status> {
        self.0.principal(&request).await?.device()?;
        let request = request.into_inner();
        let patches = request
            .groups
            .into_iter()
            .map(|patch| {
                Ok(GroupPatch {
                    value: serde_json::from_str(&patch.json).map_err(|error| {
                        Status::invalid_argument(format!("group {}: {error}", patch.group))
                    })?,
                    group: patch.group,
                    expected_revision: patch.expected_revision,
                })
            })
            .collect::<Result<Vec<_>, Status>>()?;
        let host = self.0.host.clone();
        let receipt = self
            .0
            .host
            .jobs()
            .run(move || host.patch_settings(&request.request_id, &patches))
            .await
            .map_err(writer_status)?
            .map_err(patch_status)?;
        Ok(Response::new(receipt_message(receipt)))
    }

    async fn remember_chat_pick(
        &self,
        request: Request<pb::RememberChatPickRequest>,
    ) -> Result<Response<pb::HostSettingsReceipt>, Status> {
        self.0.principal(&request).await?.device()?;
        let request = request.into_inner();
        let pick = match request.pick {
            Some(pb::remember_chat_pick_request::Pick::Model(model)) => ChatPick::Model(model),
            Some(pb::remember_chat_pick_request::Pick::Effort(effort)) => {
                ChatPick::Effort(Some(effort).filter(|effort| !effort.is_empty()))
            }
            None => return Err(Status::invalid_argument("pick is required")),
        };
        let host = self.0.host.clone();
        let receipt = self
            .0
            .host
            .jobs()
            .run(move || host.remember_chat_pick(&request.request_id, pick))
            .await
            .map_err(writer_status)?
            .map_err(patch_status)?;
        Ok(Response::new(receipt_message(receipt)))
    }

    async fn watch(
        &self,
        request: Request<pb::HostSettingsWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        self.0.principal(&request).await?.device()?;
        let store = self.0.host.host_settings().ok_or_else(inactive)?;
        let wanted = request.into_inner().groups;
        let filter =
            move |name: &str| wanted.is_empty() || wanted.iter().any(|group| group == name);
        // Subscribe before the snapshot so no change falls between them.
        let mut events = store.subscribe();
        let first = store.snapshot();
        let (send, receive) = tokio::sync::mpsc::channel(WATCH_BUFFER);
        tokio::spawn(async move {
            let mut snapshot_revision = first.revision;
            let event = pb::HostSettingsEvent {
                revision: first.revision,
                event: Some(pb::host_settings_event::Event::Snapshot(snapshot_message(
                    &first,
                ))),
            };
            if send.send(Ok(event)).await.is_err() {
                return;
            }
            loop {
                let event = match events.recv().await {
                    Ok(group) => {
                        // Groups from one patch share a revision. Only a
                        // snapshot supersedes all groups at that revision.
                        if group.revision <= snapshot_revision || !filter(&group.name) {
                            continue;
                        }
                        pb::HostSettingsEvent {
                            revision: group.revision,
                            event: Some(pb::host_settings_event::Event::Delta(group_message(
                                &group,
                            ))),
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let snapshot = store.snapshot();
                        snapshot_revision = snapshot.revision;
                        pb::HostSettingsEvent {
                            revision: snapshot.revision,
                            event: Some(pb::host_settings_event::Event::Reset(snapshot_message(
                                &snapshot,
                            ))),
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                if send.send(Ok(event)).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(receive),
        )))
    }
}

fn inactive() -> Status {
    Status::failed_precondition("host settings are not active on this agent")
}

pub struct DevicePresentationRpc(pub Arc<Stage4Services>);

#[allow(clippy::result_large_err)] // Tonic handlers return Status by value.
impl DevicePresentationRpc {
    /// Every presentation call waits for P: a device record opened before
    /// P is active would start from defaults and never claim the seed.
    fn require_active(&self) -> Result<(), Status> {
        if self
            .0
            .host
            .floor()
            .is_active(gitterm_core::stage4::HANDOFF_PRESENTATION)
        {
            Ok(())
        } else {
            Err(Status::failed_precondition(
                "device presentation is not active on this agent",
            ))
        }
    }

    async fn device_snapshot(&self, device_id: String) -> Result<DeviceSnapshot, Status> {
        let host = self.0.host.clone();
        let store = self.0.presentation.clone();
        self.0
            .presentation_jobs
            .run(move || {
                // Only a verified local GPUI device reaches this listener;
                // Preview runs on its own memory transport.
                let seed = host.presentation_seed()?;
                store.device(&device_id, seed.as_ref())
            })
            .await
            .map_err(writer_status)?
            .map_err(handoff_status)
    }
}

#[tonic::async_trait]
impl pb::device_presentation_server::DevicePresentation for DevicePresentationRpc {
    type WatchStream = EventStream<pb::PresentationEvent>;

    async fn get(
        &self,
        request: Request<pb::PresentationGetRequest>,
    ) -> Result<Response<pb::PresentationSnapshot>, Status> {
        self.require_active()?;
        let principal = self.0.principal(&request).await?;
        let device = principal.device()?.device_id.clone();
        Ok(Response::new(device_message(
            &self.device_snapshot(device).await?,
        )))
    }

    async fn patch(
        &self,
        request: Request<pb::PresentationPatchRequest>,
    ) -> Result<Response<pb::PresentationReceipt>, Status> {
        self.require_active()?;
        let principal = self.0.principal(&request).await?;
        let device = principal.device()?.device_id.clone();
        let request = request.into_inner();
        let fields: Map<String, Value> = serde_json::from_str(&request.fields_json)
            .map_err(|error| Status::invalid_argument(format!("fields: {error}")))?;
        self.device_snapshot(device.clone()).await?;
        let store = self.0.presentation.clone();
        let receipt: ShardReceipt = self
            .0
            .presentation_jobs
            .run(move || {
                store.patch(
                    &device,
                    &request.request_id,
                    &request.shard,
                    request.expected_revision,
                    fields,
                )
            })
            .await
            .map_err(writer_status)?
            .map_err(patch_status)?;
        Ok(Response::new(pb::PresentationReceipt {
            request_id: receipt.request_id,
            shard: Some(shard_message(&receipt.shard)),
        }))
    }

    async fn watch(
        &self,
        request: Request<pb::PresentationWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        self.require_active()?;
        let principal = self.0.principal(&request).await?;
        let device = principal.device()?.device_id.clone();
        let mut events = self.0.presentation.subscribe();
        let first = self.device_snapshot(device.clone()).await?;
        let services = self.0.clone();
        let (send, receive) = tokio::sync::mpsc::channel(WATCH_BUFFER);
        tokio::spawn(async move {
            let event = pb::PresentationEvent {
                request_id: String::new(),
                event: Some(pb::presentation_event::Event::Snapshot(device_message(
                    &first,
                ))),
            };
            if send.send(Ok(event)).await.is_err() {
                return;
            }
            loop {
                let event = match events.recv().await {
                    Ok(change) if change.device_id == device => pb::PresentationEvent {
                        request_id: change.request_id,
                        event: Some(pb::presentation_event::Event::Delta(shard_message(
                            &change.shard,
                        ))),
                    },
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let rpc = DevicePresentationRpc(services.clone());
                        let Ok(snapshot) = rpc.device_snapshot(device.clone()).await else {
                            return;
                        };
                        pb::PresentationEvent {
                            request_id: String::new(),
                            event: Some(pb::presentation_event::Event::Reset(device_message(
                                &snapshot,
                            ))),
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                if send.send(Ok(event)).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(receive),
        )))
    }
}

/// The GPUI's file list must match what the agent reads itself (plan
/// §2.2, GPUI root fence). A mismatch is a retryable conflict.
#[allow(clippy::result_large_err)]
async fn check_gpui_digests(root: &Path, sent: &[pb::Stage4SourceFile]) -> Result<(), Status> {
    let root = root.to_path_buf();
    let read = tokio::task::spawn_blocking(move || {
        let Some(fence) = super::host::gpui_fence(&root).map_err(handoff_status)? else {
            return Ok(Vec::new());
        };
        names::gpui_source_files(fence.root())
            .map_err(|error| Status::unavailable(format!("read the GPUI root: {error}")))
    })
    .await
    .map_err(|error| Status::internal(format!("read the GPUI root: {error}")))??;
    let mut sent: Vec<names::GpuiSourceFile> = sent
        .iter()
        .map(|file| names::GpuiSourceFile {
            name: file.name.clone(),
            size: file.size,
            modified_unix_nanos: file.modified_unix_nanos,
            sha256: file.sha256.clone(),
        })
        .collect();
    sent.sort_by(|left, right| left.name.cmp(&right.name));
    if sent == read {
        Ok(())
    } else {
        Err(Status::aborted(
            "the GPUI settings files changed while moving them; retry",
        ))
    }
}

pub struct Stage4ActivationRpc(pub Arc<Stage4Services>);

#[tonic::async_trait]
impl pb::stage4_activation_server::Stage4Activation for Stage4ActivationRpc {
    async fn activate_desktop_state(
        &self,
        request: Request<pb::ActivateDesktopStateRequest>,
    ) -> Result<Response<pb::Stage4ActivationResponse>, Status> {
        self.0.principal(&request).await?;
        let stage6 = names_stage6(&request);
        let work = stage6 && names_store(&request, names::HANDOFF_WORK);
        let marks = stage6 && names_store(&request, names::HANDOFF_REVIEW_MARKS);
        let q = names_store(&request, "q");
        let request = request.into_inner();
        let gpui = if request.gpui_root.is_empty() {
            None
        } else {
            let path = PathBuf::from(&request.gpui_root);
            if !path.is_absolute() {
                return Err(Status::invalid_argument("gpui_root must be absolute"));
            }
            let canonical =
                state_handoff::separate(&path, self.0.host.root()).map_err(handoff_status)?;
            let is_default = self.0.default_gpui_root.as_ref().is_some_and(|default| {
                default.canonicalize().unwrap_or_else(|_| default.clone()) == canonical
            });
            if !request.confirmed && !self.0.host.floor().is_active(names::HANDOFF_PRESENTATION) {
                let (source, _) = self.0.source()?;
                state_handoff::separate(&canonical, &source.root).map_err(handoff_status)?;
                check_gpui_digests(&canonical, &request.files).await?;
            }
            Some(GpuiRoot {
                path: canonical,
                is_default,
                confirmed: request.confirmed,
            })
        };
        let receipts = self
            .0
            .activate_selected(gpui, true, work, marks, stage6, q)
            .await?;
        Ok(Response::new(pb::Stage4ActivationResponse { receipts }))
    }

    async fn activate_store(
        &self,
        request: Request<pb::ActivateStoreRequest>,
    ) -> Result<Response<pb::Stage4HandoffReceipt>, Status> {
        self.0.principal(&request).await?;
        let stage6 = names_stage6(&request);
        let q = names_store(&request, "q");
        let handoff = request.into_inner().handoff;
        let receipts = match handoff.as_str() {
            "d" | "p" => self.0.activate(None, false).await?,
            "n" => self.0.activate(None, true).await?,
            names::HANDOFF_WORK => return self.0.activate_work().await.map(Response::new),
            names::HANDOFF_REVIEW_MARKS => return self.0.activate_marks().await.map(Response::new),
            "rfl" | "b" | "q" if stage6 && (handoff != "q" || q) => {
                let _running = self.0.activating.lock().await;
                let (source, _) = self.0.source()?;
                return self
                    .0
                    .activate_stage6(&handoff, source)
                    .await
                    .map(Response::new);
            }
            _ => {
                return Err(Status::unimplemented(format!(
                    "handoff {handoff:?} is not in this build"
                )))
            }
        };
        receipts
            .into_iter()
            .find(|receipt| receipt.handoff == handoff)
            .map(Response::new)
            .ok_or_else(|| Status::internal("activation returned no receipt"))
    }
}
