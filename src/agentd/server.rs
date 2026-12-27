use std::error::Error;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use gitterm_core::workspace_config::WorkspaceConfig;
use tonic::metadata::MetadataMap;
use tonic::transport::Server;
use tonic::{Request, Response, Status};

use super::claude_chats::{
    ChatActivity, ChatAttachment, ChatInfo, ChatLimits, ClaudeChatRegistry, Gap, SeqEvent,
};
use super::phone_http::PhoneServerConfig;
use super::phones::{PhoneRegistry, PhoneScope};
use super::protocol::v6::git_term_agent_server::{GitTermAgent, GitTermAgentServer};
#[cfg(not(target_os = "macos"))]
use super::protocol::v6::DirEntry;
use super::protocol::v6::{
    claude_chat_client_message, terminal_input, terminal_output, ChatEntry, ChatPreviewMessage,
    ChatPreviewRequest, ChatPreviewResponse, ClaudeChatClientMessage, ClaudeChatHistoryRequest,
    ClaudeChatHistoryResponse, ClaudeChatInfo, ClaudeChatOpened, ClaudeChatServerMessage,
    ClaudeChatState, CreatePhonePairingRequest, CreatePhonePairingResponse,
    EnsureGuidelinesRequest, EnsureGuidelinesResponse, GitDiffRequest, GitDiffResponse,
    GitStatusRequest, GitStatusResponse, HandshakeRequest, HandshakeResponse, ListChatsRequest,
    ListChatsResponse, ListClaudeChatsRequest, ListClaudeChatsResponse, ListDirRequest,
    ListDirResponse, ListDocumentsRequest, ListDocumentsResponse, ListPhonesRequest,
    ListPhonesResponse, ListProviderConfigRequest, ListProviderConfigResponse, ListSessionsRequest,
    ListSessionsResponse, PairedPhone, ReadFileChunk, ReadFileRequest, RevokePhoneRequest,
    RevokePhoneResponse, Session, SessionExited, StartSessionRequest, StopSessionRequest,
    StopSessionResponse, TerminalInput, TerminalOutput,
};
use super::sessions::{SessionManager, SessionOutput};
#[cfg(target_os = "macos")]
use super::workspace_catalog::rpc::CatalogService;

use crate::harness::claude::{ClaudeSessionConfig, RemoteClaudeChatStart};
use crate::harness::{HarnessCommand, HarnessEvent};
pub(super) use gitterm_core::remote::phone::agent_host::canonical_dir;
use gitterm_core::remote::phone::agent_host::workspace_cwd;

use super::protocol::v6::{
    FolderFactsRequest, FolderFactsResponse, WorkspaceFolderRequest, WorkspaceFolderResponse,
};

#[cfg(target_os = "macos")]
pub(super) mod artifacts;
#[cfg(target_os = "macos")]
mod content;
#[cfg(target_os = "macos")]
mod content_fd;
pub(super) mod folder_facts;
#[cfg(target_os = "macos")]
mod listeners;
pub(super) mod maintenance;
#[cfg(target_os = "macos")]
pub(super) mod preview_agent;
#[cfg(unix)]
mod preview_tasks;
mod terminal_start;
#[path = "worker_summaries.rs"]
pub(super) mod worker_summaries;
#[cfg(target_os = "macos")]
mod workspace_folder;
#[cfg(unix)]
pub use preview_tasks::serve as serve_preview_tasks;

pub const PROTOCOL_VERSION: u32 = 1;

/// Handshake capability of an agent that owns its Claude chats (TRU-152):
/// streams attach and detach, events carry a seq, `ListClaudeChats`.
pub use gitterm_core::harness::remote_chat::CLAUDE_CHAT_PERSISTENT_CAPABILITY;

/// Handshake capability of an agent serving the phone web app (TRU-151):
/// `CreatePhonePairing`, `ListPhones`, `RevokePhone`.
pub const PHONE_CAPABILITY: &str = "phone";

/// Hard ceiling for one ReadFile stream; requests may ask for less.
const READ_FILE_DEFAULT_MAX_BYTES: u64 = 2_000_000;
const READ_FILE_CHUNK_BYTES: usize = 64 * 1024;
const READ_FILE_CHANNEL_DEPTH: usize = 4;
const PICKER_WORKSPACE: &str = "workspace-picker";

/// How often idle Claude chats are looked for.
const CLAUDE_CHAT_REAP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// HTTP/2 pings, so a client that vanished without closing its connection
/// (a laptop lid, a dropped network) is detached rather than counted as
/// attached forever.
pub(super) const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
pub(super) const KEEPALIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, Clone)]
pub struct AgentServerConfig {
    pub bind_addr: SocketAddr,
    pub auth_token: String,
    pub store_dir: PathBuf,
    pub agent_name: String,
    /// Replay buffer bounds and idle timeout of agent-owned Claude chats.
    pub claude_chat_limits: ChatLimits,
    /// The phone web app (TRU-151); `None` leaves it off.
    pub phone: Option<PhoneServerConfig>,
}

/// The phone web app as the gRPC service sees it: its paired phones and
/// the base URL pairing links point at.
#[derive(Clone)]
pub struct PhoneAccess {
    pub phones: Arc<PhoneRegistry>,
    /// `http://host:port`, no trailing slash.
    pub base_url: String,
}

#[derive(Clone)]
pub struct GitTermAgentService {
    agent_name: String,
    health_root: Option<Arc<PathBuf>>,
    #[cfg(target_os = "macos")]
    pub(super) updater: Option<Arc<super::update::driver::UpdateDriver>>,
    #[cfg(target_os = "macos")]
    repair_only: bool,
    #[cfg(target_os = "macos")]
    artifacts: Option<Arc<artifacts::State>>,
    #[cfg(target_os = "macos")]
    terminal_logs: Option<Arc<super::terminal_logs::State>>,
    #[cfg(all(target_os = "macos", feature = "stt"))]
    pub(super) dictation: Option<Arc<super::dictation::Service>>,
    sessions: Arc<SessionManager>,
    claude_chats: Arc<ClaudeChatRegistry>,
    phone: Option<PhoneAccess>,
    phone_host: Option<Arc<super::phone_http::AgentPhoneController>>,
    local: Option<(Arc<super::local_host::LocalHost>, Arc<String>)>,
    workspace_config_root: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    workspace_folders: Arc<workspace_folder::Claims>,
    #[cfg(target_os = "macos")]
    catalog: Option<CatalogService>,
    #[cfg(target_os = "macos")]
    repo_feeds: Arc<super::repo_feed::checkout::Feeds>,
    #[cfg(target_os = "macos")]
    attention: Arc<super::attention_service::AttentionHub>,
    /// Stage 4 client floor (TRU-150): the handoffs a local desktop must
    /// name on its handshake.
    #[cfg(target_os = "macos")]
    stage4_floor: Option<Arc<super::stage4::floor::Stage4Floor>>,
    /// Stage 4 stores and services, served on the local-owner listener.
    #[cfg(target_os = "macos")]
    stage4: Option<Arc<super::stage4::rpc::Stage4Services>>,
    #[cfg(target_os = "macos")]
    ranking: Option<Arc<super::find_service::ranking::Ranking>>,
    #[cfg(target_os = "macos")]
    find_tails: Arc<super::find_service::overview::Tails>,
    usage_reports: Arc<super::usage_report::Reports>,
    #[cfg(all(any(test, feature = "find-test-fixture"), target_os = "macos"))]
    transcript_fixture_home: Option<PathBuf>,
    task_status: Arc<RwLock<TaskHostStatus>>,
    preview_session: Option<PreviewSession>,
    #[cfg(target_os = "macos")]
    pub(super) preview_supervisor: Option<preview_agent::Supervisor>,
    /// Local desktop identity (TRU-150), served on the local-owner listener.
    desktop: Option<Arc<super::device_identity::DesktopIdentity>>,
    /// The local-owner listener is serving, for the legacy Handshake's
    /// "unavailable" diagnostic.
    desktop_listener: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    summary_reads: Arc<worker_summaries::SummaryReads>,
    #[cfg(test)]
    closed_chat_enumerations: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
struct PreviewSession {
    caller: String,
    workspace_uid: String,
    workspaces: Arc<[WorkspaceConfig<String>]>,
}

#[derive(Default)]
struct TaskHostStatus {
    owner: Option<Arc<super::task_host::AgentTaskHost>>,
    error: String,
}

impl GitTermAgentService {
    #[cfg(target_os = "macos")]
    pub(super) fn attention_service(
        &self,
        shared: bool,
    ) -> Option<super::attention_service::AttentionService> {
        (self.preview_session.is_none()
            && self.local.is_some()
            && self.attention.served()
            && (shared || self.stage4.is_some()))
        .then(|| {
            super::attention_service::AttentionService::new(
                self.clone(),
                self.attention.clone(),
                shared,
            )
        })
    }

    #[cfg(target_os = "macos")]
    fn install_attention(&self, writer: super::workspace_catalog::CatalogWriter) {
        self.attention.install_catalog(writer);
        if let Some((local, _)) = &self.local {
            self.attention.install_close_source(local);
            local.install_attention(self.attention.clone());
        }
        self.sessions.install_attention(self.attention.clone());
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn attention_observation_passes(&self) -> usize {
        self.attention.observation_passes()
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn with_attention_fixture(
        self,
        writer: super::workspace_catalog::CatalogWriter,
    ) -> Self {
        self.install_attention(writer);
        self
    }

    #[cfg(target_os = "macos")]
    pub(super) fn find_service(&self, shared: bool) -> Option<super::find_service::FindService> {
        (self.local.is_some() && self.preview_session.is_none())
            .then(|| super::find_service::FindService::new(self.clone(), shared))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn ranking(&self) -> Option<Arc<super::find_service::ranking::Ranking>> {
        self.ranking.clone()
    }

    #[cfg(all(feature = "find-test-fixture", target_os = "macos"))]
    pub(super) fn with_transcript_fixture_home(mut self, home: PathBuf) -> Self {
        self.transcript_fixture_home = Some(home);
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn with_find_fixture(mut self, source: &Path, root: &Path, home: PathBuf) -> Self {
        let local = &self.local.as_ref().unwrap().0;
        local.install_workspace_catalog(self.stage4.as_ref().unwrap().catalog.clone());
        self.ranking = Some(Arc::new(super::find_service::ranking::Ranking::open(
            self.stage4.as_ref().unwrap().host.clone(),
        )));
        self.transcript_fixture_home = Some(home.clone());
        self.task_status.write().unwrap().owner = Some(
            super::task_host::AgentTaskHost::start_find_fixture(source, root, home, local).unwrap(),
        );
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn with_find_chats(mut self, chats: Arc<ClaudeChatRegistry>) -> Self {
        self.claude_chats = chats;
        self
    }

    #[cfg(target_os = "macos")]
    pub(super) fn find_chats(&self) -> Arc<ClaudeChatRegistry> {
        self.claude_chats.clone()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn find_tails(&self) -> Arc<super::find_service::overview::Tails> {
        self.find_tails.clone()
    }

    fn ranking_readiness(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<super::protocol::v6::SubsystemStatus>> {
        #[cfg(target_os = "macos")]
        if let Some(ranking) = &self.ranking {
            return Some(ranking.readiness());
        }
        None
    }

    #[cfg(target_os = "macos")]
    pub(super) fn repo_service(&self) -> Option<super::repo_feed::RepoService> {
        (self.catalog.is_some() && self.preview_session.is_none())
            .then(|| super::repo_feed::RepoService::new(self.clone()))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn repo_feeds(&self) -> &Arc<super::repo_feed::checkout::Feeds> {
        &self.repo_feeds
    }

    #[cfg(target_os = "macos")]
    pub(super) fn desktop_identity(&self) -> Option<Arc<super::device_identity::DesktopIdentity>> {
        self.desktop.clone()
    }

    /// A Preview agent confines one Claude chat, so it never hosts ACP
    /// providers, even for a caller that ignores the capability list.
    #[allow(clippy::result_large_err)]
    fn refuse_acp_in_preview(&self) -> Result<(), Status> {
        if self.preview_session.is_some() {
            return Err(Status::permission_denied(
                "a Preview agent does not host ACP chats",
            ));
        }
        Ok(())
    }

    pub fn new(agent_name: String) -> Self {
        Self::with_claude_chat_limits(agent_name, ChatLimits::default())
    }

    pub fn with_claude_chat_limits(agent_name: String, limits: ChatLimits) -> Self {
        Self {
            agent_name,
            health_root: None,
            #[cfg(target_os = "macos")]
            updater: None,
            #[cfg(target_os = "macos")]
            repair_only: false,
            #[cfg(target_os = "macos")]
            artifacts: None,
            #[cfg(target_os = "macos")]
            terminal_logs: None,
            #[cfg(all(target_os = "macos", feature = "stt"))]
            dictation: None,
            sessions: Arc::new(SessionManager::default()),
            claude_chats: ClaudeChatRegistry::new(limits),
            phone: None,
            phone_host: None,
            local: None,
            workspace_config_root: None,
            #[cfg(target_os = "macos")]
            workspace_folders: Arc::default(),
            #[cfg(target_os = "macos")]
            catalog: None,
            #[cfg(target_os = "macos")]
            repo_feeds: Arc::new(super::repo_feed::checkout::Feeds::new()),
            #[cfg(target_os = "macos")]
            attention: Arc::default(),
            #[cfg(target_os = "macos")]
            stage4_floor: None,
            #[cfg(target_os = "macos")]
            stage4: None,
            #[cfg(target_os = "macos")]
            ranking: None,
            #[cfg(target_os = "macos")]
            find_tails: Arc::default(),
            usage_reports: Arc::default(),
            #[cfg(all(any(test, feature = "find-test-fixture"), target_os = "macos"))]
            transcript_fixture_home: None,
            task_status: Arc::default(),
            preview_session: None,
            #[cfg(target_os = "macos")]
            preview_supervisor: None,
            desktop: None,
            desktop_listener: Arc::default(),
            #[cfg(test)]
            summary_reads: Arc::default(),
            #[cfg(test)]
            closed_chat_enumerations: Arc::default(),
        }
    }

    pub(super) fn with_health(mut self, root: &Path) -> Self {
        let activity = self.sessions.activity.clone();
        self.claude_chats.observe_activity(move |before, after| {
            activity.chat_changed(before, after);
        });
        self.health_root = Some(Arc::new(root.to_path_buf()));
        self
    }

    #[allow(clippy::result_large_err)] // Tonic handlers return Status by value.
    fn check_update_admission(&self) -> Result<(), Status> {
        #[cfg(target_os = "macos")]
        if self.repair_only {
            return Err(Status::failed_precondition("Agent update needs repair"));
        }
        #[cfg(target_os = "macos")]
        if self.health_activity().is_draining() {
            return Err(Status::unavailable("Agent updating"));
        }
        Ok(())
    }

    #[allow(clippy::result_large_err)] // Tonic handlers return Status by value.
    fn admit_launch(&self) -> Result<Option<super::lifecycle::TaskWork>, Status> {
        self.check_update_admission()?;
        #[cfg(target_os = "macos")]
        if self.updater.is_some() {
            return self
                .health_activity()
                .admit_task_work()
                .map(Some)
                .ok_or_else(|| Status::unavailable("Agent updating"));
        }
        Ok(None)
    }

    pub(super) fn health_activity(&self) -> &super::lifecycle::Activity {
        &self.sessions.activity
    }

    #[cfg(test)]
    pub(super) fn rehearsal_owners(
        &self,
    ) -> (Arc<SessionManager>, Arc<super::local_host::LocalHost>) {
        (
            self.sessions.clone(),
            self.local.as_ref().unwrap().0.clone(),
        )
    }

    pub(super) fn health_service(
        &self,
        owner_endpoint: Option<SocketAddr>,
        distinct_legacy_owner: bool,
    ) -> Option<super::lifecycle::HealthService> {
        Some(super::lifecycle::HealthService {
            agent: self.clone(),
            root: self.health_root.clone()?,
            owner_endpoint,
            distinct_legacy_owner,
        })
    }

    // These are the installation's stable capabilities. Handshake also
    // reports independently negotiated store and identity diagnostics.
    pub(super) fn health_capabilities(&self) -> Vec<String> {
        let mut capabilities = vec![
            "handshake".to_string(),
            "workspaces".to_string(),
            "worker_summaries".to_string(),
            "worker_summaries_batch".to_string(),
            "list_dir".to_string(),
            "read_file".to_string(),
            "git_status".to_string(),
            "git_diff".to_string(),
            "sessions".to_string(),
            gitterm_core::remote::launch::MANAGED_TERMINAL_CAPABILITY.into(),
            gitterm_core::remote::launch::ADOPT_CODEX_CAPABILITY.into(),
            "chats".to_string(),
            "claude_chat".to_string(),
            CLAUDE_CHAT_PERSISTENT_CAPABILITY.to_string(),
            gitterm_core::harness::remote_chat::LOCAL_HOST_CAPABILITY.to_string(),
            gitterm_core::remote::task_host_link::BROWSER_PUSH_CAPABILITY.into(),
        ];
        if self.health_root.is_some() {
            capabilities.push(super::lifecycle::CAPABILITY.into());
        }
        #[cfg(target_os = "macos")]
        if self.updater.is_some() {
            capabilities.push(super::update::driver::CAPABILITY.into());
            capabilities.push(gitterm_core::remote::lifecycle::CHECKED_UPDATE.into());
        }
        #[cfg(target_os = "macos")]
        if self.artifacts.is_some() {
            capabilities.push(artifacts::CAPABILITY.into());
            capabilities.push(gitterm_core::remote::IMAGE_STREAM_CAPABILITY.into());
        }
        #[cfg(target_os = "macos")]
        if self.terminal_logs.is_some() {
            capabilities.push(super::terminal_logs::CAPABILITY.into());
        }
        #[cfg(target_os = "macos")]
        if self.catalog.is_some() || self.preview_session.is_some() {
            capabilities.push(content::CAPABILITY.into());
        }
        capabilities
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_terminal_logs(
        &mut self,
    ) -> std::io::Result<Arc<super::terminal_logs::State>> {
        let state = super::terminal_logs::State::new(self.sessions.clone())?;
        self.terminal_logs = Some(state.clone());
        Ok(state)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn terminal_log_service(
        &self,
        distinct_legacy_owner: bool,
    ) -> Option<super::terminal_logs::LogsService> {
        Some(super::terminal_logs::LogsService {
            state: self.terminal_logs.clone()?,
            agent: self.clone(),
            distinct_legacy_owner,
        })
    }

    /// Answer local-owner Handshakes with this installation's identity.
    pub fn with_desktop_identity(
        mut self,
        identity: Arc<super::device_identity::DesktopIdentity>,
    ) -> Self {
        self.desktop = Some(identity);
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn with_stage4_floor(mut self, floor: super::stage4::floor::Stage4Floor) -> Self {
        self.stage4_floor = Some(Arc::new(floor));
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn with_stage4_fixture(
        mut self,
        services: Arc<super::stage4::rpc::Stage4Services>,
        catalog: Option<CatalogService>,
    ) -> Self {
        self.stage4_floor = Some(services.host.floor().clone());
        self.desktop = services.identity.clone();
        self.stage4 = Some(services);
        self.catalog = catalog;
        self
    }

    /// The Stage 4 services, when this agent runs them.
    #[cfg(target_os = "macos")]
    pub(crate) fn stage4(&self) -> Option<Arc<super::stage4::rpc::Stage4Services>> {
        self.stage4.clone()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn workspace_catalog_rpc(&self) -> Option<CatalogService> {
        self.catalog.clone()
    }

    /// The Stage 4 client floor, once the agent loaded it.
    #[cfg(target_os = "macos")]
    pub(crate) fn stage4_floor(&self) -> Option<Arc<super::stage4::floor::Stage4Floor>> {
        self.stage4_floor.clone()
    }

    /// Whether the local-owner listener is serving (set by whoever runs it).
    pub fn desktop_listener(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.desktop_listener.clone()
    }

    /// Inject a desktop config fixture; production resolves core's config directory.
    pub fn with_workspace_config_root(mut self, root: PathBuf) -> Self {
        self.workspace_config_root = Some(root);
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn with_catalog_fixture(mut self, catalog: CatalogService) -> Self {
        self.catalog = Some(catalog);
        self
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn workspace_config_root(&self) -> Result<&Path, Status> {
        match &self.workspace_config_root {
            Some(root) => Ok(root.as_path()),
            None => gitterm_core::config_paths::desktop_config_dir()
                .map_err(|e| Status::internal(format!("resolve workspace config root: {e}"))),
        }
    }

    #[allow(clippy::result_large_err)]
    fn require_workspace_client(&self, _supported: bool) -> Result<(), Status> {
        #[cfg(target_os = "macos")]
        if let Some(catalog) = &self.catalog {
            catalog.require_workspace_client(_supported)?;
        }
        Ok(())
    }

    #[allow(clippy::result_large_err)]
    fn check_workspace_request<T>(&self, request: &Request<T>) -> Result<(), Status> {
        self.require_workspace_client(has_workspace_capability(request.metadata()))
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)]
    pub(super) fn workspace_catalog(&self) -> Result<&CatalogService, Status> {
        self.catalog
            .as_ref()
            .ok_or_else(|| Status::unavailable("workspace catalog unavailable"))
    }

    #[allow(clippy::result_large_err)]
    fn host_workspaces(&self) -> Result<Vec<super::protocol::v6::AgentWorkspace>, Status> {
        #[cfg(target_os = "macos")]
        {
            Ok(self
                .workspace_catalog()?
                .host_rows()?
                .into_iter()
                .map(|workspace| super::protocol::v6::AgentWorkspace {
                    workspace_uid: Some(workspace.workspace_uid),
                    agent_enabled: true,
                    name: workspace.name,
                    dir: workspace.dir,
                    repos: workspace.repos,
                    color: workspace.color,
                })
                .collect())
        }
        #[cfg(not(target_os = "macos"))]
        {
            use gitterm_core::remote::phone::agent_host::workspace_exposure;

            let workspaces = self.local_workspaces()?;
            let exposure = workspace_exposure(&workspaces);
            Ok(workspaces
                .iter()
                .map(|workspace| super::protocol::v6::AgentWorkspace {
                    workspace_uid: workspace.workspace_uid.clone(),
                    agent_enabled: exposure[workspace.name.as_str()],
                    name: workspace.name.clone(),
                    dir: workspace.dir.clone(),
                    repos: workspace.repos.clone(),
                    color: workspace.color.clone(),
                })
                .collect())
        }
    }

    #[allow(clippy::result_large_err)]
    async fn open_saved_claude(
        &self,
        resume: String,
        after: Option<u64>,
    ) -> Result<Option<ChatAttachment>, Status> {
        let Some((host, _)) = &self.local else {
            return Ok(None);
        };
        let service = self.clone();
        let host = host.clone();
        tokio::task::spawn_blocking(move || {
            let root = service.workspace_config_root()?;
            if let Some(id) = host.restore_by_resume(&resume)? {
                if let Some(start) = host.durable_start(&id) {
                    let (_, cwd) = service.authorize_durable_checkout(&start, false)?;
                    if cwd != start.cwd {
                        return Err(Status::permission_denied("registered checkout has moved"));
                    }
                    host.admit_legacy_resume(&id, root)?;
                    return service
                        .claude_chats
                        .open_reserved(&id, after, true, true)
                        .map(Some)
                        .ok_or_else(|| Status::unavailable("Claude chat exited while attaching"));
                }
                return service
                    .claude_chats
                    .attach(&id, after)
                    .map(Some)
                    .ok_or_else(|| Status::unavailable("Claude chat exited while attaching"));
            }
            // Use the saved mode and workspace identity. A wake is not a phone mode selection.
            let Some(start) = service.saved_claude_start(root, &resume)? else {
                return Ok(None);
            };
            if start.workspace_uid.is_some() {
                super::local_host::validate_start(&start, true)?;
                host.open_durable(start, after, None, true, root, false)
                    .map(Some)
            } else {
                host.start_saved(start, after).map(Some)
            }
        })
        .await
        .map_err(|error| Status::internal(format!("resolve saved Claude chat: {error}")))?
    }

    #[allow(clippy::result_large_err)]
    fn saved_claude_start(
        &self,
        root: &Path,
        resume: &str,
    ) -> Result<Option<RemoteClaudeChatStart>, Status> {
        use gitterm_core::remote::phone::agent_host;

        #[cfg(target_os = "macos")]
        {
            let rows = self.workspace_catalog()?.phone_rows()?;
            agent_host::saved_catalog_claude_start(root, resume, &rows)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let rows = self.local_workspaces()?;
            agent_host::saved_legacy_claude_start(root, resume, &rows)
        }
    }

    #[allow(clippy::result_large_err)]
    fn start_legacy_claude(
        &self,
        config: ClaudeSessionConfig,
        after: Option<u64>,
    ) -> Result<ChatAttachment, Status> {
        match &self.local {
            Some((host, _)) if config.resume.is_some() => host.start_anonymous(config, after),
            _ => Ok(self.claude_chats.start_or_attach(config, after)),
        }
    }

    #[allow(clippy::result_large_err)]
    fn admit_remote_start(&self, start: &mut RemoteClaudeChatStart) -> Result<(), Status> {
        if !start.gitterm_tools || !start.persist {
            return Err(Status::permission_denied(
                "remote host starts require gitterm_tools and persist",
            ));
        }
        let matches: Vec<_> = self
            .host_workspaces()?
            .into_iter()
            .filter(|w| w.name == start.workspace)
            .collect();
        if matches.len() != 1 {
            return Err(Status::permission_denied(
                "workspace is missing or has a duplicate name",
            ));
        }
        let workspace = &matches[0];
        start.cwd = workspace_cwd(&start.cwd, &workspace.dir, &workspace.repos)?;
        Ok(())
    }

    #[allow(clippy::result_large_err)]
    fn local_workspaces(&self) -> Result<Arc<[WorkspaceConfig<String>]>, Status> {
        if let Some(preview) = &self.preview_session {
            return Ok(preview.workspaces.clone());
        }
        #[cfg(target_os = "macos")]
        {
            self.workspace_catalog()?.phone_rows()
        }
        #[cfg(not(target_os = "macos"))]
        {
            gitterm_core::workspace_document::read_legacy_local_workspaces(
                self.workspace_config_root()?,
            )
            .map(Arc::from)
            .map_err(Status::internal)
        }
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC admission status.
    fn admitted_workspace(
        &self,
        matches_selector: impl Fn(&gitterm_core::workspace_config::WorkspaceConfig<String>) -> bool,
    ) -> Result<gitterm_core::workspace_config::WorkspaceConfig<String>, Status> {
        let workspaces = self.local_workspaces()?;
        let mut matches = workspaces
            .iter()
            .filter(|workspace| matches_selector(workspace));
        matches
            .next()
            .filter(|_| matches.next().is_none())
            .cloned()
            .ok_or_else(|| {
                Status::permission_denied("workspace is missing or ambiguous on this host")
            })
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC admission status.
    fn authorize_durable_checkout(
        &self,
        start: &RemoteClaudeChatStart,
        local: bool,
    ) -> Result<
        (
            gitterm_core::workspace_config::WorkspaceConfig<String>,
            String,
        ),
        Status,
    > {
        let workspace = self.admitted_workspace(|workspace| {
            workspace.workspace_uid.is_some() && workspace.workspace_uid == start.workspace_uid
        })?;
        let cwd = if local {
            canonical_dir(&start.cwd, "cwd")?
                .into_os_string()
                .into_string()
                .map_err(|_| Status::invalid_argument("canonical cwd must be UTF-8"))?
        } else {
            workspace_cwd(&start.cwd, &workspace.dir, &workspace.repos)?
        };
        Ok((workspace, cwd))
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC admission status.
    fn admitted_git_checkout(
        &self,
        workspace_id: &str,
        root: &str,
    ) -> Result<(PathBuf, Option<PathBuf>), Status> {
        // Canonicalize before reading the catalog or discovering a repository.
        let root = canonical_dir(root, "root")?;
        let grants = if Path::new(workspace_id).is_absolute() {
            self.path_workspace_grants(workspace_id, &self.local_workspaces()?)?
        } else {
            Self::checkout_grants(&self.admitted_workspace(|workspace| {
                workspace.workspace_uid.as_deref() == Some(workspace_id)
                    || workspace.name == workspace_id
            })?)
        };
        Self::workspace_git_checkout(root, &grants)
    }

    #[allow(clippy::result_large_err)]
    fn path_workspace_grants(
        &self,
        workspace_id: &str,
        workspaces: &[gitterm_core::workspace_config::WorkspaceConfig<String>],
    ) -> Result<std::collections::BTreeSet<PathBuf>, Status> {
        let workspace_required = || {
            Status::with_details(
                tonic::Code::FailedPrecondition,
                format!("This folder needs a workspace on {}", self.agent_name),
                gitterm_core::remote::protocol::WORKSPACE_REQUIRED.into(),
            )
        };
        let selector = canonical_dir(workspace_id, "workspace path").map_err(|error| {
            if error.code() == tonic::Code::NotFound {
                workspace_required()
            } else {
                error
            }
        })?;
        let mut containing = workspaces
            .iter()
            .map(Self::checkout_grants)
            .filter(|grants| {
                selector
                    .ancestors()
                    .any(|ancestor| grants.contains(ancestor))
            });
        let grants = containing.next().ok_or_else(workspace_required)?;
        if containing.next().is_some() {
            return Err(Status::permission_denied(
                "workspace path is ambiguous on this host",
            ));
        }
        Ok(grants)
    }

    #[allow(clippy::result_large_err)]
    fn authorize_legacy_path(
        &self,
        workspace_id: &str,
        requested: &str,
    ) -> Result<PathBuf, Status> {
        let grants = self.path_workspace_grants(workspace_id, &self.local_workspaces()?)?;
        let root = canonical_dir(requested, "root")?;
        if !root.ancestors().any(|ancestor| grants.contains(ancestor)) {
            return Err(Status::permission_denied(
                "root is outside this workspace's checkout grants",
            ));
        }
        Ok(root)
    }

    pub(super) fn checkout_grants(
        workspace: &gitterm_core::workspace_config::WorkspaceConfig<String>,
    ) -> std::collections::BTreeSet<PathBuf> {
        gitterm_core::remote::phone::agent_host::workspace_checkout_dirs(
            &workspace.dir,
            &workspace.repos,
        )
        .collect()
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn workspace_git_checkout(
        root: PathBuf,
        grants: &std::collections::BTreeSet<PathBuf>,
    ) -> Result<(PathBuf, Option<PathBuf>), Status> {
        // Bound repository discovery by its canonical workspace grant.
        let boundary = root
            .ancestors()
            .filter(|ancestor| grants.contains(*ancestor))
            .last()
            .ok_or_else(|| {
                Status::permission_denied("root is outside this workspace's checkout grants")
            })?;
        let repo = match git2::Repository::open_ext(
            &root,
            git2::RepositoryOpenFlags::empty(),
            boundary.parent(),
        ) {
            Ok(repo) => repo,
            Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok((root, None)),
            Err(error) => {
                return Err(Status::failed_precondition(format!(
                    "resolve registered Git checkout: {error}"
                )))
            }
        };
        let Some(workdir) = repo.workdir() else {
            return Ok((root, None));
        };
        let workdir = workdir.canonicalize().map_err(|error| {
            Status::failed_precondition(format!("resolve Git worktree: {error}"))
        })?;
        if !workdir
            .ancestors()
            .any(|ancestor| grants.contains(ancestor))
        {
            return Err(Status::permission_denied(
                "Git worktree is outside this workspace's checkout grants",
            ));
        }
        Ok((root, Some(workdir)))
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC admission status.
    async fn authorize_registered_chat(
        &self,
        start: RemoteClaudeChatStart,
        local: bool,
    ) -> Result<(), Status> {
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            let (_, cwd) = service.authorize_durable_checkout(&start, local)?;
            if cwd != start.cwd {
                return Err(Status::permission_denied("registered checkout has moved"));
            }
            Ok(())
        })
        .await
        .map_err(|error| Status::internal(format!("authorize Claude attachment: {error}")))?
    }

    async fn authorize_registered_command(
        &self,
        start: &RemoteClaudeChatStart,
        local: bool,
        command: &HarnessCommand,
    ) -> Result<(), String> {
        use gitterm_core::chat::types::RuntimeDecision;
        if self.preview_session.is_some()
            && matches!(
                command,
                HarnessCommand::SetModel(_)
                    | HarnessCommand::SetEffort(_)
                    | HarnessCommand::SetPermissionMode(_)
                    | HarnessCommand::SetWorkspaceContext(_)
                    | HarnessCommand::Answer {
                        decision: RuntimeDecision::Allow {
                            remember: Some(_),
                            ..
                        },
                        ..
                    }
            )
        {
            return Err("Preview keeps the isolated Claude configuration".into());
        }
        if local && matches!(command, HarnessCommand::Shutdown | HarnessCommand::CloseTab) {
            return Ok(());
        }
        self.authorize_registered_chat(start.clone(), local)
            .await
            .map_err(|error| error.message().to_owned())
    }

    fn registered_snapshots(
        workspace: &gitterm_core::workspace_config::WorkspaceConfig<String>,
        cwd: &str,
        facts_dir: gitterm_core::turn_snapshots::FactsDirectory,
    ) -> gitterm_core::harness::claude::ClaudeSnapshots {
        let mut grants = Self::checkout_grants(workspace);
        let path = PathBuf::from(cwd);
        if !path.ancestors().any(|ancestor| grants.contains(ancestor)) {
            grants.insert(path);
        }
        let mut checkout_grants = std::collections::BTreeSet::new();
        let candidates = std::iter::once(PathBuf::from(cwd)).chain(grants.iter().cloned());
        for path in candidates {
            match Self::workspace_git_checkout(path.clone(), &grants) {
                Ok((_, Some(checkout))) => {
                    checkout_grants.insert(checkout);
                }
                Ok((_, None)) => {}
                Err(error) => eprintln!(
                    "[turns] skip snapshot grant {}: {}",
                    path.display(),
                    error.message()
                ),
            }
        }
        gitterm_core::harness::claude::ClaudeSnapshots {
            facts_dir,
            checkout_grants: Some(checkout_grants),
        }
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC admission status.
    async fn open_registered_claude(
        &self,
        mut start: RemoteClaudeChatStart,
        after: Option<u64>,
        local: bool,
    ) -> Result<ChatAttachment, Status> {
        super::local_host::validate_start(&start, true)?;
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            let (workspace, cwd) = service.authorize_durable_checkout(&start, local)?;
            let root = service.workspace_config_root()?;
            let host = &service
                .local
                .as_ref()
                .ok_or_else(|| Status::failed_precondition("local host unavailable"))?
                .0;
            let snapshots = (local && service.preview_session.is_none()).then(|| {
                Self::registered_snapshots(&workspace, &cwd, host.snapshot_facts_dir(root))
            });
            start.workspace = workspace.name;
            start.cwd = cwd;
            start.chrome = workspace.claude_in_chrome;
            start.guidelines = gitterm_core::guidelines::for_launch(
                root,
                Path::new(&start.cwd),
                workspace.guidelines_off,
                gitterm_core::guidelines::InstructionFile::Unknown,
            )
            .map(|guidelines| guidelines.text);
            host.open_durable(
                start,
                after,
                snapshots,
                service.preview_session.is_none(),
                root,
                local,
            )
        })
        .await
        .map_err(|error| Status::internal(format!("open registered Claude chat: {error}")))?
    }

    pub fn with_local_host(self, root: &Path, token: String) -> Result<Self, String> {
        let workspace_root = self.workspace_config_root.clone();
        self.with_local_host_at(root, token, workspace_root)
    }

    fn with_local_host_at(
        mut self,
        root: &Path,
        token: String,
        workspace_root: Option<PathBuf>,
    ) -> Result<Self, String> {
        let host = super::local_host::LocalHost::new_with_workspace_root(
            &self.claude_chats,
            root,
            self.agent_name.clone(),
            workspace_root,
            self.preview_session.is_none(),
        )?;
        host.install_browser_terminal_sessions(&self.sessions);
        self.claude_chats.add_watcher(host.clone());
        self.local = Some((host, Arc::new(token)));
        Ok(self)
    }

    pub fn with_task_host(self, agent_root: &Path) -> Result<Self, String> {
        self.try_task_host(agent_root)?;
        Ok(self)
    }

    pub(super) fn task_host(&self) -> Option<Arc<super::task_host::AgentTaskHost>> {
        self.task_status.read().unwrap().owner.clone()
    }

    fn phone_readiness(
        &self,
    ) -> tokio::sync::watch::Receiver<super::protocol::v6::SubsystemStatus> {
        self.phone_host.as_ref().map_or_else(
            || {
                tokio::sync::watch::channel(super::task_host::subsystem(
                    "phone",
                    if self.phone.is_some() {
                        ""
                    } else {
                        "unavailable"
                    },
                    "",
                ))
                .1
            },
            |phone| phone.readiness(),
        )
    }

    fn subsystems(&self) -> Vec<super::protocol::v6::SubsystemStatus> {
        let status = self.task_status.read().unwrap();
        let mut result = status
            .owner
            .as_ref()
            .filter(|host| host.owns_tasks())
            .map_or_else(
                || super::task_host::task_subsystems("unavailable", &status.error),
                |host| host.readiness(),
            );
        result.push(self.phone_readiness().borrow().clone());
        if let Some(ranking) = self.ranking_readiness() {
            result.push(ranking.borrow().clone());
        }
        result
    }

    fn try_task_host(&self, agent_root: &Path) -> Result<bool, String> {
        let root = self
            .workspace_config_root()
            .map_err(|error| error.to_string())?;
        let local = &self
            .local
            .as_ref()
            .ok_or("task ownership requires local host")?
            .0;
        match super::task_host::AgentTaskHost::start(root, agent_root, self.sessions.clone(), local)
        {
            Ok(owner) => {
                #[cfg(target_os = "macos")]
                owner.install_progress_feeds(self.repo_feeds());
                local.set_task_host_error(String::new());
                *self.task_status.write().unwrap() = TaskHostStatus {
                    owner: Some(owner),
                    error: String::new(),
                };
            }
            Err(error) => {
                use super::task_host::TaskHostStartError;
                let mut state = self.task_status.write().unwrap();
                let message = error.to_string();
                if state.error != message {
                    eprintln!("[agent] task ownership unavailable: {message}");
                    state.error = message;
                }
                let cause = match &error {
                    TaskHostStartError::McpStartup(cause) => cause.clone(),
                    TaskHostStartError::LockBusy { desktop: true, .. } => {
                        gitterm_core::remote::client::TASK_HANDOFF_WAITING_FOR_DESKTOP.into()
                    }
                    _ => String::new(),
                };
                local.set_task_host_error(cause);
                return Ok(matches!(error, TaskHostStartError::LockBusy { .. }));
            }
        }
        Ok(false)
    }

    async fn retry_task_host(
        self,
        agent_root: PathBuf,
        stopping: tokio_util::sync::CancellationToken,
    ) -> Result<(), String> {
        let mut backoff = std::time::Duration::from_secs(1);
        while self.task_host().is_none() {
            tokio::select! {
                biased;
                () = stopping.cancelled() => break,
                () = tokio::time::sleep(backoff) => {}
            }
            let service = self.clone();
            let root = agent_root.clone();
            // Finish an in-flight handoff before shutdown can release its owner.
            let lock_busy = tokio::task::spawn_blocking(move || service.try_task_host(&root))
                .await
                .map_err(|error| format!("retry task handoff: {error}"))??;
            backoff = if lock_busy {
                std::time::Duration::from_secs(1)
            } else {
                (backoff * 2).min(std::time::Duration::from_secs(15))
            };
        }
        Ok(())
    }

    /// Loopback plus the owner token as a bearer (the legacy listener), or
    /// a connection that completed the local owner proof.
    pub(super) fn is_local<T>(&self, request: &Request<T>) -> bool {
        self.local.as_ref().is_some_and(|(_, token)| {
            super::local_owner_server::owner_proof(request).is_some()
                || (request
                    .remote_addr()
                    .is_some_and(|address| address.ip().is_loopback())
                    && is_authorized_metadata(request.metadata(), token))
        })
    }

    fn is_content_owner<T>(&self, request: &Request<T>) -> bool {
        !request
            .metadata()
            .contains_key(gitterm_core::remote::metadata::CONNECTION)
            && (super::local_owner_server::owner_proof(request).is_some()
                || request.extensions().get::<LegacyContentOwner>().is_some())
    }

    fn transcript_home(&self) -> Option<PathBuf> {
        #[cfg(all(any(test, feature = "find-test-fixture"), target_os = "macos"))]
        if let Some(home) = &self.transcript_fixture_home {
            return Some(home.clone());
        }
        dirs::home_dir()
    }

    pub(super) fn closed_chat_sessions(&self) -> Vec<String> {
        #[cfg(test)]
        self.closed_chat_enumerations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.local
            .as_ref()
            .map(|(host, _)| host.closed_session_uids())
            .unwrap_or_default()
    }

    /// The agent's running Claude chats, shared with the phone server.
    pub fn claude_chats(&self) -> Arc<ClaudeChatRegistry> {
        self.claude_chats.clone()
    }

    /// Serve the phone RPCs for this phone web app (and advertise
    /// `PHONE_CAPABILITY`).
    pub fn with_phone_access(mut self, phone: PhoneAccess) -> Self {
        self.phone = Some(phone);
        self
    }

    // The phone callback contract preserves tonic::Status for HTTP error mapping.
    #[allow(clippy::result_large_err)]
    fn with_phone_listener(
        mut self,
        config: &PhoneServerConfig,
        desktop_root: PathBuf,
        transcript_home: PathBuf,
    ) -> Result<Self, String> {
        let task_status = self.task_status.clone();
        let recordings = move || {
            task_status
                .read()
                .unwrap()
                .owner
                .as_ref()
                .map(|host| host.recordings_dir())
        };
        let root = config.app_config_root.clone().unwrap_or(desktop_root);
        let local = self
            .local
            .as_ref()
            .ok_or("phone listener requires the agent local host")?
            .0
            .clone();
        let wake_host = local.clone();
        let phone_local = local.clone();
        #[cfg(target_os = "macos")]
        let policy_catalog = self.catalog.clone();
        let policy_path = config.store_dir.join("config.json");
        let host = super::phone_http::AgentPhoneHost::with_recordings_source(
            (*self.claude_chats()).clone(),
            recordings,
            root.clone(),
            transcript_home,
        )
        .with_phone_settings(
            move |request| phone_local.start_phone(request),
            move || {
                #[cfg(target_os = "macos")]
                if let Some(enabled) = policy_catalog
                    .as_ref()
                    .and_then(CatalogService::phone_allows_auto)
                {
                    return enabled;
                }
                super::config::AgentConfigFile::phone_allows_auto(&policy_path)
            },
        )
        .with_phone_wake(move |wake| wake_host.continue_phone(wake));
        #[cfg(target_os = "macos")]
        let host = if let Some(catalog) = self.catalog.clone() {
            host.with_catalog_workspaces(
                move || catalog.phone_rows(),
                move |chat| local.phone_workspace_uid(chat),
            )
        } else {
            host
        };
        let controller = super::phone_http::AgentPhoneController::new(
            config,
            root.clone(),
            self.agent_name.clone(),
            Arc::new(host),
        )?;
        #[cfg(target_os = "macos")]
        if let Some(catalog) = self.catalog.take() {
            self.catalog = Some(catalog.with_phones(controller.phones.clone()));
        }
        if let Some(apns) = &config.apns {
            let sender = super::phone_push::ApnsSender::new(apns.clone())?;
            self.claude_chats.add_watcher(super::phone_push::start(
                controller.phones.clone(),
                Arc::new(sender),
            ));
        }
        self.phone_host = Some(controller);
        Ok(self.with_workspace_config_root(root))
    }

    #[allow(clippy::result_large_err)]
    fn phone_access(&self) -> Result<PhoneAccess, Status> {
        if let Some(host) = &self.phone_host {
            let status = host.status(None).map_err(Status::internal)?;
            if !host.phones.migration_complete() {
                return Err(Status::unavailable(status.status));
            }
            return Ok(PhoneAccess {
                phones: host.phones.clone(),
                base_url: if status.address.is_empty() {
                    String::new()
                } else {
                    format!("http://{}", status.address)
                },
            });
        }
        self.phone
            .clone()
            .ok_or_else(|| Status::failed_precondition("phone access is off on this agent"))
    }
}

#[tonic::async_trait]
impl GitTermAgent for GitTermAgentService {
    async fn task_control(
        &self,
        request: Request<super::protocol::v6::TaskControlRequest>,
    ) -> Result<Response<super::protocol::v6::TaskControlResponse>, Status> {
        let _launch = self.admit_launch()?;
        let host = self
            .task_host()
            .filter(|h| h.owns_tasks())
            .ok_or_else(|| Status::unimplemented("task host is not installed"))?;
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "TaskControl requires local owner token",
            ));
        }
        self.check_workspace_request(&request)?;
        let request = request.into_inner();
        let operation = serde_json::from_str(&request.operation_json)
            .map_err(|_| Status::invalid_argument("invalid task operation JSON"))?;
        let result = host
            .control(request.caller, operation)
            .await
            .map_err(Status::failed_precondition)?;
        Ok(Response::new(super::protocol::v6::TaskControlResponse {
            result_json: result.to_string(),
        }))
    }

    async fn host_action(
        &self,
        request: Request<super::protocol::v6::HostActionRequest>,
    ) -> Result<Response<super::protocol::v6::HostActionResponse>, Status> {
        let _launch = self.admit_launch()?;
        let host = self
            .task_host()
            .filter(|h| h.owns_tasks())
            .ok_or_else(|| Status::unimplemented("task host is not installed"))?;
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "HostAction requires local owner token",
            ));
        }
        self.check_workspace_request(&request)?;
        let request = request.into_inner();
        #[cfg(target_os = "macos")]
        if let Some((action, scope)) = request.action.as_ref().and_then(|action| match action {
            super::protocol::v6::host_action_request::Action::PrWatch(action) => {
                action.review_scope.as_ref().map(|scope| (action, scope))
            }
            _ => None,
        }) {
            let gitterm_core::work::pr_watch::Command::Review(key) =
                serde_json::from_str(&action.command_json).map_err(|error| {
                    Status::invalid_argument(format!("Decode PR review: {error}"))
                })?
            else {
                return Err(Status::invalid_argument(
                    "workspace review scope requires a PR Review command",
                ));
            };
            let scope = scope.clone();
            let head = host.review_pr_head(&key);
            host.action(request)
                .await
                .map_err(Status::failed_precondition)?;
            let checkout = match self.pr_review_checkout(scope, head, key).await {
                Ok(checkout) => checkout,
                Err(error) => {
                    eprintln!("[pr-watch] resolve review checkout: {}", error.message());
                    None
                }
            };
            let result_json = serde_json::to_string(&checkout)
                .map_err(|error| Status::internal(format!("Encode PR review checkout: {error}")))?;
            return Ok(Response::new(super::protocol::v6::HostActionResponse {
                result_json,
            }));
        }
        let result = host
            .action(request)
            .await
            .map_err(Status::failed_precondition)?;
        Ok(Response::new(super::protocol::v6::HostActionResponse {
            result_json: result.to_string(),
        }))
    }

    async fn browser_ui(
        &self,
        request: Request<super::protocol::v6::BrowserUiRequest>,
    ) -> Result<Response<super::protocol::v6::BrowserUiResponse>, Status> {
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "BrowserUi requires local owner token",
            ));
        }
        let host = self
            .task_host()
            .filter(|h| h.owns_tasks())
            .ok_or_else(|| Status::unimplemented("browser host is not installed"))?;
        let request = serde_json::from_str(&request.into_inner().request_json)
            .map_err(|_| Status::invalid_argument("invalid browser UI request"))?;
        let result = host
            .browser_ui(request)
            .await
            .map_err(Status::failed_precondition)?;
        Ok(Response::new(super::protocol::v6::BrowserUiResponse {
            result_json: serde_json::to_string(&result)
                .map_err(|e| Status::internal(format!("encode browser UI response: {e}")))?,
        }))
    }

    type WatchTasksStream = tokio_stream::wrappers::ReceiverStream<
        Result<super::protocol::v6::WatchTasksEvent, Status>,
    >;
    async fn watch_tasks(
        &self,
        request: Request<super::protocol::v6::WatchTasksRequest>,
    ) -> Result<Response<Self::WatchTasksStream>, Status> {
        let local = self.is_local(&request);
        let host = self
            .task_host()
            .filter(|host| host.owns_tasks())
            .ok_or_else(|| {
                let status = self.task_status.read().unwrap();
                if local && !status.error.is_empty() {
                    Status::unavailable(status.error.clone())
                } else {
                    Status::unimplemented("task host is not installed")
                }
            })?;
        if !local {
            return Err(Status::permission_denied(
                "WatchTasks requires local owner token",
            ));
        }
        let options = request.into_inner();
        if let Some(scope) = options.presence {
            #[cfg(target_os = "macos")]
            {
                let scope = super::task_presence::Scope::from_wire(scope)
                    .map_err(Status::invalid_argument)?;
                return host.watch_presence(scope).map(Response::new);
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = scope;
                return Err(Status::unimplemented(
                    "Worktree presence requires a Mac agent",
                ));
            }
        }
        Ok(Response::new(host.watch(
            options,
            self.phone_readiness(),
            self.ranking_readiness(),
        )))
    }

    type WatchPrsStream =
        tokio_stream::wrappers::ReceiverStream<Result<super::protocol::v6::WatchPrsEvent, Status>>;

    async fn watch_prs(
        &self,
        request: Request<super::protocol::v6::WatchPrsRequest>,
    ) -> Result<Response<Self::WatchPrsStream>, Status> {
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "WatchPrs requires local owner token",
            ));
        }
        let host = self
            .task_host()
            .filter(|host| host.owns_tasks())
            .ok_or_else(|| Status::unavailable("PR owner is unavailable"))?;
        Ok(Response::new(host.watch_prs(request.into_inner())))
    }

    async fn get_plan_limits(
        &self,
        request: Request<super::protocol::v6::GetPlanLimitsRequest>,
    ) -> Result<Response<super::protocol::v6::GetPlanLimitsResponse>, Status> {
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "GetPlanLimits requires local owner token",
            ));
        }
        let host = self
            .task_host()
            .filter(|host| host.owns_tasks())
            .ok_or_else(|| Status::unavailable("plan limits owner is unavailable"))?;
        host.plan_limits()
            .await
            .map(Response::new)
            .map_err(|error| Status::internal(format!("Encode plan limits: {error}")))
    }

    async fn get_usage_report(
        &self,
        request: Request<super::protocol::v6::GetUsageReportRequest>,
    ) -> Result<Response<super::protocol::v6::GetUsageReportResponse>, Status> {
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "GetUsageReport requires local owner",
            ));
        }
        let window = gitterm_core::usage::UsageWindow::ALL
            .into_iter()
            .find(|window| window.days() == request.get_ref().window_days)
            .ok_or_else(|| Status::invalid_argument("Usage window must be 7, 30 or 90 days"))?;
        let root = self.workspace_config_root()?.to_owned();
        let home = self
            .transcript_home()
            .ok_or_else(|| Status::unavailable("Usage home unavailable"))?;
        #[cfg(target_os = "macos")]
        let usage = self
            .stage4()
            .and_then(|services| services.host.host_settings())
            .map(|store| store.snapshot().settings.usage.clone());
        #[cfg(not(target_os = "macos"))]
        let usage = None;
        let report_json = self
            .usage_reports
            .report(window, root, home, usage)
            .await
            .map_err(Status::internal)?;
        Ok(Response::new(super::protocol::v6::GetUsageReportResponse {
            report_json: report_json.to_string(),
        }))
    }

    async fn list_chat_facts(
        &self,
        request: Request<super::protocol::v6::ListChatFactsRequest>,
    ) -> Result<Response<super::protocol::v6::ListChatFactsResponse>, Status> {
        use super::protocol::v6::{ChatFact, ListChatFactsResponse};
        use gitterm_core::{chat_facts, chats::ChatBackend};

        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "ListChatFacts requires local owner token",
            ));
        }
        let super::protocol::v6::ListChatFactsRequest {
            chat_ids: ids,
            include_snapshot_checkouts,
        } = request.into_inner();
        if ids.len() > 500 {
            return Err(Status::invalid_argument(
                "ListChatFacts accepts at most 500 chat IDs",
            ));
        }
        let owner = self
            .task_host()
            .filter(|owner| owner.owns_tasks())
            .ok_or_else(|| Status::unavailable("chat facts owner is unavailable"))?;
        let dir = owner.chat_facts_dir();
        let mut paths = Vec::with_capacity(ids.len());
        let mut seen = std::collections::HashSet::with_capacity(ids.len());
        for id in ids {
            let provider = ChatBackend::from_label(&id.provider).ok_or_else(|| {
                Status::invalid_argument("ListChatFacts requires a recognized provider")
            })?;
            let path = chat_facts::facts_path(&dir, provider, &id.conversation_id)
                .map_err(Status::invalid_argument)?;
            if seen.insert(path.clone()) {
                paths.push((id, path));
            }
        }
        let facts = tokio::task::spawn_blocking(move || {
            let mut facts = Vec::new();
            for (id, path) in paths {
                match chat_facts::load_facts(&path) {
                    Ok(Some(fact)) => {
                        let modified = std::fs::metadata(&path)
                            .and_then(|meta| meta.modified())
                            .ok()
                            .map(chrono::DateTime::<chrono::Utc>::from);
                        facts.push(ChatFact {
                            chat_id: Some(id),
                            facts_json: serde_json::to_string(&fact).map_err(|error| {
                                format!("encode chat facts {}: {error}", path.display())
                            })?,
                            path: path.to_string_lossy().into_owned(),
                            modified_seconds: modified.map(|time| time.timestamp()),
                            modified_nanos: modified
                                .map_or(0, |time| time.timestamp_subsec_nanos()),
                        });
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("[chat-facts] {error}"),
                }
            }
            Ok::<_, String>(facts)
        })
        .await
        .map_err(|error| Status::internal(format!("read chat facts: {error}")))?
        .map_err(Status::internal)?;
        let snapshot_checkouts = if include_snapshot_checkouts {
            let (dirs, errors) = gitterm_core::turn_snapshots::recorded_snapshot_checkouts(&dir)
                .await
                .map_err(Status::internal)?;
            for error in errors {
                eprintln!("[turns] {error}");
            }
            dirs.into_iter()
                .map(|path| {
                    path.into_os_string()
                        .into_string()
                        .map_err(|path| format!("Snapshot checkout path is not UTF-8: {path:?}"))
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(Status::internal)?
        } else {
            Vec::new()
        };
        Ok(Response::new(ListChatFactsResponse {
            facts,
            snapshot_checkouts,
        }))
    }

    type TaskHostLinkStream = tokio_stream::wrappers::UnboundedReceiverStream<
        Result<super::protocol::v6::TaskHostEvent, Status>,
    >;

    #[allow(clippy::result_large_err)] // Preserve Tonic status codes in the command stream.
    async fn task_host_link(
        &self,
        request: Request<tonic::Streaming<super::protocol::v6::TaskHostRequest>>,
    ) -> Result<Response<Self::TaskHostLinkStream>, Status> {
        use super::protocol::v6::task_host_request::Message;
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "TaskHostLink requires loopback plus the agent's own token file",
            ));
        }
        use gitterm_core::remote::{
            metadata::BROWSER_PUSH_HEADER, task_host_link::BROWSER_PUSH_VERSION,
        };
        let browser_push = request
            .metadata()
            .get(BROWSER_PUSH_HEADER)
            .is_some_and(|value| value == BROWSER_PUSH_VERSION);
        let workspace_client = has_workspace_capability(request.metadata());
        #[cfg(target_os = "macos")]
        let floor_end = if let Some(floor) = &self.stage4_floor {
            let stores = Arc::new(super::stage4::floor::SessionStores::legacy_task_link(
                request.metadata(),
            ));
            let end = floor.session_end(stores.clone());
            floor.check_task_link(&stores)?;
            Some(end)
        } else {
            None
        };
        let floor_end = async move {
            #[cfg(target_os = "macos")]
            if let Some(end) = floor_end {
                end.await;
                return;
            }
            std::future::pending::<()>().await;
        };
        let host = self.local.as_ref().expect("local host checked").0.clone();
        let mut input = request.into_inner();
        let hello = match input.message().await?.and_then(|message| message.message) {
            Some(Message::Hello(hello)) => hello,
            _ => {
                return Err(Status::invalid_argument(
                    "TaskHostLink must start with Hello",
                ))
            }
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let guard = host.register_link(hello, tx.clone(), browser_push)?;
        host.snapshot();
        let service = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            tokio::pin!(floor_end);
            loop {
                tokio::select! {
                    _ = &mut floor_end => break,
                    _ = tx.closed() => break,
                    message = input.message() => {
                        let result = match message {
                            Ok(Some(message)) => match message.message {
                                #[cfg(target_os = "macos")]
                                Some(Message::PaneDeliveryResult(result)) if host.owns_tasks() => host.pane_delivery_result(result),
                                Some(Message::PaneChats(_) | Message::PaneDeliveryResult(_)) => {
                                    Err(Status::failed_precondition(super::local_host::PANE_DELIVERY_RETIRED))
                                }
                                Some(Message::Deliver(delivery)) => super::local_host::LocalHost::validate_deliver_request(&delivery)
                                    .and_then(|()| service.require_workspace_client(workspace_client))
                                    .and_then(|()| host.deliver(delivery)),
                                Some(Message::Ready(_)) => host.ready(),
                                Some(Message::Ack(ack)) => host.ack(&ack.session_uid),
                                Some(Message::Reject(reject)) => host.reject(&reject.session_uid, &reject.reason),
                                _ => Err(Status::invalid_argument("Hello is only valid as the first message")),
                            },
                            Ok(None) => break,
                            Err(error) => Err(error),
                        };
                        if let Err(error) = result { let _ = tx.send(Err(error)); break; }
                    }
                }
            }
        });
        Ok(Response::new(
            tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
        ))
    }

    async fn handshake(
        &self,
        request: Request<HandshakeRequest>,
    ) -> Result<Response<HandshakeResponse>, Status> {
        #[cfg(target_os = "macos")]
        let desktop_pid: Option<u32> = request
            .remote_addr()
            .filter(|address| address.ip().is_loopback())
            .and_then(|_| {
                request
                    .metadata()
                    .get(gitterm_core::remote::catalog::LOCAL_DESKTOP_PID)
            })
            .and_then(|pid| pid.to_str().ok())
            .and_then(|pid| pid.parse().ok());
        let local_owner = self.is_local(&request);
        #[cfg(all(target_os = "macos", feature = "stt"))]
        let dictation_owner = super::dictation::is_owner(&request);
        let folder_owner = self.is_content_owner(&request);
        // Desktop identity is advertised only where the proof ran.
        let proven = super::local_owner_server::owner_proof(&request).is_some();
        let desktop = self.desktop.clone().filter(|_| proven);
        // A local desktop must name every active Stage 4 handoff, or it
        // would keep writing stores the agent now owns ("Update app").
        #[cfg(target_os = "macos")]
        if proven || desktop_pid.is_some() {
            if let Some(floor) = &self.stage4_floor {
                let session = request
                    .extensions()
                    .get::<super::local_owner_server::LocalOwnerConnection>()
                    .map(|connection| &connection.stores);
                floor.admit(request.metadata(), session)?;
            }
        }
        #[cfg(target_os = "macos")]
        let request_is_relayed = request
            .metadata()
            .contains_key(gitterm_core::remote::metadata::CONNECTION);
        let request = request.into_inner();
        if request.protocol_version > PROTOCOL_VERSION {
            return Err(Status::failed_precondition(format!(
                "client protocol {} is newer than agent protocol {}",
                request.protocol_version, PROTOCOL_VERSION
            )));
        }

        // Optional by contract: an empty home_dir makes the desktop picker
        // start at "/", so log instead of failing the handshake.
        let home_dir = match dirs::home_dir() {
            Some(home) => home.to_string_lossy().to_string(),
            None => {
                eprintln!("[agent] handshake: home directory unavailable; sending empty home_dir");
                String::new()
            }
        };

        let mut capabilities = self.health_capabilities();
        #[cfg(all(target_os = "macos", feature = "stt"))]
        if self.dictation.is_some() && dictation_owner {
            capabilities.push(super::dictation::CAPABILITY.into());
        }
        if self.health_root.is_some() {
            capabilities.push(gitterm_core::remote::launch::TERMINAL_PREPARATION_CAPABILITY.into());
        }
        if folder_owner {
            capabilities.push(gitterm_core::remote::content::FOLDER_FACTS_CAPABILITY.into());
            #[cfg(target_os = "macos")]
            capabilities.push(gitterm_core::remote::content::WORKSPACE_FOLDER_CAPABILITY.into());
        }
        #[cfg(target_os = "macos")]
        if proven && self.preview_supervisor.is_some() && !request_is_relayed {
            capabilities.push(gitterm_core::remote::preview_chat::PREVIEW_AGENT_CAPABILITY.into());
        }
        #[cfg(target_os = "macos")]
        if let Some(catalog) = &self.catalog {
            capabilities.push(gitterm_core::remote::catalog::CAPABILITY.into());
            if self.preview_session.is_none() && catalog.writer().snapshot().is_ok() {
                capabilities.push(super::repo_feed::CAPABILITY.into());
            }
            capabilities.extend(catalog.source_notices().await);
        }
        if self.local.is_some() {
            capabilities.push("remote_tools_start".into());
            capabilities.push(gitterm_core::remote::client::AGENT_TASK_STORE_CAPABILITY.into());
            if self.preview_session.is_none() {
                capabilities.push(gitterm_core::harness::remote_chat::ACP_CHAT_CAPABILITY.into());
            }
            capabilities
                .push(gitterm_core::harness::remote_chat::CLAUDE_DURABLE_OPEN_CAPABILITY.into());
        }
        let (task_host, task_host_error) = {
            let status = self.task_status.read().unwrap();
            (status.owner.clone(), status.error.clone())
        };
        let owns_tasks = task_host.as_ref().is_some_and(|h| h.owns_tasks());
        #[cfg(target_os = "macos")]
        if self.local.is_some() && self.preview_session.is_none() && owns_tasks {
            capabilities.push(super::find_service::CAPABILITY.into());
            capabilities.push(gitterm_core::remote::find::EXACT_CAPABILITY.into());
        }
        #[cfg(target_os = "macos")]
        if self.attention_service(!local_owner).is_some() {
            capabilities.push(super::attention_service::CAPABILITY.into());
            capabilities.push(super::attention_service::CLOSE_CAPABILITY.into());
        }
        #[cfg(target_os = "macos")]
        if owns_tasks && self.catalog.is_some() && self.preview_session.is_none() {
            capabilities.push(worker_summaries::watch::CAPABILITY.into());
        }
        if owns_tasks {
            capabilities.push(gitterm_core::remote::client::TASK_HOST_CAPABILITY.into());
            capabilities.push("pr_watch".into());
            if local_owner {
                capabilities.push(gitterm_core::remote::client::CHAT_FACTS_CAPABILITY.into());
                capabilities.push(gitterm_core::remote::client::PRS_CAPABILITY.into());
                capabilities.push(gitterm_core::remote::client::PLAN_LIMITS_CAPABILITY.into());
            }
        }
        if self.phone_host.is_some() {
            capabilities.push(super::phone_http::PHONE_HOST_CAPABILITY.into());
        }
        if self.phone.is_some() || self.phone_host.is_some() {
            capabilities.push(PHONE_CAPABILITY.to_string());
        }
        let mut installation_id = String::new();
        if !proven {
            // Tells an agent without desktop identity apart from an older one.
            use gitterm_core::remote::local_owner::{
                DESKTOP_IDENTITY_UNAVAILABLE_CAPABILITY, LOCAL_OWNER_LISTENER_CAPABILITY,
            };
            let serving = self
                .desktop_listener
                .load(std::sync::atomic::Ordering::SeqCst);
            capabilities.push(
                if serving {
                    LOCAL_OWNER_LISTENER_CAPABILITY
                } else {
                    DESKTOP_IDENTITY_UNAVAILABLE_CAPABILITY
                }
                .into(),
            );
        }
        if let Some(desktop) = desktop {
            use super::device_identity::InstallationStatus;
            use gitterm_core::remote::local_owner::{
                DESKTOP_IDENTITY_CAPABILITY, DESKTOP_IDENTITY_SETUP_CAPABILITY,
            };
            match tokio::task::spawn_blocking(move || desktop.status())
                .await
                .map_err(|e| Status::internal(format!("desktop identity task: {e}")))?
            {
                InstallationStatus::Verified(id) => {
                    installation_id = id;
                    capabilities.push(DESKTOP_IDENTITY_CAPABILITY.into());
                }
                InstallationStatus::SetupRequired => {
                    capabilities.push(DESKTOP_IDENTITY_SETUP_CAPABILITY.into());
                }
                InstallationStatus::Unavailable => {}
            }
        }
        #[cfg(target_os = "macos")]
        if proven {
            if let Some(stage4) = &self.stage4 {
                capabilities.extend(stage4.capabilities());
                if stage4.host.connections().is_some() {
                    capabilities.push(super::stage4::relay::HOSTS_CAPABILITY.into());
                }
            }
        } else if self
            .stage4
            .as_ref()
            .is_some_and(|stage4| stage4.review_marks_active())
        {
            capabilities.push(gitterm_core::stage4::REVIEW_MARKS_CAPABILITY.into());
        }
        Ok(Response::new(HandshakeResponse {
            installation_id,
            agent_name: self.agent_name.clone(),
            agent_version: super::config::AGENT_VERSION.to_string(),
            protocol_version: PROTOCOL_VERSION,
            capabilities,
            home_dir,
            owns_tasks,
            task_host_error,
            subsystems: if local_owner {
                self.subsystems()
            } else {
                Vec::new()
            },
            task_activity: match task_host {
                Some(tasks) if owns_tasks => {
                    let count = tasks.task_activity().await;
                    #[cfg(target_os = "macos")]
                    if local_owner {
                        count + self.health_activity().task_work_count() as u64
                    } else {
                        count
                    }
                    #[cfg(not(target_os = "macos"))]
                    count
                }
                _ => 0,
            },
        }))
    }

    async fn list_workspaces(
        &self,
        request: Request<super::protocol::v6::ListWorkspacesRequest>,
    ) -> Result<Response<super::protocol::v6::ListWorkspacesResponse>, Status> {
        self.check_workspace_request(&request)?;
        Ok(Response::new(super::protocol::v6::ListWorkspacesResponse {
            workspaces: self.host_workspaces()?,
        }))
    }

    #[allow(clippy::result_large_err)] // Tonic's RPC/helper contract returns Status by value.
    async fn list_worker_summaries(
        &self,
        request: Request<super::protocol::v6::ListWorkerSummariesRequest>,
    ) -> Result<Response<super::protocol::v6::ListWorkerSummariesResponse>, Status> {
        self.check_workspace_request(&request)?;
        let service = self.clone();
        // Decode and project the entire batch off the RPC executor.
        let response = tokio::task::spawn_blocking(move || {
            service.worker_summary_response(request.into_inner())
        })
        .await
        .map_err(|_| Status::internal("worker summary read failed"))??;
        Ok(Response::new(response))
    }

    type WatchWorkerSummariesStream = std::pin::Pin<
        Box<
            dyn futures_util::Stream<
                    Item = Result<super::protocol::v6::WatchWorkerSummariesEvent, Status>,
                > + Send,
        >,
    >;

    async fn watch_worker_summaries(
        &self,
        request: Request<super::protocol::v6::WatchWorkerSummariesRequest>,
    ) -> Result<Response<Self::WatchWorkerSummariesStream>, Status> {
        #[cfg(target_os = "macos")]
        {
            if self.preview_session.is_some() {
                return Err(Status::unimplemented(
                    "worker summaries are unavailable in Preview",
                ));
            }
            if super::local_owner_server::owner_proof(&request).is_none() && self.is_local(&request)
            {
                return Err(Status::permission_denied(
                    "a verified desktop device is required",
                ));
            }
            worker_summaries::watch::watch(self, request)
                .await
                .map(|stream| Response::new(stream.into_inner()))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = request;
            Err(Status::unimplemented(
                "worker summary watches require a host catalog",
            ))
        }
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC status through blocking admission.
    #[cfg(not(target_os = "macos"))]
    async fn list_dir(
        &self,
        request: Request<ListDirRequest>,
    ) -> Result<Response<ListDirResponse>, Status> {
        if !request.get_ref().workspace_uid.is_empty() {
            return Err(Status::unimplemented(
                "workspace content requires a host catalog",
            ));
        }
        let stage8 = has_content_capability(request.metadata());
        if stage8 && request.get_ref().workspace_id != PICKER_WORKSPACE {
            return Err(use_workspace_shape());
        }
        if Path::new(&request.get_ref().workspace_id).is_absolute() {
            self.check_workspace_request(&request)?;
        }
        let mut request = request.into_inner();
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            if Path::new(&request.workspace_id).is_absolute() {
                let root = service.authorize_legacy_path(&request.workspace_id, &request.root)?;
                request.root = root.to_string_lossy().into_owned();
            }
            let mut listed = list_dir_response(request)?;
            if stage8 {
                listed.entries.retain(|entry| entry.is_dir);
            }
            Ok(Response::new(listed))
        })
        .await
        .map_err(|error| Status::internal(format!("list remote directory: {error}")))?
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC status through blocking admission.
    #[cfg(not(target_os = "macos"))]
    async fn read_file(
        &self,
        request: Request<ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        if !request.get_ref().workspace_uid.is_empty() {
            return Err(Status::unimplemented(
                "workspace content requires a host catalog",
            ));
        }
        if has_content_capability(request.metadata()) {
            return Err(use_workspace_shape());
        }
        if Path::new(&request.get_ref().workspace_id).is_absolute() {
            self.check_workspace_request(&request)?;
        }
        let mut request = request.into_inner();
        let service = self.clone();
        let (path, total_size, read_limit) = tokio::task::spawn_blocking(move || {
            if Path::new(&request.workspace_id).is_absolute() {
                let root = service.authorize_legacy_path(&request.workspace_id, &request.root)?;
                request.root = root.to_string_lossy().into_owned();
            }
            let admitted = validate_read_file_request(&request)?;
            Ok::<_, Status>(admitted)
        })
        .await
        .map_err(|error| Status::internal(format!("admit remote file read: {error}")))??;

        let (tx, rx) = tokio::sync::mpsc::channel(READ_FILE_CHANNEL_DEPTH);
        tokio::task::spawn_blocking(move || {
            let mut file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(err) => {
                    let _ = tx.blocking_send(Err(Status::internal(format!(
                        "could not open {}: {err}",
                        path.display()
                    ))));
                    return;
                }
            };
            let truncated = total_size > read_limit;
            let mut remaining = read_limit;
            let mut buf = vec![0u8; READ_FILE_CHUNK_BYTES];
            loop {
                let want = buf.len().min(remaining as usize);
                if want == 0 {
                    break;
                }
                match std::io::Read::read(&mut file, &mut buf[..want]) {
                    Ok(0) => break,
                    Ok(n) => {
                        remaining -= n as u64;
                        let chunk = ReadFileChunk {
                            data: buf[..n].to_vec(),
                            total_size,
                            truncated,
                            ..Default::default()
                        };
                        if tx.blocking_send(Ok(chunk)).is_err() {
                            return; // client went away
                        }
                    }
                    Err(err) => {
                        let _ = tx.blocking_send(Err(Status::internal(format!(
                            "read failed for {}: {err}",
                            path.display()
                        ))));
                        return;
                    }
                }
            }
        });

        Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
            rx,
        )))
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)] // Preserve the RPC status through blocking admission.
    async fn list_dir(
        &self,
        request: Request<ListDirRequest>,
    ) -> Result<Response<ListDirResponse>, Status> {
        let stage8 = has_content_capability(request.metadata());
        if request.get_ref().workspace_uid.is_empty() {
            if stage8 && request.get_ref().workspace_id != PICKER_WORKSPACE {
                return Err(use_workspace_shape());
            }
            if Path::new(&request.get_ref().workspace_id).is_absolute() {
                self.check_workspace_request(&request)?;
            }
        }
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            service
                .list_content(request.into_inner(), stage8)
                .map(Response::new)
        })
        .await
        .map_err(|error| Status::internal(format!("list remote directory: {error}")))?
    }

    type ReadFileStream = tokio_stream::wrappers::ReceiverStream<Result<ReadFileChunk, Status>>;

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)] // Preserve the RPC status through blocking admission.
    async fn read_file(
        &self,
        request: Request<ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        let stage8 = has_content_capability(request.metadata());
        if request.get_ref().workspace_uid.is_empty() {
            if stage8 {
                return Err(use_workspace_shape());
            }
            if Path::new(&request.get_ref().workspace_id).is_absolute() {
                self.check_workspace_request(&request)?;
            }
        }
        let document_read =
            self.is_content_owner(&request) && content::is_document_read(request.get_ref());
        let request = request.into_inner();
        let workspace_read = !request.workspace_uid.is_empty();
        let if_signature = request.if_signature;
        let limit = if workspace_read
            && gitterm_core::content::is_image_file(Path::new(&request.relative_path))
        {
            gitterm_core::content::MAX_IMAGE_PREVIEW_BYTES
        } else {
            READ_FILE_DEFAULT_MAX_BYTES
        };
        let read_limit = match request.max_bytes {
            0 => limit,
            // The dedicated Plans Viewer has always read the full Markdown document.
            max_bytes if document_read => max_bytes,
            max_bytes => max_bytes.min(limit),
        };
        let service = self.clone();
        let opened = tokio::task::spawn_blocking(move || service.admit_content_read(&request))
            .await
            .map_err(|error| Status::internal(format!("admit remote file read: {error}")))??;
        let total_size = opened.metadata.len();
        let signature = workspace_read.then(|| content::signature(&opened));
        let (tx, rx) = tokio::sync::mpsc::channel(READ_FILE_CHANNEL_DEPTH);
        if signature.is_some() && signature == if_signature {
            tx.try_send(Ok(ReadFileChunk {
                total_size,
                signature,
                unchanged: true,
                ..Default::default()
            }))
            .expect("new read stream has capacity");
        } else {
            tokio::task::spawn_blocking(move || {
                content::stream_content(
                    opened.file,
                    tx,
                    opened.path,
                    total_size,
                    read_limit,
                    signature,
                );
            });
        }
        Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
            rx,
        )))
    }

    #[allow(clippy::result_large_err)] // Preserve the RPC status through blocking admission.
    async fn list_documents(
        &self,
        request: Request<ListDocumentsRequest>,
    ) -> Result<Response<ListDocumentsResponse>, Status> {
        #[cfg(target_os = "macos")]
        {
            let service = self.clone();
            let cancel = tokio_util::sync::CancellationToken::new();
            let _cancel_on_drop = cancel.clone().drop_guard();
            tokio::task::spawn_blocking(move || {
                service
                    .list_content_documents(&request.into_inner().workspace_uid, &cancel)
                    .map(Response::new)
            })
            .await
            .map_err(|error| Status::internal(format!("list workspace documents: {error}")))?
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = request;
            Err(Status::unimplemented(
                "workspace content requires a host catalog",
            ))
        }
    }

    async fn folder_facts(
        &self,
        request: Request<FolderFactsRequest>,
    ) -> Result<Response<FolderFactsResponse>, Status> {
        if !self.is_content_owner(&request) {
            return Err(Status::permission_denied("local owner required"));
        }
        let input = request.into_inner();
        let guidelines = if input.guidelines_path.is_some() {
            #[cfg(target_os = "macos")]
            let settings = self
                .stage4
                .as_ref()
                .and_then(|stage4| stage4.host.host_settings())
                .map(|store| store.snapshot());
            #[cfg(not(target_os = "macos"))]
            let settings = None;
            Some((self.workspace_config_root()?.to_path_buf(), settings))
        } else {
            None
        };
        folder_facts::read(input, guidelines)
            .await
            .map(Response::new)
            .map_err(Status::invalid_argument)
    }

    async fn workspace_folder(
        &self,
        request: Request<WorkspaceFolderRequest>,
    ) -> Result<Response<WorkspaceFolderResponse>, Status> {
        if !self.is_content_owner(&request) {
            return Err(Status::permission_denied("local owner required"));
        }
        #[cfg(target_os = "macos")]
        {
            let operation = request
                .into_inner()
                .operation
                .ok_or_else(|| Status::invalid_argument("Workspace folder operation required"))?;
            let service = self.clone();
            tokio::task::spawn_blocking(move || {
                service.change_workspace_folder(operation).map_err(Box::new)
            })
            .await
            .map_err(|error| Status::internal(format!("Workspace folder worker: {error}")))?
            .map(Response::new)
            .map_err(|status| *status)
        }
        #[cfg(not(target_os = "macos"))]
        Err(Status::unimplemented(
            "Workspace folder creation requires a macOS agent",
        ))
    }

    #[allow(clippy::result_large_err)]
    async fn list_provider_config(
        &self,
        request: Request<ListProviderConfigRequest>,
    ) -> Result<Response<ListProviderConfigResponse>, Status> {
        if !self.is_content_owner(&request) {
            return Err(Status::permission_denied("local owner required"));
        }
        #[cfg(target_os = "macos")]
        {
            let service = self.clone();
            tokio::task::spawn_blocking(move || {
                service
                    .list_provider_config_entries(request.into_inner())
                    .map(Response::new)
            })
            .await
            .map_err(|error| Status::internal(format!("list provider configuration: {error}")))?
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = request;
            Err(Status::unimplemented(
                "workspace content requires a host catalog",
            ))
        }
    }

    #[allow(clippy::result_large_err)]
    async fn ensure_guidelines(
        &self,
        request: Request<EnsureGuidelinesRequest>,
    ) -> Result<Response<EnsureGuidelinesResponse>, Status> {
        if !self.is_content_owner(&request) {
            return Err(Status::permission_denied("local owner required"));
        }
        #[cfg(target_os = "macos")]
        {
            let service = self.clone();
            tokio::task::spawn_blocking(move || {
                service.ensure_content_guidelines(request.into_inner())
            })
            .await
            .map_err(|error| Status::internal(format!("create guidelines: {error}")))??;
            Ok(Response::new(EnsureGuidelinesResponse {}))
        }
        #[cfg(not(target_os = "macos"))]
        Err(Status::unimplemented(
            "workspace content requires a host catalog",
        ))
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC admission status.
    async fn git_status(
        &self,
        request: Request<GitStatusRequest>,
    ) -> Result<Response<GitStatusResponse>, Status> {
        self.check_workspace_request(&request)?;
        let request = request.into_inner();
        if request.workspace_id.trim().is_empty() {
            return Err(Status::invalid_argument("workspace_id must not be empty"));
        }
        let service = self.clone();
        let response = tokio::task::spawn_blocking(move || -> Result<GitStatusResponse, Status> {
            let (requested, repo) =
                service.admitted_git_checkout(&request.workspace_id, &request.root)?;
            let Some(repo) = repo else {
                return Ok(GitStatusResponse {
                    workspace_id: request.workspace_id,
                    root: requested.to_string_lossy().into_owned(),
                    branch_name: "main".into(),
                    repo_name: requested
                        .file_name()
                        .map_or_else(|| "repo".into(), |name| name.to_string_lossy().into_owned()),
                    ..Default::default()
                });
            };
            let status = gitterm_core::git_status::collect_repo_status_with(
                &repo,
                gitterm_core::git_status::StatusReadOptions { fsmonitor: false },
            );
            Ok(GitStatusResponse {
                workspace_id: request.workspace_id,
                root: status.root.to_string_lossy().into_owned(),
                is_git_repo: status.is_git_repo,
                repo_name: status.repo_name,
                branch_name: status.branch_name,
                staged: status.staged.into_iter().map(proto_file_status).collect(),
                unstaged: status.unstaged.into_iter().map(proto_file_status).collect(),
                untracked: status
                    .untracked
                    .into_iter()
                    .map(proto_file_status)
                    .collect(),
            })
        })
        .await
        .map_err(|error| Status::internal(format!("git status task failed: {error}")))??;
        Ok(Response::new(response))
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC admission status.
    async fn git_diff(
        &self,
        request: Request<GitDiffRequest>,
    ) -> Result<Response<GitDiffResponse>, Status> {
        self.check_workspace_request(&request)?;
        let request = request.into_inner();
        if request.workspace_id.trim().is_empty() {
            return Err(Status::invalid_argument("workspace_id must not be empty"));
        }
        if request.file_path.trim().is_empty() {
            return Err(Status::invalid_argument("file_path must not be empty"));
        }
        let file = Path::new(&request.file_path);
        if file.is_absolute()
            || file
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(Status::invalid_argument(
                "file_path must be repo-relative without parent components",
            ));
        }
        let service = self.clone();
        let response = tokio::task::spawn_blocking(move || {
            let (_, repo) = service.admitted_git_checkout(&request.workspace_id, &request.root)?;
            let lines = if let Some(repo) = repo {
                match std::fs::canonicalize(repo.join(&request.file_path)) {
                    Ok(path) if !path.starts_with(&repo) => {
                        return Err(Status::permission_denied(
                            "diff file is outside the registered Git checkout",
                        ));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(Status::failed_precondition(format!(
                            "resolve diff file: {error}"
                        )))
                    }
                }
                super::git::collect_file_diff(&repo, &request.file_path, request.staged, 3000)
            } else {
                Vec::new()
            };
            Ok(GitDiffResponse {
                workspace_id: request.workspace_id,
                file_path: request.file_path,
                staged: request.staged,
                lines: lines.into_iter().map(proto_diff_line).collect(),
            })
        })
        .await
        .map_err(|err| Status::internal(format!("git diff task failed: {err}")))??;

        Ok(Response::new(response))
    }

    async fn list_sessions(
        &self,
        request: Request<ListSessionsRequest>,
    ) -> Result<Response<ListSessionsResponse>, Status> {
        if !request.get_ref().workspace_id.is_empty() {
            self.check_workspace_request(&request)?;
        }
        let request = request.into_inner();
        let sessions = self
            .sessions
            .list_sessions(&request.workspace_id)
            .into_iter()
            .map(proto_session)
            .collect();
        Ok(Response::new(ListSessionsResponse { sessions }))
    }

    async fn list_chats(
        &self,
        _request: Request<ListChatsRequest>,
    ) -> Result<Response<ListChatsResponse>, Status> {
        Err(Status::with_details(
            tonic::Code::FailedPrecondition,
            "Update GitTerm to search this host's chats",
            b"update_required".as_slice().into(),
        ))
    }

    async fn chat_preview(
        &self,
        request: Request<ChatPreviewRequest>,
    ) -> Result<Response<ChatPreviewResponse>, Status> {
        let request = request.into_inner();
        let backend = crate::chats::ChatBackend::from_label(&request.backend).ok_or_else(|| {
            Status::invalid_argument(format!("unknown chat backend {:?}", request.backend))
        })?;
        let path = PathBuf::from(&request.path);
        let home = self
            .transcript_home()
            .ok_or_else(|| Status::internal("agent home directory unavailable"))?;
        let preview = tokio::task::spawn_blocking(move || {
            let canonical = path.canonicalize().map_err(|err| {
                Box::new(Status::not_found(format!(
                    "transcript {}: {err}",
                    path.display()
                )))
            })?;
            let home = home
                .canonicalize()
                .map_err(|err| Box::new(Status::internal(format!("resolve agent home: {err}"))))?;
            if !canonical.starts_with(&home) {
                return Err(Box::new(Status::permission_denied(
                    "transcript path must be under the agent home directory",
                )));
            }
            Ok(crate::chats::load_preview(&canonical, backend))
        })
        .await
        .map_err(|err| Status::internal(format!("chat preview task failed: {err}")))?
        .map_err(|err| *err)?;
        Ok(Response::new(ChatPreviewResponse {
            messages: preview
                .messages
                .into_iter()
                .map(|message| ChatPreviewMessage {
                    is_user: message.is_user,
                    text: message.text,
                })
                .collect(),
            message_count: preview.message_count,
        }))
    }

    #[allow(clippy::result_large_err)] // Preserve the gRPC status through blocking admission.
    async fn start_session(
        &self,
        request: Request<StartSessionRequest>,
    ) -> Result<Response<Session>, Status> {
        let _launch = self.admit_launch()?;
        self.check_workspace_request(&request)?;
        let catalog_workspace = request
            .metadata()
            .get(gitterm_core::remote::catalog::WORKSPACE_UID_SELECTOR)
            .is_some_and(|value| value.as_encoded_bytes() == b"1");
        #[cfg(target_os = "macos")]
        if catalog_workspace && self.catalog.is_none() {
            return Err(Status::failed_precondition(
                "The owning agent's workspace catalog is unavailable",
            ));
        }
        #[cfg(not(target_os = "macos"))]
        if catalog_workspace {
            return Err(Status::failed_precondition(
                "This host does not support the workspace catalog",
            ));
        }
        let local_browser = if request.get_ref().local_browser {
            if !cfg!(target_os = "macos") || !self.is_local(&request) {
                return Err(Status::permission_denied(
                    "Terminal browser integration requires the local desktop owner",
                ));
            }
            if request.get_ref().terminal_uid.is_empty() {
                return Err(Status::invalid_argument(
                    "Local browser integration requires a managed terminal UID",
                ));
            }
            self.local.as_ref().map(|(local, _)| local.clone())
        } else {
            None
        };
        let content_owner = self.is_content_owner(&request);
        let mut request = request.into_inner();
        if !content_owner {
            request.placement = None;
        }
        let ensure_workspace_docs =
            request.ensure_workspace_docs && content_owner && catalog_workspace;
        validate_terminal_placement(request.placement.as_ref())?;
        if request.workspace_id.trim().is_empty() {
            return Err(Status::invalid_argument("workspace_id must not be empty"));
        }
        let prepares_shell = request
            .preparation
            .as_ref()
            .is_some_and(|prep| prep.shell.is_some());
        if prepares_shell && request.terminal_uid.is_empty() {
            return Err(Status::invalid_argument(
                "Shell preparation requires a managed terminal UID",
            ));
        }
        if !content_owner
            && request
                .preparation
                .as_ref()
                .and_then(|prep| prep.shell.as_ref())
                .is_some_and(|shell| {
                    shell.guidelines || shell.instructions.is_some() || shell.workspace_environment
                })
        {
            return Err(Status::permission_denied(
                "Workspace terminal preparation requires the local owner",
            ));
        }
        let path_workspace = Path::new(&request.workspace_id).is_absolute();
        if path_workspace || catalog_workspace || request.preparation.is_some() {
            let service = self.clone();
            let workspace_id = request.workspace_id.clone();
            request = tokio::task::spawn_blocking(move || {
                terminal_start::select_cwd(&mut request)?;
                let cwd = &request.cwd;
                if path_workspace && !catalog_workspace {
                    request.cwd = service
                        .authorize_legacy_path(&workspace_id, cwd)?
                        .into_os_string()
                        .into_string()
                        .map_err(|_| Status::invalid_argument("canonical cwd must be UTF-8"))?;
                    return Ok::<_, Status>(request);
                }
                if !catalog_workspace {
                    return Ok(request);
                }
                let workspace = service.admitted_workspace(|row| {
                    row.workspace_uid.as_deref() == Some(workspace_id.as_str())
                })?;
                let cwd = workspace_cwd(cwd, &workspace.dir, &workspace.repos)?;
                if ensure_workspace_docs {
                    if let Some(places) =
                        gitterm_core::guidelines::config_document_places(&workspace)
                    {
                        if let Err(error) = std::fs::create_dir_all(&places.docs_dir) {
                            eprintln!(
                                "[guidelines] cannot create the work's docs folder {}: {error}",
                                places.docs_dir.display()
                            );
                        }
                    }
                }
                request.cwd = cwd;
                Ok(request)
            })
            .await
            .map_err(|error| Status::internal(format!("admit remote terminal: {error}")))??;
        }
        let desktop_root = request
            .adopt_codex_session_id
            .as_ref()
            .and_then(|_| self.workspace_config_root.clone());
        let service = self.clone();
        let info = tokio::task::spawn_blocking(move || {
            let home = request
                .adopt_codex_session_id
                .as_ref()
                .and_then(|_| dirs::home_dir());
            start_terminal_request(
                &service.sessions,
                request,
                catalog_workspace,
                home.as_deref(),
                local_browser.as_deref(),
                |workspace, launch| service.prepare_desktop_shell(workspace, launch),
                || {
                    let root = match &desktop_root {
                        Some(root) => root.as_path(),
                        None => gitterm_core::config_paths::desktop_config_dir()
                            .map_err(|error| error.to_string())?,
                    };
                    #[cfg(target_os = "macos")]
                    {
                        crate::iced_retirement::try_iced_lifetime_lease(root)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        gitterm_core::state_lock::StateLock::try_acquire_shared_in_existing_root(
                            root,
                            gitterm_core::state_lock::LOCK_FILE,
                        )
                        .map_err(|error| error.to_string())
                    }
                },
            )
        })
        .await
        .map_err(|error| Status::internal(format!("terminal launch worker: {error}")))?
        .map_err(Status::invalid_argument)?;
        Ok(Response::new(info))
    }

    async fn stop_session(
        &self,
        request: Request<StopSessionRequest>,
    ) -> Result<Response<StopSessionResponse>, Status> {
        let request = request.into_inner();
        let stopped = self
            .sessions
            .stop_session(&request.session_id)
            .map_err(Status::not_found)?;
        Ok(Response::new(StopSessionResponse { stopped }))
    }

    type AttachTerminalStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<TerminalOutput, Status>> + Send>>;

    async fn attach_terminal(
        &self,
        request: Request<tonic::Streaming<TerminalInput>>,
    ) -> Result<Response<Self::AttachTerminalStream>, Status> {
        use tokio_stream::StreamExt;

        let local = self.is_local(&request);
        let content_owner = self.is_content_owner(&request);
        let mut input = request.into_inner();

        let first = input
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("input stream closed before attach"))?;
        let Some(terminal_input::Input::Attach(mut attach)) = first.input else {
            return Err(Status::invalid_argument(
                "first message must be an attach request",
            ));
        };

        static INSTANCE: std::sync::OnceLock<uuid::Uuid> = std::sync::OnceLock::new();
        let instance = INSTANCE.get_or_init(uuid::Uuid::new_v4);
        let safe_replay = attach.safe_replay;
        let session = self.sessions.session(&attach.session_id).map_err(|error| {
            if safe_replay {
                Status::with_details(
                    tonic::Code::NotFound,
                    error,
                    instance.to_string().into_bytes().into(),
                )
            } else {
                Status::not_found(error)
            }
        })?;
        if session.local_only() && !local {
            return Err(Status::permission_denied(
                "This desktop terminal requires the local owner token",
            ));
        }
        if !content_owner {
            attach.placement = None;
        }
        validate_terminal_placement(attach.placement.as_ref())?;
        let handle = session.clone();
        let mut handles = tokio::task::spawn_blocking(move || {
            if let Some(expected) = &attach.expected_launch {
                handle.matches_launch(expected)?;
            }
            let attached = handle.attach(
                attach.cols.min(u16::MAX as u32) as u16,
                attach.rows.min(u16::MAX as u32) as u16,
                attach.safe_replay && attach.live_from_start,
            )?;
            #[cfg(target_os = "macos")]
            if let Some(placement) = attach.placement {
                handle.set_log_placement(placement);
            }
            Ok::<_, String>(attached)
        })
        .await
        .map_err(|error| Status::internal(format!("attach terminal worker: {error}")))?
        .map_err(Status::failed_precondition)?;

        if safe_replay {
            handles.output_rx.include_run_url();
        }
        let (folder, watch) = if attach.folder_events {
            let (folder, watch) = session.terminal_folder();
            (
                Some(Ok(TerminalOutput {
                    output: Some(terminal_output::Output::Folder(folder)),
                })),
                watch,
            )
        } else {
            (None, None)
        };
        let replay = if safe_replay {
            Some(Ok(TerminalOutput {
                output: Some(terminal_output::Output::Replay(
                    gitterm_core::remote::protocol::v6::TerminalReplay {
                        data: handles.replay.into(),
                        modes: handles.modes.into(),
                        agent_instance: instance.to_string(),
                        position: Some(handles.output_rx.position()),
                    },
                )),
            }))
        } else if !handles.replay.is_empty() {
            Some(Ok(TerminalOutput {
                output: Some(terminal_output::Output::Data(handles.replay.into())),
            }))
        } else {
            None
        };
        if let Some(code) = handles.already_exited {
            let exit = Ok(TerminalOutput {
                output: Some(terminal_output::Output::Exited(SessionExited {
                    exit_code: code,
                })),
            });
            let url = handles
                .output_rx
                .take_run_url()
                .map(|url| TerminalOutput {
                    output: Some(terminal_output::Output::RunUrl(url.to_string())),
                })
                .map(Ok);
            return Ok(Response::new(Box::pin(tokio_stream::iter(
                replay.into_iter().chain(folder).chain(url).chain([exit]),
            ))));
        }

        // Poll the cursor at transport speed. A lone attachment can pause
        // its PTY, while competing readers recover independently.
        let output = futures_util::stream::unfold(
            Some((handles.output_rx, watch)),
            move |state| async move {
                let (mut receiver, mut folder) = state?;
                let read = if let Some(watcher) = &mut folder {
                    tokio::select! {
                        biased;
                        changed = watcher.changed() => {
                            if changed.is_ok() {
                                let cwd = watcher.borrow_and_update().to_string();
                                return Some((Ok(TerminalOutput {
                                    output: Some(terminal_output::Output::Folder(
                                        super::protocol::v6::TerminalFolder { cwd, git_root: None, initial: false }
                                    )),
                                }), Some((receiver, folder))));
                            }
                            folder = None;
                            receiver.recv().await
                        }
                        output = receiver.recv() => output,
                    }
                } else {
                    receiver.recv().await
                };
                let (output, next) = match read {
                    Ok(SessionOutput::Data(data)) => (
                        terminal_output::Output::Data(data),
                        Some((receiver, folder)),
                    ),
                    Ok(SessionOutput::RunUrl(url)) => (
                        terminal_output::Output::RunUrl(url.to_string()),
                        Some((receiver, folder)),
                    ),
                    Ok(SessionOutput::Exited(code)) => (
                        terminal_output::Output::Exited(SessionExited { exit_code: code }),
                        None,
                    ),
                    Err(_) if safe_replay => {
                        let (data, modes) = receiver.reset_to_replay();
                        (
                            terminal_output::Output::Replay(
                                gitterm_core::remote::protocol::v6::TerminalReplay {
                                    data: data.into(),
                                    modes: modes.into(),
                                    agent_instance: String::new(),
                                    position: Some(receiver.position()),
                                },
                            ),
                            Some((receiver, folder)),
                        )
                    }
                    Err(_) => {
                        return Some((
                            Err(Status::resource_exhausted(
                                "Terminal output fell behind; reattach to recover recent output",
                            )),
                            None,
                        ));
                    }
                };
                Some((
                    Ok(TerminalOutput {
                        output: Some(output),
                    }),
                    next,
                ))
            },
        );

        tokio::spawn(async move {
            while let Ok(Some(message)) = input.message().await {
                match message.input {
                    Some(terminal_input::Input::Data(data)) => {
                        #[cfg(unix)]
                        if let [key] = data.as_slice() {
                            match session.try_write_key(*key) {
                                Ok(true) => continue,
                                Ok(false) => {}
                                Err(_) => break,
                            }
                        }
                        let session = session.clone();
                        // PTY writes can block when the child stops reading;
                        // keep them off the async runtime.
                        let result =
                            tokio::task::spawn_blocking(move || session.write_input(&data)).await;
                        if !matches!(result, Ok(Ok(()))) {
                            break;
                        }
                    }
                    Some(terminal_input::Input::Resize(resize)) => {
                        let session = session.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            session.resize(
                                resize.cols.min(u16::MAX as u32) as u16,
                                resize.rows.min(u16::MAX as u32) as u16,
                            )
                        })
                        .await;
                    }
                    Some(terminal_input::Input::Attach(_)) | None => {}
                }
            }
        });

        Ok(Response::new(Box::pin(
            tokio_stream::iter(replay.into_iter().chain(folder)).chain(output),
        )))
    }

    type ClaudeChatStream =
        tokio_stream::wrappers::ReceiverStream<Result<ClaudeChatServerMessage, Status>>;

    #[allow(clippy::result_large_err)] // Preserve the gRPC status through blocking checkout admission.
    async fn claude_chat(
        &self,
        request: Request<tonic::Streaming<ClaudeChatClientMessage>>,
    ) -> Result<Response<Self::ClaudeChatStream>, Status> {
        self.check_update_admission()?;
        let local = self.is_local(&request);
        let workspace_client = has_workspace_capability(request.metadata());
        let external_runs = request
            .metadata()
            .get(gitterm_core::remote::metadata::CHAT_EXTERNAL_RUNS_HEADER)
            .is_some_and(|value| value == "1");
        let mut input = request.into_inner();
        let first = input.message().await?;
        let _launch = self.admit_launch()?;
        let local_start = match first.as_ref().and_then(|message| message.message.as_ref()) {
            Some(claude_chat_client_message::Message::StartJson(json)) => {
                Some((json.as_str(), None, false))
            }
            Some(claude_chat_client_message::Message::Attach(attach))
                if attach.chat_id.is_empty() =>
            {
                Some((attach.start_json.as_str(), attach.after_seq, true))
            }
            _ => None,
        };
        let local_attachment = if let Some((json, after, sequenced)) = local_start {
            let mut start: RemoteClaudeChatStart = serde_json::from_str(json)
                .map_err(|_| Status::invalid_argument("invalid chat start JSON"))?;
            if start.workspace_uid.is_some()
                || !start.workspace.is_empty()
                || start.resume.is_some()
                || local
            {
                self.require_workspace_client(workspace_client)?;
            }
            if let Some(preview) = &self.preview_session {
                if start.session_uid != preview.caller
                    || start.workspace_uid.as_ref() != Some(&preview.workspace_uid)
                    || start.resume.is_some()
                    || !start.persist
                {
                    return Err(Status::permission_denied("invalid Preview chat identity"));
                }
                start.model = None;
                start.effort = None;
                start.permission_mode = "default".into();
                start.gitterm_tools = false;
            }
            if start.workspace_uid.is_some() {
                Some((
                    self.open_registered_claude(start, after, local).await?,
                    sequenced,
                ))
            } else {
                let remote_tools = !local && (start.gitterm_tools || start.persist);
                if remote_tools {
                    self.admit_remote_start(&mut start)?;
                }
                super::local_host::validate_start(&start, local || remote_tools)?;
                if (local || remote_tools) && !start.session_uid.is_empty() {
                    Some((
                        self.local
                            .as_ref()
                            .ok_or_else(|| Status::failed_precondition("local host unavailable"))?
                            .0
                            .start(start, after, local)?,
                        sequenced,
                    ))
                } else if let Some(resume) = start.resume {
                    self.open_saved_claude(resume, after)
                        .await?
                        .map(|attachment| (attachment, sequenced))
                } else {
                    None
                }
            }
        } else {
            None
        };
        let (attachment, sequenced) = if let Some(attachment) = local_attachment {
            attachment
        } else {
            match claude_chat_opening(first)? {
                ChatOpening::Start(config) => (self.start_legacy_claude(config, None)?, false),
                ChatOpening::StartOrAttach { config, after_seq } => {
                    (self.start_legacy_claude(config, after_seq)?, true)
                }
                ChatOpening::Attach { chat_id, after_seq } => {
                    if let Some((host, _)) = &self.local {
                        let start = host.durable_start(&chat_id);
                        if start.is_some() {
                            self.require_workspace_client(workspace_client)?;
                        }
                        let host = host.clone();
                        let service = self.clone();
                        let id = chat_id.clone();
                        tokio::task::spawn_blocking(move || {
                            let root = start
                                .as_ref()
                                .map(|_| service.workspace_config_root())
                                .transpose()?;
                            let snapshots = if let Some(start) = start {
                                let (workspace, cwd) =
                                    service.authorize_durable_checkout(&start, local)?;
                                if cwd != start.cwd {
                                    return Err(Status::permission_denied(
                                        "registered checkout has moved",
                                    ));
                                }
                                root.filter(|_| local && service.preview_session.is_none())
                                    .map(|root| {
                                        Self::registered_snapshots(
                                            &workspace,
                                            &cwd,
                                            host.snapshot_facts_dir(root),
                                        )
                                    })
                            } else {
                                None
                            };
                            host.restore_missing(&id)?;
                            if let Some(root) = root {
                                host.admit_legacy_resume(&id, root)?;
                            }
                            if local {
                                host.admit_registered_task_chat(&id);
                            }
                            if let (Some(chat), Some(snapshots)) =
                                (service.claude_chats.get(&id), snapshots)
                            {
                                chat.set_snapshots(snapshots);
                            }
                            Ok::<_, Status>(())
                        })
                        .await
                        .map_err(|error| {
                            Status::internal(format!("restore Claude chat: {error}"))
                        })??;
                    }
                    let attachment = self
                        .claude_chats
                        .get(&chat_id)
                        .filter(|chat| !chat.is_acp())
                        .and_then(|chat| chat.attach(after_seq, true))
                        .ok_or_else(|| {
                            eprintln!("[agent] claude_chat: attach to {chat_id}: not running");
                            Status::not_found(format!("no running Claude chat {chat_id}"))
                        })?;
                    eprintln!(
                    "[agent] claude_chat {chat_id}: a client reattached after seq {after_seq:?}"
                );
                    (attachment, true)
                }
            }
        };

        let registered = self
            .local
            .as_ref()
            .and_then(|(host, _)| host.durable_start(&attachment.opened.chat_id))
            .map(|start| (self.clone(), start, local));
        Ok(Response::new(chat_stream(
            input,
            attachment,
            sequenced,
            registered,
            external_runs,
        )))
    }

    type AcpChatStream = Self::ClaudeChatStream;

    #[allow(clippy::result_large_err)] // Keep the admission status across the blocking task.
    async fn acp_chat(
        &self,
        request: Request<tonic::Streaming<ClaudeChatClientMessage>>,
    ) -> Result<Response<Self::AcpChatStream>, Status> {
        self.check_update_admission()?;
        self.refuse_acp_in_preview()?;
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "AcpChat requires the local owner token",
            ));
        }
        let host = self
            .local
            .as_ref()
            .ok_or_else(|| Status::unavailable("local agent host unavailable"))?
            .0
            .clone();
        let root = self.workspace_config_root()?.to_path_buf();
        let mut input = request.into_inner();
        let Some(claude_chat_client_message::Message::Attach(attach)) =
            input.message().await?.and_then(|first| first.message)
        else {
            return Err(Status::invalid_argument(
                "ACP stream requires a sequenced open",
            ));
        };
        let _launch = self.admit_launch()?;
        use super::local_host::acp::OpenAcp;
        let opened = tokio::task::spawn_blocking(move || {
            if attach.chat_id.is_empty() {
                let start = serde_json::from_str(&attach.start_json)
                    .map_err(|_| Status::invalid_argument("invalid ACP open JSON"))?;
                host.open_durable_acp(root, start, Some(attach.after_seq.unwrap_or(0)), None)
            } else {
                if !attach.start_json.is_empty() {
                    return Err(Status::invalid_argument(
                        "ACP attach cannot change launch configuration",
                    ));
                }
                host.attach_acp(
                    root,
                    &attach.chat_id,
                    Some(attach.after_seq.unwrap_or(0)),
                    attach.runtime_generation.as_deref(),
                )
            }
        })
        .await
        .map_err(|error| Status::internal(format!("open ACP chat: {error}")))??;
        Ok(Response::new(match opened {
            OpenAcp::Live(attachment) => chat_stream(input, *attachment, true, None, false),
            OpenAcp::History { launch, reason } => acp_history_stream(*launch, reason),
        }))
    }

    #[allow(clippy::result_large_err)] // Keep the shutdown status across the blocking task.
    async fn stop_acp_chat(
        &self,
        request: Request<super::protocol::v6::StopAcpChatRequest>,
    ) -> Result<Response<super::protocol::v6::StopAcpChatResponse>, Status> {
        self.refuse_acp_in_preview()?;
        if !self.is_local(&request) {
            return Err(Status::permission_denied(
                "StopAcpChat requires the local owner token",
            ));
        }
        let host = self
            .local
            .as_ref()
            .ok_or_else(|| Status::unavailable("local agent host unavailable"))?
            .0
            .clone();
        let request = request.into_inner();
        tokio::task::spawn_blocking(move || host.stop_acp(&request.session_uid, request.close_tab))
            .await
            .map_err(|error| Status::internal(format!("stop ACP chat: {error}")))??;
        Ok(Response::new(super::protocol::v6::StopAcpChatResponse {}))
    }

    async fn list_claude_chats(
        &self,
        _request: Request<ListClaudeChatsRequest>,
    ) -> Result<Response<ListClaudeChatsResponse>, Status> {
        let chats = self
            .claude_chats
            .list()
            .into_iter()
            .map(proto_claude_chat)
            .collect::<Vec<_>>();
        let closed_session_uids = self.closed_chat_sessions();
        // Shutdown may still be reaping the process after registry removal.
        let chats = chats
            .into_iter()
            .filter(|chat: &ClaudeChatInfo| !closed_session_uids.contains(&chat.session_uid))
            .collect();
        Ok(Response::new(ListClaudeChatsResponse {
            chats,
            closed_session_uids,
        }))
    }

    async fn phone_host(
        &self,
        request: Request<super::protocol::v6::PhoneHostRequest>,
    ) -> Result<Response<super::protocol::v6::PhoneHostResponse>, Status> {
        if request.get_ref().enabled.is_some() && !self.is_local(&request) {
            return Err(Status::permission_denied(
                "phone host changes require the local operator",
            ));
        }
        let host = self
            .phone_host
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("agent does not own the phone host"))?;
        Ok(Response::new(
            host.status(request.into_inner().enabled)
                .map_err(Status::internal)?,
        ))
    }

    async fn create_phone_pairing(
        &self,
        request: Request<CreatePhonePairingRequest>,
    ) -> Result<Response<CreatePhonePairingResponse>, Status> {
        let phone = self.phone_access()?;
        let local = self.is_local(&request);
        let request = request.into_inner();
        let requested = PhoneScope::parse(&request.scope).map_err(Status::invalid_argument)?;
        if requested == PhoneScope::Full && (self.phone_host.is_none() || !local) {
            return Err(Status::invalid_argument(
                "agent pairing supports view or act",
            ));
        }
        if request.chat_start_grant && (self.phone_host.is_none() || !local) {
            return Err(Status::permission_denied(
                "new chat grants require the local owner",
            ));
        }
        if phone.base_url.is_empty() {
            return Err(Status::failed_precondition("phone listener is not ready"));
        }
        let pairing = phone
            .phones
            .create_pairing_with_grant(&request.device_name, requested, request.chat_start_grant)
            .map_err(|err| {
                eprintln!("[phone] could not create a pairing: {err}");
                Status::invalid_argument(err)
            })?;
        let expires_unix_secs = pairing
            .expires
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        eprintln!(
            "[phone] created a pairing for {:?} ({} scope), expiring at {expires_unix_secs}",
            request.device_name.trim(),
            pairing.scope.label(),
        );
        Ok(Response::new(CreatePhonePairingResponse {
            pairing_url: format!("{}/pair#{}", phone.base_url, pairing.code),
            code: pairing.code,
            short_code: pairing.short_code,
            expires_unix_secs,
            scope: pairing.scope.label().to_string(),
        }))
    }

    async fn list_phones(
        &self,
        _request: Request<ListPhonesRequest>,
    ) -> Result<Response<ListPhonesResponse>, Status> {
        let phone = self.phone_access()?;
        let phones = phone
            .phones
            .list()
            .into_iter()
            .map(|phone| PairedPhone {
                id: phone.id,
                name: phone.name,
                scope: phone.scope.label().to_string(),
                chat_start_grant: phone.chat_start_grant,
                created_unix_secs: phone.created_unix_secs,
                last_seen_unix_secs: phone.last_seen_unix_secs,
            })
            .collect();
        Ok(Response::new(ListPhonesResponse { phones }))
    }

    async fn revoke_phone(
        &self,
        request: Request<RevokePhoneRequest>,
    ) -> Result<Response<RevokePhoneResponse>, Status> {
        let phone = self.phone_access()?;
        let id = request.into_inner().id;
        let revoked = phone.phones.revoke(&id).map_err(|err| {
            eprintln!("[phone] revoking phone {id}: {err}");
            Status::internal(err)
        })?;
        if revoked {
            eprintln!("[phone] revoked phone {id}");
        } else {
            eprintln!("[phone] revoke: no paired phone {id}");
        }
        Ok(Response::new(RevokePhoneResponse { revoked }))
    }

    #[allow(clippy::result_large_err)]
    async fn claude_chat_history(
        &self,
        request: Request<ClaudeChatHistoryRequest>,
    ) -> Result<Response<ClaudeChatHistoryResponse>, Status> {
        let claude_config = self
            .is_local(&request)
            .then(|| std::env::var_os("CLAUDE_CONFIG_DIR"))
            .flatten();
        let session_id = request.into_inner().session_id;
        validate_claude_session_id(&session_id)?;
        let home = self
            .transcript_home()
            .ok_or_else(|| Status::internal("agent home directory unavailable"))?;
        #[cfg(target_os = "macos")]
        let source = self
            .task_host()
            .and_then(|host| host.find_source())
            .map(|(source, _)| source);
        #[cfg(not(target_os = "macos"))]
        let source: Option<Arc<gitterm_core::find::publication::Publication>> = None;
        let timeline_json = tokio::task::spawn_blocking(move || {
            let indexed = source.and_then(|source| {
                source
                    .snapshot()
                    .by_id(&format!("claude:{session_id}"))
                    .map(|entry| entry.path.clone())
            });
            let projects = match claude_config {
                Some(path) => {
                    let root = PathBuf::from(path);
                    if !root.is_absolute() {
                        return Err(Status::failed_precondition(
                            "Claude provider directory must be absolute",
                        ));
                    }
                    return claude_history_json(&session_id, &root.join("projects"), None);
                }
                None => home.join(".claude/projects"),
            };
            claude_history_json(&session_id, &projects, indexed)
        })
        .await
        .map_err(|err| Status::internal(format!("chat history task failed: {err}")))??;
        Ok(Response::new(ClaudeChatHistoryResponse { timeline_json }))
    }
}

/// A Claude session's timeline as JSON, read from its transcript on this
/// machine. Blocking.
#[allow(clippy::result_large_err)]
fn claude_history_json(
    session_id: &str,
    projects: &Path,
    indexed: Option<PathBuf>,
) -> Result<String, Status> {
    let path = indexed
        .filter(|path| path.is_file())
        .or_else(|| crate::chats::claude_session_path_under(projects, session_id))
        .ok_or_else(|| {
            Status::not_found(format!("no transcript for Claude session {session_id}"))
        })?;
    let entries = crate::harness::transcript::load_claude_history(&path).map_err(|err| {
        Status::internal(format!(
            "could not read transcript {}: {err}",
            path.display()
        ))
    })?;
    serde_json::to_string(&entries).map_err(|err| {
        Status::internal(format!(
            "could not encode the timeline of {session_id}: {err}"
        ))
    })
}

/// What the command reader hands the relay: a client message, or the end
/// of the client's stream (with its error, when it failed).
enum ClaudeChatInput {
    Message(ClaudeChatClientMessage),
    Closed(Option<String>),
}

/// What a `ClaudeChat` stream's first message asks for.
#[derive(Debug)]
enum ChatOpening {
    /// A plain `start_json` (clients from before "claude_chat_persistent"):
    /// start, or attach by resume id; no `opened` message.
    Start(ClaudeSessionConfig),
    /// An `attach` without a chat id: the same, answered with `opened`.
    StartOrAttach {
        config: ClaudeSessionConfig,
        after_seq: Option<u64>,
    },
    /// An `attach` to a chat by id, answered with `opened`.
    Attach {
        chat_id: String,
        after_seq: Option<u64>,
    },
}

/// Decode a `ClaudeChat` stream's first message: a start, or an attach
/// carrying a chat id or a start.
#[allow(clippy::result_large_err)]
fn claude_chat_opening(first: Option<ClaudeChatClientMessage>) -> Result<ChatOpening, Status> {
    let first = first
        .ok_or_else(|| Status::invalid_argument("input stream closed before the start message"))?;
    match first.message {
        Some(claude_chat_client_message::Message::StartJson(json)) => {
            Ok(ChatOpening::Start(claude_chat_start_config(&json)?))
        }
        Some(claude_chat_client_message::Message::Attach(attach)) => {
            if !attach.chat_id.is_empty() {
                // Chat ids are agent-assigned uuids; anything else names no chat.
                validate_claude_session_id(&attach.chat_id)
                    .map_err(|_| Status::invalid_argument("invalid chat id"))?;
                return Ok(ChatOpening::Attach {
                    chat_id: attach.chat_id,
                    after_seq: attach.after_seq,
                });
            }
            if attach.start_json.is_empty() {
                return Err(Status::invalid_argument(
                    "an attach needs a chat_id or a start_json",
                ));
            }
            Ok(ChatOpening::StartOrAttach {
                config: claude_chat_start_config(&attach.start_json)?,
                after_seq: attach.after_seq,
            })
        }
        Some(claude_chat_client_message::Message::CommandJson(_)) | None => Err(
            Status::invalid_argument("first message must be a start message"),
        ),
    }
}

/// The session config a start carries: JSON that decodes, with a non-empty
/// permission mode, a well-formed resume id, and a cwd that is an existing
/// absolute directory on this machine.
#[allow(clippy::result_large_err)]
fn claude_chat_start_config(json: &str) -> Result<ClaudeSessionConfig, Status> {
    let start: RemoteClaudeChatStart = serde_json::from_str(json)
        .map_err(|err| Status::invalid_argument(format!("invalid start message: {err}")))?;
    if start.permission_mode.trim().is_empty() {
        return Err(Status::invalid_argument(
            "permission_mode must not be empty",
        ));
    }
    if let Some(resume) = &start.resume {
        validate_claude_session_id(resume)?;
    }
    let cwd = canonical_dir(&start.cwd, "cwd")?;
    Ok(start.into_config(cwd))
}

/// A Claude session id names a transcript file; refuse anything that could
/// step outside the projects directory.
#[allow(clippy::result_large_err)]
pub(super) fn validate_claude_session_id(session_id: &str) -> Result<(), Status> {
    let valid = !session_id.is_empty()
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "invalid Claude session id {session_id:?}"
        )))
    }
}

type ChatTx = tokio::sync::mpsc::Sender<Result<ClaudeChatServerMessage, Status>>;

fn acp_history_stream(
    launch: gitterm_core::harness::acp_launch::Launch,
    reason: &'static str,
) -> tokio_stream::wrappers::ReceiverStream<Result<ClaudeChatServerMessage, Status>> {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        if tx
            .send(Ok(ClaudeChatServerMessage {
                opened: Some(ClaudeChatOpened {
                    read_only_reason: Some(reason.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .is_err()
            || send_stream_notice(
                &tx,
                &HarnessEvent::ReadOnly {
                    reason: reason.into(),
                },
            )
            .await
            .is_err()
        {
            return;
        }
        let (_commands, input) = tokio::sync::mpsc::unbounded_channel();
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(gitterm_core::harness::acp::run_worker_session_harness(
            launch, input, events, shutdown,
        ));
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                event = received.recv() => {
                    let Some(event) = event else { break };
                    if send_stream_notice(&tx, &event).await.is_err() {
                        break;
                    }
                }
            }
        }
        drop(stop);
        if let Err(error) = worker.await {
            eprintln!("[ACP] history replay task: {error}");
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

fn proto_session_checkout(
    context: &gitterm_core::chat::types::CheckoutContext,
) -> gitterm_core::remote::protocol::v6::RepoSessionCheckout {
    gitterm_core::remote::protocol::v6::RepoSessionCheckout {
        checkout: context
            .checkout
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        branch: context.branch.clone(),
        label: context.label.clone(),
    }
}

/// A relayed event as this stream sends it.
fn chat_event_message(event: &SeqEvent, redelivered: bool) -> ClaudeChatServerMessage {
    ClaudeChatServerMessage {
        event_json: event.json.to_string(),
        seq: event.seq,
        opened: None,
        redelivered,
        followed_checkout: event.checkout.as_ref().map(proto_session_checkout),
    }
}

/// An event for this stream only (seq 0), such as a refused command.
async fn send_stream_notice(tx: &ChatTx, event: &HarnessEvent) -> Result<(), ()> {
    let message = match serde_json::to_string(event) {
        Ok(event_json) => Ok(ClaudeChatServerMessage {
            event_json,
            ..Default::default()
        }),
        Err(err) => {
            eprintln!("[agent] claude_chat: could not encode {event:?}: {err}");
            Err(Status::internal(format!(
                "could not encode an event: {err}"
            )))
        }
    };
    tx.send(message).await.map_err(|_| ())
}

/// Send live events after `position`, advancing it. `Ok(true)` once the
/// chat's exit has been sent; `Err` when the client went away.
async fn send_live(
    tx: &ChatTx,
    events: impl IntoIterator<Item = SeqEvent>,
    position: &mut u64,
) -> Result<bool, ()> {
    for event in events {
        if event.seq <= *position {
            continue;
        }
        *position = event.seq;
        tx.send(Ok(chat_event_message(&event, false)))
            .await
            .map_err(|_| ())?;
        if event.exited {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Relay one stream's attachment to a chat: `opened` (for an `attach`
/// stream), the redelivered standing events, the replay, then live events
/// and the client's commands, until the chat exits or the client goes.
/// Ending the stream, from either side, only detaches; the chat runs on.
fn chat_stream(
    mut input: tonic::Streaming<ClaudeChatClientMessage>,
    attachment: ChatAttachment,
    sequenced: bool,
    registered: Option<(GitTermAgentService, RemoteClaudeChatStart, bool)>,
    external_runs: bool,
) -> tokio_stream::wrappers::ReceiverStream<Result<ClaudeChatServerMessage, Status>> {
    // Read commands independently so a canceled RPC read cannot lose a message.
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let next = match input.message().await {
                Ok(Some(message)) => ClaudeChatInput::Message(message),
                Ok(None) => ClaudeChatInput::Closed(None),
                Err(status) => ClaudeChatInput::Closed(Some(status.to_string())),
            };
            let closed = matches!(next, ClaudeChatInput::Closed(_));
            if input_tx.send(next).is_err() || closed {
                break;
            }
        }
    });
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    tokio::spawn(relay_claude_chat(
        attachment,
        sequenced,
        registered,
        external_runs,
        input_rx,
        tx,
    ));
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

async fn relay_claude_chat(
    mut attachment: ChatAttachment,
    sequenced: bool,
    registered: Option<(GitTermAgentService, RemoteClaudeChatStart, bool)>,
    external_runs: bool,
    mut input: tokio::sync::mpsc::UnboundedReceiver<ClaudeChatInput>,
    tx: ChatTx,
) {
    let chat_id = attachment.opened.chat_id.clone();
    let gone = |why: &str| eprintln!("[agent] claude_chat {chat_id}: {why}; detaching");
    // A rotated segment or a saturated journal is an ordinary replay gap.
    // Resolve that before announcing the position to the client.
    let journal = if let Some(mut journal) = attachment.journal_replay.take() {
        match journal.events.recv().await {
            Some(Ok(first)) => {
                attachment.opened.gap = false;
                attachment.redelivered = journal.redelivered;
                attachment.replay = journal.tail;
                Some((first, journal.events, journal.through))
            }
            Some(Err(_)) | None => None,
        }
    } else {
        None
    };
    if sequenced {
        let opened = &attachment.opened;
        let message = ClaudeChatServerMessage {
            opened: Some(ClaudeChatOpened {
                chat_id: opened.chat_id.clone(),
                attached: opened.attached,
                claude_session_id: opened.claude_session_id.clone().unwrap_or_default(),
                head_seq: opened.head_seq,
                gap: opened.gap,
                runtime_generation: opened.runtime_generation.clone(),
                read_only_reason: opened.read_only_reason.clone(),
            }),
            followed_checkout: Some(
                attachment
                    .checkout
                    .as_ref()
                    .map(proto_session_checkout)
                    .unwrap_or_default(),
            ),
            ..Default::default()
        };
        if tx.send(Ok(message)).await.is_err() {
            return gone("client went away before it was opened");
        }
    }
    for event in std::mem::take(&mut attachment.redelivered) {
        if tx.send(Ok(chat_event_message(&event, true))).await.is_err() {
            return gone("client went away during redelivery");
        }
    }
    let mut position = 0;
    if let Some((first, mut journal, through)) = journal {
        let mut next = Some(Ok(first));
        while let Some(event) = next {
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    let _ = tx.send(Err(Status::data_loss(error))).await;
                    return;
                }
            };
            position = event.seq;
            if tx
                .send(Ok(chat_event_message(&event, false)))
                .await
                .is_err()
            {
                return gone("client went away during journal replay");
            }
            next = journal.recv().await;
        }
        if position != through {
            let _ = tx
                .send(Err(Status::data_loss(
                    "ACP journal replay did not reach the buffer floor",
                )))
                .await;
            return;
        }
    }
    match send_live(&tx, std::mem::take(&mut attachment.replay), &mut position).await {
        Ok(true) => return,
        Ok(false) => {}
        Err(()) => return gone("client went away during replay"),
    }
    position = attachment.position;

    let mut runs = if external_runs {
        let (snapshot, live) = attachment.chat.watch_external_runs();
        if matches!(&snapshot, HarnessEvent::ExternalRuns(runs) if !runs.is_empty())
            && send_stream_notice(&tx, &snapshot).await.is_err()
        {
            return gone("client went away during run snapshot");
        }
        Some(live)
    } else {
        None
    };
    let mut commands_open = true;
    let mut await_exit = false;
    loop {
        tokio::select! {
            next = input.recv(), if commands_open => {
                let message = match next {
                    Some(ClaudeChatInput::Message(message)) => message,
                    Some(ClaudeChatInput::Closed(Some(error))) => {
                        return gone(&format!("client stream failed ({error})"));
                    }
                    Some(ClaudeChatInput::Closed(None)) | None if await_exit => {
                        // The client can half-close after Stop while waiting for reap.
                        commands_open = false;
                        continue;
                    }
                    Some(ClaudeChatInput::Closed(None)) => {
                        return gone("client closed the stream");
                    }
                    None => return gone("command reader ended"),
                };
                let error = match message.message {
                    Some(claude_chat_client_message::Message::CommandJson(json)) => {
                        match serde_json::from_str::<HarnessCommand>(&json) {
                            Ok(command) => {
                                if let Some((service, start, local)) = &registered {
                                    match service.authorize_registered_command(start, *local, &command).await {
                                        Ok(()) => {
                                            let stopping = matches!(command, HarnessCommand::Shutdown | HarnessCommand::CloseTab);
                                            let result = attachment.chat.send(command);
                                            await_exit |= stopping && result.is_ok();
                                            result.err()
                                        }
                                        Err(error) => Some(error),
                                    }
                                } else {
                                    attachment.chat.send(command).err()
                                }
                            }
                            Err(err) => Some(format!("the agent could not decode a command: {err}")),
                        }
                    }
                    Some(claude_chat_client_message::Message::StartJson(_))
                    | Some(claude_chat_client_message::Message::Attach(_)) => {
                        Some("the chat has already started; a second start was ignored".to_string())
                    }
                    None => Some("an empty chat message was ignored".to_string()),
                };
                if let Some(error) = error {
                    eprintln!("[agent] claude_chat {chat_id}: {error}");
                    if send_stream_notice(&tx, &HarnessEvent::Error(error)).await.is_err() {
                        return gone("client went away");
                    }
                }
            }
            update = async {
                match runs.as_mut() {
                    Some(live) => live.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                use tokio::sync::broadcast::error::RecvError;
                let event = match update {
                    Ok(event) => event,
                    Err(RecvError::Lagged(_)) => {
                        let (snapshot, live) = attachment.chat.watch_external_runs();
                        runs = Some(live);
                        Arc::new(snapshot)
                    }
                    Err(RecvError::Closed) => {
                        runs = None;
                        continue;
                    }
                };
                if send_stream_notice(&tx, &event).await.is_err() {
                    return gone("client went away during run update");
                }
            }
            _ = tx.closed() => return gone("client went away"),
            live = attachment.live.recv() => {
                let events = match live {
                    Ok(event) => vec![event],
                    // The stream fell behind the fan-out: catch up from
                    // the buffer, or end it so the client reattaches and
                    // learns of the gap.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        match attachment.chat.events_after(position) {
                            Ok(events) => events,
                            Err(Gap) => {
                                eprintln!(
                                    "[agent] claude_chat {chat_id}: a client fell {skipped} events behind, past the buffer; ending its stream"
                                );
                                let _ = tx
                                    .send(Err(Status::data_loss(
                                        "fell behind the chat's event buffer; attach again",
                                    )))
                                    .await;
                                return;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                match send_live(&tx, events, &mut position).await {
                    Ok(true) => {
                        eprintln!("[agent] claude_chat {chat_id}: claude exited; ending the stream");
                        return;
                    }
                    Ok(false) => {}
                    Err(()) => return gone("client went away"),
                }
            }
        }
    }
}

fn proto_claude_chat(info: ChatInfo) -> ClaudeChatInfo {
    let state = match info.activity {
        ChatActivity::Idle => ClaudeChatState::Idle,
        ChatActivity::TurnRunning => ClaudeChatState::TurnRunning,
        ChatActivity::AwaitingInput => ClaudeChatState::AwaitingInput,
    };
    ClaudeChatInfo {
        chat_id: info.chat_id,
        claude_session_id: info.claude_session_id.unwrap_or_default(),
        cwd: info.cwd,
        state: state as i32,
        created_unix_secs: info.created_unix_secs,
        last_activity_unix_secs: info.last_activity_unix_secs,
        attached_clients: info.attached_clients,
        workspace: info.workspace,
        session_uid: info.session_uid,
    }
}

pub(super) fn chat_entry_to_proto(entry: crate::chats::ChatIndexEntry) -> ChatEntry {
    ChatEntry {
        id: entry.id,
        backend: entry.backend.label().to_string(),
        path: entry.path.to_string_lossy().into_owned(),
        cwd: entry.cwd.to_string_lossy().into_owned(),
        repo_root: entry
            .repo_root
            .map(|root| root.to_string_lossy().into_owned())
            .unwrap_or_default(),
        is_worktree: entry.is_worktree,
        branch: entry.branch.unwrap_or_default(),
        title: entry.title,
        mtime_unix_secs: entry
            .mtime
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        size_bytes: entry.size,
        dead_cwd: entry.dead_cwd,
    }
}

#[allow(clippy::result_large_err)] // Preserve the RPC validation status.
fn validate_terminal_placement(
    placement: Option<&super::protocol::v6::TerminalPlacement>,
) -> Result<(), Status> {
    use super::protocol::v6::TerminalArea;

    if placement.is_some_and(|placement| {
        !matches!(
            TerminalArea::try_from(placement.area),
            Ok(TerminalArea::Main | TerminalArea::Bottom)
        ) || placement.tab_title.len() > 1024
    }) {
        return Err(Status::invalid_argument("invalid terminal placement"));
    }
    Ok(())
}

fn start_terminal_request<Lease>(
    sessions: &SessionManager,
    request: StartSessionRequest,
    catalog_workspace: bool,
    home: Option<&Path>,
    local_browser: Option<&super::local_host::LocalHost>,
    prepare: impl FnOnce(
        &str,
        &mut gitterm_core::remote::launch::AgentSessionLaunch,
    ) -> Result<Option<tempfile::TempDir>, String>,
    probe: impl FnOnce() -> Result<Option<Lease>, String>,
) -> Result<Session, String> {
    use gitterm_core::remote::launch::{ICED_PROBE_ERROR_NOTICE, ICED_RUNNING_NOTICE};

    let mut iced_lease = None;
    if let Some(conversation) = &request.adopt_codex_session_id {
        let notice = match probe() {
            Ok(Some(lease)) => {
                iced_lease = Some(lease);
                None
            }
            Ok(None) => Some(ICED_RUNNING_NOTICE),
            Err(error) => {
                eprintln!("[agent] check Iced lifetime before Codex launch: {error}");
                Some(ICED_PROBE_ERROR_NOTICE)
            }
        };
        if let Some(notice) = notice {
            return Ok(codex_read_only(notice, conversation, home));
        }
    }
    let launch = gitterm_core::remote::launch::AgentSessionLaunch {
        cwd: request.cwd,
        kind: request.kind,
        command: request.command,
        env: request
            .env
            .into_iter()
            .map(|var| (var.name, var.value))
            .collect(),
        cols: request.cols.min(u16::MAX as u32) as u16,
        rows: request.rows.min(u16::MAX as u32) as u16,
        adopt_codex_session_id: request.adopt_codex_session_id,
        local_browser: request.local_browser,
        ensure_workspace_docs: false,
        preparation: request.preparation,
    };
    let info = if !request.terminal_uid.is_empty() {
        let browser_env = local_browser
            .map(|local| local.browser_terminal_environment(&request.terminal_uid))
            .transpose()?
            .flatten();
        let mut registration = None;
        let register = browser_env.is_some()
            && request.placement.as_ref().is_none_or(|placement| {
                placement.area != super::protocol::v6::TerminalArea::Bottom as i32
            });
        let result = sessions.start_managed_terminal(
            request.workspace_id,
            launch,
            &request.terminal_uid,
            catalog_workspace,
            browser_env,
            request.placement,
            |workspace, launch| {
                let instructions = prepare(workspace, launch)?;
                if let (true, Some(local)) = (register, local_browser) {
                    registration = local.begin_browser_terminal(&request.terminal_uid);
                }
                Ok(instructions)
            },
        );
        if let (Err(_), Some(local), Some(generation)) = (&result, local_browser, registration) {
            local.abort_browser_terminal(&request.terminal_uid, generation);
        }
        result
    } else if catalog_workspace {
        sessions.start_catalog_terminal(request.workspace_id, launch, request.placement)
    } else {
        sessions.start_session(
            request.workspace_id,
            launch.cwd,
            launch.kind,
            launch.command,
            launch.env,
            launch.cols,
            launch.rows,
        )
    };
    drop(iced_lease);
    info.map(proto_session)
}

fn codex_read_only(notice: &str, conversation: &str, home: Option<&Path>) -> Session {
    fn history(conversation: &str, home: &Path) -> Result<Vec<ChatPreviewMessage>, String> {
        if conversation.is_empty() {
            return Ok(Vec::new());
        }
        let home = home.canonicalize().map_err(|error| error.to_string())?;
        let index = gitterm_core::find::shared_local_index(&home).refresh()?;
        let entry = index
            .entries
            .iter()
            .find(|entry| {
                entry.backend == crate::chats::ChatBackend::Codex && entry.id == conversation
            })
            .ok_or("recorded Codex conversation is unavailable")?;
        let path = entry
            .path
            .canonicalize()
            .map_err(|error| error.to_string())?;
        if !path.starts_with(&home) || !path.is_file() {
            return Err("Codex transcript must be a regular file under the agent home".into());
        }
        Ok(gitterm_core::find::load_codex_history(&path)
            .map_err(|error| format!("read Codex transcript {}: {error}", path.display()))?
            .into_iter()
            .map(|message| ChatPreviewMessage {
                is_user: message.is_user,
                text: message.text,
            })
            .collect())
    }

    let (notice, history) = match home
        .ok_or_else(|| "agent home directory unavailable".to_string())
        .and_then(|home| history(conversation, home))
    {
        Ok(history) => (notice.to_owned(), history),
        Err(error) => {
            eprintln!("[agent] open read-only Codex history: {error}");
            (
                format!("{notice}\nSaved history is unavailable"),
                Vec::new(),
            )
        }
    };
    Session {
        kind: "codex".into(),
        read_only: Some(super::protocol::v6::TerminalReadOnly { notice, history }),
        ..Default::default()
    }
}

fn proto_session(info: super::sessions::SessionInfo) -> Session {
    Session {
        session_id: info.session_id,
        workspace_id: info.workspace_id,
        kind: info.kind,
        command: info.command,
        cwd: info.cwd,
        running: info.running,
        exit_code: info.exit_code,
        created_unix_secs: info.created_unix_secs,
        read_only: None,
        git_root: info.git_root.unwrap_or_default(),
    }
}

pub(super) fn proto_diff_line(line: super::git::FileDiffLine) -> super::protocol::v6::GitDiffLine {
    use super::git::DiffLineKind;
    use super::protocol::v6::GitDiffLineKind;
    super::protocol::v6::GitDiffLine {
        content: line.content,
        kind: match line.kind {
            DiffLineKind::Context => GitDiffLineKind::Context,
            DiffLineKind::Addition => GitDiffLineKind::Addition,
            DiffLineKind::Deletion => GitDiffLineKind::Deletion,
            DiffLineKind::Header => GitDiffLineKind::Header,
        } as i32,
        old_line: line.old_line.unwrap_or(0),
        new_line: line.new_line.unwrap_or(0),
    }
}

fn proto_file_status(status: super::git::GitFileStatus) -> super::protocol::v6::GitFileStatus {
    super::protocol::v6::GitFileStatus {
        path: status.path,
        status: status.status,
        is_staged: status.is_staged,
    }
}

fn has_content_capability(metadata: &MetadataMap) -> bool {
    metadata
        .get(gitterm_core::remote::metadata::STAGE8_CAPABILITY)
        .is_some_and(|value| value == "v1")
}

fn use_workspace_shape() -> Status {
    Status::failed_precondition("use_workspace_shape")
}

/// Validate a ReadFile request: path must be an existing regular file whose
/// canonical location stays under the canonical root. Returns the canonical
/// path, the file's total size, and the effective read limit.
#[cfg(not(target_os = "macos"))]
#[allow(clippy::result_large_err)]
fn validate_read_file_request(request: &ReadFileRequest) -> Result<(PathBuf, u64, u64), Status> {
    if request.workspace_id.trim().is_empty() {
        return Err(Status::invalid_argument("workspace_id must not be empty"));
    }
    if request.root.trim().is_empty() {
        return Err(Status::invalid_argument("root must not be empty"));
    }
    if request.path.trim().is_empty() {
        return Err(Status::invalid_argument("path must not be empty"));
    }

    let root = canonical_dir(&request.root, "root")?;
    let path = Path::new(&request.path);
    if !path.is_absolute() {
        return Err(Status::invalid_argument("path must be absolute"));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|err| Status::not_found(format!("could not resolve path: {err}")))?;
    if !canonical.starts_with(&root) {
        return Err(Status::permission_denied(format!(
            "path {} is outside root {}",
            canonical.display(),
            root.display()
        )));
    }
    let metadata = std::fs::metadata(&canonical).map_err(|err| {
        Status::not_found(format!("could not stat {}: {err}", canonical.display()))
    })?;
    if !metadata.is_file() {
        return Err(Status::invalid_argument(format!(
            "{} is not a regular file",
            canonical.display()
        )));
    }

    let read_limit = if request.max_bytes == 0 {
        READ_FILE_DEFAULT_MAX_BYTES
    } else {
        request.max_bytes.min(READ_FILE_DEFAULT_MAX_BYTES)
    };
    Ok((canonical, metadata.len(), read_limit))
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::result_large_err)]
fn list_dir_response(request: ListDirRequest) -> Result<ListDirResponse, Status> {
    if request.workspace_id.trim().is_empty() {
        return Err(Status::invalid_argument("workspace_id must not be empty"));
    }
    if request.root.trim().is_empty() {
        return Err(Status::invalid_argument("root must not be empty"));
    }
    if request.current_dir.trim().is_empty() {
        return Err(Status::invalid_argument("current_dir must not be empty"));
    }

    let root = canonical_dir(&request.root, "root")?;
    let current_dir = canonical_dir(&request.current_dir, "current_dir")?;
    if !current_dir.starts_with(&root) {
        return Err(Status::permission_denied(format!(
            "current_dir {} is outside root {}",
            current_dir.display(),
            root.display()
        )));
    }

    let mut dirs: Vec<DirEntry> = Vec::new();
    let mut files: Vec<DirEntry> = Vec::new();
    let read_dir = std::fs::read_dir(&current_dir).map_err(|err| {
        Status::not_found(format!("could not read {}: {err}", current_dir.display()))
    })?;

    for entry in read_dir {
        let entry = entry.map_err(|err| {
            Status::internal(format!(
                "could not read entry in {}: {err}",
                current_dir.display()
            ))
        })?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "node_modules" || name == "target" {
            continue;
        }
        if !request.show_hidden && name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(|err| {
            Status::internal(format!(
                "could not inspect {}: {err}",
                entry.path().display()
            ))
        })?;
        let is_dir = file_type.is_dir();
        let item = DirEntry {
            name,
            // A `.git` file (worktree/submodule) counts as well as a dir.
            is_git_repo: is_dir && path.join(".git").exists(),
            path: path.to_string_lossy().to_string(),
            is_dir,
        };
        if item.is_dir {
            dirs.push(item);
        } else {
            files.push(item);
        }
    }

    dirs.sort_by_key(|entry| entry.name.to_lowercase());
    files.sort_by_key(|entry| entry.name.to_lowercase());
    dirs.extend(files);

    Ok(ListDirResponse {
        workspace_id: request.workspace_id,
        root: root.to_string_lossy().to_string(),
        current_dir: current_dir.to_string_lossy().to_string(),
        entries: dirs,
    })
}

#[cfg(unix)]
pub async fn serve_claude_preview(
    root: &Path,
    cwd: &Path,
    uid: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use gitterm_core::preview::{Preview, ProtectedRoots};
    use tonic::codegen::{http, BoxFuture, Context, Poll, Service};
    use tonic::server::NamedService;

    #[derive(Clone)]
    struct PreviewChatRpc<S>(S);
    impl<S: NamedService> NamedService for PreviewChatRpc<S> {
        const NAME: &'static str = S::NAME;
    }
    impl<S, B> Service<http::Request<B>> for PreviewChatRpc<S>
    where
        S: Service<http::Request<B>, Response = http::Response<tonic::body::BoxBody>>,
        S::Future: Send + 'static,
        S::Error: Send + 'static,
    {
        type Response = S::Response;
        type Error = S::Error;
        type Future = BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.0.poll_ready(cx)
        }

        fn call(&mut self, request: http::Request<B>) -> Self::Future {
            match request.uri().path() {
                "/gitterm.agent.v6.GitTermAgent/Handshake"
                | "/gitterm.agent.v6.GitTermAgent/ClaudeChat" => Box::pin(self.0.call(request)),
                _ => Box::pin(async {
                    Ok(
                        Status::permission_denied("the Preview agent only hosts its Claude chat")
                            .into_http(),
                    )
                }),
            }
        }
    }

    type PreviewRuntime = Arc<std::sync::Mutex<Option<gitterm_core::chat::runtime::Session>>>;

    struct PreviewProcess(PreviewRuntime);
    impl super::claude_chats::ChatProcess for PreviewProcess {
        fn send(&self, command: HarnessCommand) -> Result<(), String> {
            self.0
                .lock()
                .expect("Preview runtime poisoned")
                .as_ref()
                .ok_or("Claude Preview unavailable")?
                .send(command)
        }

        fn close_tab(&self) -> Result<(), String> {
            let runtime = self.0.lock().expect("Preview runtime poisoned");
            let session = runtime.as_ref().ok_or("Claude Preview unavailable")?;
            session.close_turn_snapshots();
            session.send(HarnessCommand::Shutdown)
        }

        fn send_answer(
            &self,
            command: HarnessCommand,
            correlation: gitterm_core::chat::runtime::CommandCorrelation,
        ) -> Result<(), String> {
            self.0
                .lock()
                .expect("Preview runtime poisoned")
                .as_ref()
                .ok_or("Claude Preview unavailable")?
                .send_correlated(command, correlation)
        }
    }

    use gitterm_core::remote::preview_chat::{PreviewEndpoint, PreviewTools, MAX_BOOTSTRAP_LINE};
    use std::io::{BufRead, Read as _, Write as _};

    if !gitterm_core::session::valid_task_host_uid(uid) {
        return Err("invalid Preview caller identity".into());
    }
    let workspace_uid = uuid::Uuid::new_v4().to_string();
    let (boot_tx, boot_rx) = tokio::sync::oneshot::channel::<Result<PreviewTools, String>>();
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("preview-parent".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut line = Vec::new();
            let result = stdin
                .by_ref()
                .take(MAX_BOOTSTRAP_LINE as u64)
                .read_until(b'\n', &mut line)
                .map_err(|error| format!("read Preview bootstrap: {error}"))
                .and_then(|_| {
                    if line.last() != Some(&b'\n') {
                        return Err("missing or oversized Preview bootstrap".into());
                    }
                    serde_json::from_slice(&line).map_err(|_| "invalid Preview bootstrap".into())
                });
            let has_parent = result.is_ok();
            let _ = boot_tx.send(result);
            if has_parent {
                let _ = std::io::copy(&mut stdin, &mut std::io::sink());
            }
            let _ = exit_tx.send(());
        })?;
    let tools = tokio::time::timeout(std::time::Duration::from_secs(10), boot_rx).await???;
    let mut servers = Vec::new();
    if let Some(tool) = tools.task {
        servers.push(
            gitterm_core::task_mcp::TaskMcpConnection::from_local_owner(tool.endpoint, tool.token)?
                .claude_mcp_server(Some(uid)),
        );
    }
    if let Some(tool) = tools.browser {
        servers.push(
            gitterm_browser::browser_mcp::BrowserMcpEndpoint::from_local_owner(
                tool.endpoint,
                tool.token,
            )?
            .claude_mcp_server(Some(uid)),
        );
    }
    let mut home = dirs::home_dir().ok_or("resolve home to protect provider state")?;
    #[cfg(target_os = "macos")]
    let managed = preview_agent::managed_home(root);
    #[cfg(not(target_os = "macos"))]
    let managed: Option<(PathBuf, PathBuf)> = None;
    if let Some((account_home, _)) = &managed {
        home = account_home.clone();
    }
    let overrides = [
        "GITTERM_V6_CONFIG_DIR",
        "GITTERM_V6_AGENT_CONFIG_DIR",
        "GITTERM_V5_CONFIG_DIR",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
    ]
    .into_iter()
    .skip(if managed.is_some() { 2 } else { 0 })
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    .chain([home.join(".config/gitterm-v6-agent")]);
    let preview = Arc::new(Preview::validate(
        root,
        ProtectedRoots::new(&home, overrides)?,
    )?);
    if root.canonicalize()? != preview.root() {
        return Err("Preview root is aliased".into());
    }
    let program = crate::harness::claude::resolve_claude_program()?;
    let provider = Arc::new(if managed.is_some() {
        super::claude_preview::Provider::new_with_path(
            preview.clone(),
            &program,
            home,
            std::env::var_os("PATH"),
        )?
    } else {
        super::claude_preview::Provider::new_with_home(preview.clone(), &program, home)?
    });
    provider.validate_workspace(cwd)?;
    let base = preview.root().join("agents").join(&workspace_uid);
    let catalog = base.join("desktop");
    let records = base.join("service");
    preview.create_private_dir(&catalog)?;
    preview.create_private_dir(&records)?;
    let workspace = serde_json::from_value(serde_json::json!({
        "workspace_uid": workspace_uid, "name": "Preview", "abbrev": "P", "color": "blue",
        "dir": cwd, "tabs": [], "guidelines_off": true
    }))?;
    let token = super::local_host::own_token(&records)?;
    let mut service = GitTermAgentService::new("Claude Preview".into());
    service.preview_session = Some(PreviewSession {
        caller: uid.into(),
        workspace_uid: workspace_uid.clone(),
        workspaces: Arc::from([workspace]),
    });
    let runtime = PreviewRuntime::default();
    let process = runtime.clone();
    let closing = tokio_util::sync::CancellationToken::new();
    let launch_cancelled = closing.clone();
    service.claude_chats = ClaudeChatRegistry::with_parts(
        ChatLimits::default(),
        Arc::new(move |config| {
            let mut slot = process.lock().expect("Preview runtime poisoned");
            let result = if slot.is_some() || launch_cancelled.is_cancelled() {
                Err(anyhow::anyhow!(
                    "Preview agent has already launched its chat or is closing"
                ))
            } else {
                provider.clone().start(config.cwd, servers.clone())
            };
            let events = match result {
                Ok((session, events)) => {
                    *slot = Some(session);
                    events
                }
                Err(error) => {
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                    let _ = tx.send(gitterm_core::chat::runtime::RuntimeEvent::Harness(
                        HarnessEvent::Error(format!("{error:#}")),
                    ));
                    let _ = tx.send(gitterm_core::chat::runtime::RuntimeEvent::Harness(
                        HarnessEvent::ProcessExited { code: None },
                    ));
                    rx
                }
            };
            (
                Box::new(PreviewProcess(process.clone()))
                    as Box<dyn super::claude_chats::ChatProcess>,
                events,
            )
        }),
        Arc::new(std::time::SystemTime::now),
    );
    let service = service
        .with_workspace_config_root(catalog)
        .with_local_host(&records, token.clone())?;
    #[allow(clippy::result_large_err)] // Tonic's interceptor signature.
    let interceptor = move |request: Request<()>| {
        if request
            .remote_addr()
            .is_some_and(|address| address.ip().is_loopback())
            && is_authorized_metadata(request.metadata(), &token)
        {
            Ok(request)
        } else {
            Err(Status::unauthenticated("invalid Preview agent token"))
        }
    };
    let authenticated = GitTermAgentServer::with_interceptor(service, interceptor);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = PreviewEndpoint {
        addr: listener.local_addr()?,
        workspace_uid,
        token_file: records.join("token"),
    };
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &endpoint)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    drop(stdout);
    Server::builder()
        .add_service(PreviewChatRpc(authenticated))
        .serve_with_incoming_shutdown(
            tokio_stream::wrappers::TcpListenerStream::new(listener),
            async move {
                tokio::select! {
                    _ = exit_rx => {}
                    _ = task_shutdown_signal() => {}
                }
                closing.cancel();
                let session = runtime.lock().expect("Preview runtime poisoned").take();
                if let Some(mut session) = session {
                    session.close_turn_snapshots();
                    if let Err(error) = session.shutdown().await {
                        eprintln!("Reap Claude Preview: {error}");
                    }
                }
            },
        )
        .await?;
    Ok(())
}

#[allow(clippy::result_large_err)]
pub async fn serve(config: AgentServerConfig) -> Result<(), Box<dyn Error + Send + Sync>> {
    serve_at(
        config,
        gitterm_core::config_paths::desktop_config_dir()?.to_path_buf(),
    )
    .await
}

pub async fn serve_at(
    config: AgentServerConfig,
    desktop_root: PathBuf,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if config.auth_token.is_empty() {
        return Err("auth token must not be empty".into());
    }

    #[cfg(target_os = "macos")]
    let starting_update = {
        let root = config.store_dir.clone();
        tokio::task::spawn_blocking(move || super::update::startup(&root)).await??
    };
    let listeners = listeners::TcpListeners::bind(config.bind_addr).await?;
    #[cfg(target_os = "macos")]
    let starting_update = {
        let root = config.store_dir.clone();
        tokio::task::spawn_blocking(move || super::update::candidate_commit(&root, starting_update))
            .await??
    };
    let expected_token = Arc::new(config.auth_token.clone());
    let own_token = Arc::new(super::local_host::own_token(&config.store_dir)?);
    #[cfg(target_os = "macos")]
    if starting_update == super::update::StartupMode::RepairOnly {
        return serve_repair_only(config, expected_token, own_token, listeners).await;
    }
    // Hold the fence across recovery, serving and provider shutdown. A second
    // agent pointed at this store must never signal first agent's live providers.
    let _acp_store =
        gitterm_core::state_lock::StateLock::acquire_named(&config.store_dir, ".acp-chats.lock")
            .map_err(|error| error.to_string())?;
    {
        let root = config.store_dir.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || terminal_start::remove_stale_instructions(&root))
                .await?
        {
            eprintln!("[agent] remove old terminal instructions: {error}");
        }
    }
    #[cfg(target_os = "macos")]
    let logs = {
        let root = config.store_dir.clone();
        match tokio::task::spawn_blocking(move || super::agent_logs::AgentLogs::open(&root)).await {
            Ok(Ok(logs)) => Some(Arc::new(logs)),
            Ok(Err(error)) => {
                std::eprintln!("[agent] initialize launchd log rotation: {error}");
                None
            }
            Err(error) => {
                std::eprintln!("[agent] start launchd log rotation: {error}");
                None
            }
        }
    };
    let acp_workspace_root = config
        .phone
        .as_ref()
        .and_then(|phone| phone.app_config_root.clone());
    let mut service = GitTermAgentService::with_claude_chat_limits(
        config.agent_name.clone(),
        config.claude_chat_limits,
    )
    .with_workspace_config_root(
        config
            .phone
            .as_ref()
            .and_then(|phone| phone.app_config_root.clone())
            .unwrap_or_else(|| desktop_root.clone()),
    )
    .with_health(&config.store_dir)
    .with_local_host_at(&config.store_dir, (*own_token).clone(), acp_workspace_root)?;
    #[cfg(target_os = "macos")]
    {
        service.updater = super::update::driver::UpdateDriver::new(
            config.store_dir.clone(),
            starting_update == super::update::StartupMode::GuardUnavailable,
        )
        .await?;
    }

    #[cfg(target_os = "macos")]
    {
        let root = config.store_dir.clone();
        match tokio::task::spawn_blocking(move || artifacts::State::open(&root)).await? {
            Ok(state) => service.artifacts = Some(Arc::new(state)),
            Err(error) => eprintln!("[artifacts] initialize storage: {error}"),
        }
    }
    #[cfg(target_os = "macos")]
    let stage4_host: Option<Arc<super::stage4::host::Stage4Host>>;
    #[cfg(target_os = "macos")]
    {
        service.catalog = Some(
            CatalogService::for_agent(
                &config.store_dir,
                service.workspace_config_root()?,
                expected_token.clone(),
                None,
                None,
            )
            .await
            .map_err(|error| format!("start workspace catalog: {error:?}"))?,
        );
        let floor = Arc::new(super::stage4::floor::Stage4Floor::load(&config.store_dir));
        service.stage4_floor = Some(floor.clone());
        stage4_host = super::stage4::host::Stage4Host::open(&config.store_dir, floor.clone())
            .map(Some)
            .or_else(|error| {
                // With a handoff active the agent must serve its stores, or
                // its readers would see the historical files.
                if floor.active().map_or(true, |active| !active.is_empty()) {
                    Err(format!(
                        "start the Stage 4 stores: {error}; {}",
                        super::stage4::host::REPAIR_HINT
                    ))
                } else {
                    eprintln!("[stage4] stores are off: {error}");
                    Ok(None)
                }
            })?;
        if let (Some(host), Some(catalog)) = (&stage4_host, &service.catalog) {
            catalog.writer().install_work_host(host);
            let snapshot = catalog
                .writer()
                .snapshot()
                .map_err(|error| format!("{error:?}"));
            if let Some(source) = super::stage4::host::resume_source(&floor, snapshot)? {
                let host = host.clone();
                tokio::task::spawn_blocking(move || {
                    host.resume(&source)?;
                    if let Err(error) = super::stage6::resume(&host, &source) {
                        eprintln!("[stage6] finish archiving PR data: {error}");
                    }
                    Ok::<(), super::state_handoff::HandoffError>(())
                })
                .await
                .map_err(|error| format!("resume the Stage 4 stores: {error}"))?
                .map_err(|error| {
                    format!(
                        "resume the Stage 4 stores: {error}; {}",
                        super::stage4::host::REPAIR_HINT
                    )
                })?;
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(host) = &stage4_host {
        let host = host.clone();
        service.ranking = Some(Arc::new(
            tokio::task::spawn_blocking(move || super::find_service::ranking::Ranking::open(host))
                .await
                .map_err(|_| "open ranking credential store")?,
        ));
    }
    #[cfg(target_os = "macos")]
    if let Some((catalog, (local, _))) = service.catalog.as_ref().zip(service.local.as_ref()) {
        local.install_workspace_catalog(catalog.writer());
        service.sessions.install_workspace_catalog(catalog.writer());
        service.install_attention(catalog.writer());
    }
    let task_root = config.store_dir.clone();
    service = tokio::task::spawn_blocking(move || service.with_task_host(&task_root))
        .await
        .map_err(|error| format!("start task handoff: {error}"))??;
    #[cfg(target_os = "macos")]
    if let Some(catalog) = service.catalog.take() {
        let status = service.task_status.clone();
        service.catalog =
            Some(catalog.with_task_host(move || status.read().unwrap().owner.clone()));
    }
    #[cfg(target_os = "macos")]
    if let Some(catalog) = &service.catalog {
        for notice in catalog.source_notices().await {
            eprintln!("[workspace catalog] {notice}");
        }
    }
    let task_service = service.clone();
    let (closed_snapshots, maintenance_closes) = tokio::sync::mpsc::unbounded_channel();
    if let Some((host, _)) = &service.local {
        host.install_snapshot_maintenance(closed_snapshots);
    }
    let maintenance_desktop = service.workspace_config_root()?.to_path_buf();
    #[cfg(target_os = "macos")]
    let preview_desktop = desktop_root.clone();
    if let Some(phone_config) = &config.phone {
        service = service.with_phone_listener(
            phone_config,
            desktop_root,
            dirs::home_dir().ok_or("resolve transcript home directory")?,
        )?;
    }

    #[cfg(target_os = "macos")]
    let preview = preview_agent::Supervisor::new(
        config.store_dir.clone(),
        preview_desktop,
        maintenance_desktop.clone(),
        dirs::home_dir(),
        service.health_activity().clone(),
    );
    #[cfg(target_os = "macos")]
    {
        service.preview_supervisor = Some(preview.clone());
    }

    let claude_chats = service.claude_chats.clone();
    let shutdown_chats = claude_chats.clone();
    let reaper = tokio::spawn(async move {
        let mut tick = tokio::time::interval(CLAUDE_CHAT_REAP_INTERVAL);
        loop {
            tick.tick().await;
            claude_chats.reap_idle();
            #[cfg(target_os = "macos")]
            super::agent_logs::flush_errors().await;
        }
    });
    let stopping = tokio_util::sync::CancellationToken::new();
    let _stop_background = stopping.clone().drop_guard();
    #[cfg(target_os = "macos")]
    let terminal_logs =
        stage4_host
            .as_ref()
            .and_then(|host| match service.install_terminal_logs() {
                Ok(state) => Some(tokio::spawn(
                    state.run(host.subscribe_to_host_settings(), stopping.clone()),
                )),
                Err(error) => {
                    eprintln!("[terminal logs] initialize listener: {error}");
                    None
                }
            });
    let maintenance = maintenance::spawn(
        task_service.clone(),
        maintenance_desktop,
        #[cfg(target_os = "macos")]
        logs,
        stopping.clone(),
        maintenance_closes,
    );
    let task_retry =
        tokio::spawn(task_service.retry_task_host(config.store_dir.clone(), stopping.clone()));
    let terminals = service.sessions.clone();
    let awake_chats = service.claude_chats.clone();
    let phone_serving = service.phone_host.as_ref().map(|host| host.serving.clone());
    let phone_host = service.phone_host.clone();
    let phone_server = async {
        match phone_host {
            Some(host) => host.run().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(phone_server);
    let awake_service_for_shutdown = service.clone();
    let awake_service = service.clone();
    let keep_awake = super::keep_awake::maintain(
        awake_chats,
        move || awake_service.task_host(),
        phone_serving,
    );
    tokio::pin!(keep_awake);
    // Desktop identity (TRU-150): an extra loopback listener behind the
    // mutual owner proof. Older clients never reach it, so its absence
    // leaves v6 behaviour as it was. A failure to make its TLS identity,
    // bind, publish or serve is logged, leaves no address file, is reported
    // by the legacy Handshake, and v6 keeps serving. Once stage 4 activation
    // needs this listener, these failures become fatal.
    super::local_owner_server::remove_address(&config.store_dir);
    #[cfg(all(target_os = "macos", feature = "stt"))]
    let mut dictation_task = None;
    let local_owner = match super::device_identity::platform_binding() {
        Some(binding) => match super::local_owner_server::bind(&config.store_dir).await {
            Ok(bound) => {
                let identity =
                    super::device_identity::DesktopIdentity::new(&config.store_dir, binding);
                service = service.with_desktop_identity(identity.clone());
                #[cfg(target_os = "macos")]
                if let (Some(host), Some(catalog)) = (&stage4_host, &service.catalog) {
                    #[cfg(feature = "stt")]
                    {
                        let dictation = super::dictation::Service::new(
                            config.store_dir.clone(),
                            service.health_activity().clone(),
                            stopping.clone(),
                        );
                        dictation_task = Some(tokio::spawn(
                            dictation
                                .clone()
                                .run(host.subscribe_to_host_settings(), catalog.writer()),
                        ));
                        service.dictation = Some(dictation);
                    }
                    let status = service.task_status.clone();
                    service.stage4 = start_stage4_services(
                        host.clone(),
                        &config.store_dir,
                        identity.clone(),
                        catalog.writer(),
                        Arc::new(move || status.read().unwrap().owner.clone()),
                    );
                }
                service
                    .desktop_listener()
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Some((bound, identity))
            }
            Err(error) => {
                eprintln!("[agent] desktop identity is off: {error}");
                None
            }
        },
        None => None,
    };
    #[cfg(target_os = "macos")]
    let stage4_shutdown = service.stage4.clone();
    let local_owner = {
        let (service, owner_token) = (service.clone(), own_token.clone());
        let store_dir = config.store_dir.clone();
        async move {
            if let Some((bound, identity)) = local_owner {
                let serving = service.desktop_listener();
                if let Err(error) =
                    super::local_owner_server::serve(service, identity, owner_token, bound).await
                {
                    eprintln!("[agent] desktop identity is off: local owner listener: {error}");
                }
                serving.store(false, std::sync::atomic::Ordering::SeqCst);
                super::local_owner_server::remove_address(&store_dir);
            }
            std::future::pending::<()>().await
        }
    };
    tokio::pin!(local_owner);
    let serving = listeners.serve(service.clone(), expected_token, own_token, stopping.clone());
    tokio::pin!(serving);
    #[cfg(target_os = "macos")]
    let (update_task, update_rx) = {
        let (drain, update_rx) = tokio::sync::mpsc::channel(1);
        let update_task = service.updater.clone().map(|updater| {
            tokio::spawn(updater.drive(service.health_activity().clone(), drain, stopping.clone()))
        });
        (update_task, update_rx)
    };
    #[cfg(target_os = "macos")]
    let mut update_rx = update_rx;
    let update_request = async {
        #[cfg(target_os = "macos")]
        if let Some(drain) = update_rx.recv().await {
            return drain;
        }
        std::future::pending().await
    };
    let mut update = None;
    let shutdown_signal = task_shutdown_signal();
    tokio::pin!(shutdown_signal);
    let served = tokio::select! {
        result = &mut serving => result.map_err(|e| e.to_string()),
        () = &mut local_owner => unreachable!("the local owner listener never ends the agent"),
        result = &mut shutdown_signal => result,
        () = &mut phone_server => unreachable!("phone monitor runs until server stops"),
        () = &mut keep_awake => unreachable!("keep-awake monitor runs until server stops"),
        drain = update_request => { update = Some(drain); Ok(()) },
    };
    #[cfg(not(target_os = "macos"))]
    let _: Option<()> = update;
    #[cfg(target_os = "macos")]
    if let Some(task) = update_task {
        task.abort();
    }
    let updating = update.is_some();
    let shutdown = async move {
        reaper.abort();
        stopping.cancel();
        #[cfg(target_os = "macos")]
        preview.shutdown().await;
        #[cfg(all(target_os = "macos", feature = "stt"))]
        if let Some(task) = dictation_task {
            task.abort();
        }
        #[cfg(target_os = "macos")]
        let logs_stopped = match terminal_logs {
            Some(logs) => logs.await,
            None => Ok(()),
        };
        #[cfg(target_os = "macos")]
        if let Some(stage4) = stage4_shutdown {
            stage4.shutdown_work().await;
        } else if let Some(work) = stage4_host.and_then(|host| host.work()) {
            work.shutdown().await;
        }
        let retry = task_retry.await;
        let maintained = maintenance.await;
        terminals.shutdown_terminals(updating);
        let acp_drained = shutdown_chats.shutdown_acp().await;
        if let Some(tasks) = awake_service_for_shutdown.task_host() {
            #[cfg(target_os = "macos")]
            if updating {
                tasks.require_update_drain();
            }
            tasks.shutdown().await?;
        }
        #[cfg(target_os = "macos")]
        super::agent_logs::flush_errors().await;
        retry??;
        maintained??;
        #[cfg(target_os = "macos")]
        logs_stopped?;
        acp_drained?;
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    };
    #[cfg(target_os = "macos")]
    if let Some(drain) = update {
        let drained = tokio::select! {
            result = drain.shutdown(shutdown) => result?,
            result = &mut serving => { result?; return Err("agent listener stopped during update".into()); }
            () = &mut local_owner => unreachable!("the local owner listener never ends the agent"),
        };
        served?;
        return drained.activate(shutdown_signal).await.map_err(Into::into);
    } else {
        shutdown.await?;
    }
    #[cfg(not(target_os = "macos"))]
    shutdown.await?;
    served?;

    Ok(())
}

#[cfg(target_os = "macos")]
async fn serve_repair_only(
    config: AgentServerConfig,
    expected_token: Arc<String>,
    own_token: Arc<String>,
    listeners: listeners::TcpListeners,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let mut service = GitTermAgentService::new(config.agent_name).with_health(&config.store_dir);
    service.repair_only = true;
    service.updater =
        super::update::driver::UpdateDriver::new(config.store_dir.clone(), false).await?;
    let (drain, mut requested) = tokio::sync::mpsc::channel(1);
    let stopping = tokio_util::sync::CancellationToken::new();
    let _stop_update = stopping.clone().drop_guard();
    let _driver = service.updater.clone().map(|updater| {
        tokio::spawn(updater.drive(service.health_activity().clone(), drain, stopping.clone()))
    });
    let owner_proof = async {
        let serve = async {
            let binding = super::device_identity::platform_binding()
                .ok_or("repair requires the Mac's local-owner binding")?;
            let identity = super::device_identity::DesktopIdentity::new(&config.store_dir, binding);
            let bound = super::local_owner_server::bind(&config.store_dir).await?;
            super::local_owner_server::serve(service.clone(), identity, own_token.clone(), bound)
                .await?;
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        };
        if let Err(error) = serve.await {
            eprintln!("[agent update] local-owner repair listener: {error}");
        }
        std::future::pending::<Result<(), Box<dyn Error + Send + Sync>>>().await
    };
    let readonly = listeners.serve(
        service.clone(),
        expected_token,
        own_token.clone(),
        stopping.clone(),
    );
    let shutdown_signal = task_shutdown_signal();
    tokio::pin!(shutdown_signal);
    tokio::select! {
        result = readonly => result.map_err(Into::into),
        result = owner_proof => result,
        result = &mut shutdown_signal => result.map_err(Into::into),
        Some(drain) = requested.recv() => {
            stopping.cancel();
            drain.activate(shutdown_signal).await.map_err(Into::into)
        },
    }
}

/// The Stage 4 services for the local-owner listener. Their stores load
/// lazily; a failure here leaves the services off and is logged.
#[cfg(target_os = "macos")]
fn start_stage4_services(
    host: Arc<super::stage4::host::Stage4Host>,
    store_dir: &std::path::Path,
    identity: Arc<super::device_identity::DesktopIdentity>,
    catalog: super::workspace_catalog::CatalogWriter,
    tasks: super::stage4::rpc::TaskOwner,
) -> Option<Arc<super::stage4::rpc::Stage4Services>> {
    let presentation = match super::stage4::presentation::PresentationStore::open(store_dir) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            eprintln!("[stage4] device presentation is off: {error}");
            return None;
        }
    };
    let default_gpui_root = std::env::var_os("GITTERM_GPUI_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".config/gitterm-gpui")));
    super::stage4::rpc::Stage4Services::new(
        host,
        presentation,
        Some(identity),
        catalog,
        default_gpui_root,
        Some(tasks),
    )
    .inspect_err(|error| eprintln!("[stage4] services are off: {error}"))
    .ok()
}

async fn task_shutdown_signal() -> Result<(), String> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|e| format!("install agent shutdown handler: {e}"))?;
        tokio::select! { result = tokio::signal::ctrl_c() => result.map_err(|e| e.to_string()), _ = term.recv() => Ok(()) }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.map_err(|e| e.to_string())
    }
}

pub(super) async fn serve_bound(
    service: GitTermAgentService,
    expected: Arc<String>,
    own: Arc<String>,
    listener: tokio::net::TcpListener,
) -> Result<(), tonic::transport::Error> {
    bearer_router(service, expected, own)
        .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
        .await
}

#[derive(Clone)]
struct LegacyContentOwner;

#[allow(clippy::result_large_err)] // Tonic interceptors return Status by value.
fn bearer_router(
    service: GitTermAgentService,
    expected: Arc<String>,
    own: Arc<String>,
) -> tonic::transport::server::Router {
    #[cfg(target_os = "macos")]
    let catalog = service
        .catalog
        .clone()
        .map(super::protocol::v6::workspace_catalog_server::WorkspaceCatalogServer::new);
    #[cfg(target_os = "macos")]
    let repo = service.repo_service().map(|repo| {
        let token = expected.clone();
        super::protocol::v6::repo_server::RepoServer::with_interceptor(
            repo,
            move |request: Request<()>| {
                if is_authorized_metadata(request.metadata(), &token) {
                    Ok(request)
                } else {
                    Err(Status::unauthenticated(
                        "missing or invalid desktop bearer token",
                    ))
                }
            },
        )
    });
    #[cfg(target_os = "macos")]
    let marks = service.stage4();
    #[cfg(target_os = "macos")]
    let attention_token = expected.clone();
    // When both bearer credentials are identical, only the proven
    // owner listener can distinguish a local owner from a shared client.
    let distinct_legacy_owner = expected != own;
    let bearer = move |mut request: Request<()>| {
        if request
            .metadata()
            .contains_key(gitterm_core::remote::metadata::CONNECTION)
        {
            return Err(Status::permission_denied(
                "connection relay requires the local owner listener",
            ));
        }
        let legacy_owner = request
            .remote_addr()
            .is_some_and(|address| address.ip().is_loopback())
            && is_authorized_metadata(request.metadata(), &own);
        if legacy_owner && distinct_legacy_owner {
            request.extensions_mut().insert(LegacyContentOwner);
        }
        if legacy_owner || is_authorized_metadata(request.metadata(), &expected) {
            Ok(request)
        } else {
            Err(Status::unauthenticated("missing or invalid bearer token"))
        }
    };
    #[cfg(target_os = "macos")]
    let find = service.find_service(true).map(|find| {
        let interceptor = bearer.clone();
        super::protocol::v6::find_server::FindServer::with_interceptor(find, interceptor)
    });
    #[cfg(target_os = "macos")]
    let attention = service.attention_service(true).map(|attention| {
        super::protocol::v6::attention_server::AttentionServer::with_interceptor(
            attention,
            move |request: Request<()>| {
                if request
                    .metadata()
                    .contains_key(gitterm_core::remote::metadata::CONNECTION)
                {
                    return Err(Status::permission_denied(
                        "connection relay requires the local owner listener",
                    ));
                }
                if is_authorized_metadata(request.metadata(), &attention_token) {
                    Ok(request)
                } else {
                    Err(Status::unauthenticated(
                        "missing or invalid desktop bearer token",
                    ))
                }
            },
        )
    });
    let health = service
        .health_service(None, distinct_legacy_owner)
        .map(|health| {
            super::protocol::v6::lifecycle_server::LifecycleServer::with_interceptor(
                health,
                bearer.clone(),
            )
        });
    #[cfg(target_os = "macos")]
    let artifacts = service
        .artifact_service(distinct_legacy_owner)
        .map(|artifacts| {
            let server = super::protocol::v6::artifacts_server::ArtifactsServer::new(artifacts)
                .max_decoding_message_size(artifacts::MESSAGE_LIMIT);
            tonic::service::interceptor::InterceptedService::new(server, bearer.clone())
        });
    #[cfg(target_os = "macos")]
    let logs = service
        .terminal_log_service(distinct_legacy_owner)
        .map(|logs| {
            super::protocol::v6::terminal_logs_server::TerminalLogsServer::with_interceptor(
                logs,
                bearer.clone(),
            )
        });
    let authenticated_service = GitTermAgentServer::with_interceptor(service, bearer.clone());
    let mut server = Server::builder()
        .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
        .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT));
    let router = server
        .add_service(authenticated_service)
        .add_optional_service(health);
    #[cfg(all(target_os = "macos", feature = "stt"))]
    let router = router.add_service(
        super::protocol::v6::dictation_server::DictationServer::with_interceptor(
            super::dictation::Rpc(None),
            super::dictation::reject_shared,
        ),
    );
    #[cfg(target_os = "macos")]
    let router = router
        .add_optional_service(artifacts)
        .add_optional_service(logs)
        .add_optional_service(catalog)
        .add_optional_service(repo)
        .add_optional_service(find)
        .add_optional_service(attention);
    #[cfg(target_os = "macos")]
    let router = router.add_optional_service(marks.map(|services| {
        super::protocol::v6::review_marks_server::ReviewMarksServer::with_interceptor(
            super::stage4::review_marks_rpc::ReviewMarksRpc {
                services,
                shared: true,
            },
            bearer,
        )
    }));
    router
}

fn has_workspace_capability(metadata: &MetadataMap) -> bool {
    use gitterm_core::remote::catalog::{CAPABILITY, REQUEST_CAPABILITY};
    metadata
        .get(REQUEST_CAPABILITY)
        .and_then(|value| value.to_str().ok())
        == Some(CAPABILITY)
}

pub fn is_authorized_metadata(metadata: &MetadataMap, expected_token: &str) -> bool {
    let Some(value) = metadata.get(gitterm_core::remote::metadata::AUTHORIZATION) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return false;
    };
    !expected_token.is_empty() && token == expected_token
}

#[cfg(test)]
pub(super) mod tests {
    #[cfg(target_os = "macos")]
    mod codex_runs;

    use super::super::protocol::v6::git_term_agent_client::GitTermAgentClient;
    use super::*;

    pub(in crate::agentd) fn catalog_capable<T>(value: T) -> Request<T> {
        use gitterm_core::remote::catalog::{CAPABILITY, REQUEST_CAPABILITY};
        let mut request = Request::new(value);
        request
            .metadata_mut()
            .insert(REQUEST_CAPABILITY, CAPABILITY.parse().unwrap());
        request
    }

    pub(in crate::agentd) async fn workspace_test_service(
        service: GitTermAgentService,
        source: &Path,
    ) -> GitTermAgentService {
        let service = service.with_workspace_config_root(source.into());
        #[cfg(target_os = "macos")]
        let service = {
            use crate::agentd::workspace_catalog::{import::ImportPaths, initialize, Activation};
            let source = source.canonicalize().unwrap();
            let root = source.join(format!("catalog-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let document = match std::fs::read(source.join("workspaces.json")) {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    serde_json::json!({"active_workspace": 0, "workspaces": []})
                        .as_object()
                        .unwrap()
                        .clone()
                }
                Err(error) => panic!("Read fixture workspaces: {error}"),
            };
            initialize(
                &root,
                Activation {
                    source: source.clone(),
                    source_identity: None,
                    backup: None,
                    source_file: None,
                    replaces: None,
                },
                document,
            )
            .unwrap();
            let catalog = CatalogService::start(
                ImportPaths {
                    agent: root.clone(),
                    source,
                    legacy_live_record: root.join("fixture-activation"),
                    backups: root.join("fixture-backups"),
                },
                Arc::new("fixture-catalog-owner".into()),
                Arc::new("fixture-shared".into()),
                None,
            )
            .await
            .unwrap();
            if let Some((local, _)) = &service.local {
                local.install_workspace_catalog(catalog.writer());
            }
            GitTermAgentService {
                catalog: Some(catalog),
                ..service
            }
        };
        service
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn workspace_rpcs_do_not_fall_back_to_a_legacy_file_when_the_catalog_is_missing() {
        let source = tempfile::tempdir().unwrap();
        write_saved_claude(source.path(), &[], vec![]);
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(source.path().into());
        for error in [
            service.host_workspaces().unwrap_err(),
            service.local_workspaces().unwrap_err(),
            service
                .saved_claude_start(source.path(), "old-session")
                .map(drop)
                .unwrap_err(),
        ] {
            assert_eq!(error.code(), tonic::Code::Unavailable);
            assert_eq!(error.message(), "workspace catalog unavailable");
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn workspace_requests_require_activation_then_the_catalog_capability() {
        use crate::agentd::workspace_catalog::{import::ImportPaths, initialize, Activation};
        use gitterm_core::remote::{catalog, client::rpc_failed};

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let source = root.join("source");
        let inactive = root.join("inactive");
        let active = root.join("active");
        for path in [&source, &inactive, &active] {
            std::fs::create_dir(path).unwrap();
        }
        let catalog_service = |agent| {
            CatalogService::start(
                ImportPaths {
                    agent,
                    source: source.clone(),
                    legacy_live_record: root.join("legacy-record"),
                    backups: root.join("backups"),
                },
                Arc::new("fixture-owner".into()),
                Arc::new("fixture-shared".into()),
                None,
            )
        };
        let request = || {
            Request::new(ListSessionsRequest {
                workspace_id: "saved-workspace".into(),
            })
        };
        let mut service = GitTermAgentService::new("fixture".into());
        service.catalog = Some(catalog_service(inactive).await.unwrap());
        let error = service.list_sessions(request()).await.unwrap_err();
        assert_eq!(error.details(), catalog::INACTIVE_STATUS.as_bytes());
        assert!(rpc_failed("list sessions", error).is_catalog_inactive());

        initialize(
            &active,
            Activation {
                source: source.clone(),
                source_identity: None,
                backup: None,
                source_file: None,
                replaces: None,
            },
            serde_json::json!({"active_workspace": 0, "workspaces": []})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
        service.catalog = Some(catalog_service(active).await.unwrap());
        let error = service.list_sessions(request()).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(error.message().contains("Update GitTerm"));
        let mut current = request();
        current.metadata_mut().insert(
            catalog::REQUEST_CAPABILITY,
            catalog::CAPABILITY.parse().unwrap(),
        );
        assert!(service
            .list_sessions(current)
            .await
            .unwrap()
            .into_inner()
            .sessions
            .is_empty());
    }
    use tokio_stream::wrappers::TcpListenerStream;

    fn workspace_fixture(root: &Path, entries: &[serde_json::Value]) {
        let file = gitterm_core::workspace_config::WorkspacesFile::<String> {
            workspaces: entries
                .iter()
                .map(|entry| {
                    let mut workspace = serde_json::json!({
                        "name":"fixture", "abbrev":"fx", "dir":root, "color":"Blue", "tabs":[],
                        "repos":[root], "run_chats_in_agent":true
                    });
                    workspace
                        .as_object_mut()
                        .unwrap()
                        .extend(entry.as_object().unwrap().clone());
                    serde_json::from_value(workspace).unwrap()
                })
                .collect(),
            ..Default::default()
        };
        std::fs::write(
            root.join("workspaces.json"),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn stage6_terminal_browser_integration_requires_local_owner() {
        let service = GitTermAgentService::new("fixture".into());
        let status = service
            .start_session(Request::new(StartSessionRequest {
                placement: None,
                terminal_uid: "pty-fixture".into(),
                local_browser: true,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn saved_codex_checks_each_launch_and_returns_read_only_history_when_blocked() {
        use gitterm_core::remote::launch::{ICED_PROBE_ERROR_NOTICE, ICED_RUNNING_NOTICE};
        use gitterm_core::state_lock::{StateLock, LOCK_FILE};

        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let transcripts = root.join(".codex/sessions/2026/12/13");
        std::fs::create_dir_all(&transcripts).unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let transcript = transcripts.join(format!("rollout-2026-12-13T10-00-00-{id}.jsonl"));
        let meta = serde_json::json!({
            "type": "session_meta", "payload": {"id": id, "cwd": root, "source": "cli"},
        });
        let line = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"A saved Codex message"}]}}"#;
        std::fs::write(transcript, format!("{meta}\n{line}\n")).unwrap();

        let manager = SessionManager::default();
        let request = |terminal_uid: &str| StartSessionRequest {
            placement: None,
            workspace_id: "ws".into(),
            cwd: root.to_string_lossy().into_owned(),
            kind: "codex".into(),
            command: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
            cols: 80,
            rows: 24,
            terminal_uid: terminal_uid.into(),
            adopt_codex_session_id: Some(id.into()),
            ..Default::default()
        };
        let start = |terminal_uid| {
            start_terminal_request(
                &manager,
                request(terminal_uid),
                false,
                Some(root),
                None,
                |_, _| Ok(None),
                || StateLock::try_acquire(root, LOCK_FILE).map_err(|error| error.to_string()),
            )
            .unwrap()
        };
        let adopted = start("first");
        assert_eq!(adopted.session_id, "term-first");
        assert!(adopted.read_only.is_none());

        let running_iced = StateLock::acquire(root).unwrap();
        let blocked = start("second");
        drop(running_iced);
        assert!(blocked.session_id.is_empty());
        let blocked = blocked.read_only.unwrap();
        assert_eq!(blocked.notice, ICED_RUNNING_NOTICE);
        assert_eq!(blocked.history[0].text, "A saved Codex message");
        assert_eq!(manager.list_sessions("ws").len(), 1);
        assert_eq!(start("second").session_id, "term-second");

        let error = start_terminal_request(
            &manager,
            request("third"),
            false,
            Some(root),
            None,
            |_, _| Ok(None),
            || Err::<Option<StateLock>, _>("fixture probe error".into()),
        )
        .unwrap();
        assert!(error.session_id.is_empty());
        let read_only = error.read_only.unwrap();
        assert_eq!(read_only.notice, ICED_PROBE_ERROR_NOTICE);
        assert_eq!(read_only.history, blocked.history);
        assert_eq!(manager.list_sessions("ws").len(), 2);
    }

    #[tokio::test]
    async fn list_chats_retired_update_required() {
        let service = GitTermAgentService::new("Fixture".into());
        let status = service
            .list_chats(Request::new(ListChatsRequest {}))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            status.message(),
            "Update GitTerm to search this host's chats"
        );
        assert_eq!(status.details(), b"update_required");
    }

    #[tokio::test]
    async fn p3_contract_rpcs_are_unimplemented_and_ownership_is_off() {
        let service = GitTermAgentService::new("fixture".into());
        assert_eq!(
            service
                .task_control(Request::new(
                    super::super::protocol::v6::TaskControlRequest::default()
                ))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
        assert_eq!(
            service
                .host_action(Request::new(
                    super::super::protocol::v6::HostActionRequest::default()
                ))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
        let result = service
            .watch_tasks(Request::new(
                super::super::protocol::v6::WatchTasksRequest::default(),
            ))
            .await;
        assert!(matches!(result, Err(status) if status.code() == tonic::Code::Unimplemented));
        let handshake = service
            .handshake(Request::new(HandshakeRequest {
                protocol_version: PROTOCOL_VERSION,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!handshake.owns_tasks);
        assert!(!handshake.capabilities.iter().any(|c| c == "task_host"));
    }

    #[tokio::test]
    async fn list_workspaces_exposes_local_rows_regardless_of_legacy_flag() {
        let root = tempfile::tempdir().unwrap();
        workspace_fixture(
            root.path(),
            &[
                serde_json::json!({}),
                serde_json::json!({"name":"disabled", "run_chats_in_agent":false}),
                serde_json::json!({"name":"malformed", "run_chats_in_agent":"old"}),
                serde_json::json!({"name":"missing", "run_chats_in_agent":null}),
                serde_json::json!({"name":"remote", "location":{"kind":"remote_agent", "remote_id":"elsewhere", "workspace_id":"/remote", "root":"/remote"}}),
                serde_json::json!({"name":"local", "location":{"kind":"local", "root":root.path()}}),
            ],
        );
        let path = root.path().join("workspaces.json");
        let before = std::fs::read(&path).unwrap();
        let service =
            workspace_test_service(GitTermAgentService::new("fixture".into()), root.path()).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = service.clone();
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(GitTermAgentServer::new(served))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let backend = gitterm_core::remote::client::RemoteAgentBackend::new(
            gitterm_core::remote::client::RemoteAgentClientConfig {
                remote_id: "fixture".into(),
                name: "fixture".into(),
                endpoint: format!("http://{addr}"),
                token_ref: "fixture".into(),
            },
            |_| Ok("fixture-token".into()),
            "fixture",
        );
        let handshake = backend.handshake().await.unwrap();
        assert_eq!(handshake.protocol_version, 1);
        assert!(handshake.capabilities.iter().any(|cap| cap == "workspaces"));
        let workspaces = backend.list_workspaces().await.unwrap();
        server.abort();
        assert_eq!(
            workspaces
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            ["fixture", "disabled", "malformed", "missing", "local"]
        );
        assert!(workspaces.iter().all(|workspace| workspace.agent_enabled));
        assert_eq!(workspaces[0].color, "Blue");
        assert_eq!(workspaces[0].repos, [root.path().to_string_lossy()]);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::write(&path, b"invalid").unwrap();
        #[cfg(not(target_os = "macos"))]
        assert!(service.host_workspaces().is_err());
        #[cfg(target_os = "macos")]
        assert_eq!(service.host_workspaces().unwrap().len(), workspaces.len());
        std::fs::remove_file(path).unwrap();
        #[cfg(not(target_os = "macos"))]
        assert!(service.host_workspaces().unwrap().is_empty());
        #[cfg(target_os = "macos")]
        assert_eq!(service.host_workspaces().unwrap().len(), workspaces.len());
    }

    #[tokio::test]
    async fn local_link_requires_own_token_and_refuses_second_stream() {
        use super::super::protocol::v6::{task_host_request, TaskHostHello, TaskHostRequest};
        let root = tempfile::tempdir().unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_local_host(root.path(), "own-token".into())
            .unwrap();
        let service = workspace_test_service(service, root.path()).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(GitTermAgentServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = GitTermAgentClient::new(channel);
        let hello = TaskHostRequest {
            message: Some(task_host_request::Message::Hello(TaskHostHello {
                ..Default::default()
            })),
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(hello.clone()).unwrap();
        let denied = client
            .task_host_link(Request::new(
                tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
            ))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(hello.clone()).unwrap();
        let mut request = Request::new(tokio_stream::wrappers::UnboundedReceiverStream::new(rx));
        request
            .metadata_mut()
            .insert("authorization", "Bearer own-token".parse().unwrap());
        let stream = client.task_host_link(request).await.unwrap().into_inner();
        let (other_tx, other_rx) = tokio::sync::mpsc::unbounded_channel();
        other_tx.send(hello).unwrap();
        let mut request = Request::new(tokio_stream::wrappers::UnboundedReceiverStream::new(
            other_rx,
        ));
        request
            .metadata_mut()
            .insert("authorization", "Bearer own-token".parse().unwrap());
        assert_eq!(
            client.task_host_link(request).await.unwrap_err().message(),
            "another GitTerm app is linked"
        );
        // A loopback connection carrying a remote/shared credential cannot enable tools.
        let start = serde_json::json!({"cwd":root.path(),"workspace":"fixture","session_uid":"uid","gitterm_tools":true,"persist":true,"permission_mode":"default","chrome":false});
        let mut request = catalog_capable(tokio_stream::once(ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::StartJson(
                start.to_string(),
            )),
        }));
        request
            .metadata_mut()
            .insert("authorization", "Bearer remote-token".parse().unwrap());
        assert_eq!(
            client.claude_chat(request).await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        drop(tx);
        drop(stream);
        drop(other_tx);
        server.abort();
    }

    #[tokio::test]
    async fn own_token_alone_does_not_make_a_remote_peer_local() {
        let root = tempfile::tempdir().unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_local_host(root.path(), "own-token".into())
            .unwrap();
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("authorization", "Bearer own-token".parse().unwrap());
        assert!(!service.is_local(&request));
        for (peer, expected) in [("100.64.0.2:1234", false), ("127.0.0.1:1234", true)] {
            request
                .extensions_mut()
                .insert(tonic::transport::server::TcpConnectInfo {
                    local_addr: None,
                    remote_addr: Some(peer.parse().unwrap()),
                });
            assert_eq!(service.is_local(&request), expected);
        }
    }

    #[tokio::test]
    async fn preview_agent_refuses_acp_rpcs_from_its_local_owner() {
        use super::super::protocol::v6::git_term_agent_server::GitTermAgent as _;

        let root = tempfile::tempdir().unwrap();
        let mut service = GitTermAgentService::new("fixture".into())
            .with_local_host(root.path(), "own-token".into())
            .unwrap();
        let local_stop = || {
            let mut request = Request::new(super::super::protocol::v6::StopAcpChatRequest {
                session_uid: "10000000-0000-4000-8000-000000000001".into(),
                close_tab: false,
            });
            request
                .metadata_mut()
                .insert("authorization", "Bearer own-token".parse().unwrap());
            request
                .extensions_mut()
                .insert(tonic::transport::server::TcpConnectInfo {
                    local_addr: None,
                    remote_addr: Some("127.0.0.1:1234".parse().unwrap()),
                });
            request
        };
        let before = service.stop_acp_chat(local_stop()).await;
        assert!(
            !matches!(&before, Err(status) if status.message().contains("Preview")),
            "{before:?}"
        );
        service.preview_session = Some(PreviewSession {
            caller: "preview".into(),
            workspace_uid: "workspace".into(),
            workspaces: Arc::from([]),
        });
        let status = service.stop_acp_chat(local_stop()).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        assert_eq!(status.message(), "a Preview agent does not host ACP chats");
        assert!(service.refuse_acp_in_preview().is_err());
    }

    #[test]
    fn auth_rejects_missing_header() {
        let metadata = MetadataMap::new();
        assert!(!is_authorized_metadata(&metadata, "secret"));
    }

    #[test]
    fn auth_rejects_wrong_scheme() {
        let mut metadata = MetadataMap::new();
        metadata.insert("authorization", "Token secret".parse().unwrap());
        assert!(!is_authorized_metadata(&metadata, "secret"));
    }

    #[test]
    fn auth_rejects_wrong_token() {
        let mut metadata = MetadataMap::new();
        metadata.insert("authorization", "Bearer wrong".parse().unwrap());
        assert!(!is_authorized_metadata(&metadata, "secret"));
    }

    #[test]
    fn auth_accepts_bearer_token() {
        let mut metadata = MetadataMap::new();
        metadata.insert("authorization", "Bearer secret".parse().unwrap());
        assert!(is_authorized_metadata(&metadata, "secret"));
    }

    #[test]
    fn grpc_service_namespace_is_isolated_from_v5() {
        type Server = GitTermAgentServer<GitTermAgentService>;
        assert_eq!(
            <Server as tonic::server::NamedService>::NAME,
            "gitterm.agent.v6.GitTermAgent"
        );
        assert_ne!(
            <Server as tonic::server::NamedService>::NAME,
            "gitterm.agent.v5.GitTermAgent"
        );
    }

    #[tokio::test]
    async fn idle_health_never_enumerates() {
        use super::super::protocol::v6::{
            lifecycle_server::Lifecycle, AgentActivity, WatchHealthRequest,
        };
        use futures_util::{FutureExt, StreamExt};
        use gitterm_core::tasks::{
            Delegation, DelegationChild, DelegationKind, DelegationParent, DelegationStatus,
            NewDelegation, TaskStoreDocument,
        };
        use std::{sync::atomic::Ordering, time::Duration};

        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let delegations = (0..3_000)
            .map(|_| {
                let mut record = Delegation::new_requested(
                    NewDelegation {
                        kind: DelegationKind::Consult,
                        parent: DelegationParent {
                            session_uid: "fixture-parent".into(),
                            chat_session_id: None,
                            workspace: "Fixture".into(),
                            cwd: desktop.path().to_path_buf(),
                        },
                        child: DelegationChild::CodexConsult {
                            thread_id: None,
                            model: None,
                        },
                        brief: "Historical fixture consult".into(),
                        target: None,
                        previous: None,
                        options: Default::default(),
                    },
                    "2026-12-25T00:00:00Z",
                );
                record.status = DelegationStatus::Cancelled;
                record
            })
            .collect();
        let document = TaskStoreDocument {
            delegations,
            ..Default::default()
        };
        std::fs::write(
            desktop.path().join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();

        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(desktop.path().into())
            .with_health(agent.path())
            .with_local_host(agent.path(), "fixture-owner".into())
            .unwrap()
            .with_task_host(agent.path())
            .unwrap();
        let task_host = service.task_host().expect("isolated task owner");
        // The current retention cap is 1,000. Seed after load to stress a
        // larger registry without loosening the production cap.
        service
            .local
            .as_ref()
            .unwrap()
            .0
            .seed_closed_health_fixture(5_000);
        assert_eq!(
            gitterm_core::tasks::TaskStore::load(agent.path().join("tasks.json"))
                .unwrap()
                .delegations()
                .len(),
            3_000
        );
        let listed = service
            .list_claude_chats(Request::new(ListClaudeChatsRequest {}))
            .await
            .unwrap();
        assert_eq!(listed.into_inner().closed_session_uids.len(), 5_000);
        service
            .handshake(Request::new(HandshakeRequest::default()))
            .await
            .unwrap();
        assert_eq!(service.claude_chats.enumeration_count(), 1);
        gitterm_core::remote::phone::claude_chats::ClaudeChatRegistry::list(&service.claude_chats);
        let chat_enumerations = service.claude_chats.enumeration_count();
        assert_eq!(chat_enumerations, 2);
        let enumerators = [
            &task_host.activity_enumerations,
            &service.closed_chat_enumerations,
        ];
        for counter in enumerators {
            assert_eq!(counter.swap(0, Ordering::Relaxed), 1);
        }

        // Advance only Watch's clock. The unrelated task-host background
        // services run on the fixture's outer runtime.
        let watcher = service.clone();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap()
                .block_on(async move {
                    let endpoint = "127.0.0.1:0".parse().unwrap();
                    let mut request = Request::new(WatchHealthRequest {});
                    request.extensions_mut().insert(
                        super::super::local_owner_server::LocalOwnerConnection {
                            peer: endpoint,
                            #[cfg(target_os = "macos")]
                            stores: Arc::default(),
                        },
                    );
                    let service_watch = watcher.health_service(Some(endpoint), false).unwrap();
                    let mut watch = service_watch.watch(request).await.unwrap().into_inner();
                    assert_eq!(
                        watch.next().await.unwrap().unwrap().activity,
                        Some(AgentActivity::default())
                    );
                    for _ in 0..600 {
                        assert!(watch.next().now_or_never().is_none());
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                });
        })
        .join()
        .unwrap();
        assert_eq!(service.claude_chats.enumeration_count(), chat_enumerations);
        for counter in enumerators {
            assert_eq!(counter.load(Ordering::Relaxed), 0);
        }
        task_host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn with_health_counts_chat_until_process_exit() {
        let dir = tempfile::tempdir().unwrap();
        let (service, spawned) = fake_chat_service();
        let service = service.with_health(dir.path());
        let config =
            claude_chat_start_config(&start_json(dir.path().to_str().unwrap()).to_string())
                .unwrap();
        let mut attachment = service.claude_chats.start_or_attach(config, None);
        assert_eq!(service.health_activity().current().chats_busy, 0);
        attachment
            .chat
            .send(HarnessCommand::SendUserMessage("fixture".into()))
            .unwrap();
        assert_eq!(service.health_activity().current().chats_busy, 1);

        let events = spawned.lock().unwrap()[0].0.clone();
        events
            .send(HarnessEvent::ProcessExited { code: Some(1) })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !attachment.live.recv().await.unwrap().exited {}
        })
        .await
        .unwrap();
        assert_eq!(service.health_activity().current().chats_busy, 0);
    }

    #[tokio::test]
    async fn handshake_returns_agent_capabilities() {
        let service = GitTermAgentService::new("test-agent".to_string());
        let response = service
            .handshake(Request::new(HandshakeRequest {
                client_name: "test-client".to_string(),
                client_version: "0.0.0".to_string(),
                protocol_version: PROTOCOL_VERSION,
            }))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(response.agent_name, "test-agent");
        assert_eq!(response.protocol_version, PROTOCOL_VERSION);
        assert!(response.capabilities.contains(&"handshake".to_string()));
        assert!(response.capabilities.contains(&"local_host".to_string()));
        assert_eq!(
            response.home_dir,
            dirs::home_dir().unwrap().to_string_lossy().to_string()
        );
    }

    #[tokio::test]
    async fn handshake_rejects_newer_client_protocol() {
        let service = GitTermAgentService::new("test-agent".to_string());
        let status = service
            .handshake(Request::new(HandshakeRequest {
                client_name: "test-client".to_string(),
                client_version: "0.0.0".to_string(),
                protocol_version: PROTOCOL_VERSION + 1,
            }))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn list_dir_returns_sorted_filtered_entries() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("z-dir")).unwrap();
        std::fs::create_dir(root.path().join("a-dir")).unwrap();
        std::fs::create_dir(root.path().join("node_modules")).unwrap();
        std::fs::create_dir(root.path().join("target")).unwrap();
        std::fs::write(root.path().join("b.txt"), "b").unwrap();
        std::fs::write(root.path().join("a.txt"), "a").unwrap();
        std::fs::write(root.path().join(".hidden"), "hidden").unwrap();

        let service = GitTermAgentService::new("test-agent".to_string());
        let response = service
            .list_dir(Request::new(ListDirRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
                current_dir: root.path().to_string_lossy().to_string(),
                show_hidden: false,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        let entries: Vec<(String, bool)> = response
            .entries
            .into_iter()
            .map(|entry| (entry.name, entry.is_dir))
            .collect();
        assert_eq!(
            entries,
            vec![
                ("a-dir".to_string(), true),
                ("z-dir".to_string(), true),
                ("a.txt".to_string(), false),
                ("b.txt".to_string(), false),
            ]
        );
    }

    #[tokio::test]
    async fn list_dir_marks_git_repos() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("repo").join(".git")).unwrap();
        // Linked worktrees and submodules carry a `.git` file, not a dir.
        std::fs::create_dir(root.path().join("worktree")).unwrap();
        std::fs::write(
            root.path().join("worktree").join(".git"),
            "gitdir: /elsewhere",
        )
        .unwrap();
        std::fs::create_dir(root.path().join("plain")).unwrap();
        std::fs::write(root.path().join("file.txt"), "f").unwrap();

        let service = GitTermAgentService::new("test-agent".to_string());
        let response = service
            .list_dir(Request::new(ListDirRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
                current_dir: root.path().to_string_lossy().to_string(),
                show_hidden: false,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        let marks: Vec<(String, bool)> = response
            .entries
            .into_iter()
            .map(|entry| (entry.name, entry.is_git_repo))
            .collect();
        assert_eq!(
            marks,
            vec![
                ("plain".to_string(), false),
                ("repo".to_string(), true),
                ("worktree".to_string(), true),
                ("file.txt".to_string(), false),
            ]
        );
    }

    #[tokio::test]
    async fn list_dir_rejects_paths_outside_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let service = GitTermAgentService::new("test-agent".to_string());
        let status = service
            .list_dir(Request::new(ListDirRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
                current_dir: outside.path().to_string_lossy().to_string(),
                show_hidden: false,
                ..Default::default()
            }))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn git_status_reports_changes_for_real_repo() {
        let root = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = crate::agentd::git::git_command()
                .args(args)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(root.path().join("new.txt"), "n").unwrap();

        let fixture = tempfile::tempdir().unwrap();
        workspace_fixture(
            fixture.path(),
            &[serde_json::json!({
                "name": "workspace", "dir": root.path(),
            })],
        );
        let service = workspace_test_service(
            GitTermAgentService::new("test-agent".into()),
            fixture.path(),
        )
        .await;
        let response = service
            .git_status(catalog_capable(GitStatusRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(response.is_git_repo);
        assert_eq!(response.branch_name, "main");
        assert_eq!(response.untracked.len(), 1);
        assert_eq!(response.untracked[0].path, "new.txt");
    }

    #[tokio::test]
    async fn git_status_refuses_unrelated_roots_and_discovery_past_the_grant() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let output = super::super::git::git_command()
            .args(["init", "-q"])
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        let granted = repo.path().join("nested");
        std::fs::create_dir(&granted).unwrap();
        workspace_fixture(
            fixture.path(),
            &[
                serde_json::json!({"name": "Scoped", "dir": granted, "repos": []}),
                serde_json::json!({"name": "Other", "dir": repo.path(), "repos": []}),
            ],
        );
        let service = workspace_test_service(
            GitTermAgentService::new("test-agent".into()),
            fixture.path(),
        )
        .await;
        let request = |path: &Path| {
            catalog_capable(GitStatusRequest {
                workspace_id: "Scoped".into(),
                root: path.to_string_lossy().into_owned(),
            })
        };
        let outside = service.git_status(request(repo.path())).await.unwrap_err();
        assert_eq!(outside.code(), tonic::Code::PermissionDenied);
        let nested = service
            .git_status(request(&granted))
            .await
            .unwrap()
            .into_inner();
        assert!(
            !nested.is_git_repo,
            "the granted folder cannot inspect its parent repository"
        );
        #[cfg(unix)]
        {
            let escape = granted.join("another-checkout");
            std::os::unix::fs::symlink(repo.path(), &escape).unwrap();
            let error = service.git_status(request(&escape)).await.unwrap_err();
            assert_eq!(error.code(), tonic::Code::PermissionDenied);
        }
    }

    #[tokio::test]
    async fn git_status_rejects_missing_root() {
        let service = GitTermAgentService::new("test-agent".to_string());
        let status = service
            .git_status(Request::new(GitStatusRequest {
                workspace_id: "workspace".to_string(),
                root: "/definitely/not/a/real/dir".to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn read_file_streams_content_within_root() {
        use tokio_stream::StreamExt;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("hello.txt"), "hello remote").unwrap();

        let service = GitTermAgentService::new("test-agent".to_string());
        let response = service
            .read_file(Request::new(ReadFileRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
                path: root.path().join("hello.txt").to_string_lossy().to_string(),
                max_bytes: 0,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        let mut data = Vec::new();
        let mut stream = response;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.unwrap();
            assert_eq!(chunk.total_size, 12);
            assert!(!chunk.truncated);
            data.extend_from_slice(&chunk.data);
        }
        assert_eq!(data, b"hello remote");
    }

    #[tokio::test]
    async fn read_file_marks_truncation_at_max_bytes() {
        use tokio_stream::StreamExt;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("big.txt"), vec![b'x'; 1000]).unwrap();

        let service = GitTermAgentService::new("test-agent".to_string());
        let mut stream = service
            .read_file(Request::new(ReadFileRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
                path: root.path().join("big.txt").to_string_lossy().to_string(),
                max_bytes: 100,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();

        let mut data = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.unwrap();
            assert_eq!(chunk.total_size, 1000);
            truncated = chunk.truncated;
            data.extend_from_slice(&chunk.data);
        }
        assert_eq!(data.len(), 100);
        assert!(truncated);
    }

    #[tokio::test]
    async fn read_file_rejects_paths_outside_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("secret.txt");
        std::fs::write(&outside_file, "secret").unwrap();

        let service = GitTermAgentService::new("test-agent".to_string());
        let status = service
            .read_file(Request::new(ReadFileRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
                path: outside_file.to_string_lossy().to_string(),
                max_bytes: 0,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn read_file_rejects_directories() {
        let root = tempfile::tempdir().unwrap();
        let service = GitTermAgentService::new("test-agent".to_string());
        let status = service
            .read_file(Request::new(ReadFileRequest {
                workspace_id: "workspace".to_string(),
                root: root.path().to_string_lossy().to_string(),
                path: root.path().to_string_lossy().to_string(),
                max_bytes: 0,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    fn start_message(json: serde_json::Value) -> Option<ClaudeChatClientMessage> {
        Some(ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::StartJson(
                json.to_string(),
            )),
        })
    }

    pub(super) fn start_json(cwd: &str) -> serde_json::Value {
        serde_json::json!({"cwd": cwd, "model": "haiku", "permission_mode": "default",
                           "effort": null, "resume": null, "chrome": false})
    }

    /// The config of a plain `start_json` opening.
    #[allow(clippy::result_large_err)]
    fn claude_chat_config(
        first: Option<ClaudeChatClientMessage>,
    ) -> Result<ClaudeSessionConfig, Status> {
        match claude_chat_opening(first)? {
            ChatOpening::Start(config) => Ok(config),
            other => panic!("not a plain start: {other:?}"),
        }
    }

    fn attach_message(
        chat_id: &str,
        after_seq: Option<u64>,
        start: &str,
    ) -> ClaudeChatClientMessage {
        ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::Attach(
                super::super::protocol::v6::ClaudeChatAttach {
                    chat_id: chat_id.to_string(),
                    after_seq,
                    runtime_generation: None,
                    start_json: start.to_string(),
                },
            )),
        }
    }

    #[test]
    fn claude_chat_attach_openings_decode() {
        let dir = tempfile::tempdir().unwrap();
        let start = start_json(&dir.path().to_string_lossy()).to_string();
        assert!(matches!(
            claude_chat_opening(Some(attach_message("0b6c-chat_1", Some(7), ""))).unwrap(),
            ChatOpening::Attach { chat_id, after_seq: Some(7) } if chat_id == "0b6c-chat_1"
        ));
        assert!(matches!(
            claude_chat_opening(Some(attach_message("", None, &start))).unwrap(),
            ChatOpening::StartOrAttach {
                after_seq: None,
                ..
            }
        ));
        let code = |message| claude_chat_opening(Some(message)).unwrap_err().code();
        assert_eq!(
            code(attach_message("", Some(1), "")),
            tonic::Code::InvalidArgument,
            "neither a chat id nor a start"
        );
        assert_eq!(
            code(attach_message("../chat", None, "")),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            code(attach_message("", None, r#"{"cwd": "/tmp"}"#)),
            tonic::Code::InvalidArgument,
            "the start is validated like a plain one"
        );
    }

    /// A chat process the test drives (see `claude_chats` for the same
    /// fake at the registry level).
    struct FakeChatProcess(tokio::sync::mpsc::UnboundedSender<HarnessCommand>);

    impl super::super::claude_chats::ChatProcess for FakeChatProcess {
        fn send_answer(
            &self,
            command: HarnessCommand,
            _: gitterm_core::chat::runtime::CommandCorrelation,
        ) -> Result<(), String> {
            self.send(command)
        }

        fn send(&self, command: HarnessCommand) -> Result<(), String> {
            self.0.send(command).map_err(|_| "fake gone".to_string())
        }
    }

    pub(super) type FakeChat = (
        super::super::claude_chats::TestEvents,
        tokio::sync::mpsc::UnboundedReceiver<HarnessCommand>,
        ClaudeSessionConfig,
    );

    pub(super) fn fake_chat_service() -> (GitTermAgentService, Arc<std::sync::Mutex<Vec<FakeChat>>>)
    {
        let spawned: Arc<std::sync::Mutex<Vec<FakeChat>>> = Arc::default();
        let registry = {
            let spawned = spawned.clone();
            ClaudeChatRegistry::with_parts(
                ChatLimits::default(),
                Arc::new(move |config| {
                    let (event_tx, event_rx) = super::super::claude_chats::test_event_channel();
                    let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
                    spawned.lock().unwrap().push((event_tx, command_rx, config));
                    (
                        Box::new(FakeChatProcess(command_tx))
                            as Box<dyn super::super::claude_chats::ChatProcess>,
                        event_rx,
                    )
                }),
                Arc::new(std::time::SystemTime::now),
            )
        };
        let service = GitTermAgentService {
            agent_name: "test-agent".to_string(),
            health_root: None,
            #[cfg(target_os = "macos")]
            updater: None,
            #[cfg(target_os = "macos")]
            repair_only: false,
            #[cfg(target_os = "macos")]
            artifacts: None,
            #[cfg(target_os = "macos")]
            terminal_logs: None,
            #[cfg(all(target_os = "macos", feature = "stt"))]
            dictation: None,
            sessions: Arc::new(SessionManager::default()),
            claude_chats: registry,
            phone: None,
            phone_host: None,
            local: None,
            workspace_config_root: None,
            #[cfg(target_os = "macos")]
            workspace_folders: Arc::default(),
            #[cfg(target_os = "macos")]
            catalog: None,
            #[cfg(target_os = "macos")]
            repo_feeds: Arc::new(crate::agentd::repo_feed::checkout::Feeds::new()),
            #[cfg(target_os = "macos")]
            attention: Arc::default(),
            #[cfg(target_os = "macos")]
            stage4_floor: None,
            #[cfg(target_os = "macos")]
            stage4: None,
            #[cfg(target_os = "macos")]
            ranking: None,
            #[cfg(target_os = "macos")]
            find_tails: Arc::default(),
            usage_reports: Arc::default(),
            #[cfg(all(any(test, feature = "find-test-fixture"), target_os = "macos"))]
            transcript_fixture_home: None,
            task_status: Arc::default(),
            preview_session: None,
            #[cfg(target_os = "macos")]
            preview_supervisor: None,
            desktop: None,
            desktop_listener: Arc::default(),
            summary_reads: Arc::default(),
            #[cfg(test)]
            closed_chat_enumerations: Arc::default(),
        };
        (service, spawned)
    }

    /// A served agent whose Claude chats are fakes, and a client for it.
    async fn fake_chat_agent(
        local_root: Option<&Path>,
    ) -> (
        GitTermAgentClient<tonic::transport::Channel>,
        Arc<ClaudeChatRegistry>,
        Arc<std::sync::Mutex<Vec<FakeChat>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client, registry, spawned, server, _) = fake_chat_agent_and_service(local_root).await;
        (client, registry, spawned, server)
    }

    async fn fake_chat_agent_and_service(
        local_root: Option<&Path>,
    ) -> (
        GitTermAgentClient<tonic::transport::Channel>,
        Arc<ClaudeChatRegistry>,
        Arc<std::sync::Mutex<Vec<FakeChat>>>,
        tokio::task::JoinHandle<()>,
        GitTermAgentService,
    ) {
        let (mut service, spawned) = fake_chat_service();
        let registry = service.claude_chats();
        if let Some(root) = local_root {
            service = service
                .with_workspace_config_root(root.into())
                .with_local_host(root, "own-token".into())
                .unwrap();
            service = workspace_test_service(service, root).await;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = service.clone();
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(GitTermAgentServer::new(served))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        (
            GitTermAgentClient::new(channel),
            registry,
            spawned,
            server,
            service,
        )
    }

    // Tonic exposes `Status` directly as the RPC error type.
    #[allow(clippy::result_large_err)]
    async fn open_chat(
        client: &mut GitTermAgentClient<tonic::transport::Channel>,
        first: ClaudeChatClientMessage,
        token: Option<&str>,
    ) -> Result<
        (
            tokio::sync::mpsc::UnboundedSender<ClaudeChatClientMessage>,
            tonic::Streaming<ClaudeChatServerMessage>,
        ),
        Status,
    > {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(first).unwrap();
        let mut request = catalog_capable(tokio_stream::wrappers::UnboundedReceiverStream::new(rx));
        if let Some(token) = token {
            request
                .metadata_mut()
                .insert("authorization", format!("Bearer {token}").parse().unwrap());
        }
        let stream = client.claude_chat(request).await?.into_inner();
        Ok((tx, stream))
    }

    async fn next_message(
        stream: &mut tonic::Streaming<ClaudeChatServerMessage>,
    ) -> ClaudeChatServerMessage {
        tokio::time::timeout(std::time::Duration::from_secs(5), stream.message())
            .await
            .expect("timed out waiting for a chat message")
            .expect("stream failed")
            .expect("stream ended")
    }

    async fn wait_for_attached(registry: &ClaudeChatRegistry, attached: u32) {
        for _ in 0..400 {
            if registry.list().first().map(|chat| chat.attached_clients) == Some(attached) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!(
            "attached clients never reached {attached}: {:?}",
            registry.list()
        );
    }

    fn event_of(message: &ClaudeChatServerMessage) -> HarnessEvent {
        serde_json::from_str(&message.event_json).unwrap()
    }

    fn saved_claude_tab(cwd: &str, session: &str, uid: &str) -> serde_json::Value {
        serde_json::json!({
            "dir":cwd, "tab_kind":"agent", "session_uid":uid,
            "chat_session_id":session, "agent_local":true,
            "agent_config":{"backend":"claude","model":"opus","permission_mode":"auto","effort":"high"}
        })
    }

    fn write_saved_claude(root: &Path, repos: &[&Path], tabs: Vec<serde_json::Value>) {
        std::fs::write(
            root.join("workspaces.json"),
            serde_json::json!({"active_workspace":0,"workspaces":[{
                "name":"Example", "workspace_uid":"10000000-0000-4000-8000-000000000002",
                "abbrev":"E", "color":"blue", "dir":root, "repos":repos,
                "guidelines_off":true, "run_chats_in_agent":true, "tabs":tabs
            }]})
            .to_string(),
        )
        .unwrap();
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn apply_fixture_workspace_rows(service: &GitTermAgentService, source: &Path) {
        use gitterm_core::remote::catalog::{ChangedRow, Mutation, OwnerWorkspaceEdit};
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap())
                .unwrap();
        let workspaces = document["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| ChangedRow {
                workspace_uid: row["workspace_uid"].as_str().unwrap().into(),
                row: row.clone(),
            })
            .collect();
        let writer = service.catalog.as_ref().unwrap().writer();
        let snapshot = writer.snapshot().unwrap();
        writer
            .mutate(
                Some(snapshot.catalog_id.clone()),
                "fixture-owner".into(),
                uuid::Uuid::new_v4().to_string(),
                snapshot.revision,
                Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
                    opened_folder: None,
                    work_park_claim: None,
                    claims_new_chats: None,
                    workspaces,
                    closed: vec![],
                    order: None,
                    active_workspace: None,
                    repos: None,
                    collapsed_repo_groups: None,
                }),
            )
            .await
            .unwrap();
    }

    async fn update_saved_claude_fixture(
        _service: &GitTermAgentService,
        root: &Path,
        repos: &[&Path],
        tabs: Vec<serde_json::Value>,
    ) {
        write_saved_claude(root, repos, tabs);
        #[cfg(target_os = "macos")]
        apply_fixture_workspace_rows(_service, root).await;
    }

    fn saved_chat_records(root: &Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(root.join("chats.json")).unwrap()).unwrap()
    }

    fn chat_ready(session: &str) -> HarnessEvent {
        HarnessEvent::Ready {
            session_id: Some(session.into()),
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        }
    }

    fn registered_open(cwd: &str, uid: &str) -> serde_json::Value {
        let mut start = start_json(cwd);
        start["workspace"] = "Example".into();
        start["workspace_uid"] = "10000000-0000-4000-8000-000000000002".into();
        start["session_uid"] = uid.into();
        start["gitterm_tools"] = true.into();
        start["persist"] = true.into();
        start
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn live_chat_before_catalog_tab_has_attention_without_adoption_metadata() {
        use super::super::protocol::v6::{
            attention_server::Attention, attention_watch_event::Event,
            workspace_catalog_server::WorkspaceCatalog, AttentionWatchRequest,
            CatalogDesktopTabsRequest, SessionAttentionReason,
        };
        use futures_util::StreamExt;

        let root = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, _, spawned, server, service) =
            fake_chat_agent_and_service(Some(root.path())).await;
        let catalog = service.catalog.as_ref().unwrap();
        service.install_attention(catalog.writer());
        let uid = uuid::Uuid::new_v4().to_string();
        let start = registered_open(root.path().to_str().unwrap(), &uid);
        let workspace = start["workspace_uid"].as_str().unwrap();
        let mut request = Request::new(AttentionWatchRequest {
            viewer_id: "fixture-hidden-desktop".into(),
            ..Default::default()
        });
        request.metadata_mut().insert(
            gitterm_core::remote::metadata::STAGE7_CAPABILITY,
            "v1".parse().unwrap(),
        );
        let mut attention = service
            .attention_service(true)
            .unwrap()
            .watch(request)
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(
            attention.next().await.unwrap().unwrap().event,
            Some(Event::Snapshot(snapshot)) if snapshot.sessions.is_empty()
        ));
        let (_commands, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            Some("fixture-shared"),
        )
        .await
        .unwrap();
        let id = next_message(&mut stream).await.opened.unwrap().chat_id;
        let events = spawned.lock().unwrap()[0].0.clone();
        events.send(chat_ready("fixture-conversation")).unwrap();
        events
            .send(HarnessEvent::RuntimeRequest {
                request_id: "fixture-question".into(),
                tool_use_id: "fixture-question".into(),
                kind: gitterm_core::chat::types::RuntimeRequestKind::Question {
                    questions: serde_json::json!([]),
                },
            })
            .unwrap();
        let row = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match attention.next().await.unwrap().unwrap().event {
                    Some(Event::Session(row))
                        if row.reason() == SessionAttentionReason::HumanInputRequired =>
                    {
                        break row
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("Attention did not see the admitted live session");
        assert_eq!(row.session_uid, uid);
        assert_eq!(row.workspace_uid, workspace);

        let mut request = catalog_capable(CatalogDesktopTabsRequest {
            workspace_uids: vec![workspace.into()],
        });
        request
            .metadata_mut()
            .insert("authorization", "Bearer fixture-shared".parse().unwrap());
        let tabs = catalog
            .list_desktop_tabs(request)
            .await
            .unwrap()
            .into_inner();
        let tabs: Vec<gitterm_core::remote::catalog::DesktopTabs> =
            serde_json::from_slice(&tabs.rows_json).unwrap();
        assert_eq!(tabs.len(), 1);
        assert!(tabs[0].tabs.is_empty());

        let chats = client
            .list_claude_chats(ListClaudeChatsRequest {})
            .await
            .unwrap()
            .into_inner();
        let [chat] = chats.chats.as_slice() else {
            panic!("expected one live Claude chat");
        };
        assert_eq!(chat.session_uid, uid);
        assert_eq!(chat.chat_id, id);
        assert_eq!(chat.workspace, "Example");
        assert_eq!(
            chat.state(),
            super::super::protocol::v6::ClaudeChatState::AwaitingInput
        );
        assert!(!chat.cwd.is_empty());
        server.abort();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn explicit_attention_close_is_replayed_or_in_the_snapshot_without_a_row() {
        use super::super::protocol::v6::{
            attention_server::Attention, attention_watch_event::Event, AttentionCursor,
            AttentionWatchRequest,
        };
        use futures_util::StreamExt;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, _, _, server, service) =
            fake_chat_agent_and_service(Some(root.path())).await;
        service.install_attention(service.catalog.as_ref().unwrap().writer());
        let attention = service.attention_service(true).unwrap();
        let request = |from: Option<AttentionCursor>| {
            let mut request = Request::new(AttentionWatchRequest {
                viewer_id: "fixture-close-viewer".into(),
                from,
                ..Default::default()
            });
            request.metadata_mut().insert(
                gitterm_core::remote::metadata::STAGE7_CAPABILITY,
                "v1".parse().unwrap(),
            );
            request
        };
        let mut watch = attention.watch(request(None)).await.unwrap().into_inner();
        let first = watch.next().await.unwrap().unwrap();
        assert!(matches!(first.event, Some(Event::Snapshot(snapshot))
            if snapshot.closed_session_uids.is_empty() && snapshot.sessions.is_empty()));
        drop(watch);

        let uid = uuid::Uuid::new_v4().to_string();
        let start = registered_open(root.path().to_str().unwrap(), &uid);
        let (commands, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            Some("fixture-shared"),
        )
        .await
        .unwrap();
        let _ = next_message(&mut stream).await.opened.unwrap();
        commands
            .send(claude_command(HarnessCommand::CloseTab))
            .unwrap();

        // The commit must reach ListClaudeChats before it reaches Attention.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let chats = client
                    .list_claude_chats(ListClaudeChatsRequest {})
                    .await
                    .unwrap()
                    .into_inner();
                if chats.closed_session_uids.contains(&uid) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let mut resumed = attention
            .watch(request(first.cursor.clone()))
            .await
            .unwrap()
            .into_inner();
        let snapshot = resumed.next().await.unwrap().unwrap();
        assert!(matches!(snapshot.event, Some(Event::Snapshot(snapshot))
            if !snapshot.reset && snapshot.closed_session_uids == [uid.clone()] && snapshot.sessions.is_empty()));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), resumed.next()).await.unwrap().unwrap().unwrap().event,
            Some(Event::ClosedSessionUid(closed)) if closed == uid
        ));
        drop(resumed);
        let mut old = first.cursor.unwrap();
        old.agent_epoch = "fixture-prior-epoch".into();
        let mut reset = attention
            .watch(request(Some(old)))
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(reset.next().await.unwrap().unwrap().event,
            Some(Event::Snapshot(snapshot)) if snapshot.reset && snapshot.closed_session_uids == [uid]));
        server.abort();
    }

    #[tokio::test]
    async fn claude_clear_rekeys_the_saved_identity_and_resumes_it() {
        use gitterm_core::harness::claude_parser::{ClaudeFrameParser, ParsedFrame};

        let root = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = registered_open(root.path().to_str().unwrap(), "gpui-123-456");
        let (commands, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            Some("own-token"),
        )
        .await
        .unwrap();
        let id = next_message(&mut stream).await.opened.unwrap().chat_id;
        let events = spawned.lock().unwrap()[0].0.clone();
        let old = chat_ready("8fec40ae-906b-44f5-a4cd-79998aaa33f1");
        events.send(old.clone()).unwrap();
        assert_eq!(event_of(&next_message(&mut stream).await), old);

        let mut parser = ClaudeFrameParser::new();
        let mut types = Vec::new();
        for line in include_str!("../../tests/fixtures/claude/turn_clear.jsonl").lines() {
            for frame in parser.parse_line(line) {
                if let ParsedFrame::Event(event) = frame {
                    events.send(event.clone()).unwrap();
                    assert_eq!(event_of(&next_message(&mut stream).await), event);
                    types.push(event);
                }
            }
        }
        assert!(matches!(
            types.first(),
            Some(HarnessEvent::ConversationReset { .. })
        ));
        assert!(matches!(
            types.last(),
            Some(HarnessEvent::TurnCompleted { .. })
        ));
        let replacement = "212e1a1e-350e-4933-97c9-dbb15c62178a";
        assert_eq!(
            saved_chat_records(root.path())[0]["start"]["resume"],
            replacement
        );
        assert!(spawned.lock().unwrap()[0].1.try_recv().is_err());

        events
            .send(HarnessEvent::ProcessExited { code: Some(0) })
            .unwrap();
        wait_for_chat_exit(&registry, &id).await;
        drop(commands);
        drop(stream);
        start["resume"] = replacement.into();
        let (_commands, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            Some("own-token"),
        )
        .await
        .unwrap();
        assert_eq!(next_message(&mut stream).await.opened.unwrap().chat_id, id);
        assert_eq!(
            spawned.lock().unwrap()[1].2.resume.as_deref(),
            Some(replacement)
        );
        server.abort();
    }

    #[tokio::test]
    async fn claude_resume_rejects_an_attached_duplicate_then_rebinds_the_orphan() {
        let root = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let catalog = root.path().join("workspaces.json");
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        let mut other = document["workspaces"][0].clone();
        let workspace = "10000000-0000-4000-8000-000000000003";
        other["workspace_uid"] = workspace.into();
        other["name"] = "Moved".into();
        document["workspaces"].as_array_mut().unwrap().push(other);
        std::fs::write(catalog, document.to_string()).unwrap();

        let cwd = root.path().to_str().unwrap();
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = registered_open(cwd, "gpui-123-1");
        start["resume"] = "shared-provider".into();
        start["model"] = "sonnet".into();
        let (commands, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            Some("own-token"),
        )
        .await
        .unwrap();
        let old = next_message(&mut stream).await.opened.unwrap().chat_id;

        let mut replacement = registered_open(cwd, "gpui-123-2");
        replacement["workspace_uid"] = workspace.into();
        replacement["resume"] = "shared-provider".into();
        let open = attach_message("", None, &replacement.to_string());
        let error = open_chat(&mut client, open.clone(), Some("own-token"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::AlreadyExists);
        assert_eq!(error.message(), "This chat is already open in another tab");
        assert_eq!(saved_chat_records(root.path())[0]["chat_id"], old);

        drop(commands);
        drop(stream);
        wait_for_attached(&registry, 0).await;
        let error = open_chat(&mut client, open.clone(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::AlreadyExists);

        let (events, mut process_commands) = {
            let mut launches = spawned.lock().unwrap();
            (
                launches[0].0.clone(),
                std::mem::replace(&mut launches[0].1, tokio::sync::mpsc::unbounded_channel().1),
            )
        };
        let reaped = async {
            let command =
                tokio::time::timeout(std::time::Duration::from_secs(5), process_commands.recv())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(command, HarnessCommand::Shutdown);
            events
                .send(HarnessEvent::ProcessExited { code: Some(0) })
                .unwrap();
        };
        let (opened, ()) = tokio::join!(open_chat(&mut client, open, Some("own-token")), reaped);
        let (_commands, mut rebound) = opened.unwrap();
        let id = next_message(&mut rebound).await.opened.unwrap().chat_id;
        assert_ne!(id, old);
        assert!(registry.get(&old).is_none());
        let records = saved_chat_records(root.path());
        assert_eq!(records.as_array().unwrap().len(), 1);
        assert_eq!(records[0]["chat_id"], id);
        assert_eq!(records[0]["start"]["session_uid"], "gpui-123-2");
        assert_eq!(records[0]["start"]["workspace_uid"], workspace);
        assert_eq!(records[0]["start"]["workspace"], "Moved");
        assert_eq!(records[0]["start"]["resume"], "shared-provider");
        let launches = spawned.lock().unwrap();
        assert_eq!(launches.len(), 2);
        assert_eq!(launches[1].2.resume.as_deref(), Some("shared-provider"));
        assert_eq!(launches[1].2.model.as_deref(), Some("sonnet"));
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_open_reserves_uid_and_retries_across_restart() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let uid = uuid::Uuid::new_v4().to_string();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = registered_open(cwd, &uid);
        let open = |start: &serde_json::Value| attach_message("", None, &start.to_string());
        let (commands, mut stream) = open_chat(&mut client, open(&start), Some("own-token"))
            .await
            .unwrap();
        let id = next_message(&mut stream).await.opened.unwrap().chat_id;
        let reserved = saved_chat_records(root.path());
        assert_eq!(reserved[0]["chat_id"], id);
        assert_eq!(reserved[0]["start"]["session_uid"], uid);
        assert_eq!(reserved[0]["confirmed"], false);
        drop(commands);
        drop(stream);

        let events = spawned.lock().unwrap()[0].0.clone();
        let ready = HarnessEvent::Ready {
            session_id: None,
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        };
        let turn = HarnessEvent::TurnStarted {
            session_id: Some("provider-session".into()),
            model: None,
        };
        events.send(ready.clone()).unwrap();
        let (_retry_commands, mut retry) = open_chat(&mut client, open(&start), Some("own-token"))
            .await
            .unwrap();
        assert_eq!(next_message(&mut retry).await.opened.unwrap().chat_id, id);
        assert_eq!(event_of(&next_message(&mut retry).await), ready);
        assert_eq!(saved_chat_records(root.path())[0]["confirmed"], false);
        events.send(turn.clone()).unwrap();
        assert_eq!(event_of(&next_message(&mut retry).await), turn);
        let confirmed = saved_chat_records(root.path());
        assert_eq!(confirmed[0]["confirmed"], true);
        assert_eq!(confirmed[0]["start"]["resume"], "provider-session");
        events
            .send(HarnessEvent::ProcessExited { code: Some(0) })
            .unwrap();
        wait_for_chat_exit(&registry, &id).await;
        assert_eq!(spawned.lock().unwrap().len(), 1);
        server.abort();

        let catalog = root.path().join("workspaces.json");
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&catalog).unwrap()).unwrap();
        document["workspaces"][0]["name"] = "Renamed".into();
        std::fs::write(catalog, document.to_string()).unwrap();
        let _iced = gitterm_core::state_lock::StateLock::acquire(root.path()).unwrap();
        let (mut client, _, spawned, server) = fake_chat_agent(Some(root.path())).await;
        start["model"] = "changed-by-client".into();
        start["permission_mode"] = "changed-by-client".into();
        let (commands, mut retry) = open_chat(&mut client, open(&start), Some("own-token"))
            .await
            .unwrap();
        let opened = next_message(&mut retry).await.opened.unwrap();
        assert_eq!(opened.chat_id, id);
        assert_eq!(opened.claude_session_id, "provider-session");
        assert!(opened.read_only_reason.is_none());
        assert_eq!(
            spawned.lock().unwrap()[0].2.resume.as_deref(),
            Some("provider-session")
        );
        assert_eq!(saved_chat_records(root.path()), confirmed);

        commands
            .send(ClaudeChatClientMessage {
                message: Some(claude_chat_client_message::Message::CommandJson(
                    serde_json::to_string(&HarnessCommand::SetModel("sonnet".into())).unwrap(),
                )),
            })
            .unwrap();
        let mut process_commands = {
            let mut launches = spawned.lock().unwrap();
            std::mem::replace(&mut launches[0].1, tokio::sync::mpsc::unbounded_channel().1)
        };
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), process_commands.recv())
                .await
                .unwrap(),
            Some(HarnessCommand::SetModel("sonnet".into()))
        );

        commands
            .send(ClaudeChatClientMessage {
                message: Some(claude_chat_client_message::Message::CommandJson(
                    serde_json::to_string(&HarnessCommand::CloseTab).unwrap(),
                )),
            })
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), process_commands.recv())
                .await
                .unwrap(),
            Some(HarnessCommand::Shutdown)
        );
        let error = open_chat(&mut client, open(&start), Some("own-token"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
        assert_eq!(spawned.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_exit_without_identity_releases_the_same_uid_for_retry() {
        let root = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let open = attach_message(
            "",
            None,
            &registered_open(root.path().to_str().unwrap(), "gpui-123-456").to_string(),
        );
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let (_, mut stream) = open_chat(&mut client, open.clone(), Some("own-token"))
            .await
            .unwrap();
        let id = next_message(&mut stream).await.opened.unwrap().chat_id;
        spawned.lock().unwrap()[0]
            .0
            .send(HarnessEvent::ProcessExited { code: Some(1) })
            .unwrap();
        wait_for_chat_exit(&registry, &id).await;
        assert_eq!(saved_chat_records(root.path()), serde_json::json!([]));
        let (_, mut retry) = open_chat(&mut client, open, Some("own-token"))
            .await
            .unwrap();
        assert_ne!(next_message(&mut retry).await.opened.unwrap().chat_id, id);
        assert_eq!(spawned.lock().unwrap().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_crash_reservation_can_be_discarded_without_launch() {
        let root = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let open = attach_message(
            "",
            None,
            &registered_open(root.path().to_str().unwrap(), "gpui-123-456").to_string(),
        );
        let (mut client, _, _, server) = fake_chat_agent(Some(root.path())).await;
        let (_, mut stream) = open_chat(&mut client, open.clone(), Some("own-token"))
            .await
            .unwrap();
        let id = next_message(&mut stream).await.opened.unwrap().chat_id;
        server.abort();

        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let (commands, mut recovery) = open_chat(&mut client, open.clone(), Some("own-token"))
            .await
            .unwrap();
        let opened = next_message(&mut recovery).await.opened.unwrap();
        assert_eq!(opened.chat_id, id);
        assert_eq!(
            opened.read_only_reason.as_deref(),
            Some(gitterm_core::remote::phone::claude_chats::UNCONFIRMED_LAUNCH)
        );
        assert!(spawned.lock().unwrap().is_empty());
        commands
            .send(claude_command(HarnessCommand::Shutdown))
            .unwrap();
        assert!(matches!(
            event_of(&next_message(&mut recovery).await),
            HarnessEvent::ProcessExited { .. }
        ));
        wait_for_chat_exit(&registry, &id).await;
        assert_eq!(saved_chat_records(root.path()), serde_json::json!([]));
        let (_, mut retry) = open_chat(&mut client, open, Some("own-token"))
            .await
            .unwrap();
        assert_ne!(next_message(&mut retry).await.opened.unwrap().chat_id, id);
        assert_eq!(spawned.lock().unwrap().len(), 1);
        server.abort();
    }

    fn claude_command(command: HarnessCommand) -> ClaudeChatClientMessage {
        ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::CommandJson(
                serde_json::to_string(&command).unwrap(),
            )),
        }
    }

    #[tokio::test]
    async fn claude_legacy_adopts_only_after_iced_releases_lifetime_lock() {
        use gitterm_core::{
            remote::phone::claude_chats::ICED_RESUME_BLOCKED,
            state_lock::{StateLock, TASK_LOCK_FILE},
        };
        let root = tempfile::tempdir().unwrap();
        let iced = StateLock::acquire(root.path()).unwrap();
        let _agent_tasks = StateLock::acquire_named(root.path(), TASK_LOCK_FILE).unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, _, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = registered_open(root.path().to_str().unwrap(), "gpui-123-456");
        start["resume"] = "legacy-provider".into();
        let open = attach_message("", None, &start.to_string());
        let (commands, mut blocked) = open_chat(&mut client, open.clone(), Some("own-token"))
            .await
            .unwrap();
        let info = next_message(&mut blocked).await.opened.unwrap();
        assert_eq!(info.read_only_reason.as_deref(), Some(ICED_RESUME_BLOCKED));
        assert_eq!(info.claude_session_id, "legacy-provider");
        commands
            .send(claude_command(HarnessCommand::SetModel("opus".into())))
            .unwrap();
        assert_eq!(
            event_of(&next_message(&mut blocked).await),
            HarnessEvent::Error(ICED_RESUME_BLOCKED.into())
        );
        assert!(spawned.lock().unwrap().is_empty());

        drop(iced);
        let (_, mut adopted) = open_chat(&mut client, open, Some("own-token"))
            .await
            .unwrap();
        let resumed = next_message(&mut adopted).await.opened.unwrap();
        assert_eq!(info.chat_id, resumed.chat_id);
        assert!(resumed.read_only_reason.is_none());
        assert_eq!(
            spawned.lock().unwrap()[0].2.resume.as_deref(),
            Some("legacy-provider")
        );
        server.abort();
    }

    #[tokio::test]
    async fn failed_iced_probe_leaves_a_saved_chat_read_only_until_a_retry() {
        use gitterm_core::{remote::phone::claude_chats::ICED_PROBE_FAILED, state_lock::LOCK_FILE};

        let root = tempfile::tempdir().unwrap();
        let bad_lock = root.path().join(LOCK_FILE);
        std::fs::create_dir(&bad_lock).unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, _, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = registered_open(root.path().to_str().unwrap(), "gpui-123-456");
        start["resume"] = "legacy-provider".into();
        let open = attach_message("", None, &start.to_string());
        let (_, mut blocked) = open_chat(&mut client, open.clone(), Some("own-token"))
            .await
            .unwrap();
        let opened = next_message(&mut blocked).await.opened.unwrap();
        assert_eq!(opened.read_only_reason.as_deref(), Some(ICED_PROBE_FAILED));
        assert_eq!(opened.claude_session_id, "legacy-provider");
        assert!(spawned.lock().unwrap().is_empty());

        std::fs::remove_dir(bad_lock).unwrap();
        let (_, mut resumed) = open_chat(&mut client, open, Some("own-token"))
            .await
            .unwrap();
        let resumed = next_message(&mut resumed).await.opened.unwrap();
        assert_eq!(opened.chat_id, resumed.chat_id);
        assert!(resumed.read_only_reason.is_none());
        assert_eq!(spawned.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn phone_wakes_post_cutover_saved_chat_in_its_saved_mode() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let mut tab = saved_claude_tab(cwd, "phone-provider", "gpui-123-456");
        tab.as_object_mut().unwrap().remove("agent_local");
        tab["agent_chat_session_id"] = "old-agent-chat-id".into();
        write_saved_claude(root.path(), &[], vec![tab]);
        let (mut client, _, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut request = start_json(cwd);
        request["resume"] = "phone-provider".into();
        request["permission_mode"] = "default".into();
        let (_, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &request.to_string()),
            None,
        )
        .await
        .unwrap();
        let opened = next_message(&mut stream).await.opened.unwrap();
        assert!(opened.read_only_reason.is_none());
        assert_eq!(spawned.lock().unwrap()[0].2.permission_mode, "auto");
        let record = saved_chat_records(root.path());
        assert_eq!(record[0]["chat_id"], opened.chat_id);
        assert_eq!(
            record[0]["start"]["workspace_uid"],
            "10000000-0000-4000-8000-000000000002"
        );
        server.abort();
    }

    #[tokio::test]
    async fn local_owner_opens_checkout_outside_workspace_grants() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, _, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let start = registered_open(outside.path().to_str().unwrap(), "gpui-123-456");
        let open = attach_message("", None, &start.to_string());
        let rejected = open_chat(&mut client, open.clone(), Some("remote-token"))
            .await
            .unwrap_err();
        assert_eq!(rejected.code(), tonic::Code::PermissionDenied);
        assert!(spawned.lock().unwrap().is_empty());
        let (_, mut local) = open_chat(&mut client, open, Some("own-token"))
            .await
            .unwrap();
        assert!(next_message(&mut local).await.opened.is_some());
        assert_eq!(
            spawned.lock().unwrap()[0].2.cwd,
            outside.path().canonicalize().unwrap()
        );
        server.abort();
    }

    #[tokio::test]
    async fn mirrored_chat_keeps_requested_mode_and_command_authority() {
        use gitterm_core::chat::types::RuntimeDecision;
        let root = tempfile::tempdir().unwrap();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, _, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let cwd = root.path().to_str().unwrap();
        let mut start = registered_open(cwd, "gpui-123-456");
        start["permission_mode"] = "auto".into();
        start["allowed_tools"] = serde_json::json!(["Bash"]);
        let (commands, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            Some("remote-token"),
        )
        .await
        .unwrap();
        assert!(next_message(&mut stream).await.opened.is_some());
        let mut process_commands = {
            let mut processes = spawned.lock().unwrap();
            assert_eq!(processes[0].2.permission_mode, "auto");
            assert_eq!(processes[0].2.mcp_servers[0].allowed_tools, ["Bash"]);
            std::mem::replace(
                &mut processes[0].1,
                tokio::sync::mpsc::unbounded_channel().1,
            )
        };
        // Check per-chat command admission, including remembered answers, without a pending provider request.
        let service =
            workspace_test_service(GitTermAgentService::new("mirror".into()), root.path()).await;
        let mut start: RemoteClaudeChatStart = serde_json::from_value(start).unwrap();
        start.cwd = root.path().canonicalize().unwrap().to_str().unwrap().into();
        let answer = HarnessCommand::Answer {
            request_id: "request".into(),
            decision: RuntimeDecision::Allow {
                updated_input: None,
                remember: Some(serde_json::json!({"type":"addRules"})),
            },
        };
        service
            .authorize_registered_command(&start, false, &answer)
            .await
            .unwrap();
        for command in [
            HarnessCommand::SetPermissionMode("acceptEdits".into()),
            HarnessCommand::SetWorkspaceContext(Some("notes".into())),
        ] {
            commands.send(claude_command(command.clone())).unwrap();
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(2), process_commands.recv())
                    .await
                    .unwrap(),
                Some(command)
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn old_git_workspace_path_selects_exactly_one_canonical_grant() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("checkout");
        std::fs::create_dir(&cwd).unwrap();
        git2::Repository::init(&cwd).unwrap();
        let config = root.path().join("config");
        std::fs::create_dir(&config).unwrap();
        write_saved_claude(&config, &[&cwd], vec![]);
        let service = workspace_test_service(GitTermAgentService::new("git".into()), &config).await;
        let path = cwd.to_str().unwrap();
        let canonical = cwd.canonicalize().unwrap();
        assert_eq!(
            service.admitted_git_checkout(path, path).unwrap(),
            (canonical.clone(), Some(canonical))
        );
        let file = config.join("workspaces.json");
        let mut workspaces: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let second = workspaces["workspaces"][0].clone();
        workspaces["workspaces"]
            .as_array_mut()
            .unwrap()
            .push(second);
        workspaces["workspaces"][1]["name"] = "Other".into();
        workspaces["workspaces"][1]["workspace_uid"] = uuid::Uuid::new_v4().to_string().into();
        std::fs::write(file, workspaces.to_string()).unwrap();
        let service = workspace_test_service(GitTermAgentService::new("git".into()), &config).await;
        assert_eq!(
            service
                .admitted_git_checkout(path, path)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
    }

    #[tokio::test]
    async fn unregistered_legacy_path_requires_a_workspace_before_remote_access() {
        use gitterm_core::remote::client::rpc_failed;

        let folder = tempfile::tempdir().unwrap();
        let outside = folder.path().to_str().unwrap().to_owned();
        let config = tempfile::tempdir().unwrap();
        workspace_fixture(config.path(), &[]);
        let service =
            workspace_test_service(GitTermAgentService::new("Mini".into()), config.path()).await;
        let git = service
            .git_status(catalog_capable(GitStatusRequest {
                workspace_id: outside.clone(),
                root: outside.clone(),
            }))
            .await
            .unwrap_err();
        let directory = service
            .list_dir(catalog_capable(ListDirRequest {
                workspace_id: outside.clone(),
                root: outside.clone(),
                current_dir: outside.clone(),
                show_hidden: false,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        let terminal = service
            .start_session(catalog_capable(StartSessionRequest {
                placement: None,
                workspace_id: outside.clone(),
                cwd: outside.clone(),
                kind: "terminal".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        let read = service
            .read_file(catalog_capable(ReadFileRequest {
                workspace_id: outside.clone(),
                root: outside,
                path: folder.path().join("sample").to_string_lossy().into_owned(),
                max_bytes: 1,
                ..Default::default()
            }))
            .await
            .map(drop)
            .expect_err("file read requires a host workspace");
        for error in [git, directory, terminal, read] {
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert_eq!(error.message(), "This folder needs a workspace on Mini");
            assert!(rpc_failed("legacy open", error).is_workspace_required());
        }
    }

    #[tokio::test]
    async fn claude_chat_open_reservation_failure_prevents_launch() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let uid = uuid::Uuid::new_v4().to_string();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let records = root.path().join("chats.json");
        std::fs::rename(&records, root.path().join("initial-chats.json")).unwrap();
        std::fs::create_dir(&records).unwrap();
        let open = attach_message("", None, &registered_open(cwd, &uid).to_string());
        let error = open_chat(&mut client, open, Some("own-token"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
        assert!(error.message().contains("write chat registry"));
        assert!(registry.list().is_empty());
        assert!(spawned.lock().unwrap().is_empty());
        server.abort();
    }

    async fn wait_for_chat_exit(registry: &ClaudeChatRegistry, chat_id: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while registry.get(chat_id).is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("chat did not exit");
    }

    #[tokio::test]
    async fn claude_chat_handler_adopts_a_ready_anonymous_chat_in_the_same_cwd() {
        assert_handler_adoption(true).await;
    }

    #[tokio::test]
    async fn claude_chat_handler_refuses_anonymous_adoption_in_another_cwd() {
        assert_handler_adoption(false).await;
    }

    async fn assert_handler_adoption(same_cwd: bool) {
        use super::super::protocol::v6::{
            task_host_event, task_host_request, TaskHostHello, TaskHostRequest,
        };
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let anonymous_cwd = if same_cwd {
            cwd
        } else {
            outside.path().to_str().unwrap()
        };
        let session = "saved-session";
        let uid = uuid::Uuid::new_v4().to_string();
        write_saved_claude(root.path(), &[], vec![]);
        let (mut client, registry, spawned, server, service) =
            fake_chat_agent_and_service(Some(root.path())).await;
        let mut anonymous_start = start_json(anonymous_cwd);
        anonymous_start["resume"] = session.into();
        let (_anonymous_commands, mut anonymous) = open_chat(
            &mut client,
            attach_message("", None, &anonymous_start.to_string()),
            None,
        )
        .await
        .unwrap();
        let chat_id = next_message(&mut anonymous).await.opened.unwrap().chat_id;
        spawned.lock().unwrap()[0]
            .0
            .send(chat_ready(session))
            .unwrap();
        assert_eq!(
            event_of(&next_message(&mut anonymous).await),
            chat_ready(session)
        );
        let hello = TaskHostRequest {
            message: Some(task_host_request::Message::Hello(TaskHostHello {
                ..Default::default()
            })),
        };
        let (link_tx, link_rx) = tokio::sync::mpsc::unbounded_channel();
        link_tx.send(hello.clone()).unwrap();
        let mut link_request = Request::new(tokio_stream::wrappers::UnboundedReceiverStream::new(
            link_rx,
        ));
        link_request
            .metadata_mut()
            .insert("authorization", "Bearer own-token".parse().unwrap());
        let mut link = client
            .task_host_link(link_request)
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(
            link.message().await.unwrap().unwrap().message,
            Some(task_host_event::Message::ReplayDone(_))
        ));

        update_saved_claude_fixture(
            &service,
            root.path(),
            &[],
            vec![saved_claude_tab(cwd, session, &uid)],
        )
        .await;
        let mut desktop_start = start_json(cwd);
        desktop_start["resume"] = session.into();
        desktop_start["workspace"] = "Example".into();
        desktop_start["session_uid"] = uid.clone().into();
        desktop_start["gitterm_tools"] = true.into();
        desktop_start["persist"] = true.into();
        let desktop = open_chat(
            &mut client,
            attach_message("", None, &desktop_start.to_string()),
            Some("own-token"),
        )
        .await;
        if same_cwd {
            let (_commands, mut stream) = desktop.unwrap();
            let opened = next_message(&mut stream).await.opened.unwrap();
            assert_eq!(opened.chat_id, chat_id);
            assert!(opened.attached);
            assert_eq!(registry.list()[0].session_uid, uid);
            assert_eq!(
                saved_chat_records(root.path())[0]["start"]["session_uid"],
                uid
            );
            assert!(matches!(
                link.message().await.unwrap().unwrap().message,
                Some(task_host_event::Message::ChatRegistered(info))
                    if info.session_uid == uid && info.agent_chat_id == chat_id
            ));
        } else {
            let error = desktop.unwrap_err();
            assert_eq!(error.code(), tonic::Code::AlreadyExists);
            assert!(error.message().contains(session));
            assert_eq!(saved_chat_records(root.path()), serde_json::json!([]));
            let chats = registry.list();
            assert_eq!(chats.len(), 1);
            assert_eq!(chats[0].chat_id, chat_id);
            assert!(
                chats[0].session_uid.is_empty(),
                "no adopted identity to announce"
            );
            assert!(chats[0].workspace.is_empty());
            assert_eq!(chats[0].attached_clients, 1);
            // A second Hello supplies a terminal response after any announcement.
            link_tx.send(hello).unwrap();
            assert_eq!(
                link.message().await.unwrap_err().code(),
                tonic::Code::InvalidArgument
            );
        }
        assert_eq!(spawned.lock().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_saved_resume_failure_before_ready_is_not_persisted() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let session = "saved-session";
        let uid = uuid::Uuid::new_v4().to_string();
        write_saved_claude(root.path(), &[], vec![saved_claude_tab(cwd, session, &uid)]);
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = start_json(cwd);
        start["resume"] = session.into();
        let open = attach_message("", None, &start.to_string());
        let (_commands, mut stream) = open_chat(&mut client, open.clone(), None).await.unwrap();
        let id = next_message(&mut stream).await.opened.unwrap().chat_id;
        let before_ready = saved_chat_records(root.path());
        let events = spawned.lock().unwrap()[0].0.clone();
        events
            .send(HarnessEvent::TurnStarted {
                session_id: Some(session.into()),
                model: None,
            })
            .unwrap();
        events
            .send(HarnessEvent::Error("resume failed".into()))
            .unwrap();
        events
            .send(HarnessEvent::ProcessExited { code: Some(1) })
            .unwrap();
        wait_for_chat_exit(&registry, &id).await;
        assert_eq!(
            before_ready,
            serde_json::json!([]),
            "attach alone must not confirm"
        );
        assert_eq!(
            saved_chat_records(root.path()),
            serde_json::json!([]),
            "a turn and failed resume without Ready must not confirm"
        );
        let (_retry_commands, mut retry) = open_chat(&mut client, open, None).await.unwrap();
        assert_ne!(next_message(&mut retry).await.opened.unwrap().chat_id, id);
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_saved_resume_checks_workspace_roots() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let uid = uuid::Uuid::new_v4().to_string();
        let session = "saved-session";
        #[cfg(unix)]
        let tab_dir = {
            let link = root.path().join("outside");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let tab_dir = outside.path().to_path_buf();
        let tab = saved_claude_tab(tab_dir.to_str().unwrap(), session, &uid);
        write_saved_claude(root.path(), &[], vec![tab.clone()]);
        let (mut client, registry, spawned, server, service) =
            fake_chat_agent_and_service(Some(root.path())).await;
        let mut start = start_json(root.path().to_str().unwrap());
        start["resume"] = session.into();
        let open = attach_message("", None, &start.to_string());
        let error = open_chat(&mut client, open.clone(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        assert!(registry.list().is_empty());
        assert!(spawned.lock().unwrap().is_empty());
        assert_eq!(saved_chat_records(root.path()), serde_json::json!([]));

        update_saved_claude_fixture(&service, root.path(), &[outside.path()], vec![tab]).await;
        let (_commands, mut stream) = open_chat(&mut client, open, None).await.unwrap();
        next_message(&mut stream).await.opened.unwrap();
        assert_eq!(
            spawned.lock().unwrap()[0].2.cwd,
            outside.path().canonicalize().unwrap()
        );
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_saved_resume_refuses_closed_uid() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let uid = uuid::Uuid::new_v4().to_string();
        let session = "saved-session";
        write_saved_claude(root.path(), &[], vec![saved_claude_tab(cwd, session, &uid)]);
        std::fs::write(
            root.path().join("closed-chats.json"),
            serde_json::json!([uid]).to_string(),
        )
        .unwrap();
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = start_json(cwd);
        start["resume"] = session.into();
        let error = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
        assert!(error.message().contains("closed"));
        assert!(registry.list().is_empty());
        assert!(spawned.lock().unwrap().is_empty());
        assert_eq!(saved_chat_records(root.path()), serde_json::json!([]));
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_saved_resume_refuses_conflicting_saved_identities() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().to_str().unwrap();
        let session = "saved-session";
        write_saved_claude(
            root.path(),
            &[],
            (0..2)
                .map(|_| saved_claude_tab(cwd, session, &uuid::Uuid::new_v4().to_string()))
                .collect(),
        );
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(root.path())).await;
        let mut start = start_json(cwd);
        start["resume"] = session.into();
        let error = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), tonic::Code::AlreadyExists);
        assert!(error
            .message()
            .contains("conflicting saved workspace identities"));
        assert!(registry.list().is_empty());
        assert!(spawned.lock().unwrap().is_empty());
        assert_eq!(saved_chat_records(root.path()), serde_json::json!([]));
        server.abort();
    }

    #[tokio::test]
    async fn claude_chat_phone_first_joins_saved_desktop_identity() {
        assert_shared_saved_claude_chat(true).await;
    }

    #[tokio::test]
    async fn claude_chat_desktop_first_joins_saved_desktop_identity() {
        assert_shared_saved_claude_chat(false).await;
    }

    #[tokio::test]
    async fn claude_chat_identified_joins_preserve_desktop_tools() {
        assert_identified_joins_preserve_tools(false).await;
    }

    #[tokio::test]
    async fn claude_chat_remote_join_preserves_phone_first_tools() {
        assert_identified_joins_preserve_tools(true).await;
    }

    async fn assert_identified_joins_preserve_tools(phone_first: bool) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let uid = uuid::Uuid::new_v4().to_string();
        let session = "saved-session";
        write_saved_claude(dir.path(), &[], vec![saved_claude_tab(cwd, session, &uid)]);
        let (mut client, _, spawned, server) = fake_chat_agent(Some(dir.path())).await;
        let mut phone = start_json(cwd);
        phone["resume"] = session.into();
        let mut desktop = phone.clone();
        desktop["workspace"] = "Example".into();
        desktop["session_uid"] = uid.into();
        desktop["gitterm_tools"] = true.into();
        desktop["persist"] = true.into();
        desktop["allowed_tools"] = serde_json::json!(["mcp__gitterm_tasks__task_get"]);

        let (start, token) = if phone_first {
            (&phone, None)
        } else {
            (&desktop, Some("own-token"))
        };
        let (_commands, mut stream) = open_chat(
            &mut client,
            attach_message("", None, &start.to_string()),
            token,
        )
        .await
        .unwrap();
        let opened = next_message(&mut stream).await.opened.unwrap();
        spawned.lock().unwrap()[0]
            .0
            .send(chat_ready(session))
            .unwrap();
        assert_eq!(
            event_of(&next_message(&mut stream).await),
            chat_ready(session)
        );
        let records = saved_chat_records(dir.path());
        assert_eq!(records[0]["start"]["allowed_tools"], start["allowed_tools"]);

        desktop["allowed_tools"] = serde_json::json!(["Bash"]);
        let join = attach_message("", None, &desktop.to_string());
        let tokens: &[&str] = if phone_first {
            &["remote-token"]
        } else {
            &["own-token", "remote-token"]
        };
        for &token in tokens {
            let (_commands, mut stream) = open_chat(&mut client, join.clone(), Some(token))
                .await
                .unwrap();
            let joined = next_message(&mut stream).await.opened.unwrap();
            assert_eq!(joined.chat_id, opened.chat_id);
            assert!(joined.attached);
            assert_eq!(saved_chat_records(dir.path()), records, "join with {token}");
        }
        assert_eq!(spawned.lock().unwrap().len(), 1);
        server.abort();
    }

    async fn assert_shared_saved_claude_chat(phone_first: bool) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let uid = uuid::Uuid::new_v4().to_string();
        let session = "saved-session";
        // The desktop saved the tab, but the agent has no confirmed launch to restore.
        write_saved_claude(dir.path(), &[], vec![saved_claude_tab(cwd, session, &uid)]);
        let (mut client, registry, spawned, server) = fake_chat_agent(Some(dir.path())).await;
        assert!(registry.list().is_empty());
        let mut phone_start = start_json(cwd);
        phone_start["resume"] = session.into();
        let mut desktop_start = phone_start.clone();
        desktop_start["workspace"] = "Example".into();
        desktop_start["session_uid"] = uid.clone().into();
        desktop_start["gitterm_tools"] = true.into();
        desktop_start["persist"] = true.into();
        desktop_start["model"] = "opus".into();
        desktop_start["permission_mode"] = "auto".into();
        desktop_start["effort"] = "high".into();
        let allowed_tool = "mcp__gitterm_tasks__task_get";
        desktop_start["allowed_tools"] = serde_json::json!([allowed_tool]);
        let phone = (attach_message("", None, &phone_start.to_string()), None);
        let desktop = (
            attach_message("", None, &desktop_start.to_string()),
            Some("own-token"),
        );
        let ((first, first_token), (second, second_token)) = if phone_first {
            (phone, desktop)
        } else {
            (desktop, phone)
        };
        let (_first_commands, mut first) =
            open_chat(&mut client, first, first_token).await.unwrap();
        let first_chat = next_message(&mut first).await.opened.unwrap();
        assert!(!first_chat.attached);
        {
            let processes = spawned.lock().unwrap();
            assert_eq!(processes.len(), 1);
            let config = &processes[0].2;
            assert_eq!(config.resume.as_deref(), Some(session));
            assert_eq!(config.model.as_deref(), Some("opus"));
            assert_eq!(config.permission_mode, "auto");
            assert_eq!(config.effort.as_deref(), Some("high"));
        }
        let events = spawned.lock().unwrap()[0].0.clone();
        events.send(chat_ready(session)).unwrap();
        assert_eq!(
            event_of(&next_message(&mut first).await),
            chat_ready(session)
        );
        if phone_first {
            let persisted = saved_chat_records(dir.path());
            assert_eq!(persisted[0]["chat_id"], first_chat.chat_id);
            assert_eq!(persisted[0]["start"]["session_uid"], uid);
            assert!(persisted[0]["start"]["allowed_tools"].is_null());
        }
        let (_second_commands, mut second) = open_chat(&mut client, second, second_token)
            .await
            .expect("the second client must join the saved Claude session");
        let second_chat = next_message(&mut second).await.opened.unwrap();
        assert_eq!(first_chat.chat_id, second_chat.chat_id);
        assert!(second_chat.attached);
        let mut conflicting = desktop_start.clone();
        let conflicting_uid = uuid::Uuid::new_v4().to_string();
        conflicting["session_uid"] = conflicting_uid.into();
        let conflict = open_chat(
            &mut client,
            attach_message("", None, &conflicting.to_string()),
            Some("own-token"),
        )
        .await
        .unwrap_err();
        assert_eq!(conflict.code(), tonic::Code::AlreadyExists);
        assert!(conflict.message().contains(session));
        assert!(conflict.message().contains(&uid));
        assert_eq!(spawned.lock().unwrap().len(), 1);
        let chats = registry.list();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].attached_clients, 2);
        assert_eq!(chats[0].session_uid, uid);
        assert_eq!(chats[0].workspace, "Example");
        assert_eq!(
            saved_chat_records(dir.path())[0]["start"]["allowed_tools"],
            serde_json::json!([allowed_tool]),
            "the local owner sets the persisted tools"
        );
        if phone_first {
            desktop_start["allowed_tools"] = serde_json::json!([]);
            let (_commands, mut retry) = open_chat(
                &mut client,
                attach_message("", None, &desktop_start.to_string()),
                Some("own-token"),
            )
            .await
            .unwrap();
            assert_eq!(
                next_message(&mut retry).await.opened.unwrap().chat_id,
                first_chat.chat_id
            );
            events
                .send(HarnessEvent::ProcessExited { code: Some(0) })
                .unwrap();
            wait_for_chat_exit(&registry, &first_chat.chat_id).await;
            let (_commands, mut restored) = open_chat(
                &mut client,
                attach_message("", None, &phone_start.to_string()),
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                next_message(&mut restored).await.opened.unwrap().chat_id,
                first_chat.chat_id
            );
            assert_eq!(
                spawned.lock().unwrap()[1].2.mcp_servers[0].allowed_tools,
                [allowed_tool]
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn a_plain_start_from_an_older_client_gets_bare_events_and_only_detaches() {
        let (mut client, registry, spawned, server) = fake_chat_agent(None).await;
        let dir = tempfile::tempdir().unwrap();
        let start = start_message(start_json(&dir.path().to_string_lossy())).unwrap();
        let (commands, mut stream) = open_chat(&mut client, start, None).await.unwrap();
        // The process starts before the stream is answered.
        let events = spawned.lock().unwrap()[0].0.clone();
        events.send(HarnessEvent::TextDelta("hi".into())).unwrap();
        // No `opened`: the first message is the event, as before.
        let first = next_message(&mut stream).await;
        assert!(first.opened.is_none());
        assert_eq!(event_of(&first), HarnessEvent::TextDelta("hi".into()));
        // Closing the stream no longer stops the process.
        drop(commands);
        drop(stream);
        wait_for_attached(&registry, 0).await;
        assert!(
            spawned.lock().unwrap()[0].1.try_recv().is_err(),
            "no shutdown"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_dropped_stream_detaches_and_a_reattach_gets_the_open_request() {
        let (mut client, registry, spawned, server) = fake_chat_agent(None).await;
        let dir = tempfile::tempdir().unwrap();
        let start = start_json(&dir.path().to_string_lossy()).to_string();

        let (commands, mut stream) = open_chat(&mut client, attach_message("", None, &start), None)
            .await
            .unwrap();
        let opened = next_message(&mut stream)
            .await
            .opened
            .expect("opened first");
        assert!(!opened.attached && !opened.gap);
        assert_eq!(opened.head_seq, 0);
        let events = spawned.lock().unwrap()[0].0.clone();
        events
            .send(HarnessEvent::TurnStarted {
                session_id: Some("s1".into()),
                model: None,
            })
            .unwrap();
        events
            .send(HarnessEvent::RuntimeRequest {
                request_id: "r1".into(),
                tool_use_id: "t1".into(),
                kind: crate::harness::RuntimeRequestKind::Question {
                    questions: serde_json::json!([]),
                },
            })
            .unwrap();
        let first = next_message(&mut stream).await;
        let second = next_message(&mut stream).await;
        assert_eq!((first.seq, second.seq), (1, 2));
        assert!(matches!(
            event_of(&second),
            HarnessEvent::RuntimeRequest { .. }
        ));

        // The client goes away without answering: only a detach.
        drop(commands);
        drop(stream);
        wait_for_attached(&registry, 0).await;
        assert!(
            spawned.lock().unwrap()[0].1.try_recv().is_err(),
            "no shutdown"
        );
        let listed = client
            .list_claude_chats(Request::new(ListClaudeChatsRequest {}))
            .await
            .unwrap()
            .into_inner()
            .chats;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].chat_id, opened.chat_id);
        assert_eq!(listed[0].claude_session_id, "s1");
        assert_eq!(listed[0].state, ClaudeChatState::AwaitingInput as i32);

        // Back after seq 2: the open request is redelivered.
        let (commands, mut stream) = open_chat(
            &mut client,
            attach_message(&opened.chat_id, Some(2), ""),
            None,
        )
        .await
        .unwrap();
        let reopened = next_message(&mut stream)
            .await
            .opened
            .expect("opened first");
        assert!(reopened.attached && !reopened.gap);
        assert_eq!(reopened.head_seq, 2);
        let turn = next_message(&mut stream).await;
        let request = next_message(&mut stream).await;
        assert!(turn.redelivered && request.redelivered);
        assert!(matches!(
            event_of(&request),
            HarnessEvent::RuntimeRequest { request_id, .. } if request_id == "r1"
        ));

        // An explicit Shutdown stops it; the exit ends the stream.
        commands
            .send(ClaudeChatClientMessage {
                message: Some(claude_chat_client_message::Message::CommandJson(
                    serde_json::to_string(&HarnessCommand::Shutdown).unwrap(),
                )),
            })
            .unwrap();
        for _ in 0..400 {
            if let Ok(command) = spawned.lock().unwrap()[0].1.try_recv() {
                assert_eq!(command, HarnessCommand::Shutdown);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        events
            .send(HarnessEvent::ProcessExited { code: Some(0) })
            .unwrap();
        let exit = next_message(&mut stream).await;
        assert_eq!(exit.seq, 3);
        assert!(matches!(
            event_of(&exit),
            HarnessEvent::ProcessExited { .. }
        ));
        assert!(stream.message().await.unwrap().is_none(), "stream ends");
        for _ in 0..400 {
            if registry.list().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(registry.list().is_empty());
        match open_chat(
            &mut client,
            attach_message(&opened.chat_id, Some(3), ""),
            None,
        )
        .await
        {
            Ok(_) => panic!("attach to a stopped chat succeeded"),
            Err(status) => assert_eq!(status.code(), tonic::Code::NotFound),
        }
        server.abort();
    }

    #[test]
    fn claude_chat_start_must_come_first_and_decode() {
        let code = |first| claude_chat_config(first).unwrap_err().code();
        assert_eq!(code(None), tonic::Code::InvalidArgument);
        assert_eq!(
            code(Some(ClaudeChatClientMessage {
                message: Some(claude_chat_client_message::Message::CommandJson(
                    r#"{"type":"interrupt"}"#.into()
                )),
            })),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            code(Some(ClaudeChatClientMessage { message: None })),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            code(start_message(serde_json::json!({"cwd": "/tmp"}))),
            tonic::Code::InvalidArgument,
            "a start missing fields does not decode"
        );
    }

    #[test]
    fn claude_chat_start_validates_its_fields() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().to_string();
        let code = |json| claude_chat_config(start_message(json)).unwrap_err().code();

        let mut empty_mode = start_json(&cwd);
        empty_mode["permission_mode"] = " ".into();
        assert_eq!(code(empty_mode), tonic::Code::InvalidArgument);

        let mut traversal = start_json(&cwd);
        traversal["resume"] = "../../etc/passwd".into();
        assert_eq!(code(traversal), tonic::Code::InvalidArgument);

        assert_eq!(
            code(start_json("relative/dir")),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            code(start_json("/definitely/not/a/real/dir")),
            tonic::Code::NotFound
        );
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(
            code(start_json(&file.to_string_lossy())),
            tonic::Code::InvalidArgument
        );

        let mut ok = start_json(&cwd);
        ok["resume"] = "67838915-705b-4a13-af63-4d08a1d7da10".into();
        ok["chrome"] = true.into();
        let config = claude_chat_config(start_message(ok)).unwrap();
        assert_eq!(config.cwd, dir.path().canonicalize().unwrap());
        assert_eq!(config.model.as_deref(), Some("haiku"));
        assert_eq!(
            config.resume.as_deref(),
            Some("67838915-705b-4a13-af63-4d08a1d7da10")
        );
        assert!(config.chrome);
        assert!(config.mcp_servers.is_empty());
        assert!(config.wire_log_dir.is_none());
    }

    #[test]
    fn claude_session_ids_are_plain_names() {
        assert!(validate_claude_session_id("67838915-705b-4a13-af63-4d08a1d7da10").is_ok());
        assert!(validate_claude_session_id("agent_a1").is_ok());
        for bad in ["", "../x", "a/b", "a b", "a.jsonl", "a\\b"] {
            assert!(validate_claude_session_id(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn handshake_advertises_claude_chat() {
        let service = GitTermAgentService::new("test-agent".to_string());
        let response = service
            .handshake(Request::new(HandshakeRequest {
                client_name: "test-client".to_string(),
                client_version: "0.0.0".to_string(),
                protocol_version: PROTOCOL_VERSION,
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(response.capabilities.contains(&"claude_chat".to_string()));
        assert!(response
            .capabilities
            .contains(&"claude_chat_persistent".to_string()));
        assert_eq!(response.protocol_version, 1);
    }

    async fn capabilities_of(service: &GitTermAgentService) -> Vec<String> {
        service
            .handshake(Request::new(HandshakeRequest {
                client_name: "test-client".to_string(),
                client_version: "0.0.0".to_string(),
                protocol_version: PROTOCOL_VERSION,
            }))
            .await
            .unwrap()
            .into_inner()
            .capabilities
    }

    #[tokio::test]
    async fn phone_rpcs_are_off_without_the_phone_app() {
        let service = GitTermAgentService::new("test-agent".to_string());
        assert!(!capabilities_of(&service)
            .await
            .contains(&PHONE_CAPABILITY.to_string()));
        let status = service
            .create_phone_pairing(Request::new(CreatePhonePairingRequest {
                device_name: "phone".into(),
                scope: "view".into(),
                chat_start_grant: false,
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        let status = service
            .list_phones(Request::new(ListPhonesRequest {}))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    }

    fn phone_rpc_request<T>(value: T, token: &str, peer: &str) -> Request<T> {
        let mut request = Request::new(value);
        request
            .extensions_mut()
            .insert(tonic::transport::server::TcpConnectInfo {
                local_addr: None,
                remote_addr: Some(peer.parse().unwrap()),
            });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    }

    #[tokio::test]
    async fn stage6_list_chat_facts_is_local_and_provider_qualified() {
        use super::super::protocol::v6::{ChatFactId, ListChatFactsRequest};
        use gitterm_core::{chat_facts, chats::ChatBackend};
        use tonic::Code;

        let desktop = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let facts_dir = chat_facts::facts_dir(desktop.path());
        std::fs::create_dir(&facts_dir).unwrap();
        for (provider, key) in [
            (ChatBackend::Claude, "TRU-150"),
            (ChatBackend::Codex, "TRU-151"),
        ] {
            let path = chat_facts::facts_path(&facts_dir, provider, "same-id").unwrap();
            std::fs::write(path, serde_json::json!({
                "issue_keys": [key],
                "checkouts": [{"dir":"/fixture/worktree","repo":"/fixture/main","edits":1,"last":"2026-12-16T00:00:00Z"}]
            }).to_string()).unwrap();
        }

        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(desktop.path().into())
            .with_local_host(agent.path(), "own-token".into())
            .unwrap()
            .with_task_host(agent.path())
            .unwrap();
        let host = service.task_host().expect("isolated owner");
        let snapshot_checkout_request = |token| {
            phone_rpc_request(
                ListChatFactsRequest {
                    chat_ids: vec![],
                    include_snapshot_checkouts: true,
                },
                token,
                "127.0.0.1:1234",
            )
        };
        assert_eq!(
            service
                .list_chat_facts(snapshot_checkout_request("remote-token"))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        let projection = service
            .list_chat_facts(snapshot_checkout_request("own-token"))
            .await
            .unwrap()
            .into_inner();
        assert!(projection.facts.is_empty());
        assert_eq!(
            projection.snapshot_checkouts,
            ["/fixture/main", "/fixture/worktree"]
        );
        let request = |token, provider: &str, id: &str, count| {
            phone_rpc_request(
                ListChatFactsRequest {
                    include_snapshot_checkouts: false,
                    chat_ids: vec![
                        ChatFactId {
                            provider: provider.into(),
                            conversation_id: id.into()
                        };
                        count
                    ],
                },
                token,
                "127.0.0.1:1234",
            )
        };
        let denied = service
            .list_chat_facts(request("remote-token", "claude", "same-id", 1))
            .await;
        let unqualified = service
            .list_chat_facts(request("own-token", "", "same-id", 1))
            .await;
        let unsafe_id = service
            .list_chat_facts(request("own-token", "claude", "../same-id", 1))
            .await;
        let oversized = service
            .list_chat_facts(request("own-token", "claude", "same-id", 501))
            .await;
        let claude = service
            .list_chat_facts(request("own-token", "claude", "same-id", 1))
            .await;
        let codex = service
            .list_chat_facts(request("own-token", "codex", "same-id", 1))
            .await;
        let missing = service
            .list_chat_facts(request("own-token", "pi", "same-id", 1))
            .await;
        for (token, allowed) in [("remote-token", false), ("own-token", true)] {
            let response = service
                .handshake(phone_rpc_request(
                    HandshakeRequest::default(),
                    token,
                    "127.0.0.1:1234",
                ))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(
                response.capabilities.iter().any(|capability| {
                    capability == gitterm_core::remote::client::CHAT_FACTS_CAPABILITY
                }),
                allowed
            );
        }
        host.shutdown().await.unwrap();

        assert_eq!(denied.unwrap_err().code(), Code::PermissionDenied);
        for invalid in [unqualified, unsafe_id, oversized] {
            assert_eq!(invalid.unwrap_err().code(), Code::InvalidArgument);
        }
        for (response, provider, key) in
            [(claude, "claude", "TRU-150"), (codex, "codex", "TRU-151")]
        {
            let rows = response.unwrap().into_inner().facts;
            assert_eq!(rows.len(), 1);
            let id = rows[0].chat_id.as_ref().unwrap();
            assert_eq!(id.provider, provider);
            assert_eq!(id.conversation_id, "same-id");
            let facts: chat_facts::ChatFacts = serde_json::from_str(&rows[0].facts_json).unwrap();
            assert_eq!(facts.issue_keys, [key]);
        }
        assert!(missing.unwrap().into_inner().facts.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn agent_phone_listener_requires_local_grant_and_starts_from_host_defaults() {
        use gitterm_core::remote::phone::{
            agent_host::CONTINUE_CAPABILITY,
            settings::{CAPABILITIES_HEADER, SETTINGS_CAPABILITY, START_CAPABILITY},
        };
        use hyper::{Body, Client, StatusCode};
        use serde_json::{json, Value};

        let dir = tempfile::tempdir().unwrap();
        let desktop = dir.path().join("desktop");
        std::fs::create_dir(&desktop).unwrap();
        workspace_fixture(&desktop, &[json!({})]);
        let settings = serde_json::from_value(json!({
            "chat": {"last": {"model": "sonnet", "effort": "high"}}
        }))
        .unwrap();
        gitterm_core::host_view::publish(
            &desktop,
            gitterm_core::host_view::HostView {
                settings: Arc::new(settings),
                guidelines: Default::default(),
                profiles: None,
            },
        );
        let config = PhoneServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            store_dir: dir.path().join("agent"),
            required: true,
            apns: None,
            app_config_root: None,
        };
        std::fs::create_dir(&config.store_dir).unwrap();
        let (service, spawned) = fake_chat_service();
        let mut service = service
            .with_local_host(&config.store_dir, "own-token".into())
            .unwrap();
        let local = &service.local.as_ref().unwrap().0;
        let root = dir.path().canonicalize().unwrap();
        let paths = super::super::workspace_catalog::import::ImportPaths {
            source: desktop.canonicalize().unwrap(),
            agent: config.store_dir.canonicalize().unwrap(),
            legacy_live_record: root.join("unused-activation"),
            backups: root.join("unused-backups"),
        };
        let document =
            serde_json::from_slice(&std::fs::read(desktop.join("workspaces.json")).unwrap())
                .unwrap();
        super::super::workspace_catalog::initialize(
            &paths.agent,
            super::super::workspace_catalog::Activation {
                source: paths.source.clone(),
                source_identity: None,
                backup: None,
                source_file: None,
                replaces: None,
            },
            document,
        )
        .unwrap();
        let catalog = CatalogService::start(
            paths,
            Arc::new("catalog-owner".into()),
            Arc::new("remote-token".into()),
            None,
        )
        .await
        .unwrap();
        local.install_workspace_catalog(catalog.writer());
        service.catalog = Some(catalog);
        let service = service
            .with_phone_listener(&config, desktop, dir.path().join("home"))
            .unwrap();

        let pairing_request = |token, peer| {
            phone_rpc_request(
                CreatePhonePairingRequest {
                    device_name: "fixture".into(),
                    scope: "act".into(),
                    chat_start_grant: true,
                },
                token,
                peer,
            )
        };
        for (token, peer) in [
            ("remote-token", "127.0.0.1:1"),
            ("own-token", "192.0.2.1:1"),
        ] {
            let denied = service
                .create_phone_pairing(pairing_request(token, peer))
                .await
                .unwrap_err();
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        }
        let pairing = service
            .create_phone_pairing(pairing_request("own-token", "127.0.0.1:1"))
            .await
            .unwrap()
            .into_inner();
        let (base, _) = pairing.pairing_url.split_once("/pair#").unwrap();
        let http = Client::new();
        let paired = http
            .request(
                hyper::Request::post(format!("{base}/api/pair"))
                    .body(Body::from(json!({"code": pairing.short_code}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(paired.status(), StatusCode::OK);
        let paired: Value =
            serde_json::from_slice(&hyper::body::to_bytes(paired).await.unwrap()).unwrap();
        let authorization = format!("Bearer {}", paired["token"].as_str().unwrap());
        let capabilities =
            format!("{START_CAPABILITY},{SETTINGS_CAPABILITY},{CONTINUE_CAPABILITY}");
        let listing = http
            .request(
                hyper::Request::get(format!("{base}/api/chats"))
                    .header("authorization", &authorization)
                    .header(CAPABILITIES_HEADER, &capabilities)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listing.status(), StatusCode::OK);
        let listing: Value =
            serde_json::from_slice(&hyper::body::to_bytes(listing).await.unwrap()).unwrap();
        for capability in [START_CAPABILITY, SETTINGS_CAPABILITY, CONTINUE_CAPABILITY] {
            assert!(listing["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability)));
        }

        let workspace_uid = listing["workspaces"][0]["id"].as_str().unwrap();
        let session_uid = uuid::Uuid::new_v4().to_string();
        let body = json!({"session_uid": session_uid, "launch_overrides": {}});
        let post = || {
            hyper::Request::post(format!("{base}/api/workspaces/{workspace_uid}/chats"))
                .header("authorization", &authorization)
                .header(CAPABILITIES_HEADER, START_CAPABILITY)
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let mut previous = None;
        for _ in 0..2 {
            let response = http.request(post()).await.unwrap();
            let status = response.status();
            let body = hyper::body::to_bytes(response).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let receipt: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                receipt["settings"],
                json!({"model":"sonnet","effort":"high","permission_mode":"default"})
            );
            if let Some(previous) = previous.replace(receipt.clone()) {
                assert_eq!(receipt, previous);
            }
        }
        let spawned = spawned.lock().unwrap();
        assert_eq!(spawned.len(), 1);
        let config = &spawned[0].2;
        assert_eq!(config.model.as_deref(), Some("sonnet"));
        assert_eq!(config.effort.as_deref(), Some("high"));
        assert_eq!(config.permission_mode, "default");
    }

    #[tokio::test]
    async fn phone_host_capability_and_local_panel_rpcs_work_while_disabled() {
        use super::super::protocol::v6::PhoneHostRequest;
        let local_request = |value, token| phone_rpc_request(value, token, "127.0.0.1:1");
        let dir = tempfile::tempdir().unwrap();
        let desktop = dir.path().join("desktop");
        let config = PhoneServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            store_dir: dir.path().join("agent"),
            required: true,
            apns: None,
            app_config_root: None,
        };
        std::fs::create_dir_all(&config.store_dir).unwrap();
        let mut service = GitTermAgentService::new("fixture".into())
            .with_local_host(&config.store_dir, "own-token".into())
            .unwrap();
        let host = Arc::new(super::super::phone_http::AgentPhoneHost::new(
            (**service.claude_chats()).clone(),
            dir.path().join("recordings"),
            desktop.clone(),
            dir.path().join("home"),
        ));
        let controller = super::super::phone_http::AgentPhoneController::new(
            &config,
            desktop,
            "fixture".into(),
            host,
        )
        .unwrap();
        service.phone_host = Some(controller.clone());
        assert!(capabilities_of(&service)
            .await
            .iter()
            .any(|c| c == super::super::phone_http::PHONE_HOST_CAPABILITY));
        let denied = service
            .create_phone_pairing(phone_rpc_request(
                CreatePhonePairingRequest {
                    device_name: "fixture".into(),
                    scope: "act".into(),
                    chat_start_grant: true,
                },
                "remote-token",
                "127.0.0.1:1",
            ))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        let pairing = service
            .create_phone_pairing(phone_rpc_request(
                CreatePhonePairingRequest {
                    device_name: "fixture".into(),
                    scope: "full".into(),
                    chat_start_grant: true,
                },
                "own-token",
                "127.0.0.1:1",
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(pairing.pairing_url.starts_with("http://127.0.0.1:"));
        let paired = controller.phones.redeem(&pairing.short_code).unwrap();
        assert!(paired.phone.chat_start_grant);
        assert!(
            service
                .list_phones(Request::new(ListPhonesRequest {}))
                .await
                .unwrap()
                .into_inner()
                .phones[0]
                .chat_start_grant
        );
        let request = local_request(
            PhoneHostRequest {
                enabled: Some(false),
            },
            "remote-token",
        );
        assert_eq!(
            service.phone_host(request).await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        let request = local_request(
            PhoneHostRequest {
                enabled: Some(false),
            },
            "own-token",
        );
        assert!(
            !service
                .phone_host(request)
                .await
                .unwrap()
                .into_inner()
                .enabled
        );
        assert!(capabilities_of(&service)
            .await
            .iter()
            .any(|c| c == super::super::phone_http::PHONE_HOST_CAPABILITY));
        assert_eq!(
            service
                .list_phones(Request::new(ListPhonesRequest {}))
                .await
                .unwrap()
                .into_inner()
                .phones
                .len(),
            1
        );
        assert!(
            service
                .revoke_phone(Request::new(RevokePhoneRequest {
                    id: paired.phone.id
                }))
                .await
                .unwrap()
                .into_inner()
                .revoked
        );
        assert!(controller.phones.authenticate(&paired.token).is_none());
        assert_eq!(
            service
                .create_phone_pairing(Request::new(CreatePhonePairingRequest {
                    device_name: "fixture".into(),
                    scope: "view".into(),
                    chat_start_grant: false,
                }))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
        let request = local_request(
            PhoneHostRequest {
                enabled: Some(true),
            },
            "own-token",
        );
        assert!(
            service
                .phone_host(request)
                .await
                .unwrap()
                .into_inner()
                .enabled
        );
    }

    #[tokio::test]
    async fn phone_rpcs_pair_list_and_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let phones = PhoneRegistry::load(dir.path()).unwrap();
        let service =
            GitTermAgentService::new("test-agent".to_string()).with_phone_access(PhoneAccess {
                phones: phones.clone(),
                base_url: "http://100.64.0.1:7778".into(),
            });
        assert!(capabilities_of(&service)
            .await
            .contains(&PHONE_CAPABILITY.to_string()));

        let status = service
            .create_phone_pairing(Request::new(CreatePhonePairingRequest {
                device_name: "phone".into(),
                scope: "admin".into(),
                chat_start_grant: false,
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);

        let status = service
            .create_phone_pairing(Request::new(CreatePhonePairingRequest {
                device_name: "phone".into(),
                scope: "full".into(),
                chat_start_grant: false,
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);

        // A pairing grants the scope asked for.
        let pairing = service
            .create_phone_pairing(Request::new(CreatePhonePairingRequest {
                device_name: "Fixture phone".into(),
                scope: "act".into(),
                chat_start_grant: false,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(pairing.scope, "act");
        assert_eq!(
            pairing.pairing_url,
            format!("http://100.64.0.1:7778/pair#{}", pairing.code)
        );
        assert_eq!(pairing.short_code.len(), 9);
        assert_eq!(pairing.short_code.as_bytes()[4], b'-');
        let paired = phones.redeem(&pairing.code).unwrap();

        let listed = service
            .list_phones(Request::new(ListPhonesRequest {}))
            .await
            .unwrap()
            .into_inner()
            .phones;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Fixture phone");
        assert_eq!(listed[0].scope, "act");

        let revoked = service
            .revoke_phone(Request::new(RevokePhoneRequest {
                id: listed[0].id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(revoked.revoked);
        assert!(phones.authenticate(&paired.token).is_none());
        let again = service
            .revoke_phone(Request::new(RevokePhoneRequest {
                id: listed[0].id.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!again.revoked);
    }

    #[tokio::test]
    async fn claude_chat_history_rejects_bad_ids_and_misses() {
        let service = GitTermAgentService::new("test-agent".to_string());
        let status = service
            .claude_chat_history(Request::new(ClaudeChatHistoryRequest {
                session_id: "../../secrets".to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        let status = service
            .claude_chat_history(Request::new(ClaudeChatHistoryRequest {
                session_id: uuid::Uuid::new_v4().to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::NotFound);
    }

    #[allow(clippy::result_large_err)]
    #[tokio::test]
    async fn claude_chat_rpcs_require_the_bearer_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_token = Arc::new("secret".to_string());
        let authenticated_service = GitTermAgentServer::with_interceptor(
            GitTermAgentService::new("test-agent".to_string()),
            move |request: Request<()>| {
                if is_authorized_metadata(request.metadata(), expected_token.as_str()) {
                    Ok(request)
                } else {
                    Err(Status::unauthenticated("missing or invalid bearer token"))
                }
            },
        );
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(authenticated_service)
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = GitTermAgentClient::new(channel);

        let status = client
            .claude_chat_history(Request::new(ClaudeChatHistoryRequest {
                session_id: "abc".to_string(),
            }))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);

        let start = ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::StartJson(
                start_json("/tmp").to_string(),
            )),
        };
        let status = client
            .claude_chat(Request::new(tokio_stream::once(start)))
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);

        // Authorized, a bad start is refused before any process starts.
        let bad = ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::CommandJson(
                r#"{"type":"interrupt"}"#.to_string(),
            )),
        };
        let mut request = Request::new(tokio_stream::once(bad));
        request
            .metadata_mut()
            .insert("authorization", "Bearer secret".parse().unwrap());
        let status = client.claude_chat(request).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);

        server.abort();
    }

    #[allow(clippy::result_large_err)]
    #[tokio::test]
    async fn grpc_client_can_call_authenticated_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let expected_token = Arc::new("secret".to_string());
        let service = GitTermAgentService::new("test-agent".to_string());
        let authenticated_service =
            GitTermAgentServer::with_interceptor(service, move |request: Request<()>| {
                if is_authorized_metadata(request.metadata(), expected_token.as_str()) {
                    Ok(request)
                } else {
                    Err(Status::unauthenticated("missing or invalid bearer token"))
                }
            });

        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(authenticated_service)
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });

        let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = GitTermAgentClient::new(channel);
        let mut request = Request::new(HandshakeRequest {
            client_name: "test-client".to_string(),
            client_version: "0.0.0".to_string(),
            protocol_version: PROTOCOL_VERSION,
        });
        request
            .metadata_mut()
            .insert("authorization", "Bearer secret".parse().unwrap());

        let response = client.handshake(request).await.unwrap().into_inner();
        assert_eq!(response.agent_name, "test-agent");
        assert_eq!(response.protocol_version, PROTOCOL_VERSION);

        server.abort();
    }
}

#[cfg(test)]
#[path = "task_host_link_tests.rs"]
mod task_host_link_tests;

#[cfg(test)]
#[path = "server_r4_tests.rs"]
mod r4_tests;

#[cfg(test)]
#[path = "task_owner_tests.rs"]
mod task_owner_tests;

#[cfg(all(test, target_os = "macos"))]
#[path = "repo_feed_tests.rs"]
mod repo_feed_tests;
