use super::*;
use crate::agentd::protocol::v6::AcpAttention;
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
    remote::phone::{
        agent_host::{local_workspaces, workspace_cwd},
        claude_chats::ChatProcess,
    },
    turn_snapshots::{Recorder, SnapshotRoots},
    workspace_config::WorkspaceConfig,
};
use std::sync::atomic::{AtomicU8, Ordering};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Registration {
    workspace_uid: String,
    agent: AcpAgent,
    unreaped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child: Option<LaunchIdentity>,
    #[serde(default)]
    grouped: bool,
    #[serde(default)]
    unresolved: bool,
    closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_at: Option<u64>,
}

impl Registration {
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
    History(Box<Launch>),
}

pub(in crate::agentd) const ICED_RUNNING_NOTE: &str =
    "Close the old GitTerm (Iced) to continue this chat here";

struct IcedQuiescence {
    _lease: Option<gitterm_core::state_lock::StateLock>,
}

// Replace this Iced-only check with iced_retirement when PR #491 lands.
// Never acquire its full cutover lease: the agent can own the task lock.
fn iced_quiescent(root: &Path) -> Result<Option<IcedQuiescence>, String> {
    use gitterm_core::state_lock::{StateLock, LOCK_FILE};
    let lease = StateLock::try_acquire(root, LOCK_FILE).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        // GPUI Live can hold the same lifetime lock. Recognize its exclusive
        // use of the file and still check for an older, lockless Iced process.
        #[cfg(target_os = "macos")]
        let gpui_owner = if lease.is_none() {
            sole_iced_lock_opener(&root.join(LOCK_FILE))?
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let gpui_owner: Option<u32> = None;
        if lease.is_none() && gpui_owner.is_none() {
            return Ok(None);
        }

        let output = std::process::Command::new("/bin/ps")
            .args(["-ww", "-axo", "pid=,comm="])
            .output()
            .map_err(|error| format!("list Iced processes: {error}"))?;
        if !output.status.success() || output.stdout.is_empty() {
            return Err(format!("list Iced processes: {}", output.status));
        }
        let mut gpui_holds_lock = false;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let (pid, executable) = line
                .trim()
                .split_once(char::is_whitespace)
                .ok_or("unrecognized process inventory row")?;
            let name = Path::new(executable.trim_start())
                .file_name()
                .and_then(|name| name.to_str());
            if matches!(name, Some("gitterm-v6" | "gitterm-v6-bin" | "GitTerm V6")) {
                return Ok(None);
            }
            gpui_holds_lock |= gpui_owner.is_some_and(|owner| pid.parse() == Ok(owner))
                && name == Some("gitterm-gpui");
        }
        Ok((lease.is_some() || gpui_holds_lock).then_some(IcedQuiescence { _lease: lease }))
    }
    #[cfg(windows)]
    {
        let Some(lease) = lease else { return Ok(None) };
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
        Ok(Some(IcedQuiescence {
            _lease: Some(lease),
        }))
    }
    #[cfg(not(any(unix, windows)))]
    {
        drop(lease);
        Err("Iced process inventory is unavailable on this platform".into())
    }
}

#[cfg(target_os = "macos")]
fn sole_iced_lock_opener(path: &Path) -> Result<Option<u32>, String> {
    let output = std::process::Command::new("/usr/sbin/lsof")
        .args(["-Fp", "--"])
        .arg(path)
        .output()
        .map_err(|error| format!("inventory Iced lifetime lock: {error}"))?;
    if !output.stderr.is_empty() || !matches!(output.status.code(), Some(0 | 1)) {
        return Err(format!("inventory Iced lifetime lock: {}", output.status));
    }
    let output = std::str::from_utf8(&output.stdout).map_err(|error| error.to_string())?;
    let mut pids = output.lines().filter_map(|line| line.strip_prefix('p'));
    match (pids.next(), pids.next()) {
        (Some(pid), None) => Ok(Some(pid.parse::<u32>().map_err(|error| error.to_string())?)),
        _ => Ok(None),
    }
}

impl LocalHost {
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
            self.commit_acp(&mut records, record)?;
            changed = true;
        }
        let mut closed = self.closed.lock().expect("requested closes poisoned");
        if !closed.contains_key(uid) {
            let mut next = closed.clone();
            next.insert(uid.into(), close_time());
            prune_closed(&mut next, close_time());
            write_closed(&self.closed_path, &next)?;
            *closed = next;
            changed = true;
        }
        drop(closed);
        if changed {
            if let Err(error) = self.prune_acp_records(&mut records, close_time()) {
                eprintln!("[ACP] prune closed registry entries: {error}");
            }
        }
        drop(records);
        if !changed {
            return Ok(());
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
        let workspace = authorized_workspace(&desktop, &start.workspace_uid)?;
        let cwd = workspace_cwd(&start.cwd, &workspace.dir, &workspace.repos)?;
        let chats = self
            .chats
            .upgrade()
            .ok_or_else(|| Status::unavailable("agent shutting down"))?;
        let id = format!("acp-{}", start.session_uid);
        let matches_start = |record: &Record, acp: &Registration| {
            acp.workspace_uid == start.workspace_uid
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
        let needs_legacy_proof = start.resume.as_ref().is_some_and(|provider| {
            let records = self.records.lock().expect("registry poisoned");
            !records.contains_key(&id) && !owned_closed(&records, agent, provider)
        });
        let iced_lease = if needs_legacy_proof {
            iced_quiescent(&desktop).unwrap_or_else(|error| {
                eprintln!("[ACP] could not verify Iced is closed: {error}");
                None
            })
        } else {
            None
        };
        let link = self.link.lock().expect("task link poisoned");
        let mut records = self.records.lock().expect("registry poisoned");
        if self
            .closed
            .lock()
            .expect("requested closes poisoned")
            .contains_key(&start.session_uid)
        {
            return Err(Status::not_found("saved chat was closed"));
        }
        let previous = if let Some(record) = records.get(&id) {
            let acp = record
                .acp
                .as_ref()
                .ok_or_else(|| Status::already_exists("session UID belongs to another backend"))?;
            if acp.closed {
                return Err(Status::not_found("saved ACP chat was closed"));
            }
            if !matches_start(record, acp) {
                return Err(Status::already_exists(
                    "session UID belongs to another ACP chat",
                ));
            }
            if let Some(chat) = chats.get(&id) {
                drop(records);
                drop(link);
                return chat
                    .attach_acp(after, generation, true)
                    .map(|attachment| OpenAcp::Live(Box::new(attachment)))
                    .ok_or_else(|| {
                        Status::unavailable("ACP provider is exiting; retry the same chat")
                    });
            }
            if acp.unreaped || acp.unresolved {
                return Err(Status::failed_precondition("ACP launch state is unresolved because the original provider session could not be identified"));
            }
            Some(record.clone())
        } else {
            if records
                .values()
                .any(|record| record.acp.is_none() && record.start.session_uid == start.session_uid)
            {
                return Err(Status::already_exists(
                    "session UID belongs to another backend",
                ));
            }
            if let Some(provider) = &start.resume {
                if provider_claimed(&records, &id, agent, provider) {
                    return Err(Status::already_exists(
                        "ACP provider session already belongs to another chat",
                    ));
                }
                if !owned_closed(&records, agent, provider) && iced_lease.is_none() {
                    drop(records);
                    drop(link);
                    return self
                        .legacy_history(&workspace, cwd, start, agent)
                        .map(|launch| OpenAcp::History(Box::new(launch)));
                }
            }
            None
        };

        let record = previous
            .clone()
            .unwrap_or_else(|| record_from_start(id.clone(), &workspace, cwd, start, agent));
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
        let caller = url::form_urlencoded::byte_serialize(uid.as_bytes()).collect::<String>();
        let servers = ["tasks", "browser"].map(|service| AcpMcpServer {
            name: format!("gitterm_{service}"),
            url: format!("{}/{service}/mcp?caller={caller}", self.proxy.endpoint),
            headers: vec![(
                "Authorization".into(),
                format!("Bearer {}", self.proxy.token),
            )],
        });
        if agent == AcpAgent::Antigravity {
            config.add_dirs = workspace_dirs(&workspace, &config.cwd);
        }
        let watch = Arc::new(AcpWatcher {
            host: Arc::downgrade(self),
            uid,
            activity: AtomicU8::new(ChatActivity::Idle as u8),
        });
        let prepare = {
            let id = id.clone();
            let host = watch.host.clone();
            move |tools| {
                let record_id = id.clone();
                let confirmations = host.clone();
                let launches = host.clone();
                let launch_id = id.clone();
                if tools {
                    config.mcp_servers.extend(servers);
                }
                let prepare = move |closed| {
                    let guidelines = guidelines::for_launch(
                        &desktop,
                        &config.cwd,
                        workspace.guidelines_off,
                        guidelines::InstructionFile::Unknown,
                    );
                    config.guidelines = guidelines::launch_instructions(
                        guidelines,
                        guidelines::config_document_places(&workspace).as_ref(),
                        tools,
                        &desktop.join("launch-instructions"),
                    );
                    let roots =
                        SnapshotRoots::new(desktop.join("turn-snapshots"), std::env::temp_dir())?;
                    let snapshots = Recorder::new(
                        roots,
                        config.cwd.clone(),
                        config.resume.clone(),
                        Some(gitterm_core::chat_facts::facts_dir(&desktop)),
                        dirs::home_dir(),
                    )
                    .with_close_token(closed);
                    Ok(acp_launch::local_launch(
                        env!("CARGO_PKG_VERSION"),
                        config,
                        program,
                        Box::new(snapshots),
                    )
                    .require_resume_identity()
                    .with_process_registration(move |pid| {
                        launches
                            .upgrade()
                            .ok_or("agent shutting down")?
                            .record_acp_child(&launch_id, pid)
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
        let metadata = metadata(&record.start);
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
        drop(records);
        drop(link);
        self.registered(&id);
        chat.attach_acp(after, generation, false)
            .map(|attachment| OpenAcp::Live(Box::new(attachment)))
            .ok_or_else(|| Status::unavailable("ACP provider exited; retry the same chat"))
    }

    #[allow(clippy::result_large_err)]
    pub(in crate::agentd) fn attach_acp(
        self: &Arc<Self>,
        desktop: PathBuf,
        chat_id: &str,
        after: Option<u64>,
        generation: Option<&str>,
    ) -> Result<ChatAttachment, Status> {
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
        match self.open_durable_acp(desktop, start, after, generation)? {
            OpenAcp::Live(attachment) => Ok(*attachment),
            OpenAcp::History(_) => Err(Status::not_found("unknown ACP chat")),
        }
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
        if agent == AcpAgent::Antigravity {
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
            || provider_claimed(&records, chat_id, acp.agent, provider)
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

    fn commit_acp(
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
            acp.clear_child(!next.confirmed && next.start.resume.is_none());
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
        }
        Ok(())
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

#[allow(clippy::result_large_err)]
fn authorized_workspace(root: &Path, uid: &str) -> Result<WorkspaceConfig<String>, Status> {
    let mut workspaces = local_workspaces(root)
        .map_err(Status::internal)?
        .into_iter()
        .filter(|workspace| workspace.workspace_uid.as_deref() == Some(uid));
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
            agent,
            closed: false,
            unreaped: false,
            child: None,
            grouped: false,
            unresolved: false,
            closed_at: None,
        }),
        confirmed: false,
        allowed_tools_set: true,
    }
}

fn owned_closed(records: &HashMap<String, Record>, agent: AcpAgent, provider: &str) -> bool {
    records.values().any(|row| {
        row.confirmed
            && row.start.resume.as_deref() == Some(provider)
            && row
                .acp
                .as_ref()
                .is_some_and(|acp| acp.agent == agent && acp.closed && !acp.unreaped)
    })
}

fn provider_claimed(
    records: &HashMap<String, Record>,
    except: &str,
    agent: AcpAgent,
    provider: &str,
) -> bool {
    records.values().any(|record| {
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
    std::iter::once(workspace.dir.as_str())
        .chain(workspace.repos.iter().map(String::as_str))
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .filter(|dir| dir.is_dir() && !dir.starts_with(cwd) && seen.insert(dir.clone()))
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
        if matches!(command, HarnessCommand::CloseTab) {
            self.snapshots_closed.cancel();
        }
        self.commands
            .send((command, None))
            .map_err(|_| "ACP provider has exited".into())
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

fn spawn(
    prepare: impl FnOnce(CancellationToken) -> Result<Launch, String> + Send + 'static,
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
            .map_err(|error| format!("prepare ACP provider: {error}"))
            .and_then(|result| result);
        match prepared {
            Ok(launch) => run_hosted_session_harness(launch, command_rx, raw, shutdown).await,
            Err(error) => {
                let _ = raw.send(RuntimeEvent::Harness(HarnessEvent::Error(error)));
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
