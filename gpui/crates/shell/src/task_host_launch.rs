//! Ordinary terminal setup and attachment to agent-owned task workers.
use super::*;
#[cfg(test)]
use gitterm_core::preview::service::AuthorizedTargets;
use gitterm_core::{
    preview::service::{Access, Class},
    task_commands::TaskPreset,
    task_host::RestoredStartup,
    tasks::HarnessConversationBackend,
    workers::{WorkerProvider, provider_for_command},
};
use gitterm_terminal::{TerminalLaunch, TerminalView};
#[cfg(test)]
use std::ffi::OsString;

/// A terminal ready for the shell to adopt with [`TaskHostOwner::take_terminal`].
#[derive(Clone, Debug)]
pub(crate) struct TerminalLaunched {
    pub focus: bool,
    pub worker_attach: bool,
    pub session_id: String,
    pub title: String,
    pub cwd: PathBuf,
    /// The persisted startup command for the tab.
    pub startup_command: Option<String>,
    pub chat_session_id: Option<String>,
    /// The pane's session target. Its `session_uid` is the task MCP caller
    /// the child's environment names (the task session id).
    pub target: session::Target,
}
impl gpui::EventEmitter<TerminalLaunched> for TaskHostOwner {}

pub(super) struct RestorePublication {
    backend: gitterm_core::remote::client::RemoteAgentBackend,
    signal: tokio::sync::watch::Receiver<()>,
    _stream: crate::find_sidebar::agent::Job<()>,
}

impl RestorePublication {
    fn subscribe(
        host: &mut TaskHostOwner,
        executor: &tokio::runtime::Handle,
        backend: &gitterm_core::remote::client::RemoteAgentBackend,
    ) -> Arc<Self> {
        use crate::find_sidebar::{agent, search};
        if let Some(shared) = host.restore_publication.upgrade()
            && search::same_backend(&shared.backend, backend)
        {
            return shared;
        }
        let (publish, signal) = tokio::sync::watch::channel(());
        let route = backend.clone();
        let stream = agent::Job(executor.spawn(async move {
            let (_watch, mut updates) =
                agent::stream(&tokio::runtime::Handle::current(), move || {
                    agent::watch(route.clone(), agent::host_scope())
                });
            while let Some(update) = updates.recv().await {
                if update.is_ok() {
                    publish.send_replace(());
                }
            }
        }));
        let shared = Arc::new(Self {
            backend: backend.clone(),
            signal,
            _stream: stream,
        });
        host.restore_publication = Arc::downgrade(&shared);
        shared
    }
}

pub(crate) fn restore_claude_terminal(
    executor: &tokio::runtime::Handle,
    id: String,
    present: (gitterm_terminal::AgentTerminalSource, RestoredStartup),
    absent: (gitterm_terminal::AgentTerminalSource, RestoredStartup),
    cx: &mut Context<TaskHostOwner>,
) -> gitterm_terminal::AgentTerminalSource {
    use crate::find_sidebar::{agent, search};
    let executor = executor.clone();
    let id = format!("claude:{id}");
    let (ready, mut agent_changes) = tokio::sync::watch::channel(search::backend(cx, &None));
    let publish_access = move |cx: &App| {
        let next = search::backend(cx, &None);
        ready.send_if_modified(|previous| {
            if search::same_access(previous, &next) {
                return false;
            }
            *previous = next;
            true
        });
    };
    let exact = publish_access.clone();
    let subscription =
        cx.observe_global::<crate::local_agent::Access>(move |_, cx| publish_access(cx));
    let exact_subscription = cx.observe_global::<search::ExactAccess>(move |_, cx| exact(cx));
    let (status, notice) = tokio::sync::watch::channel(None);
    let (mut chosen, launch) = tokio::sync::oneshot::channel();
    cx.spawn(async move |host, cx| {
        let _subscriptions = (subscription, exact_subscription);
        let set_notice = |notice| {
            status.send_if_modified(|held| {
                if *held == notice {
                    return false;
                }
                *held = notice;
                true
            });
        };
        let result = async {
            'access: loop {
                let backend = agent_changes.borrow_and_update().clone();
                let backend = match backend {
                    Ok(backend) => backend,
                    Err(error) => {
                        set_notice((error == "Update agent").then_some(error));
                        wait_for_restore_access(&mut agent_changes).await?;
                        continue;
                    }
                };
                set_notice(None);
                let mut publication = None;
                loop {
                    let mut query = agent::Job(executor.spawn({
                        let id = id.clone();
                        let backend = backend.clone();
                        async move { agent::claude_presence(&backend, id).await }
                    }));
                    let result = tokio::select! {
                        biased;
                        change = wait_for_restore_access(&mut agent_changes) => {
                            change?;
                            continue 'access;
                        }
                        result = &mut query.0 => result.map_err(|error| error.to_string())?,
                    };
                    match result {
                        Ok(Some(true)) => return Ok(present),
                        Ok(Some(false)) => return Ok(absent),
                        Ok(None) => set_notice(Some("Update agent".into())),
                        Err(error) => set_notice(Some(error)),
                    }
                    if publication.is_none() {
                        let shared = host
                            .update(cx, |host, _| {
                                RestorePublication::subscribe(host, &executor, &backend)
                            })
                            .map_err(|error| error.to_string())?;
                        let signal = shared.signal.clone();
                        publication = Some((shared, signal));
                    }
                    let (_, signal) = publication.as_mut().expect("publication subscription");
                    tokio::select! {
                        biased;
                        change = wait_for_restore_access(&mut agent_changes) => {
                            change?;
                            continue 'access;
                        }
                        result = signal.changed() => {
                            if result.is_err() {
                                wait_for_restore_access(&mut agent_changes).await?;
                                continue 'access;
                            }
                        }
                    }
                }
            }
        };
        tokio::select! {
            _ = chosen.closed() => {},
            result = result => { let _ = chosen.send(result); },
        }
    })
    .detach();
    gitterm_terminal::AgentTerminalSource::Restoring { launch, notice }
}

async fn wait_for_restore_access(
    changes: &mut tokio::sync::watch::Receiver<
        Result<gitterm_core::remote::client::RemoteAgentBackend, String>,
    >,
) -> Result<(), String> {
    changes
        .changed()
        .await
        .map_err(|_| crate::find_sidebar::search::UNAVAILABLE.to_owned())
}

fn opens_saved_codex(command: &str) -> bool {
    provider_for_command(command) == WorkerProvider::Codex
        && shell_words::split(command).is_ok_and(|words| {
            words
                .iter()
                .skip(1)
                .take_while(|word| word.as_str() != "--")
                .any(|word| matches!(word.as_str(), "resume" | "--resume" | "--last"))
        })
}

/// Saved commands without chat_session_id still select an explicit conversation.
fn terminal_conversation_id(command: &str) -> Option<String> {
    let words = shell_words::split(command).ok()?;
    let program = Path::new(words.first()?).file_name()?.to_str()?;
    if program == "claude" {
        return gitterm_core::workers::claude_preset_session_id(command)
            .ok()
            .flatten();
    }
    let flag = match program {
        "codex" => "resume",
        "pi" => "--session",
        _ => return None,
    };
    let at = words.iter().position(|word| word == flag)?;
    words.get(at + 1).filter(|id| !id.starts_with('-')).cloned()
}

/// Carry the recorded conversation even when the old tab saved only a base
/// command. The agent receives the identity separately from the shell flags.
pub(crate) fn prepare_saved_codex(
    command: &str,
    recorded: Option<&str>,
    restore: bool,
) -> Result<Option<(String, String)>, String> {
    use gitterm_core::chats::{ChatBackend, ChatBackendResume};

    if provider_for_command(command) != WorkerProvider::Codex {
        return Ok(None);
    }
    let resumes = opens_saved_codex(command);
    let command_id = terminal_conversation_id(command);
    let id = recorded.or(command_id.as_deref());
    let prepared = match id {
        Some(id) if !resumes => ChatBackend::Codex.resume_command(command, id)?,
        Some(id) if command_id.as_deref() != Some(id) => {
            // A saved tab can retain a picker/--last command even after the
            // PTY reported which conversation it opened. Resume that ID.
            ChatBackend::Codex.resume_command("codex", id)?;
            let mut words = shell_words::split(command).map_err(|error| error.to_string())?;
            let selection = words
                .iter()
                .position(|word| matches!(word.as_str(), "resume" | "--resume" | "--last"))
                .expect("validated Codex resume command");
            words[selection] = "resume".into();
            if command_id.is_some() {
                words[selection + 1] = id.into();
            } else {
                if words
                    .get(selection + 1)
                    .is_some_and(|word| word == "--last")
                {
                    words.remove(selection + 1);
                }
                words.insert(selection + 1, id.into());
            }
            shell_words::join(words)
        }
        _ => command.to_owned(),
    };
    Ok((resumes || restore || id.is_some()).then(|| (prepared, id.unwrap_or_default().to_owned())))
}

/// A launched terminal the host still owns. Dropping it kills the child's
/// process group (the PTY child leads one); the entity's release then
/// reaps the killed child.
pub(crate) struct HostTerminal {
    view: Entity<TerminalView>,
    group: Option<gitterm_terminal::TerminalProcessGroup>,
}
impl HostTerminal {
    /// The terminal, now someone else's to stop.
    fn release(mut self) -> Entity<TerminalView> {
        self.group = None;
        self.view.clone()
    }
    fn kill(&mut self) {
        if let Some(identity) = self.group.take()
            && let Err(error) = gitterm_terminal::kill_process_group(&identity)
        {
            eprintln!("[tasks] could not stop task terminal group: {error}");
        }
    }
}
impl Drop for HostTerminal {
    fn drop(&mut self) {
        self.kill();
    }
}

impl TaskHostOwner {
    #[cfg(test)]
    fn authorize_process(
        &self,
        label: &'static str,
        targets: &[PathBuf],
    ) -> Result<AuthorizedTargets, String> {
        self.host
            .services()
            .authorize_targets(
                Class {
                    label,
                    access: Access::Process,
                },
                targets,
            )
            .map_err(|denied| denied.notice().to_string())
    }

    /// A launch from GPUI's own task UI: the user's choice, which plan
    /// limits never hold.
    pub(crate) fn launch_from_ui(
        &mut self,
        task_id: &str,
        preset_index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, String> {
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        let preset_name = preset_index
            .map(|index| {
                settings
                    .agent_presets
                    .get(index)
                    .map(|preset| preset.name.clone())
                    .ok_or_else(|| "The selected agent preset is unavailable".to_string())
            })
            .transpose()?;
        self.mirror_action(
            gitterm_core::remote::client::HostAction::LaunchFromUi(
                gitterm_core::remote::client::LaunchFromUiAction {
                    task_id: task_id.into(),
                    preset_name,
                },
            ),
            cx,
        )?
        .detach();
        Ok(serde_json::json!({"task_id": task_id, "pending": true}))
    }

    /// The launched terminal of `session_id`, for the shell's new pane; the
    /// host no longer stops it.
    pub(crate) fn take_terminal(&mut self, session_id: &str) -> Option<Entity<TerminalView>> {
        self.terminals.remove(session_id).map(HostTerminal::release)
    }

    #[cfg(test)]
    pub(crate) fn has_unadopted_terminals(&self) -> bool {
        !self.terminals.is_empty()
    }

    /// Restore a saved live terminal through its owner.
    pub(crate) fn restore_terminal(
        &mut self,
        workspace: &str,
        saved: &crate::layout::TerminalSession,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        if self.is_live() {
            if saved.bottom {
                return Err("Bottom terminals restore separately".into());
            }
            let tab = gitterm_core::workspace_config::WorkspaceTabConfig {
                dir: saved.cwd.to_string_lossy().into_owned(),
                startup_command: saved.startup_command.clone(),
                task_id: saved.task_id.clone(),
                task_session_id: saved.task_session_id.clone(),
                extra: Default::default(),
                repo_dir: None,
                tab_kind: None,
                agent_config: None,
                chat_session_id: saved.chat_session_id.clone(),
                worker_shutdown_refused: false,
                session_uid: saved
                    .session_uid
                    .clone()
                    .or_else(|| saved.task_session_id.clone()),
            };
            return self
                .open_live_terminal(workspace, &tab, true, cx)
                .inspect_err(|e| {
                    eprintln!("[tasks] restore terminal: {e}");
                });
        }
        if let (Some(_), Some(task_id)) = (&saved.startup_command, &saved.task_id) {
            let error = preview_notice("task_launch_session");
            eprintln!("[tasks] {task_id}: restored a plain shell, not its command: {error}");
            return Err(error);
        }
        Err("No saved task command".into())
    }

    pub(crate) fn needs_input(&self, session_id: &str) -> bool {
        self.mirror_worker_rows().is_some_and(|rows| {
            rows.iter()
                .any(|worker| worker.task_session_id == session_id && worker.needs_input)
        })
    }

    pub(crate) fn launched_live(&self, session_id: &str) -> Option<bool> {
        self.mirror_worker_rows()?
            .iter()
            .find(|worker| worker.task_session_id == session_id)
            .map(|worker| worker.live)
    }

    /// Iced's create_tab_with_session_uid / create_bottom_terminal_for:
    /// the same environment and terminal settings builder, without task trust
    /// or a worker recorder for ordinary shells and CLI presets.
    pub(crate) fn live_terminal_launch(
        &self,
        workspace: &str,
        cwd: &Path,
        command: Option<&str>,
        target: &session::Target,
        bottom: bool,
        cx: &App,
    ) -> Result<TerminalLaunch, String> {
        if !self.is_live() {
            return Err(preview_notice("Terminal"));
        }
        #[cfg(test)]
        let launch = if cx
            .try_global::<crate::terminal_setup::ExerciseAgentShell>()
            .is_none()
        {
            self.authorize_process("Launch session", &[cwd.to_path_buf()])?;
            let env = self.live_terminal_env(workspace, cwd)?;
            let command = command
                .map(|command| self.ordinary_runtime_command(command, cwd, workspace, !bottom, cx));
            self.live_launch_spec(cwd, command.as_deref(), &env)?
        } else {
            self.agent_shell(cwd, command, None, !bottom)?
        };
        #[cfg(not(test))]
        let launch = {
            let _ = (workspace, cx);
            self.agent_shell(cwd, command, None, !bottom)?
        };
        if !bottom {
            self.host.issue_caller(&target.session_uid);
        }
        Ok(launch)
    }

    fn agent_shell(
        &self,
        cwd: &Path,
        command: Option<&str>,
        fallback: Option<&str>,
        guidelines: bool,
    ) -> Result<TerminalLaunch, String> {
        if self.runtime.is_none() {
            return Err(SHUT_DOWN.into());
        }
        let mut launch = TerminalLaunch {
            cwd: Some(cwd.to_owned()),
            startup_command: command.map(str::to_owned),
            ensure_workspace_docs: guidelines
                && command.is_some_and(gitterm_core::guidelines::starts_a_harness),
            ..Default::default()
        };
        launch.prepare_on_agent(true, guidelines);
        if let Some(prep) = &mut launch.agent_preparation {
            prep.fallback_cwd = fallback.map(str::to_owned);
        }
        Ok(launch)
    }

    #[cfg(test)]
    fn ordinary_runtime_command(
        &self,
        command: &str,
        cwd: &Path,
        workspace: &str,
        guidelines: bool,
        cx: &App,
    ) -> String {
        let command = if guidelines && gitterm_core::guidelines::starts_a_harness(command) {
            self.launch_instructions(
                cwd,
                gitterm_core::guidelines::instruction_file_for_command(command),
                workspace,
                true,
                cx,
            )
            .map(|g| gitterm_core::guidelines::configure_terminal_command(command, &g))
            .unwrap_or_else(|| command.to_string())
        } else {
            command.to_string()
        };
        gitterm_core::harness::claude::configure_terminal_chrome(
            &command,
            saved_workspace(workspace, cx).is_some_and(|ws| ws.claude_in_chrome),
        )
    }

    #[cfg(test)]
    fn live_launch_spec(
        &self,
        cwd: &Path,
        command: Option<&str>,
        env: &[(OsString, OsString)],
    ) -> Result<TerminalLaunch, String> {
        let readable: Vec<_> = env
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.to_str().ok_or("environment name is not UTF-8")?,
                    v.to_str().ok_or("environment value is not UTF-8")?,
                ))
            })
            .collect::<Result<_, String>>()?;
        #[allow(unused_mut)]
        let mut spec = gitterm_core::task_host::command::terminal_command(
            cwd,
            command,
            &readable,
            self.process_root(),
            gitterm_browser::browser_mcp::configure_browser_command,
        );
        #[cfg(test)]
        if let Some(hook) = &self.terminal_spec_hook {
            hook(&mut spec);
        }
        Ok(TerminalLaunch::from_command(spec))
    }

    pub(crate) fn authorize_remote_session(&self) -> Result<(), String> {
        if !self.is_live() {
            return Err(preview_notice("Remote terminal"));
        }
        if self.is_shut_down() {
            return Err(SHUT_DOWN.into());
        }
        self.host
            .services()
            .authorize(
                Class {
                    label: "Launch session",
                    access: Access::Process,
                },
                None,
            )
            .map_err(|error| error.notice().to_string())
    }

    /// Mount the owning agent's PTY without executing the saved bridge command.
    pub(crate) fn open_remote_terminal(
        &mut self,
        tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
        cwd: PathBuf,
        source: gitterm_terminal::AgentTerminal,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        self.open_attached_terminal(tab, cwd, source, "Remote".into(), cx)
    }

    pub(super) fn open_attached_terminal(
        &mut self,
        tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
        cwd: PathBuf,
        source: gitterm_terminal::AgentTerminal,
        title: String,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        self.authorize_remote_session()?;
        let target = session::Target {
            session_uid: tab
                .session_identity()
                .open(crate::terminal_setup::fresh_terminal_uid)
                .identity
                .session_uid,
            ..crate::sessions::fresh_target()
        };
        let session_id = target.session_uid.clone();
        let view = cx.new(|cx| {
            crate::terminal_setup::launch_agent(
                source,
                crate::terminal_setup::Placement::Main,
                &title,
                cx,
            )
        });
        self.host.issue_caller(&session_id);
        self.terminals
            .insert(session_id.clone(), HostTerminal { view, group: None });
        Ok(TerminalLaunched {
            worker_attach: false,
            focus: true,
            session_id,
            title,
            cwd,
            startup_command: tab.startup_command.clone(),
            chat_session_id: tab.chat_session_id.clone(),
            target,
        })
    }

    pub(crate) fn resume_live_terminal(
        &mut self,
        workspace: &str,
        mut tab: gitterm_core::workspace_config::WorkspaceTabConfig,
        replacing: Option<&Entity<TerminalView>>,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        use gitterm_core::chats::{ChatBackend, ChatBackendResume};

        tab.session_uid = None;
        if let (Some(command), Some(id)) = (&tab.startup_command, &tab.chat_session_id)
            && preset_backend("", command) == Some(HarnessConversationBackend::Pi)
            && terminal_conversation_id(command).as_ref() != Some(id)
        {
            let mut words = shell_words::split(command).map_err(|error| error.to_string())?;
            if let Some(flag) = words.iter().position(|word| word == "--session") {
                if words
                    .get(flag + 1)
                    .is_some_and(|word| !word.starts_with('-'))
                {
                    words.remove(flag + 1);
                }
                words.remove(flag);
            }
            words.retain(|word| !matches!(word.as_str(), "--resume" | "--continue" | "-r" | "-c"));
            tab.startup_command =
                Some(ChatBackend::Pi.resume_command(&shell_words::join(words), id)?);
        }
        self.open_live_terminal_replacing(workspace, &tab, false, replacing, cx)
    }

    /// A new CLI preset or Iced saved tab. Restart creates a new recorder;
    /// saved process identities never grant authority over an old process.
    pub(crate) fn open_live_terminal(
        &mut self,
        workspace: &str,
        tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
        restore: bool,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        self.open_live_terminal_replacing(workspace, tab, restore, None, cx)
    }

    fn open_live_terminal_replacing(
        &mut self,
        workspace: &str,
        tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
        restore: bool,
        replacing: Option<&Entity<TerminalView>>,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        if !self.is_live() {
            return Err(preview_notice("Terminal"));
        }
        if tab.task_id.is_some() {
            return self.open_mirror_worker_terminal(tab, cx);
        }
        let cwd = PathBuf::from(&tab.dir);
        let preset_kind = tab.startup_command.as_deref().and_then(|command| {
            if provider_for_command(command) == WorkerProvider::Codex {
                Some("codex")
            } else if preset_backend("", command) == Some(HarnessConversationBackend::Pi) {
                Some("pi")
            } else {
                None
            }
        });
        #[cfg(test)]
        let use_agent = preset_kind.is_some()
            || cx
                .try_global::<crate::terminal_setup::ExerciseAgentShell>()
                .is_some();
        #[cfg(not(test))]
        let use_agent = true;
        let agent_kind = preset_kind.unwrap_or(if tab.startup_command.is_some() {
            "command"
        } else {
            "shell"
        });
        let identity = tab
            .session_identity()
            .open(|| {
                if use_agent {
                    crate::terminal_setup::fresh_terminal_uid()
                } else {
                    crate::sessions::fresh_target().session_uid
                }
            })
            .identity;
        let session_id = identity.session_uid;
        let target = session::Target {
            session_uid: session_id.clone(),
            ..crate::sessions::fresh_target()
        };
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        let checked = std::cell::OnceCell::new();
        let restore_with = |exists: &dyn Fn(&str) -> bool| {
            gitterm_core::task_host::restored_startup(
                tab.startup_command.clone(),
                tab.chat_session_id.clone(),
                None,
                tab.task_session_id.as_deref(),
                |name| {
                    settings
                        .agent_presets
                        .iter()
                        .find(|p| p.name == name)
                        .and_then(|p| preset_backend(&p.name, &p.command))
                },
                exists,
                |command| command,
            )
        };
        // The UID identifies a PTY that this desktop reserved in the agent.
        // Looking up that PTY cannot adopt a conversation in the Codex home.
        let reattach_terminal = restore
            && use_agent
            && tab
                .session_uid
                .as_deref()
                .and_then(|uid| uid.strip_prefix("pty-"))
                .is_some_and(|uid| uuid::Uuid::parse_str(uid).is_ok());
        let restored = if restore && !reattach_terminal {
            restore_with(&|id| {
                let _ = checked.set(id.to_owned());
                false
            })
        } else {
            gitterm_core::task_host::RestoredStartup {
                startup_command: tab.startup_command.clone(),
                chat_session_id: tab.chat_session_id.clone(),
            }
        };
        let preflight = checked.into_inner();
        let if_present = preflight.as_ref().map(|_| restore_with(&|_| true));
        let absent_startup = restored.clone();
        let pending_restore = if_present.is_some();
        let restored = if_present.unwrap_or(restored);
        let mut command = restored.startup_command;
        let mut chat_session_id = restored.chat_session_id;
        let adoption = match (&command, agent_kind) {
            (Some(command), "codex") => prepare_saved_codex(
                command,
                chat_session_id.as_deref(),
                restore && !reattach_terminal,
            )?,
            _ => None,
        };
        let adopt_codex_session_id = adoption.map(|(prepared, id)| {
            command = Some(prepared);
            if !id.is_empty() {
                chat_session_id = Some(id.clone());
            }
            id
        });
        // Iced filters conversations open elsewhere when reopening workspaces.
        // Startup duplicates also need a reservation before either PTY starts.
        let conversation = command
            .as_deref()
            .and_then(terminal_conversation_id)
            .or_else(|| chat_session_id.clone());
        if let Some(id) = &conversation
            && self
                .terminal_conversations
                .get(id)
                .and_then(|view| view.upgrade())
                .is_some_and(|view| Some(&view) != replacing)
        {
            return Err(format!(
                "Conversation {id} is already open in another terminal"
            ));
        }
        #[cfg(test)]
        let fixture_launch = |command: Option<&str>, cx: &App| {
            let fixture_cwd = if cwd.is_dir() {
                cwd.clone()
            } else {
                tab.repo_dir
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| cwd.clone())
            };
            let authorized =
                self.authorize_process("Launch session", std::slice::from_ref(&fixture_cwd))?;
            let env = self.live_terminal_env(workspace, &fixture_cwd)?;
            self.host
                .services()
                .recheck(&authorized)
                .and_then(|()| {
                    self.host
                        .services()
                        .recheck_git_work_trees(&authorized, &env)
                })
                .map_err(|error| error.notice().to_string())?;
            let runtime = command.map(|command| {
                self.ordinary_runtime_command(command, &fixture_cwd, workspace, true, cx)
            });
            self.live_launch_spec(&fixture_cwd, runtime.as_deref(), &env)
        };
        let agent_launch =
            |command: Option<&str>| self.agent_shell(&cwd, command, tab.repo_dir.as_deref(), true);
        let launch_managed_terminal = |cx: &mut Context<Self>| {
            use gitterm_terminal::AgentTerminalSource;
            let source = if reattach_terminal
                && matches!(agent_kind, "codex" | "pi")
                && adopt_codex_session_id.is_none()
            {
                AgentTerminalSource::Attach {
                    session_id: gitterm_core::remote::launch::managed_terminal_id(&session_id)?,
                    stop_on_close: true,
                }
            } else {
                #[cfg(test)]
                let launch = if self.terminal_spec_hook.is_some() {
                    fixture_launch(command.as_deref(), cx)?
                } else {
                    agent_launch(command.as_deref())?
                };
                #[cfg(not(test))]
                let launch = agent_launch(command.as_deref())?;
                let workspace_uid = saved_workspace(workspace, cx)
                    .and_then(|workspace| workspace.workspace_uid.clone());
                let catalog_workspace = workspace_uid.is_some()
                    && self
                        .workspace_catalog
                        .as_ref()
                        .is_some_and(|store| store.uses_agent_catalog());
                let workspace_uid = workspace_uid.unwrap_or_else(|| workspace.to_owned());
                let mut source = crate::terminal_setup::managed_start(
                    launch,
                    workspace_uid.clone(),
                    session_id.clone(),
                    agent_kind.into(),
                    reattach_terminal,
                    catalog_workspace,
                    true,
                )?;
                if let AgentTerminalSource::Start { launch, .. } = &mut source {
                    launch.adopt_codex_session_id = adopt_codex_session_id;
                }
                if let Some(id) = preflight {
                    let launch = agent_launch(absent_startup.startup_command.as_deref())?;
                    let absent = crate::terminal_setup::managed_start(
                        launch,
                        workspace_uid.clone(),
                        session_id.clone(),
                        agent_kind.into(),
                        false,
                        catalog_workspace,
                        true,
                    )?;
                    let executor = self.runtime.as_ref().ok_or(SHUT_DOWN)?;
                    let present_startup = RestoredStartup {
                        startup_command: command.clone(),
                        chat_session_id: chat_session_id.clone(),
                    };
                    source = restore_claude_terminal(
                        executor.handle(),
                        id,
                        (source, present_startup),
                        (absent, absent_startup),
                        cx,
                    );
                }
                source
            };
            let terminal = crate::terminal_setup::local_pty(source, cx);
            let view = cx.new(|cx| {
                crate::terminal_setup::launch_agent(
                    terminal,
                    crate::terminal_setup::Placement::Main,
                    "Terminal",
                    cx,
                )
            });
            Ok::<_, String>(HostTerminal { view, group: None })
        };
        #[cfg(not(test))]
        let terminal = launch_managed_terminal(cx)?;
        #[cfg(test)]
        let terminal = if use_agent {
            launch_managed_terminal(cx)?
        } else {
            let launch = fixture_launch(command.as_deref(), cx)?;
            let used_cwd = launch.cwd.clone().unwrap_or_else(|| cwd.clone());
            spawn_fixture_terminal(&used_cwd, launch, cx)?
        };
        if let Some(id) = conversation {
            self.terminal_conversations
                .insert(id.clone(), terminal.view.downgrade());
            if pending_restore {
                cx.subscribe(
                    &terminal.view,
                    move |host, view, startup: &RestoredStartup, _| {
                        let current = startup
                            .startup_command
                            .as_deref()
                            .and_then(terminal_conversation_id)
                            .or_else(|| startup.chat_session_id.clone());
                        if current.as_ref() != Some(&id)
                            && host.terminal_conversations.get(&id) == Some(&view.downgrade())
                        {
                            host.terminal_conversations.remove(&id);
                        }
                    },
                )
                .detach();
            }
        }
        self.host.issue_caller(&target.session_uid);
        self.terminals.insert(session_id.clone(), terminal);
        Ok(TerminalLaunched {
            worker_attach: false,
            focus: true,
            session_id,
            title: "Terminal".into(),
            cwd,
            startup_command: if pending_restore {
                tab.startup_command.clone()
            } else {
                command
            },
            chat_session_id: if pending_restore {
                tab.chat_session_id.clone()
            } else {
                chat_session_id
            },
            target,
        })
    }

    #[cfg(test)]
    fn live_terminal_env(
        &self,
        workspace: &str,
        cwd: &Path,
    ) -> Result<Vec<(OsString, OsString)>, String> {
        let file = self.workspace_document()?;
        let resolved = file
            .workspaces
            .iter()
            .find(|row| row.workspace_uid.as_deref() == Some(workspace))
            .or_else(|| {
                let mut candidates = file.workspaces.iter().filter(|row| row.name == workspace);
                let row = candidates.next()?;
                candidates.next().is_none().then_some(row)
            });
        let env = resolved
            .map(|row| file.env_for_workspace(row, Some(cwd)))
            .unwrap_or_default()
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        self.runtime.as_ref().ok_or(SHUT_DOWN)?;
        Ok(env)
    }

    #[cfg(test)]
    pub(crate) fn launch_instructions(
        &self,
        cwd: &Path,
        instruction_file: gitterm_core::guidelines::InstructionFile,
        workspace: &str,
        task_tools: bool,
        cx: &App,
    ) -> Option<gitterm_core::guidelines::Guidelines> {
        let saved = saved_workspace(workspace, cx);
        let workspace_off = saved.is_some_and(|ws| ws.guidelines_off);
        let places = saved.and_then(gitterm_core::guidelines::config_document_places);
        let root = self.process_root();
        let instance_root = root.join(format!(
            "instance-{}",
            self.host.services().task_mcp().instance_id()
        ));
        gitterm_core::guidelines::launch_instructions(
            gitterm_core::guidelines::for_launch(root, cwd, workspace_off, instruction_file),
            places.as_ref(),
            task_tools,
            if self.is_live() { &instance_root } else { root },
        )
    }

    pub(super) fn launch_facts(
        &self,
        settings: &crate::workspace_config::IcedSettings,
        cx: &App,
    ) -> TaskMutationFacts {
        TaskMutationFacts {
            sessions: self
                .caller_chats(cx)
                .iter()
                .map(OpenChat::session_state)
                .collect(),
            presets: settings
                .agent_presets
                .iter()
                .map(|preset| TaskPreset {
                    name: preset.name.clone(),
                    command: preset.command.clone(),
                })
                .collect(),
            concurrency_limit: settings.max_concurrent_local_tasks,
            ..Default::default()
        }
    }

    /// Match Iced's worker_info: saved tab presence is not a live harness signal.
    #[cfg(test)]
    pub(crate) fn worker_tab(
        &self,
        task: &str,
        session: Option<&str>,
        _cx: &App,
    ) -> Option<gitterm_core::delegations::WorkerTab> {
        use gitterm_core::delegations::WorkerTab;
        if let Some(mirror) = &self.mirror {
            return Some(
                mirror
                    .workers
                    .iter()
                    .find(|worker| {
                        worker.task_id == task
                            && session.is_none_or(|session| session == worker.task_session_id)
                    })
                    .map_or(WorkerTab::Closed, |worker| {
                        if worker.needs_input {
                            WorkerTab::AwaitingInput
                        } else if worker.live {
                            WorkerTab::Working
                        } else {
                            WorkerTab::Idle
                        }
                    }),
            );
        }
        None
    }

    /// Iced resolves a terminal caller through its owning workspace, even
    /// when the task worktree lives outside that workspace's home directory.
    pub(super) fn live_terminal_caller(
        &self,
        uid: &str,
    ) -> Option<gitterm_core::delegation_state::Caller> {
        if !self.is_live() {
            return None;
        }
        self.host
            .require_issued_caller(Some(uid), "Terminal")
            .ok()?;
        self.terminal_callers
            .iter()
            .find(|caller| caller.target.session_uid == uid)
            .cloned()
    }

    /// Hand unadopted terminals to the shutdown reaper.
    pub(super) fn stop_terminals(&mut self, cx: &mut App) -> Vec<gitterm_terminal::Backend> {
        self.terminals
            .drain()
            .map(|(_, mut terminal)| {
                terminal.kill();
                let view = terminal.release();
                view.update(cx, |view, _| {
                    std::mem::replace(view.backend_mut(), gitterm_terminal::Backend::empty())
                })
            })
            .collect()
    }
}

#[cfg(test)]
fn spawn_fixture_terminal(
    cwd: &Path,
    launch: TerminalLaunch,
    cx: &mut App,
) -> Result<HostTerminal, String> {
    let view = cx.new(|cx| {
        crate::terminal_setup::launch(launch, crate::terminal_setup::Placement::Main, cx)
    });
    let backend = view.read(cx).backend();
    if backend.child_pid().is_none() {
        let error = backend
            .status_message()
            .unwrap_or_else(|| "the terminal did not start".into());
        return Err(format!(
            "Prepared {}, but the agent terminal could not start: {error}",
            cwd.display()
        ));
    }
    let group = backend.child_group().cloned();
    Ok(HostTerminal { view, group })
}

/// The saved entry of workspace `name` in Iced's workspaces file.
fn saved_workspace<'a>(
    name: &str,
    cx: &'a App,
) -> Option<&'a gitterm_core::workspace_config::WorkspaceConfig> {
    cx.try_global::<crate::work_sidebar::IcedWorkSource>()?
        .workspaces
        .iter()
        .find(|ws| ws.name == name)
}

/// Iced's `preset_conversation_backend`.
pub(super) fn preset_backend(name: &str, command: &str) -> Option<HarnessConversationBackend> {
    let name = name.to_lowercase();
    let executable = command
        .split_whitespace()
        .next()
        .and_then(|word| Path::new(word.trim_matches(['\'', '"'])).file_name())
        .map(|word| word.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.contains("claude") || executable == "claude" {
        Some(HarnessConversationBackend::Claude)
    } else if name.contains("codex") || executable == "codex" {
        Some(HarnessConversationBackend::Codex)
    } else if name == "pi" || executable == "pi" {
        Some(HarnessConversationBackend::Pi)
    } else {
        None
    }
}
