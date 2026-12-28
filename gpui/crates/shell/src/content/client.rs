use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::OnceCell;

use gitterm_core::{
    content::{
        MAX_FULL_TEXT_LOAD_BYTES, MAX_IMAGE_PREVIEW_BYTES, MAX_INLINE_WEBVIEW_BYTES, is_image_file,
        repo_content_id,
    },
    remote::{
        client::RemoteAgentBackend,
        content::{self, ContentClient, FileBytes},
        protocol::v6 as pb,
        stage4_client::Stage4Session,
    },
};
use gpui::App;
use tonic::{Code, Status};

use crate::{
    WorkspaceId,
    local_agent::lifecycle::{ActionAvailability, HealthHub, OwnerTransport},
    remote_client::source::RemoteSource,
};

const PREVIEW_NEEDS_AGENT: &str = "Preview needs the GitTerm agent. Start it from GitTerm.";
const AGENT_DOWN: &str = "This Mac’s agent is unavailable.";

#[derive(Clone)]
pub(crate) enum OwnerAgent {
    Live(Arc<Stage4Session>),
    Preview(Arc<OwnerTransport>),
}

#[derive(Clone)]
pub(crate) struct Agent {
    backend: RemoteAgentBackend,
    capabilities: Arc<[String]>,
}

impl OwnerAgent {
    pub(crate) fn live(session: Stage4Session) -> Self {
        Self::Live(Arc::new(session))
    }

    pub(crate) fn for_app(cx: &App) -> Result<Self, String> {
        if let Some(live) = cx.try_global::<crate::stage4_live::Stage4Live>() {
            return live
                .agent_session()
                .map(Self::live)
                .ok_or_else(|| AGENT_DOWN.into());
        }
        cx.try_global::<HealthHub>()
            .map(|health| Self::Preview(health.owner_transport().1))
            .ok_or_else(|| PREVIEW_NEEDS_AGENT.into())
    }

    pub(crate) async fn connect(&self) -> Result<Agent, String> {
        match self {
            Self::Live(session) => {
                let backend = session.stage7_backend(None);
                let capabilities = [
                    content::CAPABILITY,
                    content::FOLDER_FACTS_CAPABILITY,
                    content::WORKSPACE_FOLDER_CAPABILITY,
                    "artifacts_v1",
                    "logs_v1",
                    gitterm_core::remote::IMAGE_STREAM_CAPABILITY,
                ]
                .into_iter()
                .filter(|capability| session.has_capability(capability))
                .map(str::to_owned)
                .collect::<Vec<_>>()
                .into();
                Ok(Agent {
                    backend,
                    capabilities,
                })
            }
            Self::Preview(transport) => {
                let connection = transport.for_preview().await?;
                Ok(Agent {
                    backend: RemoteAgentBackend::from_owner_channel(
                        connection.channel,
                        env!("CARGO_PKG_VERSION"),
                    ),
                    capabilities: connection.hello.capabilities.into(),
                })
            }
        }
    }
}

/// A folder query uses the existing owner connection. Missing rows or fields
/// carry no evidence that a directory has disappeared.
#[derive(Clone)]
pub(crate) enum FolderQuery {
    Owner {
        owner: OwnerAgent,
        runtime: tokio::runtime::Handle,
    },
    #[cfg(test)]
    Fixture(FixtureFolders),
}

// The headless legacy desktop fixtures have no owner process. Limit their
// synthetic responses to paths provisioned by the fixture.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct FixtureFolders(pub(crate) PathBuf);

#[cfg(test)]
impl gpui::Global for FixtureFolders {}

#[cfg(test)]
impl FixtureFolders {
    pub(crate) fn read(
        &self,
        paths: Vec<PathBuf>,
        list_entries: Option<PathBuf>,
    ) -> HashMap<PathBuf, pb::FolderFact> {
        use std::os::unix::ffi::OsStrExt;
        // The temp folder has two names on macOS (/var and /private/var).
        let real = self.0.canonicalize().unwrap_or_else(|_| self.0.clone());
        paths
            .into_iter()
            .filter(|path| path.starts_with(&self.0) || path.starts_with(&real))
            .map(|path| {
                let dir = path.is_dir();
                let canonical = path.canonicalize().ok();
                let git_root = dir
                    .then(|| path.ancestors().find(|dir| dir.join(".git").exists()))
                    .flatten();
                let listed = list_entries.as_ref() == Some(&path);
                let entries = listed
                    .then(|| std::fs::read_dir(&path).ok())
                    .flatten()
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().as_bytes().to_vec())
                    .collect();
                let fact = pb::FolderFact {
                    is_directory: Some(dir),
                    canonical_path: canonical.map(|path| path.to_string_lossy().into_owned()),
                    git_root: git_root.map(|path| path.to_string_lossy().into_owned()),
                    git_directory: path.join(".git").exists(),
                    ignores_case: Some(false),
                    entries_known: listed,
                    entries,
                    guidelines: None,
                };
                (path, fact)
            })
            .collect()
    }
}

impl FolderQuery {
    pub(crate) fn for_app(cx: &App) -> Result<Self, String> {
        #[cfg(test)]
        if let Some(fixture) = cx.try_global::<FixtureFolders>()
            && cx.try_global::<HealthHub>().is_none()
        {
            return Ok(Self::Fixture(fixture.clone()));
        }
        Ok(Self::Owner {
            owner: OwnerAgent::for_app(cx)?,
            runtime: cx
                .try_global::<HealthHub>()
                .ok_or(AGENT_DOWN)?
                .owner_transport()
                .0,
        })
    }

    pub(crate) async fn create_workspace_folder(
        &self,
        parent: PathBuf,
        name: &str,
    ) -> Result<pb::WorkspaceFolderResponse, String> {
        #[cfg(test)]
        if let Self::Fixture(fixture) = self {
            if !parent.starts_with(&fixture.0) {
                return Err("Fixture workspace folder is outside its root".into());
            }
            let path = gitterm_core::workspace_config::create_work_folder(&parent, name).map_err(
                |error| format!("cannot create a folder in {}: {error}", parent.display()),
            )?;
            let directory = path.to_string_lossy().into_owned();
            return Ok(pb::WorkspaceFolderResponse {
                creation_id: directory.clone(),
                directory,
            });
        }
        let parent = parent
            .into_os_string()
            .into_string()
            .map_err(|_| "Workspace parent must be UTF-8")?;
        self.workspace_folder(pb::workspace_folder_request::Operation::Create(
            pb::WorkspaceFolderCreate {
                parent,
                name: name.into(),
            },
        ))
        .await
    }

    pub(crate) async fn finish_workspace_folder(&self, creation_id: String, rollback: bool) {
        #[cfg(test)]
        if let Self::Fixture(fixture) = self {
            let path = Path::new(&creation_id);
            assert!(path.starts_with(&fixture.0));
            if rollback {
                std::fs::remove_dir(path).unwrap();
            }
            return;
        }
        if let Err(error) = self
            .workspace_folder(pb::workspace_folder_request::Operation::Finish(
                pb::WorkspaceFolderFinish {
                    creation_id,
                    rollback,
                },
            ))
            .await
        {
            eprintln!("Finish workspace folder: {error}");
        }
    }

    pub(crate) async fn workspace_folder(
        &self,
        operation: pb::workspace_folder_request::Operation,
    ) -> Result<pb::WorkspaceFolderResponse, String> {
        let (owner, runtime) = match self {
            Self::Owner { owner, runtime } => (owner.clone(), runtime),
            #[cfg(test)]
            Self::Fixture(_) => return Err("Fixture has no owner connection".into()),
        };
        run(runtime, async move {
            let agent = owner.connect().await?;
            if !agent.has(content::WORKSPACE_FOLDER_CAPABILITY) {
                return Err(content::UPDATE_AGENT.into());
            }
            ContentClient::new(agent.backend, true)
                .await
                .map_err(message)?
                .workspace_folder(operation)
                .await
                .map_err(message)
        })
        .await
    }

    pub(crate) async fn read(
        self,
        paths: Vec<PathBuf>,
        list_entries: Option<PathBuf>,
    ) -> Result<HashMap<PathBuf, pb::FolderFact>, String> {
        let (owner, runtime) = match self {
            Self::Owner { owner, runtime } => (owner, runtime),
            #[cfg(test)]
            Self::Fixture(fixture) => return Ok(fixture.read(paths, list_entries)),
        };
        run(&runtime, async move {
            owner
                .connect()
                .await?
                .folder_facts(paths, list_entries, None)
                .await
        })
        .await
    }

    pub(crate) async fn repo_guidelines(
        self,
        path: PathBuf,
    ) -> Result<pb::FolderGuidelines, String> {
        let unavailable = "Could not check guidelines for this repo.";
        match self {
            Self::Owner { owner, runtime } => {
                run(&runtime, async move {
                    let mut rows = owner
                        .connect()
                        .await?
                        .folder_facts(vec![path.clone()], None, Some(path.clone()))
                        .await?;
                    rows.remove(&path)
                        .and_then(|row| row.guidelines)
                        .ok_or_else(|| unavailable.into())
                })
                .await
            }
            #[cfg(test)]
            Self::Fixture(_) => Err(unavailable.into()),
        }
    }
}

pub(crate) fn owner_down(
    cx: &App,
) -> Option<impl std::future::Future<Output = &'static str> + use<>> {
    let online = cx
        .try_global::<crate::stage4_live::Stage4Live>()
        .map(crate::stage4_live::Stage4Live::session_online);
    let preview = if online.is_none() {
        Some(cx.try_global::<HealthHub>()?.owner_transport().1)
    } else {
        None
    };
    Some(async move {
        if let Some(mut online) = online {
            let _ = online.wait_for(|state| *state == Some(false)).await;
            AGENT_DOWN
        } else {
            if let Some(preview) = preview {
                preview.wait_for_close().await;
            }
            PREVIEW_NEEDS_AGENT
        }
    })
}

pub(crate) async fn run<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    future: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    let mut job = crate::find_sidebar::agent::Job(runtime.spawn(future));
    (&mut job.0)
        .await
        .map_err(|error| format!("Agent request stopped: {error}"))?
}

impl Agent {
    pub(crate) async fn from_backend(backend: RemoteAgentBackend) -> Result<Self, String> {
        let handshake = backend
            .handshake()
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self {
            backend,
            capabilities: handshake.capabilities.into(),
        })
    }

    pub(crate) fn has(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|entry| entry == capability)
    }

    async fn content(&self, allow_legacy: bool) -> Result<ContentClient, String> {
        let scoped = self.has(content::CAPABILITY);
        if !scoped && !allow_legacy {
            return Err(content::UPDATE_AGENT.into());
        }
        ContentClient::new(self.backend.clone(), scoped)
            .await
            .map_err(message)
    }

    pub(crate) async fn folder_facts(
        &self,
        paths: Vec<PathBuf>,
        list_entries: Option<PathBuf>,
        guidelines_path: Option<PathBuf>,
    ) -> Result<HashMap<PathBuf, pb::FolderFact>, String> {
        if !self.has(content::FOLDER_FACTS_CAPABILITY) {
            return Err(content::UPDATE_AGENT.into());
        }
        let mut seen = std::collections::HashSet::new();
        let paths: Vec<_> = paths
            .into_iter()
            .filter(|path| path.is_absolute())
            .filter_map(|path| path.into_os_string().into_string().ok())
            .filter(|path| seen.insert(path.clone()))
            .collect();
        let list_entries = list_entries.and_then(|path| path.into_os_string().into_string().ok());
        let guidelines_path =
            guidelines_path.and_then(|path| path.into_os_string().into_string().ok());
        let mut client = ContentClient::new(self.backend.clone(), true)
            .await
            .map_err(message)?;
        let mut results = HashMap::new();
        for batch in paths.chunks(content::MAX_FOLDER_FACT_PATHS) {
            let response = client
                .folder_facts(pb::FolderFactsRequest {
                    paths: batch.to_owned(),
                    list_entries: list_entries
                        .as_ref()
                        .filter(|path| batch.contains(path))
                        .cloned(),
                    guidelines_path: guidelines_path
                        .as_ref()
                        .filter(|path| batch.contains(path))
                        .cloned(),
                })
                .await
                .map_err(message)?;
            results.extend(batch.iter().map(PathBuf::from).zip(response.rows));
        }
        Ok(results)
    }

    pub(crate) async fn open_terminal_logs(&self) -> Result<url::Url, String> {
        if !self.has("logs_v1") {
            return Err(content::UPDATE_AGENT.into());
        }
        let unavailable = "Terminal logs are unavailable.";
        let value = self.backend.open_terminal_logs().await.map_err(|status| {
            if status.code() == Code::Unavailable {
                AGENT_DOWN
            } else {
                unavailable
            }
        })?;
        let url = url::Url::parse(&value).map_err(|_| unavailable)?;
        if url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || url.port().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(unavailable.into());
        }
        Ok(url)
    }

    pub(crate) async fn documents(
        &self,
        workspace_uid: String,
    ) -> Result<pb::ListDocumentsResponse, String> {
        self.content(false)
            .await?
            .documents(pb::ListDocumentsRequest { workspace_uid })
            .await
            .map_err(message)
    }

    pub(crate) async fn read_document(&self, target: Target) -> Result<FileBytes, String> {
        self.content(false)
            .await?
            .read(target.read_request(u64::MAX, None)?)
            .await
            .map_err(message)
    }

    pub(crate) async fn provider_config(
        &self,
        workspace_uid: String,
        root_id: String,
    ) -> Result<pb::ListProviderConfigResponse, String> {
        self.content(false)
            .await?
            .provider_config(pb::ListProviderConfigRequest {
                workspace_uid,
                root_id,
            })
            .await
            .map_err(message)
    }

    pub(crate) async fn preview_guidelines(&self, target: Target) -> Result<(), String> {
        match self
            .content(false)
            .await?
            .read(target.read_request(1, None)?)
            .await
        {
            Ok(_) => Ok(()),
            Err(status) if status.code() == Code::NotFound => {
                Err("Edit guidelines · not available in preview".into())
            }
            Err(status) => Err(message(status)),
        }
    }

    pub(crate) async fn ensure_guidelines(&self, workspace_uid: String) -> Result<(), String> {
        self.content(false)
            .await?
            .ensure_guidelines(pb::EnsureGuidelinesRequest {
                workspace_uid,
                kind: pb::GuidelinesKind::Shared.into(),
            })
            .await
            .map_err(message)
    }

    pub(crate) async fn open_editor(
        &self,
        target: Target,
        line: Option<usize>,
        setting: &str,
    ) -> Result<(), String> {
        if !self.has("artifacts_v1") {
            return Err(content::UPDATE_AGENT.into());
        }
        let request = target.read_request(0, None)?;
        let line = line
            .map(u32::try_from)
            .transpose()
            .map_err(|_| "Line number exceeds the editor's supported range.")?;
        self.backend
            .open_in_editor(pb::OpenInEditorRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                workspace_uid: request.workspace_uid,
                root_id: request.root_id,
                relative_path: request.relative_path,
                provider_checkout_id: request.provider_checkout_id,
                line,
            })
            .await
            .map_err(|status| {
                if matches!(status.code(), Code::FailedPrecondition | Code::Internal) {
                    gitterm_core::editor::open_error(setting, status.message())
                } else {
                    message(status)
                }
            })
    }

    pub(crate) async fn create_browser_page(
        &self,
        path: &Path,
        page: super::window::BrowserContent,
    ) -> Result<PathBuf, String> {
        if !self.has("artifacts_v1") {
            return Err(content::UPDATE_AGENT.into());
        }
        match page {
            super::window::BrowserContent::Rendered { document, local } => {
                let raw_page;
                let html = if local && !super::actions::is_rendered(path) && !is_image_file(path) {
                    raw_page = gitterm_core::file_page::file_page_html(
                        &path.to_string_lossy(),
                        &document.text,
                    );
                    &raw_page
                } else {
                    document.html()
                };
                if html.len() > gitterm_core::remote::ARTIFACT_HTML_LIMIT {
                    return Err("This browser page exceeds the 16 MiB artifact limit.".into());
                }
                let response = self
                    .backend
                    .create_artifact(pb::CreateArtifactRequest {
                        request_id: uuid::Uuid::new_v4().to_string(),
                        name_hint: path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                        html: html.as_bytes().to_vec(),
                    })
                    .await
                    .map_err(message)?;
                let artifact = PathBuf::from(response.path);
                if !artifact.is_absolute() {
                    return Err("The agent returned an invalid browser page path.".into());
                }
                Ok(artifact)
            }
            super::window::BrowserContent::Original(target) => {
                self.content(false)
                    .await?
                    .read(target.read_request(1, None)?)
                    .await
                    .map_err(message)?;
                Ok(path.to_owned())
            }
        }
    }

    pub(crate) async fn picker(
        &self,
        path: String,
        legacy_remote: bool,
    ) -> Result<pb::ListDirResponse, String> {
        self.content(legacy_remote)
            .await?
            .list(pb::ListDirRequest {
                workspace_id: content::PICKER_WORKSPACE.into(),
                root: "/".into(),
                current_dir: path,
                show_hidden: true,
                ..Default::default()
            })
            .await
            .map_err(message)
    }
}

type WorkspaceResolution = Arc<OnceCell<pb::CatalogHostWorkspace>>;

/// Host health supplies capabilities. Catalog publications bound the lifetime of
/// checkout resolutions. Requests already in flight hold their own cell.
pub(crate) struct RemoteContent {
    capabilities: Mutex<Arc<[String]>>,
    catalog: Mutex<Option<HashMap<String, WorkspaceResolution>>>,
    availability: tokio::sync::watch::Sender<ActionAvailability>,
}

pub(crate) const REMOTE_AGENT_DOWN: &str = "Can’t reach the Mac this file is on.";

impl RemoteContent {
    pub(crate) fn new(capabilities: &[String]) -> Self {
        Self {
            capabilities: Mutex::new(capabilities.into()),
            catalog: Mutex::new(None),
            availability: tokio::sync::watch::channel(ActionAvailability::new(None)).0,
        }
    }

    pub(crate) fn watch_availability(&self) -> tokio::sync::watch::Receiver<ActionAvailability> {
        self.availability.subscribe()
    }

    pub(crate) fn availability(&self) -> ActionAvailability {
        self.availability.borrow().clone()
    }

    pub(crate) fn connect(&self, capabilities: &[String]) {
        let mut current = self.capabilities.lock().unwrap();
        if current.as_ref() != capabilities {
            *current = capabilities.into();
            self.catalog_changed(false);
            self.availability
                .send_replace(ActionAvailability::new(None));
        } else {
            ActionAvailability::publish(&self.availability, None);
        }
    }

    pub(crate) fn catalog_changed(&self, live: bool) {
        *self.catalog.lock().unwrap() = live.then(HashMap::new);
    }

    pub(crate) fn disconnect(&self) {
        ActionAvailability::publish(&self.availability, Some(REMOTE_AGENT_DOWN));
        self.catalog_changed(false);
    }

    fn workspace(&self, root: &str) -> WorkspaceResolution {
        self.catalog.lock().unwrap().as_mut().map_or_else(
            || Arc::new(OnceCell::new()),
            |catalog| catalog.entry(root.to_owned()).or_default().clone(),
        )
    }
}

pub(crate) async fn remote_agent(source: &RemoteSource) -> Result<Agent, String> {
    let backend = source.client.backend(&source.spec.remote)?;
    // An open file keeps its source across a reconnect, so a stale connection
    // asks the agent again.
    if let Some(connection) = source
        .content
        .as_ref()
        .filter(|connection| connection.availability.borrow().reason.is_none())
    {
        return Ok(Agent {
            backend,
            capabilities: connection.capabilities.lock().unwrap().clone(),
        });
    }
    Agent::from_backend(backend).await
}

async fn resolve_remote_workspace(
    agent: &Agent,
    root: &str,
) -> Result<pb::CatalogHostWorkspace, String> {
    let catalog = agent
        .backend
        .catalog_host_rows()
        .await
        .map_err(|error| error.to_string())?;
    let admitted = agent
        .backend
        .resolve_catalog_checkout(catalog.catalog_id, root.to_owned())
        .await
        .map_err(|error| error.to_string())?;
    catalog
        .rows
        .into_iter()
        .find(|row| row.workspace_uid == admitted.workspace_uid)
        .ok_or_else(|| "This workspace is unavailable in the agent catalog.".into())
}

async fn remote_target(
    agent: &Agent,
    source: &RemoteSource,
    path: &Path,
) -> Result<Target, String> {
    let root = &source.spec.root;
    let key = &source.spec.workspace_id;
    let task_checkout = source
        .task_checkout
        .as_ref()
        .filter(|(_, checkout)| path.starts_with(checkout));
    let task_target = |uid: &str, (task, checkout): &(String, PathBuf)| {
        Target::new(uid.to_owned(), format!("task:{task}"), checkout, path)
    };
    if !Path::new(key).is_absolute() {
        return if let Some(task) = task_checkout {
            task_target(key, task)
        } else {
            Target::new(key.clone(), "workspace".into(), Path::new(root), path)
        };
    }
    let cell = source.content.as_ref().map_or_else(
        || Arc::new(OnceCell::new()),
        |connection| connection.workspace(root),
    );
    let row = cell
        .get_or_try_init(|| resolve_remote_workspace(agent, root))
        .await?;
    if let Some(task) = task_checkout {
        return task_target(&row.workspace_uid, task);
    }
    let (root, id) = root_for(path, Path::new(&row.root), &row.repos)
        .ok_or("The path is outside this workspace's folders.")?;
    Target::new(row.workspace_uid.clone(), id, &root, path)
}

pub(crate) async fn read_remote(
    source: &RemoteSource,
    path: &Path,
    signature: Option<pb::FileSignature>,
) -> Result<FileBytes, String> {
    let agent = remote_agent(source).await?;
    if agent.has(content::CAPABILITY) {
        return remote_target(&agent, source, path)
            .await?
            .read(&agent, path, signature)
            .await;
    }
    agent
        .content(true)
        .await?
        .read(pb::ReadFileRequest {
            workspace_id: source.spec.workspace_id.clone(),
            root: source.spec.root.clone(),
            path: path.to_string_lossy().into_owned(),
            max_bytes: max_file_bytes(path),
            ..Default::default()
        })
        .await
        .map_err(message)
}

pub(crate) async fn list_remote(
    source: &RemoteSource,
    path: &Path,
    show_hidden: bool,
) -> Result<pb::ListDirResponse, String> {
    let agent = remote_agent(source).await?;
    if agent.has(content::CAPABILITY) {
        return remote_target(&agent, source, path)
            .await?
            .list(&agent, show_hidden)
            .await;
    }
    agent
        .content(true)
        .await?
        .list(pb::ListDirRequest {
            workspace_id: source.spec.workspace_id.clone(),
            root: source.spec.root.clone(),
            current_dir: path.to_string_lossy().into_owned(),
            show_hidden,
            ..Default::default()
        })
        .await
        .map_err(message)
}

fn message(status: Status) -> String {
    match status.code() {
        Code::Unimplemented => content::UPDATE_AGENT.into(),
        Code::PermissionDenied | Code::InvalidArgument => {
            "GitTerm could not admit this path to the workspace.".into()
        }
        Code::Unavailable => "The workspace's agent is unavailable.".into(),
        Code::NotFound => "The requested content could not be found.".into(),
        _ => status.message().into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) workspace_uid: String,
    pub(crate) root_id: String,
    pub(crate) relative: PathBuf,
    pub(crate) provider_checkout_id: String,
}

impl Target {
    pub(crate) fn new(
        workspace_uid: String,
        root_id: String,
        root: &Path,
        path: &Path,
    ) -> Result<Self, String> {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| "The path is outside this workspace's folders.")?;
        Ok(Self {
            workspace_uid,
            root_id,
            relative: relative.to_owned(),
            provider_checkout_id: String::new(),
        })
    }

    fn relative(&self) -> Result<String, String> {
        let relative = self.relative.to_str().ok_or("This path is not UTF-8.")?;
        if relative.starts_with('/') || relative.split('/').any(|part| part == "..") {
            return Err("A path within the workspace is required.".into());
        }
        Ok(relative.into())
    }

    pub(crate) fn read_request(
        &self,
        max_bytes: u64,
        signature: Option<pb::FileSignature>,
    ) -> Result<pb::ReadFileRequest, String> {
        Ok(pb::ReadFileRequest {
            workspace_uid: self.workspace_uid.clone(),
            root_id: self.root_id.clone(),
            relative_path: self.relative()?,
            provider_checkout_id: self.provider_checkout_id.clone(),
            max_bytes,
            if_signature: signature,
            ..Default::default()
        })
    }

    pub(crate) async fn read(
        &self,
        agent: &Agent,
        path: &Path,
        signature: Option<pb::FileSignature>,
    ) -> Result<FileBytes, String> {
        agent
            .content(false)
            .await?
            .read(self.read_request(max_file_bytes(path), signature)?)
            .await
            .map_err(message)
    }

    pub(crate) async fn list(
        &self,
        agent: &Agent,
        show_hidden: bool,
    ) -> Result<pb::ListDirResponse, String> {
        agent
            .content(false)
            .await?
            .list(pb::ListDirRequest {
                workspace_uid: self.workspace_uid.clone(),
                root_id: self.root_id.clone(),
                relative_path: self.relative()?,
                show_hidden,
                ..Default::default()
            })
            .await
            .map_err(message)
    }
}

pub(crate) fn max_file_bytes(path: &Path) -> u64 {
    if is_image_file(path) {
        MAX_IMAGE_PREVIEW_BYTES
    } else if super::actions::is_rendered(path) {
        MAX_INLINE_WEBVIEW_BYTES
    } else {
        MAX_FULL_TEXT_LOAD_BYTES
    }
}

pub(crate) fn root_for(path: &Path, dir: &Path, repos: &[String]) -> Option<(PathBuf, String)> {
    let (plans, docs) = gitterm_core::workspace_config::document_roots(dir);
    let home = [
        (dir.to_owned(), "workspace".into()),
        (plans, "plans".into()),
        (docs, "docs".into()),
    ];
    home.into_iter()
        .chain(
            repos
                .iter()
                .filter(|repo| Path::new(repo) != dir)
                .map(|repo| (PathBuf::from(repo), repo_content_id(repo))),
        )
        .filter(|(root, _)| path.starts_with(root))
        .max_by_key(|(root, _)| root.components().count())
}

pub(crate) fn local_target(
    owner: &crate::WorkspaceOwner,
    workspace: WorkspaceId,
    path: &Path,
) -> Result<Target, String> {
    let saved = owner
        .iced_workspace(workspace)
        .ok_or("This workspace is unavailable in the catalog.")?;
    let uid = saved
        .workspace_uid
        .clone()
        .ok_or("This workspace has no catalog identity.")?;
    if let Some(context) = owner
        .model
        .active_sessions
        .get(&workspace)
        .and_then(|id| owner.model.session_contexts.get(id))
        && let (Some(task), Some(root)) = (&context.task_id, &context.task_root)
        && path.starts_with(root)
    {
        return Target::new(uid, format!("task:{task}"), root, path);
    }
    let home = Path::new(&saved.dir);
    let guidelines = gitterm_core::guidelines::guidelines_path;
    if let Some(catalog) = owner.iced_catalog()
        && path == guidelines(&catalog.source)
    {
        return Target::new(uid, "guidelines".into(), &catalog.source, path);
    }
    let (root, id) = root_for(path, home, &saved.repos)
        .ok_or("The path is outside this workspace's folders.")?;
    Target::new(uid, id, &root, path)
}

pub(crate) fn picker_listing(
    result: Result<pb::ListDirResponse, String>,
    requested: gitterm_core::content::source::SourcePath,
) -> gitterm_core::content::source::SourceDirListing {
    use gitterm_core::content::source::{SourceDirEntry, SourceDirListing, SourcePath};
    let path = |value: String| match &requested {
        SourcePath::Local(_) => SourcePath::Local(value.into()),
        SourcePath::Remote(_) => SourcePath::Remote(value),
    };
    match result {
        Ok(listing) => {
            let parent = Path::new(&listing.current_dir)
                .parent()
                .map(|dir| path(dir.to_string_lossy().into_owned()));
            SourceDirListing {
                tab_id: 0,
                display_dir: format!("{}/", listing.current_dir.trim_end_matches('/')),
                current_dir: path(listing.current_dir),
                parent,
                entries: listing
                    .entries
                    .into_iter()
                    .filter(|entry| entry.is_dir)
                    .map(|entry| SourceDirEntry {
                        name: entry.name,
                        path: path(entry.path),
                        is_dir: entry.is_dir,
                        is_git_repo: entry.is_git_repo,
                    })
                    .collect(),
                error: None,
            }
        }
        Err(error) => SourceDirListing {
            tab_id: 0,
            display_dir: requested.display(),
            current_dir: requested,
            parent: None,
            entries: Vec::new(),
            error: Some(error),
        },
    }
}

#[cfg(test)]
mod tests;

impl crate::Shell {
    pub(super) fn viewer_target(
        &self,
        workspace: WorkspaceId,
        path: &Path,
        cx: &App,
    ) -> Result<Target, String> {
        let owner = self.owner.read(cx);
        if let Some(checkout) = self.agent_file_checkout(workspace, path, cx) {
            let uid = owner
                .iced_workspace(workspace)
                .and_then(|row| row.workspace_uid.clone())
                .ok_or("This workspace has no catalog identity.")?;
            let parent = path.parent().ok_or("Provider file has no directory.")?;
            let mut target =
                Target::new(uid, format!("provider:{}", path.display()), parent, path)?;
            target.provider_checkout_id = checkout;
            return Ok(target);
        }
        local_target(owner, workspace, path)
    }
}

pub(crate) fn prepare_image_connection(
    cx: &App,
) -> Result<gitterm_gpui_chat::ImageConnection, String> {
    static IMAGE_UPLOAD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

    if let Some(reason) = crate::local_agent::lifecycle::action_reason(cx) {
        return Err(reason.to_string());
    }
    let owner = OwnerAgent::for_app(cx)?;
    let runtime = cx
        .try_global::<HealthHub>()
        .ok_or("The GitTerm agent runtime is unavailable.")?
        .owner_transport()
        .0;
    Ok(Box::pin(async move {
        let agent = run(&runtime, async move { owner.connect().await }).await?;
        if !agent.has("artifacts_v1") {
            return Err(content::UPDATE_AGENT.into());
        }
        let permit = IMAGE_UPLOAD
            .acquire()
            .await
            .map_err(|_| "The image preparation queue has closed.")?;
        let upload: gitterm_gpui_chat::ImageUpload = Box::new(move |raster| {
            Box::pin(async move {
                run(&runtime, async move {
                    let _permit = permit;
                    agent.prepare_image(raster).await
                })
                .await
            })
        });
        Ok(upload)
    }))
}

impl Agent {
    async fn prepare_image(
        &self,
        raster: gitterm_gpui_chat::ImageRaster,
    ) -> Result<gitterm_core::chat::types::ImageAttachment, String> {
        use gitterm_core::remote::{
            IMAGE_INPUT_CHUNK, IMAGE_INPUT_LIMIT, IMAGE_STREAM_CAPABILITY, IMAGE_UNARY_INPUT_LIMIT,
        };
        use pb::{PrepareImagePart, PrepareImageStart, prepare_image_part::Part};

        let size = raster.header.len() + raster.pixels().len();
        let stream = self.has(IMAGE_STREAM_CAPABILITY);
        if !stream && size > IMAGE_UNARY_INPUT_LIMIT {
            return Err(content::UPDATE_AGENT.into());
        }
        if size as u64 > IMAGE_INPUT_LIMIT {
            return Err("Image exceeds the 256 MiB preparation limit.".into());
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let response = if stream {
            let start = Part::Start(PrepareImageStart {
                request_id,
                media_type: raster.media_type.into(),
                size: size as u64,
            });
            let header = Part::Pixels(raster.header.to_vec());
            let pixels = raster.pixels().len();
            let chunks = (0..pixels).step_by(IMAGE_INPUT_CHUNK).map(move |start| {
                Part::Pixels(
                    raster.pixels()[start..(start + IMAGE_INPUT_CHUNK).min(pixels)].to_vec(),
                )
            });
            let parts = std::iter::once(start)
                .chain(std::iter::once(header))
                .chain(chunks)
                .map(|part| PrepareImagePart { part: Some(part) });
            self.backend
                .prepare_image_stream(tokio_stream::iter(parts))
                .await
        } else {
            let mut bytes = Vec::with_capacity(size);
            bytes.extend_from_slice(&raster.header);
            bytes.extend_from_slice(raster.pixels());
            self.backend
                .prepare_image(pb::PrepareImageRequest {
                    request_id,
                    media_type: raster.media_type.into(),
                    bytes,
                })
                .await
        }
        .map_err(message)?;
        Ok(gitterm_core::chat::types::ImageAttachment {
            media_type: response.media_type,
            data: response.data,
        })
    }
}
