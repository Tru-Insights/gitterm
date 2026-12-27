//! Local-owner dictation. The transport, capture and inference share no
//! audio or result with the agent's storage, chat, or terminal subsystems.

#![allow(clippy::result_large_err)] // Tonic's RPC signatures use Status by value.

mod capture;
mod install;
mod model;

use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
};

use futures_util::{stream, Stream, StreamExt};
use gitterm_core::{
    dictation::{self as stt, InferenceHooks, Transcriber},
    remote::metadata::CONNECTION,
};
use tokio::sync::{broadcast, watch, Notify};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use super::{
    lifecycle::Activity,
    local_owner_server::LocalOwnerConnection,
    protocol::v6::{
        dictation_server::Dictation, CancelInstallRequest, CancelInstallResponse,
        DictationClientMessage, DictationFailureCode, DictationModel, DictationServerMessage,
        DictationState, DictationStatus, DictationStatusRequest, InstallModelRequest,
    },
    stage4::host_settings::HostSettingsStore,
    workspace_catalog::{Activation, CatalogWriter},
};

pub(super) const CAPABILITY: &str = "dictation_v1";
pub(super) use capture::MESSAGE_LIMIT;
const REQUEST_CAPABILITY: &str = "gitterm-dictation";

type RpcStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

pub(super) fn is_owner<T>(request: &Request<T>) -> bool {
    !request.metadata().contains_key(CONNECTION)
        && request
            .extensions()
            .get::<LocalOwnerConnection>()
            .is_some_and(|connection| connection.peer.ip().is_loopback())
}

fn admit<T>(request: &Request<T>) -> Result<(), Status> {
    if !is_owner(request) {
        return Err(Status::permission_denied(
            "Dictation requires the local owner",
        ));
    }
    if request
        .metadata()
        .get(REQUEST_CAPABILITY)
        .is_none_or(|value| value != "v1")
    {
        return Err(Status::failed_precondition(
            "Dictation requires gitterm-dictation: v1",
        ));
    }
    Ok(())
}

// The shared listener returns the same denial for every principal before
// decoding a body. It has no Dictation state or shared-bearer capability.
pub(super) fn reject_shared(_: Request<()>) -> Result<Request<()>, Status> {
    Err(Status::permission_denied(
        "Dictation requires the local owner",
    ))
}

#[derive(Clone)]
pub(super) struct Rpc(pub(super) Option<Arc<Service>>);

impl Rpc {
    fn service<T>(&self, request: &Request<T>) -> Result<&Arc<Service>, Status> {
        admit(request)?;
        self.0
            .as_ref()
            .ok_or_else(|| Status::unavailable("Dictation is unavailable"))
    }
}

#[tonic::async_trait]
impl Dictation for Rpc {
    type WatchStatusStream = RpcStream<DictationStatus>;
    type DictateStream = RpcStream<DictationServerMessage>;

    async fn status(
        &self,
        request: Request<DictationStatusRequest>,
    ) -> Result<Response<DictationStatus>, Status> {
        let service = self.service(&request)?;
        Ok(Response::new(service.inner.lock().unwrap().status.clone()))
    }

    async fn watch_status(
        &self,
        request: Request<DictationStatusRequest>,
    ) -> Result<Response<Self::WatchStatusStream>, Status> {
        let service = self.service(&request)?;
        let (snapshot, updates) = service.watch();
        let updates = stream::unfold(
            (updates, Arc::downgrade(service)),
            |(mut updates, service)| async {
                let status = match updates.recv().await {
                    Ok(status) => status,
                    Err(broadcast::error::RecvError::Closed) => return None,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (snapshot, subscribe) = service.upgrade()?.watch();
                        updates = subscribe;
                        snapshot
                    }
                };
                Some((Ok(status), (updates, service)))
            },
        );
        Ok(Response::new(Box::pin(
            stream::once(async { Ok(snapshot) }).chain(updates),
        )))
    }

    async fn dictate(
        &self,
        request: Request<Streaming<DictationClientMessage>>,
    ) -> Result<Response<Self::DictateStream>, Status> {
        let service = self.service(&request)?;
        Ok(Response::new(Box::pin(capture::open(
            service,
            request.into_inner(),
        ))))
    }

    async fn install_model(
        &self,
        request: Request<InstallModelRequest>,
    ) -> Result<Response<DictationModel>, Status> {
        let service = self.service(&request)?;
        Ok(Response::new(
            service.install(request.into_inner().request_id).await?,
        ))
    }

    async fn cancel_install(
        &self,
        request: Request<CancelInstallRequest>,
    ) -> Result<Response<CancelInstallResponse>, Status> {
        let service = self.service(&request)?;
        service.cancel_install(&request.into_inner().request_id)?;
        Ok(Response::new(CancelInstallResponse {}))
    }
}

pub(super) struct Service {
    root: PathBuf,
    activity: Activity,
    stop: CancellationToken,
    backend: Arc<dyn Backend>,
    inner: Mutex<Inner>,
    changes: broadcast::Sender<DictationStatus>,
    refresh: Notify,
}

struct Inner {
    status: DictationStatus,
    enabled: bool,
    model: ModelState,
    active: bool,
    checking_model: bool,
    install: Option<install::Install>,
    install_error: String,
    refresh_after_work: bool,
}

enum ModelState {
    Preparing,
    Missing(String),
    Incompatible(String),
    Ready(DictationModel),
}

impl Inner {
    fn update(&mut self, updates: &broadcast::Sender<DictationStatus>) {
        let (state, detail, model) = match &self.model {
            ModelState::Preparing => (
                DictationState::Preparing,
                "Preparing the speech model",
                None,
            ),
            ModelState::Missing(detail) => (DictationState::ModelMissing, detail.as_str(), None),
            ModelState::Incompatible(detail) => {
                (DictationState::ModelIncompatible, detail.as_str(), None)
            }
            ModelState::Ready(model) => (DictationState::Ready, "", Some(model.clone())),
        };
        let (state, detail) = if self.active {
            (DictationState::Active, "Dictation is active")
        } else if self.install.is_some() {
            (DictationState::Preparing, "Installing the speech model")
        } else if !self.enabled {
            (DictationState::Disabled, "Dictation is off")
        } else {
            (state, detail)
        };
        let install = self.install.as_ref().map(|install| &install.progress);
        let install_bytes = if matches!(
            state,
            DictationState::ModelMissing | DictationState::ModelIncompatible
        ) && !self.checking_model
        {
            stt::SPEECH_MODEL.bytes
        } else {
            0
        };
        let install_error = if install_bytes != 0 {
            &self.install_error
        } else {
            ""
        };
        if self.status.state() != state
            || self.status.detail != detail
            || self.status.model != model
            || self.status.install.as_ref() != install
            || self.status.install_bytes != install_bytes
            || self.status.install_error != install_error
        {
            self.status.revision += 1;
            self.status.state = state.into();
            self.status.detail = detail.into();
            self.status.model = model;
            self.status.install = install.cloned();
            self.status.install_bytes = install_bytes;
            self.status.install_error = install_error.into();
            let _ = updates.send(self.status.clone());
        }
    }
}

impl Service {
    pub(super) fn new(root: PathBuf, activity: Activity, stop: CancellationToken) -> Arc<Self> {
        Self::with_backend(root, activity, stop, Arc::new(Whisper))
    }

    fn with_backend(
        root: PathBuf,
        activity: Activity,
        stop: CancellationToken,
        backend: Arc<dyn Backend>,
    ) -> Arc<Self> {
        let changes = broadcast::channel(16).0;
        let mut inner = Inner {
            status: DictationStatus {
                limits: Some(capture::limits()),
                ..Default::default()
            },
            enabled: true,
            model: ModelState::Preparing,
            active: false,
            checking_model: false,
            install: None,
            install_error: String::new(),
            refresh_after_work: false,
        };
        inner.update(&changes);
        Arc::new(Self {
            root,
            activity,
            stop,
            backend,
            inner: Mutex::new(inner),
            changes,
            refresh: Notify::new(),
        })
    }

    fn watch(&self) -> (DictationStatus, broadcast::Receiver<DictationStatus>) {
        let inner = self.inner.lock().unwrap();
        (inner.status.clone(), self.changes.subscribe())
    }

    fn set_model(&self, model: ModelState) {
        let mut inner = self.inner.lock().unwrap();
        inner.model = model;
        inner.update(&self.changes);
    }

    async fn check_model(self: &Arc<Self>, enabled: bool, catalog: &CatalogWriter) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.enabled = enabled;
            if inner.active || inner.install.is_some() {
                inner.refresh_after_work = true;
                inner.update(&self.changes);
                return;
            }
            inner.checking_model = true;
            inner.update(&self.changes);
        }
        let service = self.clone();
        let catalog = catalog.clone();
        let state = tokio::task::spawn_blocking(move || {
            let desktop = catalog.snapshot().ok();
            service.prepare_model(desktop.as_ref().map(|snapshot| &snapshot.activation))
        })
        .await
        .unwrap_or_else(|_| ModelState::Incompatible("Speech model verification failed".into()));
        let mut inner = self.inner.lock().unwrap();
        inner.checking_model = false;
        inner.model = state;
        inner.update(&self.changes);
    }

    fn prepare_model(&self, desktop: Option<&Activation>) -> ModelState {
        match model::prepare(&self.root, desktop, self.backend.as_ref(), || {
            self.set_model(ModelState::Preparing)
        }) {
            Ok(Some(model)) => ModelState::Ready(model),
            Ok(None) => ModelState::Missing(format!(
                "Speech model missing at {}",
                self.root.join("models").join(model::FILE_NAME).display()
            )),
            Err(error) => ModelState::Incompatible(format!("{error:#}")),
        }
    }

    pub(super) async fn run(
        self: Arc<Self>,
        mut activated: watch::Receiver<Option<Arc<HostSettingsStore>>>,
        catalog: CatalogWriter,
    ) {
        loop {
            let store = activated.borrow_and_update().clone();
            let mut events = store.as_ref().map(|store| store.subscribe());
            loop {
                let enabled = store
                    .as_ref()
                    .is_none_or(|store| store.snapshot().settings.stt_enabled.unwrap_or(true));
                self.check_model(enabled, &catalog).await;
                tokio::select! {
                    biased;
                    () = self.stop.cancelled() => return,
                    change = activated.changed() => {
                        if change.is_err() {
                            return;
                        }
                        break;
                    }
                    () = self.refresh.notified() => (),
                    () = next_setting_change(events.as_mut()) => (),
                }
            }
        }
    }
}

async fn next_setting_change(
    events: Option<&mut broadcast::Receiver<super::stage4::store::Group>>,
) {
    if let Some(events) = events {
        loop {
            match events.recv().await {
                Ok(group) if group.name == "stt_enabled" => return,
                Ok(_) => (),
                Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    std::future::pending().await
}

trait Backend: Send + Sync {
    fn verify_model(&self, path: &Path) -> Result<(), String>;

    fn transcribe(
        &self,
        agent_root: &Path,
        samples: &[f32],
        hooks: InferenceHooks<'_>,
    ) -> Result<String, InferenceError>;
}

enum InferenceError {
    /// The file is no longer the verified one, so it needs another check.
    ModelChanged(String),
    Model(String),
    Compute,
}

struct Whisper;

impl Backend for Whisper {
    fn verify_model(&self, path: &Path) -> Result<(), String> {
        stt::disable_native_logging();
        Transcriber::load(path).map(drop)
    }

    fn transcribe(
        &self,
        agent_root: &Path,
        samples: &[f32],
        hooks: InferenceHooks<'_>,
    ) -> Result<String, InferenceError> {
        use std::os::fd::AsRawFd;

        stt::disable_native_logging();
        let file = model::open_verified(agent_root)
            .map_err(|error| InferenceError::ModelChanged(format!("{error:#}")))?;
        // Open the checked inode even if a replacement arrives during model load.
        let path = PathBuf::from(format!("/dev/fd/{}", file.as_raw_fd()));
        let transcriber = Transcriber::load(&path).map_err(|_| {
            InferenceError::Model("Whisper could not load the verified speech model".into())
        })?;
        drop(file);
        if (hooks.abort)() {
            return Err(InferenceError::Compute);
        }
        transcriber
            .transcribe_16khz(samples, Some(hooks))
            .map_err(|_| InferenceError::Compute)
    }
}

fn unavailable(state: &Inner) -> (DictationFailureCode, String) {
    use DictationFailureCode as Code;
    let code = match state.status.state() {
        DictationState::Disabled => Code::Disabled,
        DictationState::ModelMissing => Code::ModelMissing,
        DictationState::ModelIncompatible => Code::ModelIncompatible,
        _ => return (Code::Preparing, "Preparing the speech model".into()),
    };
    (code, state.status.detail.clone())
}

#[cfg(test)]
mod tests;
