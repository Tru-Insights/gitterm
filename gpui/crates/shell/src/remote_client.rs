//! Remote machines use the local agent's connection relay. Tests supply
//! isolated backends or implement the same RemoteClient interface.

pub(crate) mod source;

use crate::local_agent::lifecycle::run_background_rpc as block_on;
use std::path::Path;

use anyhow::Result;
use gitterm_core::remote::{
    client::{RemoteAgentBackend, RemoteAgentClientError, RemoteAgentHandshake},
    config::RemoteAgentConfig,
    phone_panel::{PairedPhoneInfo, PhonePairing},
    source::{SourceDirListing, SourceHost, SourcePath},
    ssh_sessions::{RemoteHostConfig, RemoteSessionsSnapshot},
};

/// Conversation id and agent chat id pairs, from the complete running list.
pub type RunningChatList = Vec<(String, String)>;
pub(crate) type AdoptionSnapshot = (
    Vec<gitterm_core::remote::client::RunningClaudeChat>,
    Vec<String>,
);
pub(crate) type RemoteRead<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send>>;

pub enum SavedHistoryError {
    Unavailable(String),
    Failed(String),
}

/// Blocking calls, run on the background executor. Errors are user-facing.
pub trait RemoteClient: Send + Sync {
    fn backend(&self, _remote: &RemoteAgentConfig) -> Result<RemoteAgentBackend, String> {
        #[cfg(test)]
        return Ok(fixture_backend(_remote.clone()));
        #[cfg(not(test))]
        Err("Connection relay unavailable".into())
    }

    fn handshake(&self, remote: &RemoteAgentConfig) -> Result<RemoteAgentHandshake, String>;
    fn list_workspaces(
        &self,
        _remote: &RemoteAgentConfig,
    ) -> Result<Vec<gitterm_core::remote::client::AgentWorkspace>, String> {
        Err("Host workspace listing unavailable".into())
    }
    fn workspace_tabs(
        &self,
        _remote: &RemoteAgentConfig,
        _workspace_uids: Vec<String>,
    ) -> Result<Vec<gitterm_core::remote::catalog::DesktopTabs>, String> {
        Err("Host workspace tabs unavailable".into())
    }
    fn resolve_workspace_checkout(
        &self,
        _remote: &RemoteAgentConfig,
        _cwd: &Path,
    ) -> Result<String, RemoteAgentClientError> {
        Err(RemoteAgentClientError::new(
            "Host workspace lookup unavailable",
        ))
    }
    fn admit_workspace_checkout(
        &self,
        _remote: &RemoteAgentConfig,
        _workspace_uid: &str,
        _cwd: &Path,
    ) -> Result<(), String> {
        Err("Host workspace admission unavailable".into())
    }
    fn open_host_folder(&self, _remote: &RemoteAgentConfig, _dir: &Path) -> Result<String, String> {
        Err("Host workspace creation unavailable".into())
    }
    fn list_worker_summaries(
        &self,
        _remote: &RemoteAgentConfig,
        _workspace: String,
    ) -> Result<Vec<gitterm_core::remote::protocol::v6::WorkerSummary>, String> {
        Err("Host worker summaries unavailable".into())
    }
    fn list_worker_summaries_batch(
        &self,
        _remote: &RemoteAgentConfig,
        _workspaces: Vec<String>,
    ) -> Result<Vec<gitterm_core::remote::protocol::v6::WorkspaceWorkerSummaries>, String> {
        Err("Host batch worker summaries unavailable".into())
    }
    fn source_list(
        &self,
        _source: &source::Spec,
        _dir: String,
        _hidden: bool,
    ) -> Result<SourceDirListing, String> {
        Err("Remote directory listing unavailable".into())
    }
    fn source_read(
        &self,
        _source: &source::Spec,
        _path: String,
    ) -> Result<gitterm_core::content::source::SourceFileContent, String> {
        Err("Remote file preview unavailable".into())
    }
    #[cfg(test)]
    fn source_status(
        &self,
        _source: &source::Spec,
    ) -> Result<gitterm_core::content::source::SourceGitStatus, String> {
        Err("Remote Git status unavailable".into())
    }
    #[cfg(test)]
    fn source_diff(
        &self,
        _source: &source::Spec,
        _path: String,
        _staged: bool,
    ) -> Result<Vec<gitterm_core::git_diff::FileDiffLine>, String> {
        Err("Remote Git diff unavailable".into())
    }

    /// Live only; Preview callers never enter this route. Default fakes stay offline.
    fn start_session(
        &self,
        _remote: &RemoteAgentConfig,
        _workspace: String,
        _launch: gitterm_core::remote::launch::AgentSessionLaunch,
    ) -> Result<String, String> {
        Err("remote session launch unavailable".into())
    }
    fn start_workspace_terminal(
        &self,
        _remote: &RemoteAgentConfig,
        _workspace_uid: String,
        _launch: gitterm_core::remote::launch::AgentSessionLaunch,
    ) -> Result<String, String> {
        Err("Host workspace terminal launch unavailable".into())
    }
    /// Live chat supervision; defaults keep Preview and read-only fakes inert.
    fn chat_runtime(
        &self,
        _remote: &RemoteAgentConfig,
        _config: gitterm_core::harness::claude::ClaudeSessionConfig,
        _attach: Option<String>,
    ) -> Result<
        (
            gitterm_core::chat::runtime::Session,
            tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
        ),
        String,
    > {
        Err("Remote chat unavailable".into())
    }
    fn acp_chat_runtime(
        &self,
        _remote: &RemoteAgentConfig,
        _start: gitterm_core::harness::remote_chat::RemoteAcpChatStart,
        _persist: Box<dyn FnOnce() -> Result<String, String> + Send>,
        _visible: tokio::sync::watch::Receiver<bool>,
    ) -> Result<
        (
            gitterm_core::chat::runtime::Session,
            tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
        ),
        String,
    > {
        Err("Agent ACP chat unavailable".into())
    }
    fn stop_acp_chat(
        &self,
        _remote: &RemoteAgentConfig,
        _session_uid: String,
        _close_tab: bool,
    ) -> Result<(), String> {
        Err("Agent ACP chat unavailable".into())
    }
    fn local_chat_runtime(
        &self,
        _remote: &RemoteAgentConfig,
        _config: gitterm_core::harness::claude::ClaudeSessionConfig,
        _start: crate::local_agent::Start,
        _attach: Option<String>,
    ) -> Result<
        (
            gitterm_core::chat::runtime::Session,
            tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
        ),
        String,
    > {
        Err("Local agent chat unavailable".into())
    }
    fn chat_history(
        &self,
        _remote: &RemoteAgentConfig,
        _id: &str,
    ) -> Result<Vec<gitterm_core::chat::state::AgentEvent>, String> {
        Err("Remote chat history unavailable".into())
    }
    /// Exact source times travel beside, rather than inside, the conversation.
    fn chat_history_replay(
        &self,
        remote: &RemoteAgentConfig,
        id: &str,
        _delegations: &[(String, String)],
    ) -> Result<gitterm_core::chat::history::HistoryReplay, String> {
        self.chat_history(remote, id).map(Into::into)
    }
    fn saved_chat_history(
        &self,
        remote: &RemoteAgentConfig,
        id: &str,
        delegations: &[(String, String)],
    ) -> Result<gitterm_core::chat::history::HistoryReplay, SavedHistoryError> {
        self.chat_history_replay(remote, id, delegations)
            .map_err(SavedHistoryError::Failed)
    }
    fn chat_preview(
        &self,
        _remote: &RemoteAgentConfig,
        _path: &Path,
        _backend: gitterm_core::chats::ChatBackend,
    ) -> Result<gitterm_core::chats::ChatPreview, String> {
        Err("Remote chat preview unavailable".into())
    }
    fn running_chats(&self, _remote: &RemoteAgentConfig) -> Result<RunningChatList, String> {
        Err("Remote running chats unavailable".into())
    }
    /// Full observations for the Chats overview (the same read-only RPC).
    fn overview_running_chats(
        &self,
        _remote: &RemoteAgentConfig,
    ) -> Result<Vec<gitterm_core::remote::client::RunningClaudeChat>, String> {
        Err("Remote running chats unavailable".into())
    }
    fn live_chats_for_adoption(&self, remote: &RemoteAgentConfig) -> RemoteRead<AdoptionSnapshot> {
        let backend = self.backend(remote);
        Box::pin(async move {
            backend?
                .claude_chat_snapshot()
                .await
                .map_err(|error| error.to_string())
        })
    }
    fn activation_workers(
        &self,
        remote: &RemoteAgentConfig,
        uid: String,
    ) -> RemoteRead<Vec<gitterm_core::remote::protocol::v6::WorkerSummary>> {
        let backend = self.backend(remote);
        Box::pin(async move {
            let mut stream = backend?
                .watch_worker_summaries(vec![uid.clone()], None)
                .await
                .map_err(|error| error.to_string())?;
            let event = stream
                .message()
                .await
                .map_err(|error| error.to_string())?
                .ok_or("Host worker stream closed before activation")?;
            if !event.snapshot && !event.reset
                || event.rows.iter().any(|row| row.workspace_uid != uid)
            {
                return Err("Host worker stream returned an invalid activation snapshot".into());
            }
            Ok(event.rows.into_iter().filter_map(|edit| edit.row).collect())
        })
    }
    /// Iced's picker source: the remote's whole filesystem (root "/").
    fn list_dir(&self, remote: &RemoteAgentConfig, dir: String) -> SourceDirListing;
    /// A legacy SSH host's tmux sessions (Iced's remote-content Refresh).
    fn list_sessions(&self, host: &RemoteHostConfig) -> RemoteSessionsSnapshot;
    /// The phones paired with the agent (Iced's `list_phones`, capability
    /// "phone"). Write calls below require the shell's Live authorization.
    fn list_phones(&self, remote: &RemoteAgentConfig) -> Result<Vec<PairedPhoneInfo>, String>;
    fn create_phone_pairing(
        &self,
        _remote: &RemoteAgentConfig,
        _device_name: String,
        _scope: String,
    ) -> Result<PhonePairing, String> {
        Err("phone pairing unavailable".into())
    }
    fn revoke_phone(&self, _remote: &RemoteAgentConfig, _id: String) -> Result<bool, String> {
        Err("phone revocation unavailable".into())
    }
}

/// Last successful running list per machine, shared by resume and native chats.
/// Like Iced, a refresh failure retains observations; a successful empty list
/// clears them. With no observation, a lookup failure must stop the launch.
#[derive(Clone, Default)]
pub(crate) struct RunningChats(
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, RunningChatList>>>,
);

impl RunningChats {
    pub(crate) fn lookup(
        &self,
        client: &dyn RemoteClient,
        remote: &RemoteAgentConfig,
        id: &str,
    ) -> Result<Option<String>, String> {
        let refreshed = client.running_chats(remote);
        let mut observed = self
            .0
            .lock()
            .map_err(|error| format!("Running chat observations: {error}"))?;
        match refreshed {
            Ok(chats) => {
                observed.insert(remote.id.clone(), chats);
            }
            Err(error) if observed.contains_key(&remote.id) => {
                eprintln!(
                    "[remote-chat] could not list running chats on {} (keeping the last list): {error}",
                    remote.id
                );
            }
            Err(error) => {
                return Err(format!(
                    "Cannot list running chats on {}: {error}",
                    remote.id
                ));
            }
        }
        Ok(observed
            .get(&remote.id)
            .and_then(|chats| chats.iter().find(|(session, _)| session == id))
            .map(|(_, chat)| chat.clone()))
    }
}

/// The agent workspace id Iced's folder picker lists through.

#[derive(Default)]
pub struct AgentClient {
    session: Option<gitterm_core::remote::stage4_client::Stage4Session>,
}

impl AgentClient {
    pub(crate) fn for_app(cx: &gpui::App) -> Self {
        Self {
            session: cx
                .try_global::<crate::stage4_live::Stage4Live>()
                .and_then(crate::stage4_live::Stage4Live::agent_session),
        }
    }

    fn read_claude_history(
        &self,
        remote: &RemoteAgentConfig,
        id: &str,
        delegations: &[(String, String)],
    ) -> Result<Option<gitterm_core::chat::history::HistoryReplay>, SavedHistoryError> {
        let backend = self
            .backend(remote)
            .map_err(SavedHistoryError::Unavailable)?;
        let entries = block_on(backend.claude_chat_history(id.into()))
            .map_err(SavedHistoryError::Failed)?
            .map_err(|error| {
                if error.is_transport_unavailable() {
                    SavedHistoryError::Unavailable(error.to_string())
                } else {
                    SavedHistoryError::Failed(error.to_string())
                }
            })?;
        Ok(
            entries
                .map(|entries| gitterm_core::chat::history::history_replay(entries, delegations)),
        )
    }
}

#[derive(Debug, Clone)]
pub struct PreviewSourceHost;

impl SourceHost for PreviewSourceHost {
    type ClientConfig = RemoteAgentBackend;
    fn backend(backend: Self::ClientConfig) -> RemoteAgentBackend {
        backend
    }
    fn local_display_dir(_root: &Path, dir: &Path) -> String {
        format!("{}/", dir.display())
    }
}

impl RemoteClient for AgentClient {
    fn backend(&self, remote: &RemoteAgentConfig) -> Result<RemoteAgentBackend, String> {
        let gitterm_core::remote::config::RemoteAgentAuthConfig::Token { token_ref } = &remote.auth;
        if remote.id == crate::local_agent::LOCAL_AGENT_ID && token_ref.starts_with("file:") {
            return crate::local_agent::local_backend(remote.clone());
        }
        if let Some(session) = &self.session {
            return Ok(session.remote_backend(remote.clone()));
        }
        #[cfg(test)]
        return Ok(fixture_backend(remote.clone()));
        #[cfg(not(test))]
        Err("This Mac's agent connection relay is unavailable".into())
    }

    fn source_list(
        &self,
        source: &source::Spec,
        dir: String,
        hidden: bool,
    ) -> Result<SourceDirListing, String> {
        block_on(
            source
                .workspace_source(self.backend(&source.remote)?)
                .list_dir(0, SourcePath::Remote(dir), hidden),
        )
    }
    fn source_read(
        &self,
        source: &source::Spec,
        path: String,
    ) -> Result<gitterm_core::content::source::SourceFileContent, String> {
        block_on(
            source
                .workspace_source(self.backend(&source.remote)?)
                .read_file(
                    &SourcePath::Remote(path),
                    gitterm_core::content::MAX_INLINE_WEBVIEW_BYTES,
                ),
        )?
    }
    #[cfg(test)]
    fn source_status(
        &self,
        source: &source::Spec,
    ) -> Result<gitterm_core::content::source::SourceGitStatus, String> {
        block_on(
            source
                .workspace_source(self.backend(&source.remote)?)
                .git_status(),
        )?
    }
    #[cfg(test)]
    fn source_diff(
        &self,
        source: &source::Spec,
        path: String,
        staged: bool,
    ) -> Result<Vec<gitterm_core::git_diff::FileDiffLine>, String> {
        block_on(
            source
                .workspace_source(self.backend(&source.remote)?)
                .git_diff(path, staged),
        )?
    }

    fn handshake(&self, remote: &RemoteAgentConfig) -> Result<RemoteAgentHandshake, String> {
        let backend = self.backend(remote)?;
        block_on(backend.handshake())?.map_err(|error| error.to_string())
    }
    fn start_session(
        &self,
        remote: &RemoteAgentConfig,
        workspace: String,
        launch: gitterm_core::remote::launch::AgentSessionLaunch,
    ) -> Result<String, String> {
        let backend = self.backend(remote)?;
        block_on(backend.start_session(
            workspace,
            launch.cwd,
            launch.kind,
            launch.command,
            launch.env,
            launch.cols,
            launch.rows,
        ))?
        .map(|session| session.session_id)
        .map_err(|error| error.to_string())
    }
    fn start_workspace_terminal(
        &self,
        remote: &RemoteAgentConfig,
        workspace_uid: String,
        launch: gitterm_core::remote::launch::AgentSessionLaunch,
    ) -> Result<String, String> {
        let backend = self.backend(remote)?;
        block_on(backend.start_workspace_terminal(workspace_uid, launch))?
            .map(|session| session.session_id)
            .map_err(|error| error.to_string())
    }
    fn chat_runtime(
        &self,
        remote: &RemoteAgentConfig,
        config: gitterm_core::harness::claude::ClaudeSessionConfig,
        attach: Option<String>,
    ) -> Result<
        (
            gitterm_core::chat::runtime::Session,
            tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
        ),
        String,
    > {
        let backend = self.backend(remote)?;
        Ok(match attach {
            Some(id) => gitterm_core::harness::remote_chat::attach_remote(backend, config, id),
            None => gitterm_core::harness::remote_chat::spawn_remote(backend, config),
        })
    }
    fn acp_chat_runtime(
        &self,
        remote: &RemoteAgentConfig,
        start: gitterm_core::harness::remote_chat::RemoteAcpChatStart,
        persist: Box<dyn FnOnce() -> Result<String, String> + Send>,
        visible: tokio::sync::watch::Receiver<bool>,
    ) -> Result<
        (
            gitterm_core::chat::runtime::Session,
            tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
        ),
        String,
    > {
        gitterm_core::harness::remote_chat::spawn_acp(
            self.backend(remote)?,
            start,
            persist,
            visible,
        )
    }
    fn stop_acp_chat(
        &self,
        remote: &RemoteAgentConfig,
        session_uid: String,
        close_tab: bool,
    ) -> Result<(), String> {
        let backend = self.backend(remote)?;
        block_on(backend.stop_acp_chat(session_uid, close_tab))?.map_err(|e| e.to_string())
    }
    fn local_chat_runtime(
        &self,
        remote: &RemoteAgentConfig,
        config: gitterm_core::harness::claude::ClaudeSessionConfig,
        start: crate::local_agent::Start,
        attach: Option<String>,
    ) -> Result<
        (
            gitterm_core::chat::runtime::Session,
            tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
        ),
        String,
    > {
        local_chat_with_backend(self.backend(remote)?, config, start, attach)
    }
    fn chat_history(
        &self,
        remote: &RemoteAgentConfig,
        id: &str,
    ) -> Result<Vec<gitterm_core::chat::state::AgentEvent>, String> {
        self.chat_history_replay(remote, id, &[])
            .map(|replay| replay.events)
    }
    fn chat_history_replay(
        &self,
        remote: &RemoteAgentConfig,
        id: &str,
        delegations: &[(String, String)],
    ) -> Result<gitterm_core::chat::history::HistoryReplay, String> {
        self.read_claude_history(remote, id, delegations)
            .map(Option::unwrap_or_default)
            .map_err(|error| match error {
                SavedHistoryError::Unavailable(message) | SavedHistoryError::Failed(message) => {
                    message
                }
            })
    }
    fn saved_chat_history(
        &self,
        remote: &RemoteAgentConfig,
        id: &str,
        delegations: &[(String, String)],
    ) -> Result<gitterm_core::chat::history::HistoryReplay, SavedHistoryError> {
        self.read_claude_history(remote, id, delegations)?
            .ok_or_else(|| {
                SavedHistoryError::Failed(format!("Saved Claude session not found: {id}"))
            })
    }
    fn list_workspaces(
        &self,
        remote: &RemoteAgentConfig,
    ) -> Result<Vec<gitterm_core::remote::client::AgentWorkspace>, String> {
        let backend = self.backend(remote)?;
        block_on(async {
            let catalog = backend
                .catalog_host_rows()
                .await
                .map_err(|error| error.to_string())?;
            Ok(catalog
                .rows
                .into_iter()
                .map(|row| gitterm_core::remote::client::AgentWorkspace {
                    workspace_uid: Some(row.workspace_uid),
                    agent_enabled: true,
                    name: row.name,
                    dir: row.root,
                    repos: row.repos,
                    color: row.color,
                })
                .collect())
        })?
    }
    fn workspace_tabs(
        &self,
        remote: &RemoteAgentConfig,
        workspace_uids: Vec<String>,
    ) -> Result<Vec<gitterm_core::remote::catalog::DesktopTabs>, String> {
        let backend = self.backend(remote)?;
        block_on(backend.catalog_desktop_tabs(workspace_uids))?
            .map(|(_, _, rows)| rows)
            .map_err(|error| error.to_string())
    }
    fn resolve_workspace_checkout(
        &self,
        remote: &RemoteAgentConfig,
        cwd: &Path,
    ) -> Result<String, RemoteAgentClientError> {
        let backend = self.backend(remote).map_err(RemoteAgentClientError::new)?;
        let cwd = cwd
            .to_str()
            .ok_or_else(|| RemoteAgentClientError::new("Host checkout path is not UTF-8"))?
            .to_owned();
        block_on(async {
            // The relay shares a streaming channel with no per-call deadline.
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let catalog = backend.catalog_host_rows().await?;
                backend
                    .resolve_catalog_checkout(catalog.catalog_id, cwd)
                    .await
                    .map(|admitted| admitted.workspace_uid)
            })
            .await
            .unwrap_or_else(|_| {
                Err(gitterm_core::remote::client::rpc_failed(
                    "resolve host workspace",
                    tonic::Status::deadline_exceeded("The host did not answer in time"),
                ))
            })
        })
        .map_err(RemoteAgentClientError::new)?
    }
    fn admit_workspace_checkout(
        &self,
        remote: &RemoteAgentConfig,
        workspace_uid: &str,
        cwd: &Path,
    ) -> Result<(), String> {
        let backend = self.backend(remote)?;
        let cwd = cwd
            .to_str()
            .ok_or("Host checkout path is not UTF-8")?
            .to_owned();
        block_on(async {
            let catalog = backend
                .catalog_host_rows()
                .await
                .map_err(|error| error.to_string())?;
            backend
                .admit_catalog_checkout(catalog.catalog_id, workspace_uid.into(), cwd)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })?
    }
    fn open_host_folder(&self, remote: &RemoteAgentConfig, dir: &Path) -> Result<String, String> {
        let backend = self.backend(remote)?;
        let directory = dir
            .to_str()
            .ok_or("Host workspace path is not UTF-8")?
            .to_owned();
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or("Choose a workspace folder on that Mac")?
            .to_owned();
        block_on(async {
            let catalog = backend
                .catalog_host_rows()
                .await
                .map_err(|error| error.to_string())?;
            let intent = uuid::Uuid::new_v4().to_string();
            let operation = gitterm_core::remote::catalog::Mutation::OpenFolder {
                directory,
                name: Some(name),
                initial_tab: None,
            };
            let send = || {
                backend.mutate_catalog(
                    catalog.catalog_id.clone(),
                    catalog.revision,
                    intent.clone(),
                    &operation,
                )
            };
            let receipt = match send().await {
                Err(error) if error.is_transport_unavailable() => send().await,
                result => result,
            };
            receipt
                .map(|receipt| receipt.workspace_uid)
                .map_err(|error| error.to_string())
        })?
    }
    fn list_worker_summaries(
        &self,
        remote: &RemoteAgentConfig,
        workspace: String,
    ) -> Result<Vec<gitterm_core::remote::protocol::v6::WorkerSummary>, String> {
        let backend = self.backend(remote)?;
        block_on(async {
            backend
                .list_worker_summaries(workspace)
                .await
                .map_err(|e| e.to_string())
        })?
    }
    fn list_worker_summaries_batch(
        &self,
        remote: &RemoteAgentConfig,
        workspaces: Vec<String>,
    ) -> Result<Vec<gitterm_core::remote::protocol::v6::WorkspaceWorkerSummaries>, String> {
        let backend = self.backend(remote)?;
        block_on(async {
            backend
                .list_worker_summaries_batch(workspaces)
                .await
                .map_err(|e| e.to_string())
        })?
    }
    fn overview_running_chats(
        &self,
        remote: &RemoteAgentConfig,
    ) -> Result<Vec<gitterm_core::remote::client::RunningClaudeChat>, String> {
        let backend = self.backend(remote)?;
        block_on(async { backend.list_claude_chats().await.map_err(|e| e.to_string()) })?
    }
    fn running_chats(&self, remote: &RemoteAgentConfig) -> Result<RunningChatList, String> {
        let backend = self.backend(remote)?;
        block_on(async {
            let handshake = backend
                .handshake()
                .await
                .map_err(|error| error.to_string())?;
            if !handshake
                .capabilities
                .iter()
                .any(|c| c == gitterm_core::harness::remote_chat::CLAUDE_CHAT_PERSISTENT_CAPABILITY)
            {
                return Ok(vec![]);
            }
            Ok(backend
                .list_claude_chats()
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|chat| (chat.claude_session_id, chat.chat_id))
                .collect())
        })?
    }
    fn list_dir(&self, remote: &RemoteAgentConfig, dir: String) -> SourceDirListing {
        use crate::content::client::{Agent, picker_listing};
        let result = self.backend(remote).and_then(|backend| {
            block_on(async {
                Agent::from_backend(backend)
                    .await?
                    .picker(dir.clone(), true)
                    .await
            })?
        });
        picker_listing(result, SourcePath::Remote(dir))
    }
    fn chat_preview(
        &self,
        remote: &RemoteAgentConfig,
        path: &Path,
        backend: gitterm_core::chats::ChatBackend,
    ) -> Result<gitterm_core::chats::ChatPreview, String> {
        let client = self.backend(remote)?;
        block_on(client.chat_preview(path.to_string_lossy().into_owned(), backend))?
            .map_err(|error| error.to_string())
    }
    fn list_sessions(&self, host: &RemoteHostConfig) -> RemoteSessionsSnapshot {
        RemoteSessionsSnapshot {
            host_name: host.name.clone(),
            sessions: Vec::new(),
            error: Some("Configure a GitTerm agent to open sessions for this host".into()),
        }
    }
    fn list_phones(&self, remote: &RemoteAgentConfig) -> Result<Vec<PairedPhoneInfo>, String> {
        let backend = self.backend(remote)?;
        block_on(backend.list_phones())?.map_err(|error| error.to_string())
    }
    fn create_phone_pairing(
        &self,
        remote: &RemoteAgentConfig,
        device_name: String,
        scope: String,
    ) -> Result<PhonePairing, String> {
        let backend = self.backend(remote)?;
        block_on(backend.create_phone_pairing(device_name, scope))?
            .map_err(|error| error.to_string())
    }
    fn revoke_phone(&self, remote: &RemoteAgentConfig, id: String) -> Result<bool, String> {
        let backend = self.backend(remote)?;
        block_on(backend.revoke_phone(id))?.map_err(|error| error.to_string())
    }
}

pub(crate) fn local_chat_with_backend(
    backend: RemoteAgentBackend,
    config: gitterm_core::harness::claude::ClaudeSessionConfig,
    start: crate::local_agent::Start,
    attach: Option<String>,
) -> Result<
    (
        gitterm_core::chat::runtime::Session,
        tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
    ),
    String,
> {
    let mut request = gitterm_core::harness::remote_chat::RemoteClaudeChatStart::from_local_config(
        &config,
        start.workspace,
        start.session_uid,
        start.persist,
        start.allowed_tools,
    )?;
    request.workspace_uid = start.workspace_uid;
    Ok(gitterm_core::harness::remote_chat::spawn_local(
        backend, config, request, attach,
    ))
}

pub(crate) fn read_remotes(
    cx: &gpui::App,
    catalog: Option<&crate::workspace_config::IcedCatalog>,
) -> Vec<RemoteAgentConfig> {
    if let Some(live) = cx
        .try_global::<crate::stage4_live::Stage4Live>()
        .filter(|live| live.has_connection_service())
    {
        return live.remotes();
    }
    // Legacy catalog fixtures exercise presentation and host projection.
    #[cfg(test)]
    return catalog.map_or_else(Vec::new, fixture_remotes);
    #[cfg(not(test))]
    {
        let _ = catalog;
        Vec::new()
    }
}

#[cfg(test)]
pub(crate) fn fixture_remotes(
    catalog: &crate::workspace_config::IcedCatalog,
) -> Vec<RemoteAgentConfig> {
    use gitterm_core::remote::config::{REMOTE_AGENTS_FILE, configured_remote_agents};
    let file = std::fs::read(catalog.source.join(REMOTE_AGENTS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    configured_remote_agents(file, &catalog.remote_agents)
}

#[cfg(test)]
pub(crate) fn fixture_backend(config: RemoteAgentConfig) -> RemoteAgentBackend {
    RemoteAgentBackend::new(
        config.into(),
        |reference| {
            use gitterm_core::remote::client::RemoteAgentClientError;
            crate::repo_client::record_fixture_request(reference);
            let path = reference
                .strip_prefix("file:")
                .map(Path::new)
                // Fixture tokens live in a test temp dir: /tmp, or the system temp dir
                // (/private/var/folders/... on a Mac whose TMPDIR is not /tmp).
                .filter(|path| {
                    let temp = std::env::temp_dir();
                    let temp = temp.canonicalize().unwrap_or(temp);
                    path.starts_with("/private/tmp")
                        || path.starts_with("/tmp")
                        || path.starts_with(&temp)
                })
                .ok_or_else(|| RemoteAgentClientError::new("fixture credential unavailable"))?;
            std::fs::read_to_string(path)
                .map(|value| value.trim().to_owned())
                .map_err(|_| RemoteAgentClientError::new("fixture credential unavailable"))
        },
        env!("CARGO_PKG_VERSION"),
    )
}

/// Tests never reach a real remote: unless a test installs its own fake,
/// every read fails here without touching the network or a token.
#[cfg(test)]
pub(crate) struct Offline;

#[cfg(test)]
impl RemoteClient for Offline {
    fn handshake(&self, _: &RemoteAgentConfig) -> Result<RemoteAgentHandshake, String> {
        Err("offline in tests".into())
    }
    fn list_dir(&self, _: &RemoteAgentConfig, dir: String) -> SourceDirListing {
        SourceDirListing {
            tab_id: 0,
            current_dir: SourcePath::Remote(dir.clone()),
            display_dir: format!("{dir}/"),
            parent: None,
            entries: vec![],
            error: Some("offline in tests".into()),
        }
    }
    fn list_sessions(&self, host: &RemoteHostConfig) -> RemoteSessionsSnapshot {
        RemoteSessionsSnapshot {
            host_name: host.name.clone(),
            sessions: vec![],
            error: Some("offline in tests".into()),
        }
    }
    fn list_phones(&self, _: &RemoteAgentConfig) -> Result<Vec<PairedPhoneInfo>, String> {
        Err("offline in tests".into())
    }
}
