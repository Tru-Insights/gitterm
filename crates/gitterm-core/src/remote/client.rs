//! Neutral V6 remote transport. Credential lookup and host version are supplied by the host.

use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::Request;

use super::phone_panel::{PairedPhoneInfo, PhonePairing};
use super::protocol::v6::git_term_agent_client::GitTermAgentClient;
use super::protocol::v6::GitDiffRequest;
use super::protocol::v6::GitStatusRequest;
use super::protocol::v6::HandshakeRequest;
use super::protocol::v6::ListDirRequest;
use super::protocol::v6::ReadFileRequest;
use super::protocol::v6::{
    claude_chat_client_message, terminal_input, AttachRequest, ChatEntry, ChatPreviewRequest,
    ClaudeChatAttach, ClaudeChatClientMessage, ClaudeChatHistoryRequest, ClaudeChatState, EnvVar,
    ListChatsRequest, ListClaudeChatsRequest, ListSessionsRequest, Resize, StartSessionRequest,
    StopSessionRequest, TerminalInput,
};
use super::protocol::v6::{CreatePhonePairingRequest, ListPhonesRequest, RevokePhoneRequest};
/// V6 wire protocol version, pinned against the host server in fixture tests.
pub const PROTOCOL_VERSION: u32 = 1;

/// A local workspace on the agent's own Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentWorkspace {
    pub workspace_uid: Option<String>,
    pub agent_enabled: bool,
    pub name: String,
    pub dir: String,
    pub repos: Vec<String>,
    pub color: String,
}

/// The agent's side of a remote Claude chat: one harness event as JSON
/// per item, in order (TRU-152).
pub type ClaudeChatEventStream = std::pin::Pin<
    Box<dyn tokio_stream::Stream<Item = Result<String, RemoteAgentClientError>> + Send>,
>;

/// The agent's side of an attached Claude chat ("claude_chat_persistent"):
/// `opened` first, then events with their seq.
pub type ClaudeChatFrameStream = std::pin::Pin<
    Box<dyn tokio_stream::Stream<Item = Result<ClaudeChatFrame, RemoteAgentClientError>> + Send>,
>;

/// How an attached chat stream opens: a chat by id after a seq, or a start
/// (which the agent turns into an attach when its resume id is running).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeChatOpen {
    Chat {
        chat_id: String,
        after_seq: Option<u64>,
    },
    AcpChat {
        chat_id: String,
        after_seq: u64,
        runtime_generation: String,
    },
    Start {
        start_json: String,
    },
}

/// The agent's answer to an attach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeChatOpened {
    pub chat_id: String,
    /// Joined a chat that was already running.
    pub attached: bool,
    /// Empty until Claude reports it.
    pub claude_session_id: String,
    pub head_seq: u64,
    /// The events after the requested seq are gone: reload the history.
    pub gap: bool,
    pub runtime_generation: Option<String>,
    pub read_only_reason: Option<String>,
}

/// One message of an attached chat stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeChatFrame {
    Opened(ClaudeChatOpened),
    Checkout {
        context: crate::chat::types::CheckoutContext,
        seq: Option<u64>,
    },
    /// A harness event as JSON. `seq` 0 is a notice for this stream only;
    /// `redelivered` repeats an event the stream's position covers.
    Event {
        json: String,
        seq: u64,
        redelivered: bool,
    },
}

/// What a running chat is doing, from `ListClaudeChats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunningClaudeChatState {
    Idle,
    TurnRunning,
    AwaitingInput,
}

/// A Claude chat the agent is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningClaudeChat {
    pub chat_id: String,
    /// Empty until Claude reports it.
    pub claude_session_id: String,
    pub cwd: String,
    pub state: RunningClaudeChatState,
    pub created_unix_secs: u64,
    pub last_activity_unix_secs: u64,
    pub attached_clients: u32,
    pub workspace: String,
    pub session_uid: String,
}

#[derive(Debug, Clone)]
pub struct RemoteAgentClientConfig {
    pub remote_id: String,
    pub name: String,
    pub endpoint: String,
    pub token_ref: String,
}

impl From<super::config::RemoteAgentConfig> for RemoteAgentClientConfig {
    /// The transport identity of a saved remote; the token stays a reference.
    fn from(agent: super::config::RemoteAgentConfig) -> Self {
        let token_ref = match agent.auth {
            super::config::RemoteAgentAuthConfig::Token { token_ref } => token_ref,
        };
        Self {
            remote_id: agent.id,
            name: agent.name,
            endpoint: agent.endpoint,
            token_ref,
        }
    }
}

/// P3 task API DTOs. JSON responses retain the task MCP result shape.
/// These contracts are available before the agent advertises `task_host`.
pub use super::protocol::v6::{
    host_action_request::Action as HostAction, publish_task_action, ArchiveFinishedTasksAction,
    ArchiveTaskAction, CancelTaskQueueAction, CleanupTaskWorktreeAction, CloseWorkerAction,
    DismissDelegationAction, HostActionRequest, HostActionResponse, IndexOlderChatsAction,
    LaunchFromUiAction, PrWatchAction, PublishTaskAction, ReleaseWorkerFolderAction,
    ResumeTaskWorkerAction, SendDelegationAction, SetRoutingPinAction, StopTaskAction,
    TaskControlRequest, TaskControlResponse, TaskPresenceUpdate, TaskProgressRow,
    TaskProgressUpdate, TaskWorkerRow, TaskWorkspaceScope, WatchTasksEvent, WatchTasksRequest,
};

pub const CHAT_FACTS_CAPABILITY: &str = "chat_facts_v1";
pub const PRS_CAPABILITY: &str = "prs_v2";
pub const PLAN_LIMITS_CAPABILITY: &str = "plan_limits_v1";
pub use super::protocol::v6::{
    pr_change, ChatFact, ChatFactId, PrRevision, WatchPrsEvent, WatchPrsRequest,
};

#[derive(serde::Deserialize, serde::Serialize)]
pub struct ResumedTaskWorker {
    pub task_id: String,
    pub task_session_id: String,
    pub conversation_id: String,
    pub agent_session_id: String,
    pub workspace: String,
    pub worktree: std::path::PathBuf,
}

pub const TASK_HOST_CAPABILITY: &str = "task_host";
pub const AGENT_TASK_STORE_CAPABILITY: &str = "agent_task_store_v1";
pub const TASK_HANDOFF_WAITING_FOR_DESKTOP: &str = "Quit GitTerm so tasks can move to the agent";

pub use super::state::RemoteAgentHandshake;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentDirectory {
    pub remote_id: String,
    pub workspace_id: String,
    pub root: String,
    pub current_dir: String,
    pub entries: Vec<RemoteAgentDirEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentDirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// False from agents that predate the field.
    pub is_git_repo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentGitStatus {
    pub remote_id: String,
    pub root: String,
    pub is_git_repo: bool,
    pub repo_name: String,
    pub branch_name: String,
    pub staged: Vec<RemoteAgentGitFile>,
    pub unstaged: Vec<RemoteAgentGitFile>,
    pub untracked: Vec<RemoteAgentGitFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentGitFile {
    pub path: String,
    pub status: String,
    pub is_staged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentDiff {
    pub remote_id: String,
    pub file_path: String,
    pub staged: bool,
    pub lines: Vec<crate::git_diff::FileDiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentSession {
    pub session_id: String,
    pub workspace_id: String,
    pub kind: String,
    pub command: String,
    pub cwd: String,
    pub git_root: Option<String>,
    pub running: bool,
    pub exit_code: i32,
    pub created_unix_secs: u64,
    pub read_only: Option<TerminalReadOnly>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalReadOnly {
    pub notice: String,
    pub history: Vec<crate::chats::ChatPreviewMessage>,
}

/// An attached session: the input/resize sender plus the live output
/// stream (scrollback replay arrives first).
pub type TerminalAttachment = (
    tokio::sync::mpsc::Sender<TerminalSend>,
    std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<TerminalRecv, RemoteAgentClientError>> + Send>,
    >,
);

/// Messages the attach bridge sends after the initial attach.
#[derive(Debug, Clone)]
pub enum TerminalSend {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// Output events received from an attached session.
#[derive(Debug, Clone)]
pub enum TerminalRecv {
    Data(prost::bytes::Bytes),
    Replay {
        data: prost::bytes::Bytes,
        modes: prost::bytes::Bytes,
        agent_instance: String,
        position: Option<super::protocol::v6::TerminalOutputPosition>,
    },
    Exited(i32),
    RunUrl(String),
    Folder(super::protocol::v6::TerminalFolder),
}

/// Share one terminal connection per endpoint on the caller's I/O runtime.
/// The last attachment dropping also releases its connection.
#[derive(Default)]
pub struct TerminalChannels {
    channels: std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<Channel>>>,
}

impl TerminalChannels {
    fn channel(&self, endpoint: &str) -> Result<std::sync::Arc<Channel>, RemoteAgentClientError> {
        let mut channels = self.channels.lock().expect("terminal channels poisoned");
        if let Some(channel) = channels.get(endpoint).and_then(std::sync::Weak::upgrade) {
            return Ok(channel);
        }
        channels.retain(|_, channel| channel.strong_count() != 0);
        let endpoint_config = long_lived_endpoint(endpoint, Some(1024 * 1024))?
            .initial_connection_window_size(16 * 1024 * 1024);
        let channel = std::sync::Arc::new(endpoint_config.connect_lazy());
        channels.insert(endpoint.to_owned(), std::sync::Arc::downgrade(&channel));
        Ok(channel)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentFileContent {
    pub remote_id: String,
    pub path: String,
    pub data: Vec<u8>,
    /// Full on-disk size, which can exceed `data.len()` when truncated.
    pub total_size: u64,
    pub truncated: bool,
}

#[derive(Clone)]
pub struct RemoteAgentBackend {
    config: RemoteAgentClientConfig,
    transport: BackendTransport,
    client_version: &'static str,
}

#[derive(Clone)]
enum BackendTransport {
    Direct(fn(&str) -> Result<String, RemoteAgentClientError>),
    OwnerRoot(std::sync::Arc<super::local_owner::shared::OwnerRoot>),
    OwnerChannel(Channel),
    Enrolled {
        session: super::stage4_client::Stage4Session,
        relay: bool,
    },
}

impl std::fmt::Debug for RemoteAgentBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteAgentBackend")
            .field("remote_id", &self.config.remote_id)
            .field("endpoint", &self.config.endpoint)
            .finish_non_exhaustive()
    }
}

pub use super::protocol::v6::PhoneHostResponse;
pub const PHONE_HOST_CAPABILITY: &str = "phone_host";

impl RemoteAgentBackend {
    pub async fn phone_host(
        &self,
        enabled: Option<bool>,
    ) -> Result<PhoneHostResponse, RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::PhoneHostRequest { enabled });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        GitTermAgentClient::new(channel)
            .phone_host(request)
            .await
            .map(|r| r.into_inner())
            .map_err(|e| RemoteAgentClientError::new(format!("phone_host failed: {}", e.message())))
    }

    /// A one-time pairing for a phone named `device_name` (capability
    /// "phone").
    pub async fn create_phone_pairing(
        &self,
        device_name: String,
        scope: String,
    ) -> Result<PhonePairing, RemoteAgentClientError> {
        self.create_phone_pairing_with_grant(device_name, scope, false)
            .await
    }

    pub async fn create_phone_pairing_with_grant(
        &self,
        device_name: String,
        scope: String,
        chat_start_grant: bool,
    ) -> Result<PhonePairing, RemoteAgentClientError> {
        let mut request = Request::new(CreatePhonePairingRequest {
            device_name,
            scope,
            chat_start_grant,
        });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .create_phone_pairing(request)
            .await
            .map_err(|err| {
                RemoteAgentClientError::new(format!(
                    "create_phone_pairing failed: {}",
                    err.message()
                ))
            })?
            .into_inner();
        // The long code itself is only ever used inside the URL.
        Ok(PhonePairing {
            pairing_url: response.pairing_url,
            expires_unix_secs: response.expires_unix_secs,
            scope: response.scope,
            short_code: response.short_code,
        })
    }

    /// The phones paired with the agent (capability "phone").
    pub async fn list_phones(&self) -> Result<Vec<PairedPhoneInfo>, RemoteAgentClientError> {
        let mut request = Request::new(ListPhonesRequest {});
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .list_phones(request)
            .await
            .map_err(|err| {
                RemoteAgentClientError::new(format!("list_phones failed: {}", err.message()))
            })?
            .into_inner();
        Ok(response
            .phones
            .into_iter()
            .map(|phone| PairedPhoneInfo {
                id: phone.id,
                name: phone.name,
                scope: phone.scope,
                chat_start_grant: phone.chat_start_grant,
                created_unix_secs: phone.created_unix_secs,
                last_seen_unix_secs: phone.last_seen_unix_secs,
            })
            .collect())
    }

    /// Revoke a paired phone; `false` when the agent had no phone `id`.
    pub async fn revoke_phone(&self, id: String) -> Result<bool, RemoteAgentClientError> {
        let mut request = Request::new(RevokePhoneRequest { id });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .revoke_phone(request)
            .await
            .map_err(|err| {
                RemoteAgentClientError::new(format!("revoke_phone failed: {}", err.message()))
            })?
            .into_inner();
        Ok(response.revoked)
    }
    pub fn new(
        config: RemoteAgentClientConfig,
        resolve_token_ref: fn(&str) -> Result<String, RemoteAgentClientError>,
        client_version: &'static str,
    ) -> Self {
        Self {
            config,
            transport: BackendTransport::Direct(resolve_token_ref),
            client_version,
        }
    }

    pub fn local_owner(
        mut config: RemoteAgentClientConfig,
        agent_root: std::path::PathBuf,
        client_version: &'static str,
    ) -> Self {
        config.token_ref.clear();
        Self {
            config,
            transport: BackendTransport::OwnerRoot(super::local_owner::shared::OwnerRoot::at(
                agent_root,
            )),
            client_version,
        }
    }

    pub fn from_owner_channel(channel: Channel, client_version: &'static str) -> Self {
        Self {
            config: RemoteAgentClientConfig {
                remote_id: String::new(),
                name: "This Mac".into(),
                endpoint: String::new(),
                token_ref: String::new(),
            },
            transport: BackendTransport::OwnerChannel(channel),
            client_version,
        }
    }

    pub(super) fn enrolled(
        mut config: RemoteAgentClientConfig,
        session: super::stage4_client::Stage4Session,
        relay: bool,
    ) -> Self {
        config.token_ref.clear();
        Self {
            config,
            transport: BackendTransport::Enrolled { session, relay },
            client_version: env!("CARGO_PKG_VERSION"),
        }
    }

    pub fn for_connection(&self, config: RemoteAgentClientConfig) -> Option<Self> {
        match &self.transport {
            BackendTransport::Enrolled { session, .. } => {
                Some(Self::enrolled(config, session.clone(), true))
            }
            _ => None,
        }
    }

    pub(super) async fn channel(&self) -> Result<Channel, RemoteAgentClientError> {
        match &self.transport {
            BackendTransport::Direct(_) => connect_channel(&self.config.endpoint).await,
            BackendTransport::OwnerRoot(root) => root.channel().await,
            BackendTransport::OwnerChannel(channel) => Ok(channel.clone()),
            BackendTransport::Enrolled { session, .. } => Ok(session.channel()),
        }
    }

    pub(super) async fn stream_channel(
        &self,
        receive_window: Option<u32>,
    ) -> Result<Channel, RemoteAgentClientError> {
        match &self.transport {
            BackendTransport::Direct(_) => {
                connect_long_lived_channel(&self.config.endpoint, receive_window).await
            }
            _ => self.channel().await,
        }
    }

    pub fn config(&self) -> &RemoteAgentClientConfig {
        &self.config
    }

    pub async fn handshake(&self) -> Result<RemoteAgentHandshake, RemoteAgentClientError> {
        self.handshake_with_task_activity()
            .await
            .map(|(handshake, _)| handshake)
    }

    /// Service-maintenance health includes task activity without changing the
    /// connection-authority DTO used by chat and workspace consumers.
    pub async fn handshake_with_task_activity(
        &self,
    ) -> Result<(RemoteAgentHandshake, u64), RemoteAgentClientError> {
        self.handshake_inner(None).await
    }

    pub async fn handshake_from_local_desktop(
        &self,
    ) -> Result<RemoteAgentHandshake, RemoteAgentClientError> {
        if !self
            .config
            .endpoint
            .strip_prefix("http://")
            .and_then(|endpoint| endpoint.parse::<std::net::SocketAddr>().ok())
            .is_some_and(|endpoint| endpoint.ip().is_loopback())
        {
            return Err(RemoteAgentClientError::new(
                "Local desktop handshake requires a loopback agent",
            ));
        }
        self.handshake_inner(Some(std::process::id()))
            .await
            .map(|(handshake, _)| handshake)
    }

    async fn handshake_inner(
        &self,
        desktop_pid: Option<u32>,
    ) -> Result<(RemoteAgentHandshake, u64), RemoteAgentClientError> {
        let mut request = Request::new(HandshakeRequest {
            client_name: "GitTerm V6 desktop".to_string(),
            client_version: self.client_version.to_string(),
            protocol_version: PROTOCOL_VERSION,
        });

        self.authorize_route(&mut request)?;
        let token = request
            .metadata()
            .get(super::metadata::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_owned();
        let channel = self.channel().await?;
        let mut client = GitTermAgentClient::new(channel);
        if let Some(pid) = desktop_pid {
            local_desktop_headers(&mut request, pid);
        }

        let response = client
            .handshake(request)
            .await
            .map_err(|err| {
                // Do not retain peer metadata/details: they can echo credentials too.
                let message = if token.is_empty() {
                    err.message().to_string()
                } else {
                    err.message().replace(&token, "[redacted]")
                };
                rpc_failed("handshake", tonic::Status::new(err.code(), message))
            })?
            .into_inner();

        Ok((
            RemoteAgentHandshake {
                remote_id: self.config.remote_id.clone(),
                endpoint: self.config.endpoint.clone(),
                agent_name: response.agent_name,
                agent_version: response.agent_version,
                protocol_version: response.protocol_version,
                capabilities: response.capabilities,
                home_dir: response.home_dir,
                owns_tasks: response.owns_tasks,
                task_host_error: response.task_host_error,
            },
            response.task_activity,
        ))
    }

    pub async fn list_dir(
        &self,
        workspace_id: String,
        root: String,
        current_dir: String,
        show_hidden: bool,
    ) -> Result<RemoteAgentDirectory, RemoteAgentClientError> {
        let mut request = Request::new(ListDirRequest {
            workspace_id,
            root,
            current_dir,
            show_hidden,
            ..Default::default()
        });

        self.authorize_route(&mut request)?;
        let mut client = GitTermAgentClient::new(self.channel().await?);

        let response = client
            .list_dir(request)
            .await
            .map_err(|err| workspace_rpc_failed("list_dir", err, &self.config.name))?
            .into_inner();

        Ok(RemoteAgentDirectory {
            remote_id: self.config.remote_id.clone(),
            workspace_id: response.workspace_id,
            root: response.root,
            current_dir: response.current_dir,
            entries: response
                .entries
                .into_iter()
                .map(|entry| RemoteAgentDirEntry {
                    name: entry.name,
                    path: entry.path,
                    is_dir: entry.is_dir,
                    is_git_repo: entry.is_git_repo,
                })
                .collect(),
        })
    }

    pub async fn read_file(
        &self,
        workspace_id: String,
        root: String,
        path: String,
        max_bytes: u64,
    ) -> Result<RemoteAgentFileContent, RemoteAgentClientError> {
        let mut request = Request::new(ReadFileRequest {
            workspace_id,
            root,
            path: path.clone(),
            max_bytes,
            ..Default::default()
        });

        self.authorize_route(&mut request)?;
        let mut client = GitTermAgentClient::new(self.channel().await?);

        let mut stream = client
            .read_file(request)
            .await
            .map_err(|err| workspace_rpc_failed("read_file", err, &self.config.name))?
            .into_inner();

        let mut data = Vec::new();
        let mut total_size = 0u64;
        let mut truncated = false;
        while let Some(chunk) = stream
            .message()
            .await
            .map_err(|err| rpc_failed("read_file stream", err))?
        {
            total_size = chunk.total_size;
            truncated = chunk.truncated;
            data.extend_from_slice(&chunk.data);
        }

        Ok(RemoteAgentFileContent {
            remote_id: self.config.remote_id.clone(),
            path,
            data,
            total_size,
            truncated,
        })
    }

    pub async fn git_status(
        &self,
        workspace_id: String,
        root: String,
    ) -> Result<RemoteAgentGitStatus, RemoteAgentClientError> {
        let mut request = Request::new(GitStatusRequest { workspace_id, root });

        self.authorize_route(&mut request)?;
        let mut client = GitTermAgentClient::new(self.channel().await?);

        let response = client
            .git_status(request)
            .await
            .map_err(|err| workspace_rpc_failed("git_status", err, &self.config.name))?
            .into_inner();

        let map = |file: super::protocol::v6::GitFileStatus| RemoteAgentGitFile {
            path: file.path,
            status: file.status,
            is_staged: file.is_staged,
        };
        Ok(RemoteAgentGitStatus {
            remote_id: self.config.remote_id.clone(),
            root: response.root,
            is_git_repo: response.is_git_repo,
            repo_name: response.repo_name,
            branch_name: response.branch_name,
            staged: response.staged.into_iter().map(map).collect(),
            unstaged: response.unstaged.into_iter().map(map).collect(),
            untracked: response.untracked.into_iter().map(map).collect(),
        })
    }

    pub async fn git_diff(
        &self,
        workspace_id: String,
        root: String,
        file_path: String,
        staged: bool,
    ) -> Result<RemoteAgentDiff, RemoteAgentClientError> {
        let mut request = Request::new(GitDiffRequest {
            workspace_id,
            root,
            file_path,
            staged,
        });

        self.authorize_route(&mut request)?;
        let mut client = GitTermAgentClient::new(self.channel().await?);

        let response = client
            .git_diff(request)
            .await
            .map_err(|err| workspace_rpc_failed("git_diff", err, &self.config.name))?
            .into_inner();

        use super::protocol::v6::GitDiffLineKind;
        let lines = response
            .lines
            .into_iter()
            .map(|line| crate::git_diff::FileDiffLine {
                content: line.content,
                kind: match GitDiffLineKind::try_from(line.kind) {
                    Ok(GitDiffLineKind::Addition) => crate::git_diff::DiffLineKind::Addition,
                    Ok(GitDiffLineKind::Deletion) => crate::git_diff::DiffLineKind::Deletion,
                    Ok(GitDiffLineKind::Header) => crate::git_diff::DiffLineKind::Header,
                    _ => crate::git_diff::DiffLineKind::Context,
                },
                old_line: (line.old_line > 0).then_some(line.old_line),
                new_line: (line.new_line > 0).then_some(line.new_line),
            })
            .collect();

        Ok(RemoteAgentDiff {
            remote_id: self.config.remote_id.clone(),
            file_path: response.file_path,
            staged: response.staged,
            lines,
        })
    }

    /// The agent machine's chat index (TRU-78): entries in the same
    /// shape the desktop builds locally, with paths that are only
    /// meaningful on the agent's machine.
    pub async fn list_chats(
        &self,
    ) -> Result<Vec<crate::chats::ChatIndexEntry>, RemoteAgentClientError> {
        let mut request = Request::new(ListChatsRequest {});
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .list_chats(request)
            .await
            .map_err(|err| rpc_failed("list_chats", err))?
            .into_inner();
        Ok(response
            .chats
            .into_iter()
            .filter_map(chat_entry_from_proto)
            .collect())
    }

    pub async fn chat_preview(
        &self,
        path: String,
        backend: crate::chats::ChatBackend,
    ) -> Result<crate::chats::ChatPreview, RemoteAgentClientError> {
        let mut request = Request::new(ChatPreviewRequest {
            path,
            backend: backend.label().to_string(),
        });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .chat_preview(request)
            .await
            .map_err(|err| rpc_failed("chat_preview", err))?
            .into_inner();
        Ok(crate::chats::ChatPreview {
            messages: response
                .messages
                .into_iter()
                .map(|message| crate::chats::ChatPreviewMessage {
                    is_user: message.is_user,
                    text: message.text,
                })
                .collect(),
            message_count: response.message_count,
        })
    }

    /// Task MCP ingress. Caller is a host-issued session uid; the server must
    /// validate provenance and deserialize operation_json as TaskControlOperation.
    /// Requires `task_host`; S0 servers return UNIMPLEMENTED.
    pub async fn task_control(
        &self,
        request: TaskControlRequest,
    ) -> Result<TaskControlResponse, RemoteAgentClientError> {
        let mut request = Request::new(request);
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        GitTermAgentClient::new(channel)
            .task_control(request)
            .await
            .map(|r| r.into_inner())
            .map_err(|err| rpc_failed("task_control", err))
    }

    /// Trusted UI action ingress; the agent still checks target ownership and
    /// card recipient authorization. Requires `task_host`.
    pub async fn host_action(
        &self,
        action: HostAction,
    ) -> Result<HostActionResponse, RemoteAgentClientError> {
        let internal_job = matches!(
            action,
            HostAction::IndexOlderChats(_) | HostAction::SnapshotMaintenance(_)
        );
        let mut request = Request::new(HostActionRequest {
            action: Some(action),
        });
        self.authorize(&mut request)?;
        let channel = if internal_job {
            self.stream_channel(None).await?
        } else {
            self.channel().await?
        };
        GitTermAgentClient::new(channel)
            .host_action(request)
            .await
            .map(|r| r.into_inner())
            .map_err(|err| rpc_failed("host_action", err))
    }

    /// Local operator controls, authenticated separately from browser MCP.
    pub async fn browser_ui(&self, request_json: String) -> Result<String, RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::BrowserUiRequest { request_json });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        GitTermAgentClient::new(channel)
            // Six retained full-page captures can exceed tonic's default 4 MiB.
            .max_decoding_message_size(usize::MAX)
            .browser_ui(request)
            .await
            .map(|r| r.into_inner().result_json)
            .map_err(|err| rpc_failed("browser_ui", err))
    }

    /// Full worker snapshots; on reconnect replace all rows and reset revision
    /// tracking. An ended stream invalidates live state. Requires `task_host`.
    pub async fn watch_tasks(
        &self,
    ) -> Result<tonic::Streaming<WatchTasksEvent>, RemoteAgentClientError> {
        self.watch_tasks_with_options(WatchTasksRequest::default())
            .await
    }

    pub async fn watch_tasks_with_pr_deltas(
        &self,
        pr_deltas: bool,
    ) -> Result<tonic::Streaming<WatchTasksEvent>, RemoteAgentClientError> {
        self.watch_tasks_with_options(WatchTasksRequest {
            pr_deltas,
            ..Default::default()
        })
        .await
    }

    pub async fn watch_tasks_with_options(
        &self,
        options: WatchTasksRequest,
    ) -> Result<tonic::Streaming<WatchTasksEvent>, RemoteAgentClientError> {
        let mut request = Request::new(options);
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        GitTermAgentClient::new(channel)
            // PR snapshots include the local chat/facts index.
            .max_decoding_message_size(usize::MAX)
            .watch_tasks(request)
            .await
            .map(|r| r.into_inner())
            .map_err(|err| rpc_failed("watch_tasks", err))
    }

    pub async fn watch_prs(
        &self,
        resume_revision: Option<PrRevision>,
    ) -> Result<tonic::Streaming<WatchPrsEvent>, RemoteAgentClientError> {
        let mut request = Request::new(WatchPrsRequest {
            resume_revision,
            page_size: 0,
        });
        self.authorize(&mut request)?;
        GitTermAgentClient::new(self.stream_channel(None).await?)
            .watch_prs(request)
            .await
            .map(|result| result.into_inner())
            .map_err(|error| rpc_failed("watch_prs", error))
    }

    pub async fn get_plan_limits(
        &self,
    ) -> Result<super::protocol::v6::GetPlanLimitsResponse, RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::GetPlanLimitsRequest {});
        self.authorize(&mut request)?;
        GitTermAgentClient::new(self.channel().await?)
            .get_plan_limits(request)
            .await
            .map(|result| result.into_inner())
            .map_err(|error| rpc_failed("get_plan_limits", error))
    }

    pub async fn get_usage_report(
        &self,
        window: crate::usage::UsageWindow,
    ) -> Result<crate::usage::UsageReport, RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::GetUsageReportRequest {
            window_days: window.days(),
        });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .max_decoding_message_size(usize::MAX)
            .get_usage_report(request)
            .await
            .map_err(|error| rpc_failed("get_usage_report", error))?
            .into_inner();
        tokio::task::spawn_blocking(move || serde_json::from_str(&response.report_json))
            .await
            .map_err(|error| RemoteAgentClientError::new(format!("Usage report worker: {error}")))?
            .map_err(|error| RemoteAgentClientError::new(format!("Read Usage report: {error}")))
    }

    pub async fn list_chat_facts(
        &self,
        chat_ids: Vec<super::protocol::v6::ChatFactId>,
    ) -> Result<super::protocol::v6::ListChatFactsResponse, RemoteAgentClientError> {
        self.read_chat_facts(super::protocol::v6::ListChatFactsRequest {
            chat_ids,
            include_snapshot_checkouts: false,
        })
        .await
    }

    pub async fn snapshot_checkouts(&self) -> Result<Vec<String>, RemoteAgentClientError> {
        self.read_chat_facts(super::protocol::v6::ListChatFactsRequest {
            chat_ids: Vec::new(),
            include_snapshot_checkouts: true,
        })
        .await
        .map(|response| response.snapshot_checkouts)
    }

    async fn read_chat_facts(
        &self,
        query: super::protocol::v6::ListChatFactsRequest,
    ) -> Result<super::protocol::v6::ListChatFactsResponse, RemoteAgentClientError> {
        let mut request = Request::new(query);
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        GitTermAgentClient::new(channel)
            .list_chat_facts(request)
            .await
            .map(|response| response.into_inner())
            .map_err(|error| rpc_failed("list_chat_facts", error))
    }

    /// Requires the additive `workspaces` handshake capability.
    pub async fn list_workspaces(&self) -> Result<Vec<AgentWorkspace>, RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::ListWorkspacesRequest {});
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .list_workspaces(request)
            .await
            .map_err(|err| rpc_failed("list_workspaces", err))?
            .into_inner();
        Ok(response
            .workspaces
            .into_iter()
            .map(|workspace| AgentWorkspace {
                workspace_uid: workspace.workspace_uid,
                agent_enabled: workspace.agent_enabled,
                name: workspace.name,
                dir: workspace.dir,
                repos: workspace.repos,
                color: workspace.color,
            })
            .collect())
    }

    /// Read-only summaries; requires the additive `worker_summaries` capability.
    pub async fn list_worker_summaries(
        &self,
        workspace: String,
    ) -> Result<Vec<super::protocol::v6::WorkerSummary>, RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::ListWorkerSummariesRequest {
            workspace,
            ..Default::default()
        });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        Ok(GitTermAgentClient::new(channel)
            .list_worker_summaries(request)
            .await
            .map_err(|err| rpc_failed("list_worker_summaries", err))?
            .into_inner()
            .workers)
    }

    /// Read-only grouped summaries; requires `worker_summaries_batch`.
    pub async fn list_worker_summaries_batch(
        &self,
        workspaces: Vec<String>,
    ) -> Result<Vec<super::protocol::v6::WorkspaceWorkerSummaries>, RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::ListWorkerSummariesRequest {
            workspaces,
            ..Default::default()
        });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        Ok(GitTermAgentClient::new(channel)
            .list_worker_summaries(request)
            .await
            .map_err(|err| rpc_failed("list_worker_summaries_batch", err))?
            .into_inner()
            .groups)
    }

    pub async fn watch_worker_summaries(
        &self,
        workspace_uids: Vec<String>,
        from: Option<super::protocol::v6::Stage7Cursor>,
    ) -> Result<
        tonic::Streaming<super::protocol::v6::WatchWorkerSummariesEvent>,
        RemoteAgentClientError,
    > {
        let mut request = Request::new(super::protocol::v6::WatchWorkerSummariesRequest {
            workspace_uids,
            from,
        });
        self.authorize_stage7(&mut request)?;
        GitTermAgentClient::new(self.stream_channel(None).await?)
            .watch_worker_summaries(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|error| watch_rpc_failed("watch_worker_summaries", error))
    }

    pub async fn list_sessions(
        &self,
        workspace_id: String,
    ) -> Result<Vec<RemoteAgentSession>, RemoteAgentClientError> {
        let mut request = Request::new(ListSessionsRequest { workspace_id });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .list_sessions(request)
            .await
            .map_err(|err| rpc_failed("list_sessions", err))?
            .into_inner();
        Ok(response
            .sessions
            .into_iter()
            .map(session_from_proto)
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_session(
        &self,
        workspace_id: String,
        cwd: String,
        kind: String,
        command: Vec<String>,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
    ) -> Result<RemoteAgentSession, RemoteAgentClientError> {
        self.start_unmanaged_terminal(
            workspace_id,
            crate::remote::launch::AgentSessionLaunch {
                cwd,
                kind,
                command,
                env,
                cols,
                rows,
                adopt_codex_session_id: None,
                local_browser: false,
                ensure_workspace_docs: false,
                preparation: None,
            },
            false,
        )
        .await
    }

    pub async fn start_workspace_terminal(
        &self,
        workspace_uid: String,
        launch: crate::remote::launch::AgentSessionLaunch,
    ) -> Result<RemoteAgentSession, RemoteAgentClientError> {
        self.start_unmanaged_terminal(workspace_uid, launch, true)
            .await
    }

    async fn start_unmanaged_terminal(
        &self,
        workspace_id: String,
        mut launch: super::launch::AgentSessionLaunch,
        use_workspace_uid: bool,
    ) -> Result<RemoteAgentSession, RemoteAgentClientError> {
        let fallback = if launch.preparation.is_some()
            && !self
                .handshake()
                .await?
                .capabilities
                .iter()
                .any(|capability| capability == super::launch::TERMINAL_PREPARATION_CAPABILITY)
        {
            legacy_terminal_launch(&mut launch)?
        } else {
            None
        };
        self.start_terminal_request(
            StartSessionRequest {
                placement: None,
                workspace_id,
                cwd: launch.cwd,
                kind: launch.kind,
                command: launch.command,
                env: launch
                    .env
                    .into_iter()
                    .map(|(name, value)| EnvVar { name, value })
                    .collect(),
                cols: launch.cols.into(),
                rows: launch.rows.into(),
                terminal_uid: String::new(),
                adopt_codex_session_id: None,
                local_browser: false,
                ensure_workspace_docs: false,
                preparation: launch.preparation,
            },
            use_workspace_uid,
            fallback,
        )
        .await
    }

    pub async fn start_managed_terminal(
        &self,
        workspace_id: String,
        launch: super::launch::AgentSessionLaunch,
        terminal_uid: String,
    ) -> Result<RemoteAgentSession, RemoteAgentClientError> {
        self.start_managed_terminal_for(workspace_id, launch, terminal_uid, false)
            .await
    }

    pub async fn start_managed_terminal_for(
        &self,
        workspace_id: String,
        launch: super::launch::AgentSessionLaunch,
        terminal_uid: String,
        use_workspace_uid: bool,
    ) -> Result<RemoteAgentSession, RemoteAgentClientError> {
        self.start_managed_terminal_placed(
            workspace_id,
            launch,
            terminal_uid,
            use_workspace_uid,
            None,
        )
        .await
    }

    pub async fn start_managed_terminal_placed(
        &self,
        workspace_id: String,
        mut launch: super::launch::AgentSessionLaunch,
        terminal_uid: String,
        use_workspace_uid: bool,
        placement: Option<super::protocol::v6::TerminalPlacement>,
    ) -> Result<RemoteAgentSession, RemoteAgentClientError> {
        let capabilities = self.handshake().await?.capabilities;
        if !capabilities
            .iter()
            .any(|capability| capability == super::launch::MANAGED_TERMINAL_CAPABILITY)
        {
            return Err(RemoteAgentClientError::new(
                "Update the GitTerm agent to open desktop terminals",
            ));
        }
        if launch.adopt_codex_session_id.is_some()
            && !capabilities
                .iter()
                .any(|capability| capability == super::launch::ADOPT_CODEX_CAPABILITY)
        {
            return Err(RemoteAgentClientError::new(
                super::launch::ICED_PROBE_ERROR_NOTICE,
            ));
        }
        let legacy_fallback = if capabilities
            .iter()
            .any(|capability| capability == super::launch::TERMINAL_PREPARATION_CAPABILITY)
        {
            None
        } else {
            legacy_terminal_launch(&mut launch)?
        };
        self.start_terminal_request(
            StartSessionRequest {
                placement: self.owner_placement(placement),
                workspace_id,
                cwd: launch.cwd,
                kind: launch.kind,
                command: launch.command,
                env: launch
                    .env
                    .into_iter()
                    .map(|(name, value)| EnvVar { name, value })
                    .collect(),
                cols: launch.cols.into(),
                rows: launch.rows.into(),
                terminal_uid,
                adopt_codex_session_id: launch.adopt_codex_session_id,
                local_browser: launch.local_browser,
                ensure_workspace_docs: launch.ensure_workspace_docs,
                preparation: launch.preparation,
            },
            use_workspace_uid,
            legacy_fallback,
        )
        .await
    }

    async fn start_terminal_request(
        &self,
        mut input: StartSessionRequest,
        use_workspace_uid: bool,
        fallback: Option<String>,
    ) -> Result<RemoteAgentSession, RemoteAgentClientError> {
        let channel = self.channel().await?;
        let mut client = GitTermAgentClient::new(channel);
        let request = |input| {
            let mut request = Request::new(input);
            self.authorize(&mut request)?;
            if use_workspace_uid {
                request.metadata_mut().insert(
                    crate::remote::catalog::WORKSPACE_UID_SELECTOR,
                    tonic::metadata::MetadataValue::from_static("1"),
                );
            }
            Ok::<_, RemoteAgentClientError>(request)
        };
        let result = if let Some(fallback) = fallback.filter(|cwd| cwd != &input.cwd) {
            match client.start_session(request(input.clone())?).await {
                Err(status) if terminal_folder_refused(&status) => {
                    input.cwd = fallback;
                    client.start_session(request(input)?).await
                }
                result => result,
            }
        } else {
            client.start_session(request(input)?).await
        };
        let response = result
            .map_err(|err| workspace_rpc_failed("start_session", err, &self.config.name))?
            .into_inner();
        Ok(session_from_proto(response))
    }

    pub async fn stop_session(&self, session_id: String) -> Result<bool, RemoteAgentClientError> {
        let mut request = Request::new(StopSessionRequest { session_id });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .stop_session(request)
            .await
            .map_err(|err| {
                if err.code() == tonic::Code::NotFound {
                    RemoteAgentClientError::not_found(err.message().to_owned())
                } else {
                    rpc_failed("stop_session", err)
                }
            })?
            .into_inner();
        Ok(response.stopped)
    }

    /// Attach to a session: returns a sender for input/resizes and the
    /// live output stream (recent scrollback replays first). The connection
    /// has no request timeout — it lives as long as the session/attach.
    pub async fn attach_terminal(
        &self,
        session_id: String,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalAttachment, RemoteAgentClientError> {
        self.attach_terminal_inner(
            AttachRequest {
                placement: None,
                session_id,
                cols: cols.into(),
                rows: rows.into(),
                safe_replay: false,
                expected_launch: None,
                live_from_start: false,
                folder_events: false,
            },
            None,
        )
        .await
    }

    pub async fn attach_terminal_replay(
        &self,
        channels: &TerminalChannels,
        session_id: String,
        expected_launch: Option<super::protocol::v6::TerminalLaunchIdentity>,
        live_from_start: bool,
    ) -> Result<TerminalAttachment, RemoteAgentClientError> {
        self.attach_terminal_replay_placed(
            channels,
            session_id,
            expected_launch,
            live_from_start,
            None,
            false,
        )
        .await
    }

    pub async fn attach_terminal_replay_placed(
        &self,
        channels: &TerminalChannels,
        session_id: String,
        expected_launch: Option<super::protocol::v6::TerminalLaunchIdentity>,
        live_from_start: bool,
        placement: Option<super::protocol::v6::TerminalPlacement>,
        folder_events: bool,
    ) -> Result<TerminalAttachment, RemoteAgentClientError> {
        self.attach_terminal_inner(
            AttachRequest {
                placement: self.owner_placement(placement),
                session_id,
                cols: 0,
                rows: 0,
                safe_replay: true,
                expected_launch,
                live_from_start,
                folder_events,
            },
            if matches!(self.transport, BackendTransport::Direct(_)) {
                Some(channels.channel(&self.config.endpoint)?)
            } else {
                None
            },
        )
        .await
    }

    fn owner_placement(
        &self,
        placement: Option<super::protocol::v6::TerminalPlacement>,
    ) -> Option<super::protocol::v6::TerminalPlacement> {
        match &self.transport {
            BackendTransport::OwnerRoot(_)
            | BackendTransport::OwnerChannel(_)
            | BackendTransport::Enrolled { relay: false, .. } => placement,
            _ => None,
        }
    }

    #[allow(clippy::result_large_err)] // Preserve the status from the owner RPC.
    pub async fn open_terminal_logs(&self) -> Result<String, tonic::Status> {
        use super::protocol::v6::{
            terminal_logs_client::TerminalLogsClient, OpenTerminalLogsRequest,
        };
        let mut request = Request::new(OpenTerminalLogsRequest {});
        self.authorize_route(&mut request)
            .map_err(|_| tonic::Status::unavailable("This Mac’s agent is unavailable."))?;
        let channel = self
            .channel()
            .await
            .map_err(|_| tonic::Status::unavailable("This Mac’s agent is unavailable."))?;
        TerminalLogsClient::new(channel)
            .open_terminal_logs(request)
            .await
            .map(|response| response.into_inner().url)
    }

    async fn attach_terminal_inner(
        &self,
        attach: AttachRequest,
        shared: Option<std::sync::Arc<Channel>>,
    ) -> Result<TerminalAttachment, RemoteAgentClientError> {
        use tokio_stream::StreamExt;

        let (input_tx, input_rx) = tokio::sync::mpsc::channel::<TerminalSend>(64);
        let attach = TerminalInput {
            input: Some(terminal_input::Input::Attach(attach)),
        };
        let outbound = tokio_stream::once(attach).chain(
            tokio_stream::wrappers::ReceiverStream::new(input_rx).map(|send| match send {
                TerminalSend::Data(data) => TerminalInput {
                    input: Some(terminal_input::Input::Data(data)),
                },
                TerminalSend::Resize { cols, rows } => TerminalInput {
                    input: Some(terminal_input::Input::Resize(Resize {
                        cols: cols as u32,
                        rows: rows as u32,
                    })),
                },
            }),
        );

        let mut request = Request::new(outbound);
        self.authorize_route(&mut request)?;
        let channel = match (&self.transport, &shared) {
            (BackendTransport::OwnerRoot(root), _) => root.terminal_channel().await?,
            (_, Some(channel)) => Channel::clone(channel),
            (_, None) => self.stream_channel(Some(1024 * 1024)).await?,
        };

        let stream = GitTermAgentClient::new(channel)
            .attach_terminal(request)
            .await
            .map_err(|err| {
                if err.code() == tonic::Code::NotFound {
                    let mut error = RemoteAgentClientError::not_found(err.message().to_owned());
                    error.terminal_instance = uuid::Uuid::try_parse_ascii(err.details())
                        .ok()
                        .map(|id| id.to_string());
                    error
                } else {
                    let retryable = matches!(
                        err.code(),
                        tonic::Code::Cancelled
                            | tonic::Code::DeadlineExceeded
                            | tonic::Code::Unavailable
                            | tonic::Code::Unknown
                    );
                    let relay_busy = err.code() == tonic::Code::ResourceExhausted
                        && err.message() == "relay stream limit"
                        && matches!(
                            self.transport,
                            BackendTransport::Enrolled { relay: true, .. }
                        );
                    let mut error = rpc_failed("attach_terminal", err);
                    error.transport_unavailable = retryable || relay_busy;
                    error
                }
            })?
            .into_inner();

        use super::protocol::v6::terminal_output;
        let output = stream.map(move |item| {
            // Retain the shared channel for as long as this attachment exists.
            let _channel = &shared;
            item.map_err(|err| RemoteAgentClientError::new(format!("attach stream: {err:?}")))
                .map(|out| match out.output {
                    Some(terminal_output::Output::Data(data)) => TerminalRecv::Data(data),
                    Some(terminal_output::Output::Exited(exited)) => {
                        TerminalRecv::Exited(exited.exit_code)
                    }
                    Some(terminal_output::Output::Replay(replay)) => TerminalRecv::Replay {
                        data: replay.data,
                        modes: replay.modes,
                        agent_instance: replay.agent_instance,
                        position: replay.position,
                    },
                    Some(terminal_output::Output::RunUrl(url)) => TerminalRecv::RunUrl(url),
                    Some(terminal_output::Output::Folder(folder)) => TerminalRecv::Folder(folder),
                    None => TerminalRecv::Data(prost::bytes::Bytes::new()),
                })
        });

        Ok((input_tx, Box::pin(output)))
    }

    /// Local app link; send Hello first, then Deliver messages. Dropping either
    /// half closes the registration. Requires the `local_host` capability.
    pub async fn task_host_link(
        &self,
        messages: tokio::sync::mpsc::UnboundedReceiver<super::protocol::v6::TaskHostRequest>,
    ) -> Result<tonic::Streaming<super::protocol::v6::TaskHostEvent>, RemoteAgentClientError> {
        self.task_host_link_with_browser_updates(messages, false)
            .await
    }

    pub(crate) async fn task_host_link_with_browser_updates(
        &self,
        messages: tokio::sync::mpsc::UnboundedReceiver<super::protocol::v6::TaskHostRequest>,
        browser_updates: bool,
    ) -> Result<tonic::Streaming<super::protocol::v6::TaskHostEvent>, RemoteAgentClientError> {
        let channel = self.stream_channel(None).await?;
        let mut request = Request::new(tokio_stream::wrappers::UnboundedReceiverStream::new(
            messages,
        ));
        self.authorize(&mut request)?;
        request.metadata_mut().insert(
            crate::stage4::STORES_HEADER,
            crate::stage4::stores_header_value(crate::stage4::CLIENT_STORES)
                .parse()
                .expect("handoff names are valid ASCII metadata"),
        );
        super::lifecycle::gpui_headers(request.metadata_mut());
        if browser_updates {
            request.metadata_mut().insert(
                super::metadata::BROWSER_PUSH_HEADER,
                tonic::metadata::MetadataValue::from_static(
                    super::task_host_link::BROWSER_PUSH_VERSION,
                ),
            );
        }
        GitTermAgentClient::new(channel)
            .task_host_link(request)
            .await
            .map(|response| response.into_inner())
            .map_err(|err| rpc_failed("task_host_link", err))
    }

    /// Open a native Claude chat on the agent (TRU-152): `start_json` is
    /// the first message, each string from `commands_json` one command
    /// after it. Returns the agent's events as JSON, in order. Closing
    /// `commands_json` ends the stream; an agent without
    /// "claude_chat_persistent" then stops its process, one with it only
    /// detaches. The connection has no request timeout; it lives as long
    /// as the chat.
    pub async fn claude_chat(
        &self,
        start_json: String,
        commands_json: tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatEventStream, RemoteAgentClientError> {
        use tokio_stream::StreamExt;

        let channel = self.stream_channel(None).await?;
        let start = ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::StartJson(start_json)),
        };
        let outbound = tokio_stream::once(start).chain(
            tokio_stream::wrappers::UnboundedReceiverStream::new(commands_json).map(|json| {
                ClaudeChatClientMessage {
                    message: Some(claude_chat_client_message::Message::CommandJson(json)),
                }
            }),
        );
        let mut request = Request::new(outbound);
        self.authorize(&mut request)?;
        let stream = GitTermAgentClient::new(channel)
            .claude_chat(request)
            .await
            .map_err(|err| rpc_failed("claude_chat", err))?
            .into_inner();
        Ok(Box::pin(stream.map(|item| {
            item.map(|message| message.event_json)
                .map_err(|err| RemoteAgentClientError::new(format!("claude_chat stream: {err:?}")))
        })))
    }

    /// Attach to a Claude chat the agent owns ("claude_chat_persistent"),
    /// or start one: `open` is the first message, each string from
    /// `commands_json` one command after it. The stream yields `Opened`
    /// first, then events with their seq. Closing `commands_json` (or
    /// dropping the stream) detaches; the chat keeps running. A chat id
    /// that is no longer running fails with `is_not_found()`.
    pub async fn claude_chat_attach(
        &self,
        open: ClaudeChatOpen,
        commands_json: tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatFrameStream, RemoteAgentClientError> {
        self.attach_chat_stream(open, commands_json, false).await
    }

    pub async fn acp_chat_attach(
        &self,
        open: ClaudeChatOpen,
        commands_json: tokio::sync::mpsc::UnboundedReceiver<String>,
    ) -> Result<ClaudeChatFrameStream, RemoteAgentClientError> {
        self.attach_chat_stream(open, commands_json, true).await
    }

    pub async fn stop_acp_chat(
        &self,
        session_uid: String,
        close_tab: bool,
    ) -> Result<(), RemoteAgentClientError> {
        let mut request = Request::new(super::protocol::v6::StopAcpChatRequest {
            session_uid,
            close_tab,
        });
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        GitTermAgentClient::new(channel)
            .stop_acp_chat(request)
            .await
            .map_err(|error| rpc_failed("stop_acp_chat", error))?;
        Ok(())
    }

    async fn attach_chat_stream(
        &self,
        open: ClaudeChatOpen,
        commands_json: tokio::sync::mpsc::UnboundedReceiver<String>,
        acp: bool,
    ) -> Result<ClaudeChatFrameStream, RemoteAgentClientError> {
        use tokio_stream::StreamExt;

        let channel = self.stream_channel(None).await?;
        let attach = match open {
            ClaudeChatOpen::Chat { chat_id, after_seq } => ClaudeChatAttach {
                chat_id,
                after_seq,
                start_json: String::new(),
                runtime_generation: None,
            },
            ClaudeChatOpen::AcpChat {
                chat_id,
                after_seq,
                runtime_generation,
            } => ClaudeChatAttach {
                chat_id,
                after_seq: Some(after_seq),
                start_json: String::new(),
                runtime_generation: Some(runtime_generation),
            },
            ClaudeChatOpen::Start { start_json } => ClaudeChatAttach {
                chat_id: String::new(),
                after_seq: acp.then_some(0),
                start_json,
                runtime_generation: None,
            },
        };
        let first = ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::Attach(attach)),
        };
        let outbound = tokio_stream::once(first).chain(
            tokio_stream::wrappers::UnboundedReceiverStream::new(commands_json).map(|json| {
                ClaudeChatClientMessage {
                    message: Some(claude_chat_client_message::Message::CommandJson(json)),
                }
            }),
        );
        let mut request = Request::new(outbound);
        self.authorize(&mut request)?;
        let mut client = GitTermAgentClient::new(channel)
            // A long chat's replayed history arrives as one event, over tonic's default 4 MiB.
            .max_decoding_message_size(usize::MAX);
        if !acp {
            request.metadata_mut().insert(
                super::metadata::CHAT_EXTERNAL_RUNS_HEADER,
                "1".parse().unwrap(),
            );
            request.metadata_mut().insert(
                super::metadata::CHAT_FRESH_START_HEADER,
                "1".parse().unwrap(),
            );
        }
        let (operation, response) = if acp {
            ("acp_chat", client.acp_chat(request).await)
        } else {
            ("claude_chat", client.claude_chat(request).await)
        };
        let stream = match response {
            Ok(response) => response.into_inner(),
            Err(status) if status.code() == tonic::Code::NotFound => {
                return Err(RemoteAgentClientError::not_found(format!(
                    "{operation} attach: {}",
                    status.message()
                )))
            }
            Err(err) => return Err(rpc_failed(operation, err)),
        };
        Ok(Box::pin(futures_util::StreamExt::flat_map(
            stream,
            move |item| {
                let (frame, checkout) = match item {
                    Ok(message) => {
                        let seq = message.opened.is_none().then_some(message.seq);
                        let checkout = message.followed_checkout.map(|checkout| {
                            Ok(ClaudeChatFrame::Checkout {
                                context: crate::chat::types::CheckoutContext {
                                    checkout: checkout.checkout.map(Into::into),
                                    branch: checkout.branch,
                                    label: checkout.label,
                                },
                                seq,
                            })
                        });
                        let frame = match message.opened {
                            Some(opened) => ClaudeChatFrame::Opened(ClaudeChatOpened {
                                chat_id: opened.chat_id,
                                attached: opened.attached,
                                claude_session_id: opened.claude_session_id,
                                head_seq: opened.head_seq,
                                gap: opened.gap,
                                runtime_generation: opened.runtime_generation,
                                read_only_reason: opened.read_only_reason,
                            }),
                            None => ClaudeChatFrame::Event {
                                json: message.event_json,
                                seq: message.seq,
                                redelivered: message.redelivered,
                            },
                        };
                        (Ok(frame), checkout)
                    }
                    Err(error) => (
                        Err(RemoteAgentClientError::new(format!(
                            "{operation} stream: {error:?}"
                        ))),
                        None,
                    ),
                };
                tokio_stream::iter(std::iter::once(frame).chain(checkout))
            },
        )))
    }

    /// The Claude chats the agent is running ("claude_chat_persistent").
    pub async fn list_claude_chats(
        &self,
    ) -> Result<Vec<RunningClaudeChat>, RemoteAgentClientError> {
        self.claude_chat_snapshot().await.map(|(chats, _)| chats)
    }

    pub async fn claude_chat_snapshot(
        &self,
    ) -> Result<(Vec<RunningClaudeChat>, Vec<String>), RemoteAgentClientError> {
        let mut request = Request::new(ListClaudeChatsRequest {});
        self.authorize(&mut request)?;
        let channel = self.channel().await?;
        let response = GitTermAgentClient::new(channel)
            .list_claude_chats(request)
            .await
            .map_err(|err| rpc_failed("list_claude_chats", err))?
            .into_inner();
        let chats = response
            .chats
            .into_iter()
            .map(|chat| {
                let state = match ClaudeChatState::try_from(chat.state) {
                    Ok(ClaudeChatState::Idle) => RunningClaudeChatState::Idle,
                    Ok(ClaudeChatState::TurnRunning) => RunningClaudeChatState::TurnRunning,
                    Ok(ClaudeChatState::AwaitingInput) => RunningClaudeChatState::AwaitingInput,
                    Ok(ClaudeChatState::Unspecified) | Err(_) => {
                        return Err(RemoteAgentClientError::new(format!(
                            "list_claude_chats: chat {} has unknown state {}",
                            chat.chat_id, chat.state
                        )))
                    }
                };
                Ok(RunningClaudeChat {
                    chat_id: chat.chat_id,
                    claude_session_id: chat.claude_session_id,
                    cwd: chat.cwd,
                    state,
                    created_unix_secs: chat.created_unix_secs,
                    last_activity_unix_secs: chat.last_activity_unix_secs,
                    attached_clients: chat.attached_clients,
                    workspace: chat.workspace,
                    session_uid: chat.session_uid,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((chats, response.closed_session_uids))
    }

    /// A Claude session's timeline from its transcript on the agent's
    /// machine. `None` when the agent has no transcript for the id.
    pub async fn claude_chat_history(
        &self,
        session_id: String,
    ) -> Result<Option<Vec<crate::harness::transcript::TimedEntry>>, RemoteAgentClientError> {
        let mut request = Request::new(ClaudeChatHistoryRequest {
            session_id: session_id.clone(),
        });
        self.authorize_route(&mut request)?;
        let channel = self.channel().await?;
        let response = match GitTermAgentClient::new(channel)
            // Claude timelines can exceed tonic's default 4 MiB response limit.
            .max_decoding_message_size(usize::MAX)
            .claude_chat_history(request)
            .await
        {
            Ok(response) => response.into_inner(),
            Err(status) if status.code() == tonic::Code::NotFound => return Ok(None),
            Err(err) => return Err(rpc_failed("claude_chat_history", err)),
        };
        serde_json::from_str(&response.timeline_json)
            .map(Some)
            .map_err(|err| {
                RemoteAgentClientError::new(format!(
                    "claude_chat_history for {session_id}: undecodable timeline: {err}"
                ))
            })
    }

    pub(super) fn authorize_route<T>(
        &self,
        request: &mut Request<T>,
    ) -> Result<(), RemoteAgentClientError> {
        use super::metadata::{AUTHORIZATION, CONNECTION};
        match &self.transport {
            BackendTransport::Direct(resolve) => {
                let token = resolve(&self.config.token_ref)?;
                let mut bearer = format!("Bearer {token}")
                    .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
                    .map_err(|_| RemoteAgentClientError::new("Invalid agent bearer"))?;
                bearer.set_sensitive(true);
                request.metadata_mut().insert(AUTHORIZATION, bearer);
                // The owning loopback bearer also reaches the release floor.
                // Only the proven owner transport advertises its claim and all stores.
                request.metadata_mut().insert(
                    crate::stage4::STORES_HEADER,
                    tonic::metadata::MetadataValue::from_static(crate::stage4::STAGE9_CLIENT),
                );
            }
            BackendTransport::OwnerRoot(_) | BackendTransport::OwnerChannel(_) => {
                local_owner_headers(request);
            }
            BackendTransport::Enrolled { session, relay } => {
                session.authorize(request);
                if *relay {
                    let id = super::metadata::connection_selector(&self.config.remote_id)
                        .parse()
                        .map_err(|_| RemoteAgentClientError::new("Invalid connection ID"))?;
                    request.metadata_mut().insert(CONNECTION, id);
                }
            }
        }
        Ok(())
    }

    pub fn authorize<T>(&self, request: &mut Request<T>) -> Result<(), RemoteAgentClientError> {
        self.authorize_route(request)?;
        request.metadata_mut().insert(
            super::catalog::REQUEST_CAPABILITY,
            tonic::metadata::MetadataValue::from_static(super::catalog::CAPABILITY),
        );
        Ok(())
    }

    pub fn authorize_stage7<T>(
        &self,
        request: &mut Request<T>,
    ) -> Result<(), RemoteAgentClientError> {
        self.authorize(request)?;
        request.metadata_mut().insert(
            super::metadata::STAGE7_CAPABILITY,
            tonic::metadata::MetadataValue::from_static("v1"),
        );
        Ok(())
    }
}

pub fn local_owner_headers<T>(request: &mut Request<T>) {
    super::stage4_client::Stage4Headers::new(crate::stage4::CLIENT_STORES, None).apply_to(request);
}

pub fn local_desktop_headers<T>(request: &mut Request<T>, pid: u32) {
    local_owner_headers(request);
    request.metadata_mut().insert(
        super::catalog::LOCAL_DESKTOP_PID,
        pid.to_string()
            .parse()
            .expect("PID is valid ASCII metadata"),
    );
}

/// Decode a wire chat entry. Entries with an unknown backend label
/// (from a newer agent) are skipped rather than failing the whole list.
pub(super) fn chat_entry_from_proto(entry: ChatEntry) -> Option<crate::chats::ChatIndexEntry> {
    let backend = crate::chats::ChatBackend::from_label(&entry.backend)?;
    Some(crate::chats::ChatIndexEntry {
        id: entry.id,
        backend,
        path: PathBuf::from(entry.path),
        cwd: PathBuf::from(entry.cwd),
        repo_root: (!entry.repo_root.is_empty()).then(|| PathBuf::from(entry.repo_root)),
        is_worktree: entry.is_worktree,
        branch: (!entry.branch.is_empty()).then_some(entry.branch),
        title: entry.title,
        // The wire proto has no latest-topic field yet; remote rows stay
        // single-line (TRU-158 is local-index only).
        latest: None,
        mtime: std::time::UNIX_EPOCH + Duration::from_secs(entry.mtime_unix_secs.max(0) as u64),
        size: entry.size_bytes,
        dead_cwd: entry.dead_cwd,
        // Facts files live on each machine's own config dir and are not on
        // the wire yet; remote rows show no keys, repos or fan-out.
        facts: None,
        root_id: None,
    })
}

fn legacy_terminal_launch(
    launch: &mut super::launch::AgentSessionLaunch,
) -> Result<Option<String>, RemoteAgentClientError> {
    let Some(preparation) = launch.preparation.take() else {
        return Ok(None);
    };
    if let Some(shell) = preparation.shell {
        if shell
            .startup_command
            .as_ref()
            .is_some_and(|command| !command.trim().is_empty())
        {
            return Err(RemoteAgentClientError::new(super::content::UPDATE_AGENT));
        }
        if let Some(shell) = shell.shell {
            launch.command = vec![shell, "-l".into()];
        }
        if let Some(lang) = shell.lang {
            launch.env.push(("LANG".into(), lang));
        }
    }
    Ok(preparation.fallback_cwd)
}

fn terminal_folder_refused(status: &tonic::Status) -> bool {
    use tonic::Code;
    let message = status.message();
    matches!(status.code(), Code::NotFound | Code::InvalidArgument)
        && (message.starts_with("could not resolve cwd")
            || message.starts_with("could not resolve root")
            || message.starts_with("cwd must be")
            || message.starts_with("cwd is not a directory")
            || message.starts_with("root is not a directory")
            || (message.starts_with("cwd ") && message.ends_with("is not a directory")))
}

fn session_from_proto(session: super::protocol::v6::Session) -> RemoteAgentSession {
    RemoteAgentSession {
        session_id: session.session_id,
        workspace_id: session.workspace_id,
        kind: session.kind,
        command: session.command,
        cwd: session.cwd,
        git_root: (!session.git_root.is_empty()).then_some(session.git_root),
        running: session.running,
        exit_code: session.exit_code,
        created_unix_secs: session.created_unix_secs,
        read_only: session.read_only.map(|read_only| TerminalReadOnly {
            notice: read_only.notice,
            history: read_only
                .history
                .into_iter()
                .map(|message| crate::chats::ChatPreviewMessage {
                    is_user: message.is_user,
                    text: message.text,
                })
                .collect(),
        }),
    }
}

pub async fn connect_channel(endpoint: &str) -> Result<Channel, RemoteAgentClientError> {
    let mut builder = Endpoint::from_shared(endpoint.to_string())
        .map_err(|err| RemoteAgentClientError::new(format!("invalid endpoint {endpoint}: {err}")))?
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10));

    if endpoint.starts_with("https://") {
        builder = builder
            .tls_config(ClientTlsConfig::new().with_enabled_roots())
            .map_err(|err| {
                RemoteAgentClientError::new(format!("invalid TLS config for {endpoint}: {err}"))
            })?;
    }

    builder
        .connect()
        .await
        .map_err(|err| RemoteAgentClientError {
            transport_unavailable: true,
            ..RemoteAgentClientError::new(format!("could not connect to {endpoint}: {err:?}"))
        })
}

/// A channel for a stream that lives as long as its session or chat: a
/// connect timeout but no per-request timeout. HTTP/2 pings, even while
/// idle, notice a connection that died silently (the Mac slept, the
/// network changed) so a chat can reconnect.
pub(super) async fn connect_long_lived_channel(
    endpoint: &str,
    receive_window: Option<u32>,
) -> Result<Channel, RemoteAgentClientError> {
    long_lived_endpoint(endpoint, receive_window)?
        .connect()
        .await
        .map_err(|err| {
            RemoteAgentClientError::new(format!("could not connect to {endpoint}: {err:?}"))
        })
}

fn long_lived_endpoint(
    endpoint: &str,
    receive_window: Option<u32>,
) -> Result<Endpoint, RemoteAgentClientError> {
    let builder = Endpoint::from_shared(endpoint.to_string())
        .map_err(|err| RemoteAgentClientError::new(format!("invalid endpoint {endpoint}: {err}")))?
        .connect_timeout(Duration::from_secs(5))
        .http2_keep_alive_interval(Duration::from_secs(20))
        .keep_alive_timeout(Duration::from_secs(20))
        .keep_alive_while_idle(true)
        .initial_stream_window_size(receive_window)
        .initial_connection_window_size(receive_window);
    if endpoint.starts_with("https://") {
        builder
            .tls_config(ClientTlsConfig::new().with_enabled_roots())
            .map_err(|err| RemoteAgentClientError::new(format!("invalid TLS config: {err}")))
    } else {
        Ok(builder)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAgentClientError {
    message: String,
    not_found: bool,
    failed_precondition: Option<String>,
    workspace_required: bool,
    catalog_inactive: bool,
    transport_unavailable: bool,
    timed_out: bool,
    startup_unavailable: bool,
    authentication: bool,
    terminal_instance: Option<String>,
}

/// What an older agent answers a V6 desktop with: its gRPC router has no
/// `gitterm.agent.v6.GitTermAgent` service, so every call comes back
/// `Unimplemented`. Said plainly so the user knows to upgrade the agent.
pub const OLDER_AGENT_MESSAGE: &str =
    "remote agent is V5 (or older); upgrade it to V6 (gitterm-v6-agent)";

/// Map a failed RPC to a client error. `Unimplemented` from a V6 agent
/// cannot happen (it serves every method of this proto), so it means the
/// agent speaks an older protocol package.
pub fn rpc_failed(operation: &str, status: tonic::Status) -> RemoteAgentClientError {
    if status.code() == tonic::Code::Unimplemented {
        return RemoteAgentClientError::new(format!(
            "{OLDER_AGENT_MESSAGE} ({operation} is unimplemented there: {})",
            status.message()
        ));
    }
    let mut error = RemoteAgentClientError::new(format!("{operation} failed: {status:?}"));
    error.failed_precondition =
        (status.code() == tonic::Code::FailedPrecondition).then(|| status.message().to_owned());
    error.workspace_required = error.failed_precondition.is_some()
        && status.details() == super::protocol::WORKSPACE_REQUIRED;
    error.catalog_inactive = error.failed_precondition.is_some()
        && status.details() == super::catalog::INACTIVE_STATUS.as_bytes();
    error.authentication = status.code() == tonic::Code::Unauthenticated;
    error.transport_unavailable = status.code() == tonic::Code::Unavailable;
    error.timed_out = status.code() == tonic::Code::DeadlineExceeded
        || (status.code() == tonic::Code::Cancelled && status.message() == "Timeout expired");
    error.startup_unavailable =
        error.transport_unavailable && status.message() != crate::stage4::AGENT_UNAVAILABLE;
    error
}

pub fn watch_rpc_failed(operation: &str, status: tonic::Status) -> RemoteAgentClientError {
    // Retry notices must not change when a server sends different response headers.
    let message = (status.code() != tonic::Code::Unimplemented).then(|| {
        format!(
            "{operation} failed: {:?}: {}",
            status.code(),
            status.message()
        )
    });
    let mut error = rpc_failed(operation, status);
    if let Some(message) = message {
        error.message = message;
    }
    error
}

fn workspace_rpc_failed(
    operation: &str,
    status: tonic::Status,
    host: &str,
) -> RemoteAgentClientError {
    let mut error = rpc_failed(operation, status);
    if error.is_workspace_required() {
        error.message = format!("This folder needs a workspace on {host}");
    }
    error
}

impl RemoteAgentClientError {
    pub(super) fn owner_unavailable(startup_unavailable: bool) -> Self {
        Self {
            transport_unavailable: true,
            startup_unavailable,
            ..Self::new("This Mac's agent is unavailable")
        }
    }

    pub fn is_workspace_required(&self) -> bool {
        self.workspace_required
    }

    pub fn is_catalog_inactive(&self) -> bool {
        self.catalog_inactive
    }

    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            not_found: false,
            failed_precondition: None,
            workspace_required: false,
            catalog_inactive: false,
            transport_unavailable: false,
            timed_out: false,
            startup_unavailable: false,
            authentication: false,
            terminal_instance: None,
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            not_found: true,
            failed_precondition: None,
            workspace_required: false,
            catalog_inactive: false,
            transport_unavailable: false,
            timed_out: false,
            startup_unavailable: false,
            authentication: false,
            terminal_instance: None,
        }
    }

    /// The pinned service could not be reached or is currently unavailable.
    pub fn is_transport_unavailable(&self) -> bool {
        self.transport_unavailable
    }

    pub fn is_timed_out(&self) -> bool {
        self.timed_out
    }

    pub fn is_startup_unavailable(&self) -> bool {
        self.startup_unavailable
    }

    pub fn is_unauthenticated(&self) -> bool {
        self.authentication
    }

    /// The server rejected the current ownership/state precondition.
    pub fn is_failed_precondition(&self) -> bool {
        self.failed_precondition.is_some()
    }

    pub(crate) fn failed_precondition_message(&self) -> Option<&str> {
        self.failed_precondition.as_deref()
    }

    /// The agent answered, and what was asked for does not exist there
    /// (as opposed to a transport or auth failure).
    pub fn terminal_instance(&self) -> Option<&str> {
        self.terminal_instance.as_deref()
    }

    pub fn is_not_found(&self) -> bool {
        self.not_found
    }
}

impl fmt::Display for RemoteAgentClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for RemoteAgentClientError {}

#[cfg(test)]
mod ownership_error_tests {
    use super::*;

    #[tokio::test]
    async fn startup_retry_owner_channel_distinguishes_absence_from_invalid_config() {
        let root = tempfile::tempdir().unwrap();
        let result = || async {
            super::super::local_owner::channel_at_root(root.path(), None)
                .await
                .unwrap_err()
        };
        assert!(super::super::local_owner::transport_unavailable(
            &result().await
        ));
        let address_file = root.path().join(super::super::local_owner::ADDRESS_FILE);
        std::fs::write(&address_file, "malformed").unwrap();
        assert!(!super::super::local_owner::transport_unavailable(
            &result().await
        ));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        std::fs::write(&address_file, socket.local_addr().unwrap().to_string()).unwrap();
        std::fs::write(root.path().join("token"), "fixture-token").unwrap();
        drop(socket);
        assert!(super::super::local_owner::transport_unavailable(
            &result().await
        ));
        assert!(
            rpc_failed("handshake", tonic::Status::unavailable("fixture")).is_startup_unavailable()
        );
        assert!(!rpc_failed(
            "handshake",
            tonic::Status::unavailable(crate::stage4::AGENT_UNAVAILABLE),
        )
        .is_startup_unavailable());
        assert!(
            !rpc_failed("handshake", tonic::Status::permission_denied("fixture"))
                .is_startup_unavailable()
        );
        assert!(
            !rpc_failed("handshake", tonic::Status::failed_precondition("fixture"))
                .is_startup_unavailable()
        );
    }

    #[test]
    fn workspace_required_names_the_configured_mac() {
        let status = tonic::Status::with_details(
            tonic::Code::FailedPrecondition,
            "This folder needs a workspace on mac-hostname",
            super::super::protocol::WORKSPACE_REQUIRED.into(),
        );
        let error = workspace_rpc_failed("git_status", status, "Mini");
        assert!(error.is_workspace_required());
        assert_eq!(error.to_string(), "This folder needs a workspace on Mini");
    }

    #[test]
    fn watch_failure_is_stable_across_response_headers() {
        let failure = |date: &'static str| {
            let mut status = tonic::Status::unavailable("Host is restarting");
            status
                .metadata_mut()
                .insert("date", tonic::metadata::MetadataValue::from_static(date));
            watch_rpc_failed("watch workspace catalog", status)
        };
        let error = failure("first");
        assert_eq!(error, failure("second"));
        assert!(error.to_string().contains("Host is restarting"));
        assert!(error.is_transport_unavailable());
    }

    #[test]
    fn local_task_owner_precondition_is_typed() {
        let error = rpc_failed(
            "task_host_link",
            tonic::Status::failed_precondition("ownership changed"),
        );
        assert!(error.is_failed_precondition());
        assert!(error.to_string().contains("ownership changed"));
        assert!(
            !rpc_failed("task_host_link", tonic::Status::unavailable("offline"))
                .is_failed_precondition()
        );
    }
}

#[cfg(test)]
mod terminal_preparation_tests {
    use super::*;
    use crate::remote::{
        launch::AgentSessionLaunch,
        protocol::v6::{TerminalPreparation, TerminalShell},
    };

    #[test]
    fn older_agent_opens_plain_shell_and_refuses_to_drop_startup_command() {
        let launch = AgentSessionLaunch {
            kind: "shell".into(),
            cwd: "/fixture/saved".into(),
            command: vec![],
            env: vec![],
            cols: 80,
            rows: 24,
            adopt_codex_session_id: None,
            local_browser: false,
            ensure_workspace_docs: false,
            preparation: Some(TerminalPreparation {
                fallback_cwd: Some("/fixture/repo".into()),
                shell: Some(TerminalShell {
                    shell: Some("/bin/zsh".into()),
                    lang: Some("en_US.UTF-8".into()),
                    ..Default::default()
                }),
            }),
        };
        let mut plain = launch.clone();
        assert_eq!(
            legacy_terminal_launch(&mut plain).unwrap().as_deref(),
            Some("/fixture/repo")
        );
        assert_eq!(plain.command, ["/bin/zsh", "-l"]);
        assert!(plain.preparation.is_none());
        let mut scripted = launch;
        scripted
            .preparation
            .as_mut()
            .unwrap()
            .shell
            .as_mut()
            .unwrap()
            .startup_command = Some("printf hello".into());
        assert_eq!(
            legacy_terminal_launch(&mut scripted)
                .unwrap_err()
                .to_string(),
            super::super::content::UPDATE_AGENT
        );
        assert!(terminal_folder_refused(&tonic::Status::not_found(
            "could not resolve cwd"
        )));
        assert!(!terminal_folder_refused(&tonic::Status::unavailable(
            "agent offline"
        )));
    }
}
