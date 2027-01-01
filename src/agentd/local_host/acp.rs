use super::*;
#[cfg(target_os = "macos")]
pub(in crate::agentd) mod catalog;
use crate::agentd::protocol::v6::AcpAttention;
#[cfg(target_os = "macos")]
use crate::iced_retirement::try_iced_lifetime_lease as iced_quiescent;
use gitterm_core::attention::{harness_event_attention_reason, AttentionReason};
use gitterm_core::worker_process::{self, LaunchIdentity};
use gitterm_core::{
    chat::{
        runtime::{CommandCorrelation, RuntimeEvent},
        types::{AcpAgent, AgentBackend, AgentBackendConfig, HarnessCommand},
    },
    guidelines,
    harness::{
        acp::{run_hosted_session_harness, AcpMcpServer},
        acp_launch::{self, Launch},
        remote_chat::RemoteAcpChatStart,
    },
    remote::phone::{agent_host::workspace_cwd, claude_chats::ChatProcess},
    turn_snapshots::{Recorder, SnapshotRoots},
    workspace_config::WorkspaceConfig,
};
use std::sync::atomic::{AtomicU8, Ordering};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Registration {
    workspace_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog_tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    catalog_no_tab: bool,
    agent: AcpAgent,
    unreaped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child: Option<LaunchIdentity>,
    #[serde(default)]
    grouped: bool,
    #[serde(default)]
    unresolved: bool,
    #[serde(default = "legacy_origin_unknown")]
    adopted_legacy: bool,
    closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_at: Option<u64>,
}

// Older registrations never recorded their origin. Fence their provider IDs
// conservatively because they may already have been adopted from Iced.
fn legacy_origin_unknown() -> bool {
    true
}

impl Registration {
    pub(super) fn durable_binding(&self) -> Option<super::super::protocol::v6::AcpChatBinding> {
        use super::super::protocol::v6::{acp_chat_binding::CheckoutBinding, AcpChatBinding};
        let checkout_binding = match &self.catalog_tab_id {
            Some(id) => CheckoutBinding::CatalogTabId(id.clone()),
            None if self.catalog_no_tab => CheckoutBinding::NoTab(true),
            None => return None,
        };
        Some(AcpChatBinding {
            origin_workspace_uid: self.workspace_uid.clone(),
            agent: match self.agent {
                AcpAgent::Antigravity => "antigravity",
                AcpAgent::OpenCode => "opencode",
                AcpAgent::Codex => "codex",
                AcpAgent::Gemini => "gemini",
            }
            .into(),
            checkout_binding: Some(checkout_binding),
        })
    }

    pub(super) fn is_open(&self) -> bool {
        !self.closed
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed
    }

    #[cfg(target_os = "macos")]
    pub(super) fn attention_workspace(&self) -> Option<&str> {
        (!self.closed).then_some(self.workspace_uid.as_str())
    }
    fn reap(&self) -> Result<(), String> {
        if let Some(child) = &self.child {
            worker_process::reap_recorded_child(child, self.grouped)?;
        }
        Ok(())
    }

    fn clear_child(&mut self, unknown_session: bool) {
        // A strict load can retry a recorded provider ID. Only an unidentified
        // session/new could fork the conversation on the next open.
        self.unresolved |= self.child.is_some() && unknown_session;
        self.child = None;
        self.unreaped = false;
    }

    fn expired(&self, now: u64) -> bool {
        self.closed
            && !self.unreaped
            && self
                .closed_at
                .is_some_and(|at| now.saturating_sub(at) > CLOSE_RETENTION_SECS)
    }
}

pub(super) fn recover_records(
    path: &Path,
    records: &mut Vec<Record>,
    closed: &HashMap<String, u64>,
    now: u64,
) -> Result<(), String> {
    let mut changed = false;
    records.retain_mut(|record| {
        let acp = record.acp.as_mut().expect("ACP registry entry");
        if !acp.closed && closed.contains_key(&record.start.session_uid) {
            acp.closed = true;
            record.start.gitterm_tools = false;
            changed = true;
        }
        if acp.closed && acp.closed_at.is_none() {
            acp.closed_at = Some(
                closed
                    .get(&record.start.session_uid)
                    .copied()
                    .unwrap_or(now),
            );
            changed = true;
        }
        if acp.unreaped {
            if acp.child.is_none() {
                eprintln!("[ACP] clear pre-identity reap flag for {}", record.chat_id);
            }
            match acp.reap() {
                Ok(()) => {
                    acp.clear_child(!record.confirmed && record.start.resume.is_none());
                    changed = true;
                }
                Err(error) => eprintln!("[ACP] recover {}: {error}", record.chat_id),
            }
        }
        let expired = acp.expired(now);
        changed |= expired;
        !expired
    });
    if changed {
        write_records_to(path, records.iter())?;
    }
    Ok(())
}

pub(in crate::agentd) enum OpenAcp {
    Live(Box<ChatAttachment>),
    History {
        launch: Box<Launch>,
        reason: &'static str,
    },
}

const ICED_RUNNING_NOTE: &str = "Close the old GitTerm (Iced) to continue this chat here";

const ICED_CHECK_FAILED_NOTE: &str = "Could not check whether the old GitTerm is running";
const RETRY_START_NOTE: &str = "This chat did not finish starting. Close it and start a new one";
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(not(target_os = "macos"))]
struct IcedQuiescence {
    _lease: gitterm_core::state_lock::StateLock,
}

#[cfg(not(target_os = "macos"))]
fn iced_quiescent(root: &Path) -> Result<Option<IcedQuiescence>, String> {
    use gitterm_core::state_lock::{StateLock, LOCK_FILE};
    let Some(lease) = StateLock::try_acquire_shared_in_existing_root(root, LOCK_FILE)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    #[cfg(unix)]
    {
        let output = std::process::Command::new("/bin/ps")
            .args(["-ww", "-axo", "pid=,comm="])
            .output()
            .map_err(|error| format!("list Iced processes: {error}"))?;
        if !output.status.success() || output.stdout.is_empty() {
            return Err(format!("list Iced processes: {}", output.status));
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let (_, executable) = line
                .trim()
                .split_once(char::is_whitespace)
                .ok_or("unrecognized process inventory row")?;
            let name = Path::new(executable.trim_start())
                .file_name()
                .and_then(|name| name.to_str());
            if matches!(name, Some("gitterm-v6" | "gitterm-v6-bin" | "GitTerm V6")) {
                return Ok(None);
            }
        }
        Ok(Some(IcedQuiescence { _lease: lease }))
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot").ok_or("SystemRoot is unavailable")?;
        let output = std::process::Command::new(PathBuf::from(root).join("System32/tasklist.exe"))
            .args(["/FO", "CSV", "/NH"])
            .output()
            .map_err(|error| format!("list Iced processes: {error}"))?;
        if !output.status.success() || output.stdout.is_empty() {
            return Err(format!("list Iced processes: {}", output.status));
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let (name, _) = line
                .strip_prefix('"')
                .and_then(|line| line.split_once(r#"","#))
                .ok_or("unrecognized process inventory row")?;
            if matches!(
                name.to_ascii_lowercase().strip_suffix(".exe"),
                Some("gitterm-v6" | "gitterm-v6-bin" | "gitterm v6")
            ) {
                return Ok(None);
            }
        }
        Ok(Some(IcedQuiescence { _lease: lease }))
    }
    #[cfg(not(any(unix, windows)))]
    {
        drop(lease);
        Err("Iced process inventory is unavailable on this platform".into())
    }
}

impl LocalHost {
    fn probe_iced(&self, root: &Path) -> Result<Option<impl Send>, &'static str> {
        #[cfg(test)]
        if let Some(probe) = self.acp_test_probe {
            return match probe(root) {
                Ok(true) => Ok(None),
                denied => Err(iced_read_only_reason(denied)),
            };
        }
        match iced_quiescent(root) {
            Ok(Some(lease)) => Ok(Some(lease)),
            denied => Err(iced_read_only_reason(denied)),
        }
    }

    #[allow(clippy::result_large_err)]
    pub(in crate::agentd) fn stop_acp(&self, uid: &str, close: bool) -> Result<(), Status> {
        if !valid_task_host_uid(uid) {
            return Err(Status::invalid_argument("invalid ACP chat UID"));
        }
        let id = format!("acp-{uid}");
        if close {
            self.close_acp(&id, uid).map_err(Status::internal)?;
        }
        let chat = self.chats.upgrade().and_then(|chats| chats.get(&id));
        if let Some(chat) = chat {
            let command = if close {
                HarnessCommand::CloseTab
            } else {
                HarnessCommand::Shutdown
            };
            chat.send(command).map_err(Status::unavailable)?;
        }
        Ok(())
    }

    fn close_acp(&self, chat_id: &str, uid: &str) -> Result<(), String> {
        let mut records = self.records.lock().expect("registry poisoned");
        if records
            .values()
            .any(|record| record.acp.is_none() && record.start.session_uid == uid)
        {
            return Err("session UID belongs to another backend".into());
        }
        let mut changed = false;
        if let Some(record) = records
            .get(chat_id)
            .filter(|record| record.acp.as_ref().is_some_and(|acp| !acp.closed))
        {
            let mut record = record.clone();
            let acp = record.acp.as_mut().expect("ACP launch policy");
            acp.closed = true;
            acp.closed_at = Some(close_time());
            record.start.gitterm_tools = false;
            record.tools_rejected = false;
            self.commit_acp(&mut records, record)?;
            changed = true;
        }
        changed |= self.record_tab_close(uid)?;
        let closed_start = changed
            .then(|| records.get(chat_id))
            .flatten()
            .filter(|record| record.acp.is_some())
            .map(|record| record.start.clone());
        if changed {
            if let Err(error) = self.prune_acp_records(&mut records, close_time()) {
                eprintln!("[ACP] prune closed registry entries: {error}");
            }
        }
        if changed {
            self.discard_task_progress(chat_id);
        }
        drop(records);
        if !changed {
            return Ok(());
        }
        if let Some(start) = closed_start {
            self.maintain_closed_snapshots(chat_id, &start);
        }
        #[cfg(target_os = "macos")]
        if let Some(attention) = self.attention() {
            attention.close_chat(uid);
        }
        self.unregistered(uid.to_owned());
        self.emit(task_host_event::Message::ChatClosed(
            super::super::protocol::v6::ChatClosed {
                session_uid: uid.to_owned(),
            },
        ));
        Ok(())
    }

    #[allow(clippy::result_large_err)]
    pub(in crate::agentd) fn open_durable_acp(
        self: &Arc<Self>,
        desktop: PathBuf,
        start: RemoteAcpChatStart,
        after: Option<u64>,
        generation: Option<&str>,
    ) -> Result<OpenAcp, Status> {
        self.open_acp(desktop, start, after, generation, false)
    }

    #[allow(clippy::result_large_err)]
    fn open_acp(
        self: &Arc<Self>,
        desktop: PathBuf,
        start: RemoteAcpChatStart,
        after: Option<u64>,
        generation: Option<&str>,
        derive_owner: bool,
    ) -> Result<OpenAcp, Status> {
        let AgentBackend::Acp(agent) = start.config.backend() else {
            return Err(Status::invalid_argument("ACP chat requires an ACP backend"));
        };
        if let Some(reason) = start.config.read_only_note() {
            return Err(Status::failed_precondition(reason));
        }
        if !valid_task_host_uid(&start.session_uid)
            || uuid::Uuid::parse_str(&start.workspace_uid).is_err()
        {
            return Err(Status::invalid_argument(
                "ACP open requires a valid session and workspace UID",
            ));
        }
        if let Some(id) = &start.resume {
            validate_provider_id(id)?;
        }
        let id = format!("acp-{}", start.session_uid);
        #[cfg(target_os = "macos")]
        let snapshot = self.acp_catalog_snapshot()?;
        #[cfg(target_os = "macos")]
        let (workspace, cwd, binding, identity) = {
            let catalog = catalog::Catalog::new(&snapshot).map_err(Status::unavailable)?;
            let previous = self
                .records
                .lock()
                .expect("registry poisoned")
                .get(&id)
                .cloned();
            let (workspace, cwd, binding) = if let Some(record) = previous.as_ref() {
                let acp = record.acp.as_ref().ok_or_else(|| {
                    Status::already_exists("session UID belongs to another backend")
                })?;
                if acp.closed {
                    return Err(Status::not_found("saved ACP chat was closed"));
                }
                if acp.unresolved {
                    return Err(Status::failed_precondition(RETRY_START_NOTE));
                }
                let owner = catalog.owner(record).map_err(Status::permission_denied)?;
                if !derive_owner
                    && owner.workspace.workspace_uid.as_deref() != Some(&start.workspace_uid)
                {
                    return Err(Status::permission_denied(
                        "ACP open workspace is not the saved owner",
                    ));
                }
                owner.validate_cwd(&record.start.cwd)?;
                let cwd = workspace_cwd(&start.cwd, &owner.workspace.dir, &owner.workspace.repos)?;
                (
                    owner.workspace.clone(),
                    cwd,
                    owner.binding().map(str::to_owned),
                )
            } else {
                let workspace = catalog
                    .workspace(&start.workspace_uid)
                    .map_err(Status::permission_denied)?;
                let cwd = workspace_cwd(&start.cwd, &workspace.dir, &workspace.repos)?;
                let record =
                    record_from_start(id.clone(), workspace, cwd.clone(), start.clone(), agent);
                let owner = catalog.owner(&record).map_err(Status::permission_denied)?;
                owner.validate_cwd(&cwd)?;
                (workspace.clone(), cwd, owner.binding().map(str::to_owned))
            };
            (workspace, cwd, binding, previous)
        };
        #[cfg(not(target_os = "macos"))]
        let (workspace, cwd, binding) = {
            let _ = derive_owner;
            let workspace = authorized_workspace(&desktop, &start.workspace_uid)?;
            let cwd = workspace_cwd(&start.cwd, &workspace.dir, &workspace.repos)?;
            (workspace, cwd, None::<String>)
        };
        if start
            .catalog_tab_id
            .as_ref()
            .is_some_and(|id| binding.as_ref() != Some(id))
        {
            return Err(Status::permission_denied("ACP catalog reservation changed"));
        }
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        let matches_start = |record: &Record, acp: &Registration| {
            (cfg!(target_os = "macos") || acp.workspace_uid == start.workspace_uid)
                && acp.agent == agent
                && record.start.cwd == cwd
                && start
                    .resume
                    .as_ref()
                    .is_none_or(|provider| record.start.resume.as_ref() == Some(provider))
        };
        // Recovery and the process inventory can block. Neither may hold the
        // link or records lock used by other chats and delivery receipts.
        self.recover_missing_acp(&chats, &id, matches_start)
            .map_err(|error| {
                Status::failed_precondition(format!("ACP launch state is unresolved: {error}"))
            })?;
        let mut iced_proof = None;
        let deadline = std::time::Instant::now() + CLOSE_WAIT;
        let (link, mut records, previous, adopted_legacy) = loop {
            let link = self.link.lock().expect("task link poisoned");
            let mut records = self.records.lock().expect("registry poisoned");
            #[cfg(target_os = "macos")]
            if !self.acp_catalog_current(&snapshot)
                || match (identity.as_ref(), records.get(&id)) {
                    (Some(before), Some(current)) => !catalog::same_registration(before, current),
                    (None, None) => false,
                    _ => true,
                }
            {
                return Err(Status::unavailable(
                    "ACP registration or workspace publication changed; retry open",
                ));
            }
            if self
                .closed
                .lock()
                .expect("requested closes poisoned")
                .contains_key(&start.session_uid)
            {
                return Err(Status::not_found("saved chat was closed"));
            }
            let previous = if let Some(record) = records.get(&id) {
                let acp = record.acp.as_ref().ok_or_else(|| {
                    Status::already_exists("session UID belongs to another backend")
                })?;
                if acp.closed {
                    return Err(Status::not_found("saved ACP chat was closed"));
                }
                if !matches_start(record, acp) {
                    return Err(Status::already_exists(
                        "session UID belongs to another ACP chat",
                    ));
                }
                if let Some(chat) = chats.get(&id) {
                    let bound_now = acp.catalog_tab_id.is_none() && binding.is_some();
                    if bound_now {
                        let mut next = record.clone();
                        let acp = next.acp.as_mut().expect("ACP registration");
                        acp.catalog_tab_id = binding.clone();
                        acp.catalog_no_tab = false;
                        self.commit_acp(&mut records, next)
                            .map_err(Status::internal)?;
                    }
                    self.admit_acp_workspace(&records[&id], &workspace);
                    drop(records);
                    drop(link);
                    if bound_now {
                        self.registered(&id);
                    }
                    #[cfg(target_os = "macos")]
                    self.admit_acp_attention(&start.session_uid, &workspace);
                    let attachment = chat.attach_acp(after, generation, true).ok_or_else(|| {
                        Status::unavailable("ACP provider is exiting; retry the same chat")
                    })?;
                    return Ok(OpenAcp::Live(Box::new(attachment)));
                }
                if acp.unresolved {
                    return Err(Status::failed_precondition(RETRY_START_NOTE));
                }
                if acp.unreaped {
                    return Err(Status::unavailable(
                        "ACP provider has not finished exiting; retry the same chat",
                    ));
                }
                Some(record.clone())
            } else {
                if records.values().any(|record| {
                    record.acp.is_none() && record.start.session_uid == start.session_uid
                }) {
                    return Err(Status::already_exists(
                        "session UID belongs to another backend",
                    ));
                }
                if let Some(owner) = start
                    .resume
                    .as_ref()
                    .and_then(|provider| provider_claim(&records, &id, agent, provider))
                {
                    if !owner.acp.as_ref().expect("ACP owner").closed {
                        return Err(Status::already_exists(
                            "ACP provider session already belongs to another chat",
                        ));
                    }
                    let closing_id = owner.chat_id.clone();
                    drop(link);
                    let (guard, timeout) = self
                        .acp_exit
                        .wait_timeout_while(
                            records,
                            deadline.saturating_duration_since(std::time::Instant::now()),
                            |records| {
                                records
                                    .get(&closing_id)
                                    .and_then(|owner| owner.acp.as_ref())
                                    .is_some_and(|acp| acp.unreaped)
                            },
                        )
                        .expect("registry poisoned");
                    drop(guard);
                    if timeout.timed_out() {
                        return Err(Status::unavailable(
                            "ACP provider is still closing; retry the same chat",
                        ));
                    }
                    continue;
                }
                None
            };
            let provider = previous
                .as_ref()
                .map_or(start.resume.as_ref(), |row| row.start.resume.as_ref());
            let adopted_legacy = provider.is_some_and(|provider| {
                previous.as_ref().map_or_else(
                    || owned_closed(&records, agent, provider).is_none_or(|acp| acp.adopted_legacy),
                    |row| row.acp.as_ref().expect("ACP registration").adopted_legacy,
                )
            });
            if adopted_legacy && iced_proof.is_none() {
                drop(records);
                drop(link);
                match self.probe_iced(&desktop) {
                    Ok(lease) => iced_proof = Some(lease),
                    Err(reason) => {
                        let resume = provider.cloned();
                        let mut history = start;
                        history.resume = resume;
                        let launch = self.legacy_history(&workspace, cwd, history, agent)?;
                        return Ok(OpenAcp::History {
                            launch: Box::new(launch),
                            reason,
                        });
                    }
                }
                continue;
            }
            break (link, records, previous, adopted_legacy);
        };

        let mut record = previous.clone().unwrap_or_else(|| {
            let mut record = record_from_start(id.clone(), &workspace, cwd, start, agent);
            record
                .acp
                .as_mut()
                .expect("ACP registration")
                .adopted_legacy = adopted_legacy;
            record
        });
        if binding.is_some() {
            let acp = record.acp.as_mut().expect("ACP registration");
            acp.catalog_tab_id = binding;
            acp.catalog_no_tab = false;
        }
        let config = AgentBackendConfig::Acp {
            agent,
            model: record.start.model.clone().unwrap_or_default(),
            mode: Some(record.start.permission_mode.clone()),
            effort: record.start.effort.clone(),
        };
        let program =
            acp_launch::resolve_program(agent.program()).map_err(Status::failed_precondition)?;
        let mut config = acp_launch::session_config(
            &config,
            PathBuf::from(&record.start.cwd),
            record.start.resume.clone(),
            Vec::new(),
            None,
        )
        .ok_or_else(|| Status::failed_precondition("saved ACP backend is read-only"))?;
        let uid = record.start.session_uid.clone();
        #[cfg(not(target_os = "macos"))]
        let notes_uid = uid.clone();
        let caller = url::form_urlencoded::byte_serialize(uid.as_bytes()).collect::<String>();
        let servers = ["tasks", "browser"].map(|service| AcpMcpServer {
            name: format!("gitterm_{service}"),
            url: format!("{}/{service}/mcp?caller={caller}", self.proxy.endpoint),
            headers: vec![(
                "Authorization".into(),
                format!("Bearer {}", self.proxy.token),
            )],
        });
        #[cfg(target_os = "macos")]
        let watch_uid = uid.clone();
        let watch = Arc::new(AcpWatcher {
            host: Arc::downgrade(self),
            uid,
            activity: AtomicU8::new(ChatActivity::Idle as u8),
        });
        let prepare = {
            let workspace = workspace.clone();
            let id = id.clone();
            let host = watch.host.clone();
            move |tools| {
                let record_id = id.clone();
                let confirmations = host.clone();
                let launches = host.clone();
                let probe_host = host.clone();
                let launch_id = id.clone();
                if tools {
                    config.mcp_servers.extend(servers);
                }
                let prepare = move |closed| {
                    #[cfg(target_os = "macos")]
                    let (publication, documents) = probe_host
                        .upgrade()
                        .ok_or_else(|| PrepareError::Setup("agent shutting down".into()))?
                        .validate_acp_launch(&launch_id, &workspace)
                        .map_err(PrepareError::Setup)?;
                    #[cfg(not(target_os = "macos"))]
                    let documents = acp_chat_documents(&workspace, &notes_uid);
                    let guidelines = guidelines::for_launch(
                        &desktop,
                        &config.cwd,
                        workspace.guidelines_off,
                        guidelines::InstructionFile::Unknown,
                    );
                    config.guidelines = guidelines::launch_with_documents(
                        guidelines,
                        documents,
                        tools,
                        &desktop.join("launch-instructions"),
                    );
                    let roots =
                        SnapshotRoots::new(desktop.join("turn-snapshots"), std::env::temp_dir())
                            .map_err(PrepareError::Setup)?;
                    let snapshots = Recorder::new(
                        roots,
                        config.cwd.clone(),
                        config.resume.clone(),
                        None,
                        dirs::home_dir(),
                    )
                    .with_facts_directory(Some(
                        probe_host
                            .upgrade()
                            .ok_or_else(|| PrepareError::Setup("agent shutting down".into()))?
                            .snapshot_facts_dir(&desktop),
                    ))
                    .with_close_token(closed);
                    // Launch can be deferred while GitTerm tools are being admitted.
                    let lease = if adopted_legacy {
                        probe_host
                            .upgrade()
                            .ok_or_else(|| PrepareError::Setup("agent shutting down".into()))?
                            .probe_iced(&desktop)
                            .map_err(PrepareError::ReadOnly)?
                    } else {
                        None
                    };
                    if matches!(agent, AcpAgent::Antigravity | AcpAgent::Codex) {
                        config.add_dirs = workspace_dirs(&workspace, &config.cwd);
                    }
                    let launch = acp_launch::local_launch(
                        env!("CARGO_PKG_VERSION"),
                        config,
                        program,
                        Box::new(snapshots),
                    )
                    .require_resume_identity();
                    #[cfg(target_os = "macos")]
                    let launch = {
                        let host = probe_host.clone();
                        let publication = publication.clone();
                        let chat_id = launch_id.clone();
                        launch.with_spawn_check(move || {
                            host.upgrade()
                                .ok_or("agent shutting down")?
                                .check_acp_spawn(&publication, &chat_id)
                        })
                    };
                    Ok(launch
                        .with_process_registration(move |pid| {
                            let _lease = lease;
                            let host = launches.upgrade().ok_or("agent shutting down")?;
                            #[cfg(target_os = "macos")]
                            if !host.acp_catalog_current(&publication) {
                                return Err(
                                    "ACP workspace publication changed during launch".into()
                                );
                            }
                            host.record_acp_child(&launch_id, pid)
                        })
                        .with_identity_confirmation(move |session| {
                            confirmations
                                .upgrade()
                                .ok_or("agent shutting down")?
                                .confirm_acp(&record_id, session)
                        }))
                };
                spawn(prepare, id, host)
            }
        };
        let allowed = self.owns_tasks()
            || !record.start.gitterm_tools
            || link.sender.is_none()
            || self
                .app
                .state
                .lock()
                .expect("app link poisoned")
                .accepted
                .contains(&record.start.session_uid);
        let tools = record.start.gitterm_tools;
        let cwd = PathBuf::from(&record.start.cwd);
        let mut metadata = metadata(&record.start);
        metadata.workspace.clone_from(&workspace.name);
        records.insert(id.clone(), record);
        if let Err(error) = self.write_acp_records(&records) {
            match previous {
                Some(record) => {
                    records.insert(id, record);
                }
                None => {
                    records.remove(&id);
                }
            }
            return Err(Status::internal(error));
        }
        // The launch task takes its own fresh proof when it is ready to spawn.
        drop(iced_proof);
        let chat = match chats.restore_acp(
            id.clone(),
            cwd,
            metadata,
            Box::new(prepare),
            tools,
            allowed,
            watch,
            self.acp_replay.clone(),
        ) {
            Ok(chat) => chat,
            Err(error) => {
                match previous {
                    Some(record) => {
                        records.insert(id, record);
                    }
                    None => {
                        records.remove(&id);
                    }
                }
                self.write_acp_records(&records).map_err(Status::internal)?;
                return Err(Status::failed_precondition(error));
            }
        };
        self.admit_acp_workspace(&records[&id], &workspace);
        drop(records);
        drop(link);
        #[cfg(target_os = "macos")]
        if tools {
            self.admit_acp_attention(&watch_uid, &workspace);
        }
        self.registered(&id);
        chat.attach_acp(after, generation, false)
            .map(|attachment| OpenAcp::Live(Box::new(attachment)))
            .ok_or_else(|| Status::unavailable("ACP provider exited; retry the same chat"))
    }

    #[cfg(target_os = "macos")]
    fn admit_acp_attention(&self, session: &str, workspace: &WorkspaceConfig<String>) {
        if let (Some(attention), Some(uid)) = (self.attention(), workspace.workspace_uid.as_deref())
        {
            attention.admit_acp_chat(session, uid, &workspace.name);
        }
    }

    #[allow(clippy::result_large_err)]
    pub(in crate::agentd) fn attach_acp(
        self: &Arc<Self>,
        desktop: PathBuf,
        chat_id: &str,
        after: Option<u64>,
        generation: Option<&str>,
    ) -> Result<OpenAcp, Status> {
        let start = {
            let records = self.records.lock().expect("registry poisoned");
            let record = records
                .get(chat_id)
                .ok_or_else(|| Status::not_found("unknown ACP chat"))?;
            let acp = record
                .acp
                .as_ref()
                .ok_or_else(|| Status::not_found("unknown ACP chat"))?;
            RemoteAcpChatStart {
                catalog_tab_id: None,
                workspace_uid: acp.workspace_uid.clone(),
                session_uid: record.start.session_uid.clone(),
                cwd: record.start.cwd.clone(),
                resume: record.start.resume.clone(),
                config: AgentBackendConfig::Acp {
                    agent: acp.agent,
                    model: record.start.model.clone().unwrap_or_default(),
                    mode: Some(record.start.permission_mode.clone()),
                    effort: record.start.effort.clone(),
                },
            }
        };
        self.open_acp(desktop, start, after, generation, true)
    }

    #[allow(clippy::result_large_err)]
    fn legacy_history(
        &self,
        workspace: &WorkspaceConfig<String>,
        cwd: String,
        start: RemoteAcpChatStart,
        agent: AcpAgent,
    ) -> Result<Launch, Status> {
        let program =
            acp_launch::resolve_program(agent.program()).map_err(Status::failed_precondition)?;
        let mut config =
            acp_launch::session_config(&start.config, cwd.into(), start.resume, Vec::new(), None)
                .ok_or_else(|| Status::failed_precondition("saved ACP backend is read-only"))?;
        if matches!(agent, AcpAgent::Antigravity | AcpAgent::Codex) {
            config.add_dirs = workspace_dirs(workspace, &config.cwd);
        }
        let roots = SnapshotRoots::new(
            self.acp_path.with_file_name("turn-snapshots"),
            std::env::temp_dir(),
        )
        .map_err(Status::internal)?;
        let snapshots = Recorder::new(roots, config.cwd.clone(), None, None, None);
        Ok(acp_launch::local_launch(
            env!("CARGO_PKG_VERSION"),
            config,
            program,
            Box::new(snapshots),
        )
        .history_only())
    }

    fn recover_missing_acp(
        &self,
        chats: &ClaudeChatRegistry,
        id: &str,
        matches_start: impl Fn(&Record, &Registration) -> bool,
    ) -> Result<(), String> {
        let needs_reap = || {
            self.records
                .lock()
                .expect("registry poisoned")
                .get(id)
                .and_then(|record| {
                    record
                        .acp
                        .as_ref()
                        .filter(|acp| !acp.closed && acp.unreaped && matches_start(record, acp))
                })
                .filter(|_| chats.get(id).is_none())
                .cloned()
        };
        if needs_reap().is_none() {
            return Ok(());
        }
        let _recovery = self.acp_recovery.lock().expect("ACP recovery poisoned");
        if let Some(acp) = needs_reap() {
            acp.reap()?;
            let mut records = self.records.lock().expect("registry poisoned");
            let mut next = records.get(id).ok_or("missing ACP registration")?.clone();
            next.acp
                .as_mut()
                .expect("ACP launch policy")
                .clear_child(!next.confirmed && next.start.resume.is_none());
            self.commit_acp(&mut records, next)?;
        }
        Ok(())
    }

    fn prune_acp_records(
        &self,
        records: &mut HashMap<String, Record>,
        now: u64,
    ) -> Result<(), String> {
        let expired: Vec<_> = records
            .iter()
            .filter_map(|(id, row)| {
                row.acp
                    .as_ref()
                    .filter(|acp| acp.expired(now))
                    .map(|_| id.clone())
            })
            .collect();
        if expired.is_empty() {
            return Ok(());
        }
        let removed: Vec<_> = expired
            .into_iter()
            .filter_map(|id| records.remove(&id).map(|row| (id, row)))
            .collect();
        if let Err(error) = self.write_acp_records(records) {
            records.extend(removed);
            return Err(error);
        }
        Ok(())
    }

    fn record_acp_child(&self, chat_id: &str, pid: u32) -> Result<(), String> {
        let child = worker_process::capture_recoverable_child(pid)?;
        let mut records = self.records.lock().expect("registry poisoned");
        let mut next = records
            .get(chat_id)
            .ok_or("missing ACP registration")?
            .clone();
        let acp = next.acp.as_mut().ok_or("missing ACP launch policy")?;
        if acp.closed || acp.unreaped {
            return Err("ACP registration is closed or already running".into());
        }
        acp.child = Some(child);
        acp.grouped = cfg!(unix);
        acp.unreaped = true;
        self.commit_acp(&mut records, next)
    }

    fn confirm_acp(&self, chat_id: &str, provider: &str) -> Result<(), String> {
        validate_provider_id(provider).map_err(|status| status.message().to_owned())?;
        let mut records = self.records.lock().expect("registry poisoned");
        let record = records.get(chat_id).ok_or("missing ACP registration")?;
        let acp = record.acp.as_ref().ok_or("missing ACP launch policy")?;
        if acp.closed
            || record
                .start
                .resume
                .as_deref()
                .is_some_and(|id| id != provider)
            || provider_claim(&records, chat_id, acp.agent, provider).is_some()
        {
            return Err("ACP provider identity conflicts with the reserved chat".into());
        }
        if record.confirmed {
            return Ok(());
        }
        let mut next = record.clone();
        next.start.resume = Some(provider.into());
        next.confirmed = true;
        self.commit_acp(&mut records, next)
    }

    pub(super) fn commit_acp(
        &self,
        records: &mut HashMap<String, Record>,
        record: Record,
    ) -> Result<(), String> {
        let id = record.chat_id.clone();
        let previous = records
            .insert(id.clone(), record)
            .expect("existing ACP registration");
        if let Err(error) = self.write_acp_records(records) {
            records.insert(id, previous);
            return Err(error);
        }
        Ok(())
    }

    fn finish_acp(&self, chat_id: &str, settings: SettingsChange) -> Result<(), String> {
        let acp = self
            .records
            .lock()
            .expect("registry poisoned")
            .get(chat_id)
            .and_then(|record| record.acp.clone());
        // ProcessExited can also follow a failed wait. Keep the recorded owner
        // until recovery succeeds, while other chats remain free to proceed.
        if let Some(acp) = acp {
            acp.reap()?;
        }
        let mut records = self.records.lock().expect("registry poisoned");
        if let Some(record) = records.get(chat_id) {
            let mut next = record.clone();
            let acp = next.acp.as_mut().ok_or("missing ACP launch policy")?;
            acp.clear_child(false);
            if let Some(model) = settings.model {
                next.start.model = Some(model);
            }
            if let Some(mode) = settings.mode {
                next.start.permission_mode = mode;
            }
            if let Some(effort) = settings.effort {
                next.start.effort = effort;
            }
            self.commit_acp(&mut records, next)?;
            self.acp_exit.notify_all();
        }
        Ok(())
    }
}

fn iced_read_only_reason<T>(denied: Result<T, String>) -> &'static str {
    match denied {
        Ok(_) => ICED_RUNNING_NOTE,
        Err(error) => {
            eprintln!("[ACP] could not verify Iced is closed: {error}");
            ICED_CHECK_FAILED_NOTE
        }
    }
}

#[allow(clippy::result_large_err)]
fn validate_provider_id(id: &str) -> Result<(), Status> {
    if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        Err(Status::invalid_argument("invalid ACP provider session ID"))
    } else {
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::result_large_err)]
fn authorized_workspace(root: &Path, uid: &str) -> Result<WorkspaceConfig<String>, Status> {
    let rows = gitterm_core::workspace_document::read_legacy_local_workspaces(root)
        .map_err(Status::internal)?;
    let mut workspaces = rows
        .into_iter()
        .filter(|row| row.workspace_uid.as_deref() == Some(uid));
    let workspace = workspaces.next().ok_or_else(|| {
        Status::permission_denied("ACP workspace is not registered on this agent")
    })?;
    if workspaces.next().is_some() {
        return Err(Status::failed_precondition(
            "ACP workspace identity is ambiguous",
        ));
    }
    Ok(workspace)
}

fn acp_chat_documents(workspace: &WorkspaceConfig<String>, uid: &str) -> Option<String> {
    workspace
        .tabs
        .iter()
        .find(|tab| tab.session_uid.as_deref() == Some(uid))
        .and_then(|tab| guidelines::saved_chat_documents_note(workspace, tab))
        .or_else(|| {
            guidelines::config_document_places(workspace)
                .as_ref()
                .map(guidelines::documents_note)
        })
}

fn record_from_start(
    chat_id: String,
    workspace: &WorkspaceConfig<String>,
    cwd: String,
    start: RemoteAcpChatStart,
    agent: AcpAgent,
) -> Record {
    let AgentBackendConfig::Acp {
        model,
        mode,
        effort,
        ..
    } = start.config
    else {
        unreachable!()
    };
    Record {
        chat_id,
        start: RemoteClaudeChatStart {
            workspace: workspace.name.clone(),
            workspace_uid: None,
            cwd,
            session_uid: start.session_uid,
            gitterm_tools: true,
            persist: true,
            allowed_tools: Vec::new(),
            model: (!model.is_empty()).then_some(model),
            permission_mode: mode.unwrap_or_else(|| agent.default_mode().into()),
            effort,
            resume: start.resume,
            chrome: false,
            guidelines: None,
        },
        acp: Some(Registration {
            workspace_uid: start.workspace_uid,
            catalog_tab_id: None,
            catalog_no_tab: true,
            agent,
            closed: false,
            unreaped: false,
            child: None,
            grouped: false,
            unresolved: false,
            adopted_legacy: false,
            closed_at: None,
        }),
        confirmed: false,
        allowed_tools_set: true,
        legacy_pending: false,
        recovery_required: false,
        tools_rejected: false,
        phone_start: None,
    }
}

fn owned_closed<'a>(
    records: &'a HashMap<String, Record>,
    agent: AcpAgent,
    provider: &str,
) -> Option<&'a Registration> {
    records.values().find_map(|row| {
        (row.confirmed && row.start.resume.as_deref() == Some(provider))
            .then_some(row.acp.as_ref())
            .flatten()
            .filter(|acp| acp.agent == agent && acp.closed && !acp.unreaped)
    })
}

fn provider_claim<'a>(
    records: &'a HashMap<String, Record>,
    except: &str,
    agent: AcpAgent,
    provider: &str,
) -> Option<&'a Record> {
    records.values().find(|record| {
        record.chat_id != except
            && record.start.resume.as_deref() == Some(provider)
            && record
                .acp
                .as_ref()
                .is_some_and(|acp| acp.agent == agent && (!acp.closed || acp.unreaped))
    })
}

fn workspace_dirs(workspace: &WorkspaceConfig<String>, cwd: &Path) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    gitterm_core::remote::phone::agent_host::workspace_checkout_dirs(
        &workspace.dir,
        &workspace.repos,
    )
    .filter(|dir| !dir.starts_with(cwd) && seen.insert(dir.clone()))
    .collect()
}

struct AcpWatcher {
    host: Weak<LocalHost>,
    uid: String,
    activity: AtomicU8,
}
impl ChatEventWatcher for AcpWatcher {
    fn closing(&self, chat_id: &str) -> Result<(), String> {
        let host = self.host.upgrade().ok_or("agent shutting down")?;
        host.close_acp(chat_id, &self.uid)
    }

    fn observe(&self, chat_id: &str, event: &HarnessEvent) {
        if let Some(host) = self.host.upgrade() {
            host.observe_task_progress(chat_id, event);
            #[cfg(target_os = "macos")]
            if super::super::attention_service::AttentionHub::observes_chat(event) {
                host.observe_attention(chat_id, event);
            }
        }
        let exited = matches!(event, HarnessEvent::ProcessExited { .. });
        let turn_ended = matches!(event, HarnessEvent::TurnCompleted { .. });
        if !matches!(
            event,
            HarnessEvent::Ready { .. }
                | HarnessEvent::TurnCompleted { .. }
                | HarnessEvent::ProcessExited { .. }
                | HarnessEvent::UserMessageEcho { .. }
                | HarnessEvent::TurnStarted { .. }
                | HarnessEvent::RuntimeRequest { .. }
                | HarnessEvent::RuntimeRequestResolved { .. }
                | HarnessEvent::Error(_)
        ) {
            return;
        }
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let activity = match event {
            HarnessEvent::Ready { .. } => {
                host.registered(chat_id);
                return;
            }
            HarnessEvent::ProcessExited { .. } => ChatActivity::Idle,
            _ => {
                let Some(chat) = host.chats.upgrade().and_then(|chats| chats.get(chat_id)) else {
                    return;
                };
                chat.activity()
            }
        };
        let changed = self.activity.swap(activity as u8, Ordering::Relaxed) != activity as u8;
        let attention = match harness_event_attention_reason(event) {
            Some(AttentionReason::CompletedUnread) => Some(AcpAttention::Completed as i32),
            Some(AttentionReason::AgentFailed) => Some(AcpAttention::Failed as i32),
            _ => None,
        };
        if changed || turn_ended || attention.is_some() {
            host.emit(task_host_event::Message::ChatState(ChatState {
                session_uid: self.uid.clone(),
                busy: activity != ChatActivity::Idle,
                turn_ended,
                rate_limit_json: None,
                acp_awaiting_input: Some(activity == ChatActivity::AwaitingInput),
                acp_attention: attention,
            }));
        }
        if exited {
            if !host.task_progress_chat_ready(chat_id) {
                // Serialize removal with a concurrent registration or reopen.
                let _records = host.records.lock().expect("registry poisoned");
                host.task_progress.forget_chat(chat_id);
            }
            host.unregistered(self.uid.clone());
        }
    }
}

struct Process {
    commands: mpsc::UnboundedSender<(HarnessCommand, Option<CommandCorrelation>)>,
    _stop: oneshot::Sender<()>,
    snapshots_closed: CancellationToken,
}

impl ChatProcess for Process {
    fn send(&self, command: HarnessCommand) -> Result<(), String> {
        self.commands
            .send((command, None))
            .map_err(|_| "ACP provider has exited".into())
    }

    fn close_tab(&self) -> Result<(), String> {
        self.snapshots_closed.cancel();
        self.send(HarnessCommand::CloseTab)
    }

    fn send_answer(
        &self,
        command: HarnessCommand,
        correlation: CommandCorrelation,
    ) -> Result<(), String> {
        self.commands
            .send((command, Some(correlation)))
            .map_err(|_| "ACP provider has exited".into())
    }
}

#[derive(Default)]
struct SettingsChange {
    model: Option<String>,
    mode: Option<String>,
    effort: Option<Option<String>>,
}
impl SettingsChange {
    fn observe(&mut self, event: &RuntimeEvent) {
        match event {
            RuntimeEvent::Harness(HarnessEvent::ModelChanged(model)) => {
                self.model = Some(model.clone())
            }
            RuntimeEvent::Harness(HarnessEvent::PermissionModeChanged(mode)) => {
                self.mode = Some(mode.clone())
            }
            RuntimeEvent::Harness(HarnessEvent::EffortChanged { effort, .. }) => {
                self.effort = Some(effort.clone())
            }
            _ => {}
        }
    }
}

enum PrepareError {
    ReadOnly(&'static str),
    Setup(String),
}

fn spawn(
    prepare: impl FnOnce(CancellationToken) -> Result<Launch, PrepareError> + Send + 'static,
    chat_id: String,
    host: Weak<LocalHost>,
) -> (Box<dyn ChatProcess>, mpsc::UnboundedReceiver<RuntimeEvent>) {
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (events, event_rx) = mpsc::unbounded_channel();
    let (raw, mut raw_rx) = mpsc::unbounded_channel();
    let (stop, shutdown) = oneshot::channel();
    let snapshots_closed = CancellationToken::new();
    let close = snapshots_closed.clone();
    tokio::spawn(async move {
        let prepared = tokio::task::spawn_blocking(move || prepare(close))
            .await
            .map_err(|error| PrepareError::Setup(format!("prepare ACP provider: {error}")))
            .and_then(|result| result);
        match prepared {
            Ok(launch) => run_hosted_session_harness(launch, command_rx, raw, shutdown).await,
            Err(error) => {
                let event = match error {
                    PrepareError::ReadOnly(reason) => HarnessEvent::ReadOnly {
                        reason: reason.into(),
                    },
                    PrepareError::Setup(error) => HarnessEvent::Error(error),
                };
                let _ = raw.send(RuntimeEvent::Harness(event));
                let _ = raw.send(RuntimeEvent::Harness(HarnessEvent::ProcessExited {
                    code: None,
                }));
            }
        }
    });
    tokio::spawn(async move {
        let mut settings = SettingsChange::default();
        while let Some(event) = raw_rx.recv().await {
            settings.observe(&event);
            if matches!(
                event,
                RuntimeEvent::Harness(HarnessEvent::ProcessExited { .. })
            ) {
                let result = tokio::task::spawn_blocking(move || {
                    host.upgrade()
                        .ok_or("agent shutting down")?
                        .finish_acp(&chat_id, settings)
                })
                .await;
                if let Err(error) = result
                    .map_err(|error| error.to_string())
                    .and_then(|result| result)
                {
                    let _ = events.send(RuntimeEvent::Harness(HarnessEvent::Error(error)));
                }
                let _ = events.send(event);
                return;
            }
            if events.send(event).is_err() {
                return;
            }
        }
    });
    (
        Box::new(Process {
            commands,
            _stop: stop,
            snapshots_closed,
        }),
        event_rx,
    )
}

#[cfg(test)]
mod tests;
