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
    closed: bool,
}

impl Registration {
    fn recover(&mut self) -> Result<(), String> {
        let child = self
            .child
            .as_ref()
            .ok_or("no recorded ACP process identity")?;
        worker_process::reap_recorded_child(child)?;
        self.child = None;
        self.unreaped = false;
        Ok(())
    }
}

pub(super) fn recover_children(path: &Path, records: &mut [Record]) -> Result<(), String> {
    let mut changed = false;
    for record in records.iter_mut() {
        let acp = record.acp.as_mut().expect("ACP registry entry");
        if acp.unreaped {
            match acp.recover() {
                Ok(()) => changed = true,
                Err(error) => eprintln!("[ACP] recover {}: {error}", record.chat_id),
            }
        }
    }
    if changed {
        write_records_to(path, records.iter())?;
    }
    Ok(())
}

const UNFENCED_RESUME: &str = "This chat may be open in an older GitTerm; quit it, then reopen";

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
            record
                .acp
                .as_mut()
                .ok_or("missing ACP launch policy")?
                .closed = true;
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
    ) -> Result<ChatAttachment, Status> {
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
        let id = format!("acp-{}", start.session_uid);
        let previous =
            if let Some(record) = records.get(&id) {
                let acp = record.acp.as_ref().ok_or_else(|| {
                    Status::already_exists("session UID belongs to another backend")
                })?;
                if acp.closed {
                    return Err(Status::not_found("saved ACP chat was closed"));
                }
                if acp.workspace_uid != start.workspace_uid
                    || acp.agent != agent
                    || record.start.cwd != cwd
                    || start
                        .resume
                        .as_ref()
                        .is_some_and(|provider| record.start.resume.as_ref() != Some(provider))
                {
                    return Err(Status::already_exists(
                        "session UID belongs to another ACP chat",
                    ));
                }
                let id = record.chat_id.clone();
                if let Some(chat) = chats.get(&id) {
                    drop(records);
                    drop(link);
                    return chat.attach_acp(after, generation, true).ok_or_else(|| {
                        Status::unavailable("ACP provider is exiting; retry the same chat")
                    });
                }
                let mut record = record.clone();
                if acp.unreaped {
                    record
                        .acp
                        .as_mut()
                        .expect("ACP registration")
                        .recover()
                        .map_err(|error| {
                            Status::failed_precondition(format!(
                                "ACP launch state is unresolved: {error}"
                            ))
                        })?;
                    self.commit_acp(&mut records, record.clone())
                        .map_err(Status::internal)?;
                }
                Some(record)
            } else {
                if records.values().any(|record| {
                    record.acp.is_none() && record.start.session_uid == start.session_uid
                }) {
                    return Err(Status::already_exists(
                        "session UID belongs to another backend",
                    ));
                }
                // Legacy frontends can still load their saved provider sessions directly.
                if start.resume.is_some() {
                    return Err(Status::failed_precondition(UNFENCED_RESUME));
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
            self.acp_path
                .parent()
                .expect("ACP registry directory")
                .to_path_buf(),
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
        self.open_durable_acp(desktop, start, after, generation)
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
        let mut records = self.records.lock().expect("registry poisoned");
        if let Some(record) = records.get(chat_id) {
            let mut next = record.clone();
            let acp = next.acp.as_mut().ok_or("missing ACP launch policy")?;
            if let Some(child) = &acp.child {
                // ProcessExited can also follow a failed wait. Keep ownership
                // on disk until the OS confirms the recorded child is gone.
                worker_process::reap_recorded_child(child)?;
            }
            acp.child = None;
            acp.unreaped = false;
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
        }),
        confirmed: false,
        allowed_tools_set: true,
    }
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
