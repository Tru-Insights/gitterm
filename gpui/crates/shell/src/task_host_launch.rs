//! H5b B10b: `task_launch_session` in fixture mode, in the order of Iced's
//! `try_launch_task_child`: the preset from Iced's settings, the worker
//! delegation the launch carries out, its model and options on the command,
//! a preassigned Claude session id, then admission (`TaskHost::admit_launch`,
//! which may queue), the Codex notify hook, the brief, the terminal child and
//! last `TaskHost::publish_launch`. The session is announced only after the
//! store saved it and attached its worker; a failed publication revokes the
//! recorder and stops the recorded worker tree before discarding the terminal.
//!
//! The child runs `/bin/sh -c <command>` in a terminal whose environment is
//! exactly the fixture child environment (every other inherited variable is
//! removed), with the task MCP variables naming the task session. Briefs and
//! guidelines are written under the preview root, never Iced's config dir.
//!
//! The host keeps each launched terminal until the shell adopts it into a
//! pane ([`TerminalLaunched`]); one never adopted is killed at shutdown.
//! Only tasks and worker delegations this host stored are launched or
//! attached: a record imported from Iced answers the preview notice.
//!
//! As in Iced, the fixture tick starts queued launches when a slot frees
//! ([`TaskHostOwner::promote_queued_tasks`]), a launched agent's exit folds
//! into its task's lifecycle ([`TaskHostOwner::terminal_exited`]), and the
//! terminal's `task_update_handoff` is attributed to its task session.
//! Closing its pane folds the session into its task
//! ([`TaskHostOwner::session_closed`]); a worker's final session closes
//! once its result went out ([`TaskHostOwner::close_final_workers`]).
use super::*;
use gitterm_core::{
    plan_limits::Provider,
    session,
    task_commands::{SessionLaunch, TaskLaunchOrigin, TaskPreset},
    task_host::{
        LaunchAdmission, LaunchPolicy, LaunchRequest, LaunchedSession, LinkedSession, Promotion,
        TaskSessionLiveState, TaskSessionOutcome, launch_provider,
    },
    tasks::{
        ExecutorTarget, HarnessConversationBackend, HarnessConversationRef, HarnessKind,
        HarnessSelection, ObjectiveDeliveryState, TaskWorktreeState, WorkspaceLocationIdentity,
    },
    workers::{WorkerProvider, provider_for_command},
};
use gitterm_terminal::{SessionState, TerminalLaunch, TerminalView};
use std::{
    collections::HashMap,
    ffi::OsString,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Composed task briefs, under the preview root (Iced's `task-briefs`).
pub(crate) const BRIEFS: &str = "task-briefs";
/// Variables the PTY launcher sets itself when the overlay does not.
/// The terminal's own variables (gitterm_terminal's `BackendSettings`
/// defaults), added on top of the fixture env.
const TERMINAL_SET: [(&str, &str); 2] = [("TERM", "xterm-256color"), ("COLORTERM", "truecolor")];

const LAUNCHER_SET: [&str; 7] = [
    "LANG",
    "PATH",
    "USER",
    "LOGNAME",
    "SHELL",
    "ALACRITTY_WINDOW_ID",
    "WINDOWID",
];

/// A fixture launch published task session `session_id`; the shell adopts
/// its terminal with [`TaskHostOwner::take_terminal`].
#[derive(Clone, Debug)]
pub(crate) struct TerminalLaunched {
    pub focus: bool,
    pub worker_attach: bool,
    pub session_id: String,
    pub title: String,
    pub cwd: PathBuf,
    /// Iced's persisted `startup_command` for the tab (see
    /// [`persisted_startup_command`]).
    pub startup_command: Option<String>,
    pub chat_session_id: Option<String>,
    /// The pane's session target. Its `session_uid` is the task MCP caller
    /// the child's environment names (the task session id).
    pub target: session::Target,
}
impl gpui::EventEmitter<TerminalLaunched> for TaskHostOwner {}

/// Immediate UI launches select their tab; MCP and queue promotions stay behind it.
pub(super) struct LaunchPresentation {
    pub label: &'static str,
    pub focus: bool,
}

/// A launched terminal's child exited; the shell marks its pane exited.
#[derive(Clone, Debug)]
pub(crate) struct TerminalExited {
    pub session_id: String,
}
impl gpui::EventEmitter<TerminalExited> for TaskHostOwner {}

/// Iced's `FinalWorkerStopped` closing the tab: the shell closes the pane
/// holding this worker's final session ([`TaskHostOwner::close_final_workers`]).
#[derive(Clone, Debug)]
pub(crate) struct FinalWorkerClose {
    pub target: session::Target,
}
impl gpui::EventEmitter<FinalWorkerClose> for TaskHostOwner {}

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

/// A launched session, adopted or not: liveness and the provider it
/// spends, for worker lookup and plan limits.
pub(super) struct Launched {
    pub(super) task_id: String,
    pub(super) cwd: PathBuf,
    provider: Option<Provider>,
    pub(super) view: gpui::WeakEntity<TerminalView>,
    /// The pane's target, for the reducer's session facts.
    pub(super) target: session::Target,
    /// Iced's `task_live_state` for the tab: working from an agent's
    /// launch, none once its child exited.
    pub(super) live: Option<TaskSessionLiveState>,
    /// Iced's tab attention `HumanInputRequired`: set when the worker
    /// reports blocked or its turn ends, cleared by any input written to the
    /// terminal (its input callback, off the host).
    needs_input: Arc<AtomicBool>,
    /// Iced's `worker_closing`: its final-worker close is under way.
    closing: bool,
    shutdown_refused: bool,
    title: Option<String>,
    pub(super) process: Option<gitterm_core::worker_process::WorkerProcess>,
    pub(super) watchdog: super::watchdogs::Watchdog,
    pub(super) progress_revision: u64,
}

pub(super) enum Started {
    Session(serde_json::Value),
    Queued(usize),
}

impl TaskHostOwner {
    fn spawn_live_terminal(
        &self,
        cwd: &Path,
        command: Option<&str>,
        env: Vec<(OsString, OsString)>,
        session_id: &str,
        needs_input: &Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Result<HostTerminal, String> {
        let launch = self.live_launch_spec(cwd, command, &env)?;
        spawn_terminal_launch(cwd, launch, cx.weak_entity(), session_id, needs_input, cx)
    }

    /// The `task_launch_session` arm in fixture mode (an agent's launch).
    pub(super) fn launch_session(
        &mut self,
        reply: TaskControlReply,
        launch: SessionLaunch,
        label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let result = self.launch_task_session(launch, label, cx);
        reply.send(result);
    }

    /// A launch from GPUI's own task UI: the user's choice, which plan
    /// limits never hold.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn launch_from_ui(
        &mut self,
        task_id: &str,
        preset_index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, String> {
        let label = "task_launch_session";
        if self.task_read_only {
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
            return Ok(serde_json::json!({"task_id": task_id, "pending": true}));
        }
        if !self.own_tasks.contains(task_id) {
            return Err(preview_notice(label));
        }
        self.authorize_process(label, &self.task_worktree(task_id))?;
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        let preset_name = preset_index
            .map(|index| {
                settings
                    .agent_presets
                    .get(index)
                    .map(|p| p.name.clone())
                    .ok_or_else(|| "The selected agent preset is unavailable".to_owned())
            })
            .transpose()?;
        let launch = SessionLaunch {
            task_id: task_id.to_string(),
            preset_name,
            origin: TaskLaunchOrigin::User,
            user_model_choice: false,
        };
        let facts = self.launch_facts(&settings, cx);
        // Like Iced's try_launch_task_child, retain the UI's index through
        // command construction and queue admission. Names are MCP selectors.
        match self.try_launch(
            &launch,
            preset_index,
            &settings,
            facts,
            LaunchPresentation { label, focus: true },
            cx,
        )? {
            Started::Session(session) => Ok(session),
            Started::Queued(position) => Ok(serde_json::json!({
                "task_id": task_id,
                "queued": true,
                "queue_position": position,
            })),
        }
    }

    /// The launched terminal of `session_id`, for the shell's new pane; the
    /// host no longer stops it.
    pub(crate) fn take_terminal(&mut self, session_id: &str) -> Option<Entity<TerminalView>> {
        self.terminals.remove(session_id).map(HostTerminal::release)
    }

    /// Iced's relaunch restore of a task tab (src/main.rs, the saved tab
    /// loop of workspace restore, then `create_tab_with_session_uid`), in
    /// Live mode, or the guarded fixture route in Preview. A saved task
    /// runs the command rebuilt as a launch builds it, as the same task
    /// session, in a terminal this host owns until the shell adopts it
    /// ([`Self::take_terminal`]). A refusal retains a stopped pane and its
    /// saved identity in Live; Preview may fall back to its plain shell.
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
        let (Some(_), Some(task_id)) = (&saved.startup_command, &saved.task_id) else {
            return Err("No saved task command".into());
        };
        self.try_restore(saved, task_id, cx).inspect_err(|error| {
            eprintln!("[tasks] {task_id}: restored a plain shell, not its command: {error}");
        })
    }

    fn try_restore(
        &mut self,
        saved: &crate::layout::TerminalSession,
        task_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<TerminalLaunched, String> {
        const LABEL: &str = "task_launch_session";
        if self.is_live() {
            return Err("Saved workers are not adopted after restart".into());
        }
        if !self.own_tasks.contains(task_id) {
            return Err(preview_notice(LABEL));
        }
        let mut task = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.get(task_id))
            .cloned()
            .ok_or_else(|| format!("Task {task_id} is not available"))?;
        let WorkspaceLocationIdentity::Local { .. } = &task.workspace.location else {
            return Err("Remote task sessions require the later remote-executor slice".into());
        };
        let worktree = task.worktree.path.clone().filter(|path| path.is_dir());
        // Iced's folder: the saved one while it is a directory, else the
        // task's worktree.
        let folder = if saved.cwd.is_dir() {
            saved.cwd.clone()
        } else {
            worktree.clone().ok_or_else(|| {
                format!(
                    "neither {} nor task {task_id}'s worktree is a folder",
                    saved.cwd.display()
                )
            })?
        };
        let fixture = self.fixture_of(&folder, LABEL)?;
        // Trust and guidelines read the task's worktree, as its launch did.
        let worktree = worktree.unwrap_or_else(|| folder.clone());
        // Iced keeps the saved task session, or fixes a new one before the
        // terminal starts.
        let session_id = saved
            .task_session_id
            .clone()
            .unwrap_or_else(TaskRecord::fresh_id);
        // Both ids reach the Codex notify hook's `/bin/sh -c` script, so
        // only ids in the form GPUI makes go on.
        if !is_gpui_id(task_id) || !is_gpui_id(&session_id) {
            return Err("its task or session id is not one GPUI makes".into());
        }
        let env = self.terminal_child_env(&fixture, &session_id)?;
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        let presets: Vec<&str> = settings
            .agent_presets
            .iter()
            .map(|preset| preset.command.as_str())
            .collect();
        // The saved command itself must be in GPUI's saved form: the
        // rewrite below may unquote it or replace it with a recorded
        // conversation, which would hide a form GPUI never saves.
        let saved_command = saved
            .startup_command
            .as_deref()
            .ok_or("there is no saved command")?;
        restorable_add_dirs(saved_command, &presets, task_id, &session_id)?;
        let notify = self
            .servers
            .as_ref()
            .ok_or(SHUT_DOWN)?
            .task_mcp
            .as_ref()
            .ok_or(SHUT_DOWN)?
            .notify_endpoint();
        // A transcript lives where the fixture child's Claude writes it.
        let projects = runs::value_of(&env, "CLAUDE_CONFIG_DIR")
            .map(|dir| PathBuf::from(dir).join("projects"));
        let transcript_exists = |id: &str| {
            projects
                .as_deref()
                .is_some_and(|projects| claude_transcript_exists(projects, id))
        };
        // Iced prunes phantom Claude refs at startup, before tabs restore:
        // a launched session that never got a message resumes nothing.
        gitterm_core::task_host::prune_phantom_claude_conversations(&mut task, transcript_exists);
        let restored = gitterm_core::task_host::restored_startup(
            saved.startup_command.clone(),
            None,
            Some(&task),
            saved.task_session_id.as_deref(),
            |name| {
                settings
                    .agent_presets
                    .iter()
                    .find(|preset| preset.name == name)
                    .and_then(|preset| preset_backend(&preset.name, &preset.command))
            },
            transcript_exists,
            |command| {
                gitterm_core::task_mcp::configure_codex_notify(
                    &command,
                    &notify,
                    task_id,
                    &session_id,
                )
            },
        );
        let command = restored
            .startup_command
            .clone()
            .ok_or("the saved command was dropped")?;
        // Only a command in the form GPUI's own launch saves runs (issue
        // 86); its extra folders join the folder and worktree under the
        // guard, and a command whose folders are uncertain never starts.
        let add_dirs = restorable_add_dirs(&command, &presets, task_id, &session_id)?;
        let mut targets = vec![folder.clone()];
        for target in std::iter::once(worktree.clone()).chain(add_dirs) {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        let authorized = self.authorize_process(LABEL, &targets)?;
        let runtime = self.runtime_command(&command, &worktree, &env, &task, cx)?;
        // The fixture guard once more, right before the child starts, with
        // the work tree Git itself would use (issue 84).
        let services = self.host.services();
        services
            .recheck(&authorized)
            .and_then(|()| services.recheck_git_work_trees(&authorized, &env))
            .map_err(|denied| denied.notice().to_string())?;
        let needs_input = Arc::new(AtomicBool::new(false));
        let terminal = spawn_terminal(
            &folder,
            Some(runtime),
            env,
            cx.weak_entity(),
            &session_id,
            &needs_input,
            cx,
        )?;
        let target = session::Target {
            session_uid: session_id.clone(),
            task_id: Some(task_id.to_string()),
            task_session_id: Some(session_id.clone()),
            ..crate::sessions::fresh_target()
        };
        // Iced's restored tab tracks no live state until its agent signals.
        self.launched.insert(
            session_id.clone(),
            Launched {
                task_id: task_id.to_string(),
                cwd: folder.clone(),
                provider: launch_provider(&command),
                view: terminal.view.downgrade(),
                target: target.clone(),
                live: None,
                needs_input,
                closing: false,
                shutdown_refused: false,
                title: None,
                watchdog: Default::default(),
                progress_revision: 0,
                process: None,
            },
        );
        self.terminals.insert(session_id.clone(), terminal);
        let label = task
            .sessions
            .iter()
            .find(|session| session.task_session_id == session_id)
            .map_or("Terminal", |session| session.label.as_str());
        Ok(TerminalLaunched {
            worker_attach: false,
            focus: true,
            title: format!("{label} · {}", task.title),
            session_id,
            cwd: folder,
            startup_command: restored.startup_command,
            chat_session_id: restored.chat_session_id,
            target,
        })
    }

    /// Iced's `LaunchSession` arm, after the fixture guard authorized the
    /// task's worktree.
    fn launch_task_session(
        &mut self,
        launch: SessionLaunch,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, String> {
        if !self.own_tasks.contains(&launch.task_id) {
            // An imported task stays as Iced wrote it.
            return Err(preview_notice(label));
        }
        self.authorize_process(label, &self.task_worktree(&launch.task_id))?;
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        let facts = self.launch_facts(&settings, cx);
        let preset_idx = match self.reduce(TaskMutation::LaunchSession(launch.clone()), &facts)? {
            TaskMutationAction::LaunchSession { preset_index, .. } => preset_index,
            TaskMutationAction::QueueSession { preset_index, .. } => Some(preset_index),
            _ => unreachable!("launch effect"),
        };
        let cost_note = launch.user_model_choice.then_some(runs::COST_NOTE);
        match self.try_launch(
            &launch,
            preset_idx,
            &settings,
            facts,
            LaunchPresentation {
                label,
                focus: false,
            },
            cx,
        )? {
            Started::Session(mut session) => {
                if let Some(note) = cost_note {
                    session["cost_note"] = serde_json::json!(note);
                }
                Ok(session)
            }
            Started::Queued(position) => Ok(serde_json::json!({
                "task_id": launch.task_id,
                "queued": true,
                "queue_position": position,
                "cost_note": cost_note,
                "detail": "Concurrency or plan limits deferred this launch; it starts automatically when capacity permits.",
            })),
        }
    }

    /// Iced's `try_launch_task_child`, with the fixture's terminal.
    pub(super) fn try_launch(
        &mut self,
        launch: &SessionLaunch,
        preset_idx: Option<usize>,
        settings: &crate::workspace_config::IcedSettings,
        mut facts: TaskMutationFacts,
        presentation: LaunchPresentation,
        cx: &mut Context<Self>,
    ) -> Result<Started, String> {
        let LaunchPresentation { label, focus } = presentation;
        let task_id = launch.task_id.as_str();
        let task = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.get(task_id))
            .cloned()
            .ok_or_else(|| format!("Task {task_id} is not available"))?;
        let worktree = task
            .worktree
            .path
            .clone()
            .ok_or_else(|| format!("Task {} has no prepared worktree to resume", task.title))?;
        if task.worktree.state != TaskWorktreeState::Ready || !worktree.is_dir() {
            return Err(format!(
                "Task {} worktree is not ready at {}",
                task.title,
                worktree.display()
            ));
        }
        let (command, child_label, harness, backend) = match preset_idx {
            Some(index) => {
                let preset = settings
                    .agent_presets
                    .get(index)
                    .ok_or("The selected agent preset is unavailable")?;
                (
                    Some(preset.command.clone()),
                    preset.name.clone(),
                    Some(HarnessSelection {
                        kind: HarnessKind::TerminalPreset {
                            preset_name: preset.name.clone(),
                        },
                        model: None,
                    }),
                    preset_backend(&preset.name, &preset.command),
                )
            }
            None => (None, "Terminal".to_string(), None, None),
        };
        // Explicit Live relaunch carries the saved worker's constraints;
        // process authority still comes only from the new launch recorder.
        let worker = command
            .as_ref()
            .and_then(|_| {
                self.host
                    .worker_awaiting_launch(task_id, &child_label, |session| {
                        self.session_live(session, cx)
                    })
            })
            .filter(|worker| {
                self.is_live() || self.own_delegations.contains_key(&worker.delegation_id)
            });
        let worker_model = worker.as_ref().and_then(|worker| worker.model.clone());
        let options = worker
            .as_ref()
            .map(|worker| worker.options.clone())
            .unwrap_or_default();
        // The worker's extra folders go on the command: the guard covers
        // them with the worktree, now and right before the child starts.
        let targets: Vec<PathBuf> = std::iter::once(worktree.clone())
            .chain(options.add_dirs.iter().cloned())
            .collect();
        let authorized = self.authorize_process(label, &targets)?;
        let (command, harness) = match (command, worker_model.as_deref()) {
            (Some(command), Some(model)) => (
                Some(
                    gitterm_core::workers::with_model_flag(&command, model).map_err(|error| {
                        format!("The worker model {model} cannot be passed to preset {child_label}: {error}")
                    })?,
                ),
                harness.map(|harness| HarnessSelection {
                    model: Some(model.to_string()),
                    ..harness
                }),
            ),
            (command, _) => (command, harness),
        };
        let command = command
            .map(|command| {
                gitterm_core::workers::with_launch_options(
                    &command,
                    options.effort,
                    &options.add_dirs,
                )
                .map_err(|error| {
                    format!(
                        "The worker's options cannot be passed to preset {child_label}: {error}"
                    )
                })
            })
            .transpose()?;
        let (command, chat_session_id) = match command {
            Some(command) => {
                let (command, id) = with_preassigned_session_id(&command);
                (Some(command), id)
            }
            None => (None, None),
        };
        let launched_agent = command.is_some();
        let WorkspaceLocationIdentity::Local { .. } = &task.workspace.location else {
            return Err("Remote task sessions require the later remote-executor slice".into());
        };
        let provider = command.as_deref().and_then(launch_provider);
        let policy = self.policy();
        let policy = LaunchPolicy {
            reason: policy.report.routing.reason.clone(),
            evaluation: policy.evaluation,
            running_workers: provider.map_or(0, |provider| self.running_workers(provider, cx)),
            codex_runs: self.runs.len(),
        };
        facts.slot_holders = self.slot_holders(cx);
        let request = LaunchRequest {
            task_id: task_id.into(),
            preset_idx,
            preset_name: preset_idx.map(|_| child_label.clone()),
            origin: launch.origin,
            user_model_choice: launch.user_model_choice,
            worker,
            provider,
            harness: harness.clone(),
            launched_agent,
            worktree: worktree.clone(),
        };
        // A queued launch is written to the store: the preview's own copy.
        self.writable_store()?;
        let ticket = match self.host.admit_launch(request, policy, facts)? {
            LaunchAdmission::Queued { position } => return Ok(Started::Queued(position)),
            LaunchAdmission::Open(ticket) => ticket,
        };
        let session_id = ticket.session_id().to_string();
        // Iced's tab target. The caller uid is the task session id, which
        // the child's task MCP URL already names (Iced's is the tab's own).
        let target = session::Target {
            session_uid: session_id.clone(),
            task_id: Some(task_id.to_string()),
            task_session_id: Some(session_id.clone()),
            ..crate::sessions::fresh_target()
        };
        let owner = cx.weak_entity();
        let needs_input = Arc::new(AtomicBool::new(false));
        let process = if self.is_live() && launched_agent {
            match gitterm_core::worker_process::WorkerProcess::new() {
                Ok(process) => Some(process),
                Err(error) => {
                    self.host.abandon_launch(ticket);
                    return Err(error);
                }
            }
        } else {
            None
        };
        let prepared = (|| {
            let notify = self
                .servers
                .as_ref()
                .ok_or(SHUT_DOWN)?
                .task_mcp
                .as_ref()
                .ok_or(SHUT_DOWN)?
                .notify_endpoint();
            let command = match command {
                Some(command) if backend == Some(HarnessConversationBackend::Codex) => {
                    Some(gitterm_core::task_mcp::configure_codex_notify(
                        &command,
                        &notify,
                        task_id,
                        &session_id,
                    ))
                }
                other => other,
            };
            // Kept for the persisted command: a restart must never re-submit
            // the objective (Iced's `pre_injection_command`).
            let pre_injection = command.clone();
            // Iced's TRU-128 brief delivery, written under the preview root.
            let (command, objective_delivery) = match command {
                Some(command) if accepts_initial_prompt(&command, backend) => {
                    match self.write_brief(&session_id, &task, ticket.worker()) {
                        Ok(brief) => (
                            Some(command_with_initial_prompt(&command, &brief)),
                            if matches!(
                                backend,
                                Some(
                                    HarnessConversationBackend::Codex
                                        | HarnessConversationBackend::Claude
                                )
                            ) {
                                ObjectiveDeliveryState::Pending
                            } else {
                                ObjectiveDeliveryState::Delivered
                            },
                        ),
                        Err(error) => {
                            eprintln!(
                                "[tasks] Brief for task {task_id} session {session_id} could not be embedded ({error}); the session starts unbriefed"
                            );
                            (Some(command), ObjectiveDeliveryState::NotDelivered)
                        }
                    }
                }
                other => (other, ObjectiveDeliveryState::NotDelivered),
            };
            let mut env = if self.is_live() {
                let mut env =
                    self.live_terminal_env(&task.workspace.name, &worktree, &session_id)?;
                if let Some(process) = &process {
                    env.push((
                        gitterm_core::worker_process::PID_FILE_ENV.into(),
                        process.pid_file().into_os_string(),
                    ));
                }
                env
            } else {
                let fixture = self.fixture_of(&worktree, label)?;
                self.terminal_child_env(&fixture, &session_id)?
            };
            if command
                .as_deref()
                .is_some_and(|command| provider_for_command(command) == WorkerProvider::Antigravity)
            {
                env.push((
                    gitterm_core::task_commands::mcp_protocol::WORKER_NOTIFY_URL_ENV.into(),
                    format!("{notify}?task_id={task_id}&session_id={session_id}").into(),
                ));
            }
            let command = command
                .map(|command| self.runtime_command(&command, &worktree, &env, &task, cx))
                .transpose()?;
            // The fixture guard once more, right before the child starts,
            // with the work tree Git itself would use (issue 84).
            let services = self.host.services();
            services
                .recheck(&authorized)
                .and_then(|()| services.recheck_git_work_trees(&authorized, &env))
                .map_err(|denied| denied.notice().to_string())?;
            let terminal = if self.is_live() {
                self.spawn_live_terminal(
                    &worktree,
                    command.as_deref(),
                    env,
                    &session_id,
                    &needs_input,
                    cx,
                )?
            } else {
                spawn_terminal(
                    &worktree,
                    command,
                    env,
                    owner,
                    &session_id,
                    &needs_input,
                    cx,
                )?
            };
            Ok::<_, String>((terminal, objective_delivery, pre_injection))
        })();
        let (terminal, objective_delivery, pre_injection) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.host.abandon_launch(ticket);
                return Err(error);
            }
        };
        #[cfg(test)]
        if let Some(hook) = self.before_publish.take() {
            hook(self);
        }
        let startup_command = persisted_startup_command(
            chat_session_id.as_deref(),
            worker_model.as_deref(),
            &options,
            pre_injection,
        );
        let saved_chat_session_id = chat_session_id.clone();
        let conversation = chat_session_id.map(|session_id| HarnessConversationRef {
            backend: backend.unwrap_or(HarnessConversationBackend::Claude),
            session_id,
        });
        let timestamp = chrono::Utc::now().to_rfc3339();
        // Revoke and capture the worker before dropping its terminal.
        if let Err(error) = self.writable_store() {
            if let Some(process) = process {
                self.discard_unpublished_worker(process)
                    .map_err(|cleanup| format!("{error}; {cleanup}"))?;
            }
            drop(terminal);
            self.host.abandon_launch(ticket);
            return Err(error);
        }
        let published = self.host.publish_launch(
            ticket,
            LaunchedSession {
                label: child_label.clone(),
                harness,
                conversation,
                objective_delivery,
                timestamp,
            },
            &terminal,
        );
        if let Err(error) = published {
            if let Some(process) = process {
                self.discard_unpublished_worker(process)
                    .map_err(|cleanup| format!("{error}; {cleanup}"))?;
            }
            return Err(error);
        }
        if launched_agent {
            // Iced's apply_task_session_signal: a started agent is working.
            if let Err(error) = self.writable_store().and_then(|store| {
                store
                    .record_lifecycle_signal(
                        task_id,
                        TaskLifecycle::Running,
                        None,
                        &chrono::Utc::now().to_rfc3339(),
                    )
                    .map_err(|error| error.to_string())
            }) {
                eprintln!("[tasks] {task_id}: lifecycle not updated after launch: {error}");
            }
        }
        self.launched.insert(
            session_id.clone(),
            Launched {
                task_id: task_id.to_string(),
                cwd: worktree.clone(),
                provider,
                view: terminal.view.downgrade(),
                target: target.clone(),
                live: launched_agent.then_some(TaskSessionLiveState::Working),
                needs_input,
                closing: false,
                shutdown_refused: false,
                title: None,
                watchdog: Default::default(),
                progress_revision: 0,
                process,
            },
        );
        self.terminals.insert(session_id.clone(), terminal);
        if self.is_live() {
            // Issue only after save + attach succeed. The child's MCP URL
            // names this session, and Live handoffs require an issued caller.
            self.host.issue_caller(&session_id);
        }
        let conversation_id = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.get(task_id))
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|item| item.task_session_id == session_id)
            })
            .and_then(|item| item.conversation.as_ref())
            .map(|conversation| conversation.session_id.clone());
        cx.emit(TerminalLaunched {
            worker_attach: false,
            focus,
            session_id: session_id.clone(),
            title: format!("{child_label} · {}", task.title),
            cwd: worktree.clone(),
            startup_command,
            chat_session_id: saved_chat_session_id,
            target,
        });
        cx.notify();
        Ok(Started::Session(serde_json::json!({
            "task_id": task_id,
            "session_id": session_id,
            "label": child_label,
            "workspace": task.workspace.name,
            "worktree_path": task.worktree.path,
            "preset_name": preset_idx.map(|_| child_label.clone()),
            "conversation_id": conversation_id,
            "objective_submitted": false,
        })))
    }

    /// Iced's `promote_queued_tasks`, on the fixture tick: start queued
    /// launches while capacity allows, oldest first. A launch that can no
    /// longer start fails its task rather than sitting Queued.
    pub(super) fn promote_queued_tasks(&mut self, cx: &mut Context<Self>) {
        const LABEL: &str = "task_launch_session";
        if self.host.launch_queue().is_empty() || self.is_shut_down() {
            return;
        }
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        for _ in 0..self.host.launch_queue().len() {
            let running = self.slot_holders(cx).len();
            let entry = match self
                .host
                .next_queued_launch(running, settings.max_concurrent_local_tasks)
            {
                Promotion::Stop => break,
                Promotion::Skip => continue,
                Promotion::Start(entry) => entry,
            };
            // Only this host's own tasks are queued; anything else drops out.
            if !self.own_tasks.contains(&entry.task_id) {
                continue;
            }
            let launch = SessionLaunch {
                task_id: entry.task_id.clone(),
                preset_name: entry
                    .preset_idx
                    .and_then(|index| settings.agent_presets.get(index))
                    .map(|preset| preset.name.clone()),
                origin: entry.origin,
                user_model_choice: entry.user_model_choice,
            };
            let facts = self.launch_facts(&settings, cx);
            match self.try_launch(
                &launch,
                entry.preset_idx,
                &settings,
                facts,
                LaunchPresentation {
                    label: LABEL,
                    focus: false,
                },
                cx,
            ) {
                Ok(_) => {}
                Err(error) => {
                    eprintln!("[tasks] {}: queued launch failed: {error}", entry.task_id);
                    match self.writable_store() {
                        Ok(_) => self.host.fail_queued_launch(&entry.task_id, &error),
                        Err(store) => eprintln!(
                            "[tasks] {}: queued-launch failure not saved: {store}",
                            entry.task_id
                        ),
                    }
                }
            }
        }
    }

    /// A task terminal's title changed. Iced's terminal-title adapter sets or
    /// clears input attention from it, even before a keystroke. Attention is
    /// shown by host observers, so notify only when it flips: redraws stay
    /// off the per-title path, and a silent flip is not missed.
    pub(super) fn terminal_title(&mut self, session: &str, title: &str, cx: &mut Context<Self>) {
        let live = self.is_live();
        if live {
            self.set_terminal_needs_input(session, title.starts_with('✳'), cx);
        }
        if let Some(launched) = self.launched.get_mut(session) {
            launched.title = Some(title.to_owned());
        }
        if live
            && let Some(task_id) = self
                .launched
                .get(session)
                .map(|launched| launched.task_id.clone())
        {
            self.terminal_progress(&task_id, title);
        }
    }

    /// Set a task terminal's input attention; notify host observers only when
    /// it flips.
    pub(crate) fn set_terminal_needs_input(
        &mut self,
        session: &str,
        needs_input: bool,
        cx: &mut Context<Self>,
    ) {
        let flipped = self.launched.get(session).is_some_and(|launched| {
            launched.needs_input.swap(needs_input, Ordering::Relaxed) != needs_input
        });
        if flipped {
            cx.notify();
        }
    }

    /// Iced's `Action::Shutdown` arm for a task tab: a session that was
    /// observably live ended without reporting an outcome, so it stopped;
    /// the task's other sessions decide its lifecycle with it.
    pub(super) fn terminal_exited(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let Some(launched) = self.launched.get_mut(session_id) else {
            return;
        };
        self.host.revoke_caller(&launched.target.session_uid);
        let task_id = launched.task_id.clone();
        let was_live = launched.live.take().is_some();
        cx.emit(TerminalExited {
            session_id: session_id.to_string(),
        });
        if was_live {
            self.apply_task_session_signal(&task_id, Some((TaskLifecycle::Stopped, None)), cx);
        }
        cx.notify();
    }

    /// Iced's `apply_task_session_signal` over the task's launched
    /// terminals still open and its chat panes, which track no live state.
    pub(super) fn apply_task_session_signal(
        &mut self,
        task_id: &str,
        ended: Option<TaskSessionOutcome>,
        cx: &App,
    ) {
        let Some((target, detail)) = self.task_session_outcome(task_id, ended, cx) else {
            return;
        };
        if let Err(error) = self.writable_store().and_then(|store| {
            store
                .record_lifecycle_signal(task_id, target, detail, &chrono::Utc::now().to_rfc3339())
                .map_err(|error| error.to_string())
        }) {
            eprintln!("GitTerm GPUI dropped a task lifecycle signal: {error}");
        }
    }

    pub(super) fn task_session_outcome(
        &self,
        task_id: &str,
        ended: Option<TaskSessionOutcome>,
        cx: &App,
    ) -> Option<TaskSessionOutcome> {
        let store = self.host.store().as_ref()?;
        let is_final = |session: Option<&str>| store.worker_session_is_final(task_id, session);
        let terminals = self
            .launched
            .iter()
            .filter(|(_, launched)| {
                launched.task_id == task_id && launched.view.upgrade().is_some()
            })
            .map(|(session, launched)| LinkedSession {
                live: launched.live,
                is_final: is_final(Some(session)),
            });
        let chats = self
            .caller_chats(cx)
            .into_iter()
            .filter(|chat| chat.task_id.as_deref() == Some(task_id))
            .map(|chat| LinkedSession {
                live: None,
                is_final: is_final(chat.task_session_id.as_deref()),
            });
        let sessions: Vec<LinkedSession> = terminals.chain(chats).collect();
        gitterm_core::task_host::task_session_signal(&sessions, ended)
    }

    /// The reducer's session facts for launched terminals still open, as
    /// Iced's facts list a task tab: its target, terminal turn control and
    /// whether it is observably live.
    pub(super) fn terminal_session_states(&self) -> Vec<session::State> {
        self.launched
            .values()
            .filter(|launched| launched.view.upgrade().is_some())
            .map(|launched| session::State {
                target: launched.target.clone(),
                control: session::TurnControl::Terminal,
                task_live: launched.live.is_some(),
                last_tab: false,
            })
            .collect()
    }

    /// Iced's `worker_reported` for a launched terminal (src/main.rs
    /// `worker_reported`): done clears its live state, blocked leaves it
    /// awaiting input and needing the user.
    pub(super) fn worker_reported_live(&mut self, session_id: &str, done: bool) {
        if let Some(launched) = self.launched.get_mut(session_id) {
            launched.live = (!done).then_some(TaskSessionLiveState::AwaitingInput);
            if !done {
                launched.needs_input.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Iced's `TurnEnded` arm for a launched terminal: a still-open terminal
    /// of `task_id` running `session_id` now awaits input and needs the
    /// user. Whether one did.
    pub(super) fn terminal_turn_ended(&mut self, task_id: &str, session_id: &str) -> bool {
        match self.launched.get_mut(session_id) {
            Some(launched) if launched.task_id == task_id && launched.view.upgrade().is_some() => {
                launched.live = Some(TaskSessionLiveState::AwaitingInput);
                launched.needs_input.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    /// Iced's terminal-write arm for a task tab (src/main.rs
    /// `resumed_blocked`): input answers a blocked worker or notify-driven
    /// idle, making the session live before its next report arrives.
    pub(super) fn terminal_input(&mut self, session_id: &str, cx: &mut Context<Self>) {
        use gitterm_core::tasks::{DelegationChild, DelegationStatus};
        let Some(task_id) = self
            .launched
            .get(session_id)
            .map(|launched| launched.task_id.clone())
        else {
            return;
        };
        let resumed_blocked = self.host.store().as_ref().is_some_and(|store| {
            store.open_worker_delegations(&task_id).iter().any(|d| {
                d.status == DelegationStatus::Blocked
                    && matches!(&d.child, DelegationChild::TaskSession {
                        task_session_id: Some(id), ..
                    } if id == session_id)
            })
        });
        let resumed_waiting = self.launched.get(session_id).is_some_and(|launched| {
            gitterm_core::task_host::input_resumes_waiting(launched.live, launched.title.as_deref())
        });
        if let Some(launched) = self.launched.get_mut(session_id) {
            launched.watchdog.prompt = Default::default();
        }
        let resumed_interrupted = self.launched.get(session_id).is_some_and(|launched| {
            launched.live.is_none()
                && self
                    .host
                    .store()
                    .as_ref()
                    .and_then(|store| store.get(&task_id))
                    .is_some_and(|task| task.lifecycle == TaskLifecycle::Interrupted)
        });
        if !resumed_blocked && !resumed_waiting && !resumed_interrupted {
            return;
        }
        if let Some(launched) = self.launched.get_mut(session_id) {
            launched.live = Some(TaskSessionLiveState::Working);
        }
        self.apply_task_session_signal(&task_id, None, cx);
        cx.notify();
    }

    /// Raw harness title, before the pane adds folder/status decorations.
    pub(crate) fn notification_terminal_title(&self, session_id: &str) -> Option<&str> {
        self.launched.get(session_id)?.title.as_deref()
    }
    pub(crate) fn notification_session_working(&self, session_id: &str) -> bool {
        self.launched
            .get(session_id)
            .is_some_and(|session| session.live == Some(TaskSessionLiveState::Working))
    }
    /// Whether launched session `session_id` shows Iced's input-needed attention.
    pub(crate) fn needs_input(&self, session_id: &str) -> bool {
        if let Some(mirror) = &self.mirror {
            return mirror
                .workers
                .iter()
                .any(|worker| worker.task_session_id == session_id && worker.needs_input);
        }
        self.launched
            .get(session_id)
            .is_some_and(|launched| launched.needs_input.load(Ordering::Relaxed))
    }

    /// Whether this host launched `session_id` and, if so, whether its
    /// session is observably live (Iced's `task_live_state.is_some()`, the
    /// fact its close prompt reads).
    pub(crate) fn launched_live(&self, session_id: &str) -> Option<bool> {
        if let Some(mirror) = &self.mirror {
            return mirror
                .workers
                .iter()
                .find(|worker| worker.task_session_id == session_id)
                .map(|worker| worker.live);
        }
        self.launched
            .get(session_id)
            .map(|launched| launched.live.is_some())
    }

    pub(super) fn mark_panel_resume_live(&mut self, session: &str, cx: &mut Context<Self>) {
        if let Some(launched) = self.launched.get_mut(session) {
            launched.live = Some(TaskSessionLiveState::Working);
        }
        self.apply_task_session_signal(
            self.launched
                .get(session)
                .map(|l| l.task_id.clone())
                .as_deref()
                .unwrap_or(""),
            None,
            cx,
        );
    }

    /// Iced's `close_task_tab` once the tab is gone: the session no longer
    /// counts for its task, whose other sessions decide its lifecycle; one
    /// that was live stopped. The pane that held the terminal stops and
    /// reaps its child; a terminal still unadopted is dropped, which kills
    /// its group.
    pub(crate) fn session_closed(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.terminals.remove(session_id);
        let Some(launched) = self.launched.remove(session_id) else {
            return;
        };
        self.host.revoke_caller(&launched.target.session_uid);
        self.host.revoke_caller(session_id);
        self.apply_task_session_signal(
            &launched.task_id,
            launched
                .live
                .is_some()
                .then_some((TaskLifecycle::Stopped, None)),
            cx,
        );
        cx.notify();
    }

    /// Iced's `close_final_worker` over the launched terminals still open:
    /// each worker's final session whose result is `ready` starts closing
    /// and claims no live state. Their targets, for the shell to close.
    pub(super) fn start_final_worker_closes(
        &mut self,
        ready: &std::collections::HashSet<String>,
    ) -> Vec<session::Target> {
        let Some(store) = self.host.store().as_ref() else {
            return Vec::new();
        };
        let mut closing = Vec::new();
        for (session_id, launched) in &mut self.launched {
            if launched.view.upgrade().is_none() {
                continue;
            }
            let worker = gitterm_core::task_host::WorkerSession {
                task_id: Some(&launched.task_id),
                task_session_id: Some(session_id),
                closing: launched.closing,
                shutdown_refused: launched.shutdown_refused,
                live: launched.live,
            };
            if gitterm_core::task_host::final_worker_closes(store, &worker, ready) {
                launched.closing = true;
                launched.live = None;
                closing.push(launched.target.clone());
            }
        }
        closing
    }

    /// Iced's `close_final_workers` live check: another open session of
    /// `task_id`, not itself closing, is observably live.
    pub(super) fn task_live_besides_closing(&self, task_id: &str) -> bool {
        self.launched.values().any(|launched| {
            launched.task_id == task_id
                && launched.view.upgrade().is_some()
                && !launched.closing
                && launched.live.is_some()
        })
    }

    /// Iced's `working_sessions` for launched terminals still open: those
    /// whose agent is working.
    pub(crate) fn terminal_working_sessions(&self) -> Vec<String> {
        self.launched
            .values()
            .filter(|launched| launched.view.upgrade().is_some())
            .filter(|launched| matches!(launched.live, Some(TaskSessionLiveState::Working)))
            .map(|launched| launched.target.session_uid.clone())
            .collect()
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
        self.authorize_process("Launch session", &[cwd.to_path_buf()])?;
        let browser_caller = if bottom {
            format!("terminal-{}", target.tab_id)
        } else {
            target.session_uid.clone()
        };
        let env = self.live_terminal_env_for(
            workspace,
            cwd,
            &browser_caller,
            (!bottom).then_some(target.session_uid.as_str()),
        )?;
        let command = command
            .map(|command| self.ordinary_runtime_command(command, cwd, workspace, !bottom, cx));
        let launch = self.live_launch_spec(cwd, command.as_deref(), &env)?;
        if !bottom {
            self.host.issue_caller(&target.session_uid);
        }
        Ok(launch)
    }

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
        let view = make_host_terminal(
            |cx| {
                crate::terminal_setup::launch_agent(
                    source,
                    crate::terminal_setup::Placement::Main,
                    cx,
                )
            },
            cx.weak_entity(),
            &session_id,
            &Arc::new(AtomicBool::new(false)),
            cx,
        );
        self.host.issue_caller(&session_id);
        self.terminals
            .insert(session_id.clone(), HostTerminal { view, group: None });
        Ok(TerminalLaunched {
            worker_attach: false,
            focus: true,
            session_id,
            title: "Remote".into(),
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
        if self.task_read_only && tab.task_id.is_some() {
            return self.open_mirror_worker_terminal(tab, cx);
        }
        // Iced's restore_task_tab: final worker sessions stay closed unless
        // their shutdown was refused, and missing worktrees never launch.
        if restore && let Some(task_id) = tab.task_id.as_deref() {
            let store = self.host.store().as_ref();
            if !tab.worker_shutdown_refused
                && store.is_some_and(|store| {
                    store.worker_session_is_final(task_id, tab.task_session_id.as_deref())
                })
            {
                return Err("Saved worker session is completed or failed".into());
            }
            let launch_dir = Path::new(tab.repo_dir.as_deref().unwrap_or(&tab.dir));
            if store.is_some_and(|store| store.task_worktree_missing(task_id))
                || !launch_dir.is_dir()
            {
                return Err(format!("Task {task_id} worktree is missing"));
            }
        }
        let mut task = tab
            .task_id
            .as_deref()
            .and_then(|id| self.host.store().as_ref()?.get(id))
            .cloned();
        if tab.task_id.is_some() && task.is_none() {
            return Err("Saved terminal task is unavailable".into());
        }
        if task.as_ref().is_some_and(|task| {
            !matches!(
                task.workspace.location,
                WorkspaceLocationIdentity::Local { .. }
            )
        }) {
            return Err("Remote task terminals cannot be restored locally".into());
        }
        let mut cwd = PathBuf::from(&tab.dir);
        if !cwd.is_dir() {
            cwd = tab
                .repo_dir
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| task.as_ref()?.worktree.path.clone())
                .unwrap_or(cwd);
        }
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
        let agent_kind = if tab.task_id.is_none() && use_agent {
            Some(preset_kind.unwrap_or(if tab.startup_command.is_some() {
                "command"
            } else {
                "shell"
            }))
        } else {
            None
        };
        let identity = tab
            .session_identity()
            .open(|| {
                if agent_kind.is_some() {
                    crate::terminal_setup::fresh_terminal_uid()
                } else {
                    crate::sessions::fresh_target().session_uid
                }
            })
            .identity;
        let task_session = tab.task_id.as_ref().map(|_| {
            tab.task_session_id
                .clone()
                .unwrap_or_else(TaskRecord::fresh_id)
        });
        let target = session::Target {
            session_uid: identity.session_uid,
            task_id: tab.task_id.clone(),
            task_session_id: task_session.clone(),
            ..crate::sessions::fresh_target()
        };
        let session_id = task_session
            .as_deref()
            .unwrap_or(&target.session_uid)
            .to_string();
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        let exists = |id: &str| {
            dirs::home_dir()
                .is_some_and(|home| claude_transcript_exists(&home.join(".claude/projects"), id))
        };
        if let Some(task) = &mut task {
            gitterm_core::task_host::prune_phantom_claude_conversations(task, exists);
        }
        let restored = if restore {
            gitterm_core::task_host::restored_startup(
                tab.startup_command.clone(),
                tab.chat_session_id.clone(),
                task.as_ref(),
                tab.task_session_id.as_deref(),
                |name| {
                    settings
                        .agent_presets
                        .iter()
                        .find(|p| p.name == name)
                        .and_then(|p| preset_backend(&p.name, &p.command))
                },
                exists,
                |command| match (&tab.task_id, &task_session, &self.servers) {
                    (Some(task), Some(session), Some(servers)) => {
                        gitterm_core::task_mcp::configure_codex_notify(
                            &command,
                            &servers
                                .task_mcp
                                .as_ref()
                                .expect("hosting task MCP")
                                .notify_endpoint(),
                            task,
                            session,
                        )
                    }
                    _ => command,
                },
            )
        } else {
            gitterm_core::task_host::RestoredStartup {
                startup_command: tab.startup_command.clone(),
                chat_session_id: tab.chat_session_id.clone(),
            }
        };
        let mut command = restored.startup_command;
        let mut chat_session_id = restored.chat_session_id;
        // The UID identifies a PTY that this desktop reserved in the agent.
        // Looking up that PTY cannot adopt a conversation in the Codex home.
        let reattach_terminal = restore
            && agent_kind.is_some()
            && tab
                .session_uid
                .as_deref()
                .and_then(|uid| uid.strip_prefix("pty-"))
                .is_some_and(|uid| uuid::Uuid::parse_str(uid).is_ok());
        let adoption = match (&command, agent_kind) {
            (Some(command), Some("codex")) => prepare_saved_codex(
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
        let mut targets = vec![cwd.clone()];
        if let Some(worktree) = task.as_ref().and_then(|t| t.worktree.path.clone()) {
            targets.push(worktree);
        }
        let authorized = self.authorize_process("Launch session", &targets)?;
        let process = (task.is_some() && command.is_some())
            .then(gitterm_core::worker_process::WorkerProcess::new)
            .transpose()?;
        let mut env = self.live_terminal_env(workspace, &cwd, &target.session_uid)?;
        if command
            .as_deref()
            .is_some_and(|command| provider_for_command(command) == WorkerProvider::Antigravity)
            && let (Some(task), Some(session)) = (&task, &task_session)
        {
            let notify = self
                .servers
                .as_ref()
                .and_then(|servers| servers.task_mcp.as_ref())
                .ok_or(SHUT_DOWN)?
                .notify_endpoint();
            env.push((
                gitterm_core::task_commands::mcp_protocol::WORKER_NOTIFY_URL_ENV.into(),
                format!("{notify}?task_id={}&session_id={session}", task.task_id).into(),
            ));
        }
        if let Some(process) = &process {
            env.push((
                gitterm_core::worker_process::PID_FILE_ENV.into(),
                process.pid_file().into(),
            ));
        }
        let runtime = command
            .as_deref()
            .map(|command| match &task {
                Some(task) => self.runtime_command(command, &cwd, &env, task, cx),
                None => Ok(self.ordinary_runtime_command(command, &cwd, workspace, true, cx)),
            })
            .transpose()?;
        self.host
            .services()
            .recheck(&authorized)
            .and_then(|()| {
                self.host
                    .services()
                    .recheck_git_work_trees(&authorized, &env)
            })
            .map_err(|e| e.notice().to_string())?;
        let needs_input = Arc::new(AtomicBool::new(false));
        let terminal = if let Some(kind) = agent_kind {
            use gitterm_terminal::AgentTerminalSource;
            let source = if reattach_terminal
                && matches!(kind, "codex" | "pi")
                && adopt_codex_session_id.is_none()
            {
                AgentTerminalSource::Attach {
                    session_id: gitterm_core::remote::launch::managed_terminal_id(&session_id)?,
                    stop_on_close: true,
                }
            } else {
                let launch = self.live_launch_spec(&cwd, runtime.as_deref(), &env)?;
                let workspace_uid = saved_workspace(workspace, cx)
                    .and_then(|workspace| workspace.workspace_uid.clone())
                    .unwrap_or_else(|| workspace.to_owned());
                let mut source = crate::terminal_setup::managed_start(
                    launch,
                    workspace_uid,
                    session_id.clone(),
                    kind.into(),
                    reattach_terminal,
                )?;
                if let AgentTerminalSource::Start { launch, .. } = &mut source {
                    launch.adopt_codex_session_id = adopt_codex_session_id;
                }
                source
            };
            let terminal = crate::terminal_setup::local_pty(source, cx);
            let view = make_host_terminal(
                |cx| {
                    crate::terminal_setup::launch_agent(
                        terminal,
                        crate::terminal_setup::Placement::Main,
                        cx,
                    )
                },
                cx.weak_entity(),
                &session_id,
                &needs_input,
                cx,
            );
            HostTerminal { view, group: None }
        } else {
            self.spawn_live_terminal(&cwd, runtime.as_deref(), env, &session_id, &needs_input, cx)?
        };
        if let Some(id) = conversation {
            self.terminal_conversations
                .insert(id, terminal.view.downgrade());
        }
        self.host.issue_caller(&target.session_uid);
        if let Some(task) = &task {
            self.host.issue_caller(&session_id);
            self.launched.insert(
                session_id.clone(),
                Launched {
                    task_id: task.task_id.clone(),
                    cwd: cwd.clone(),
                    provider: command.as_deref().and_then(launch_provider),
                    view: terminal.view.downgrade(),
                    target: target.clone(),
                    live: None,
                    needs_input,
                    closing: false,
                    shutdown_refused: tab.worker_shutdown_refused,
                    title: None,
                    watchdog: Default::default(),
                    progress_revision: 0,
                    process,
                },
            );
        }
        self.terminals.insert(session_id.clone(), terminal);
        Ok(TerminalLaunched {
            worker_attach: false,
            focus: true,
            session_id,
            title: task
                .as_ref()
                .map_or_else(|| "Terminal".into(), |t| t.title.clone()),
            cwd,
            startup_command: command,
            chat_session_id,
            target,
        })
    }

    fn live_terminal_env(
        &self,
        workspace: &str,
        cwd: &Path,
        session: &str,
    ) -> Result<Vec<(OsString, OsString)>, String> {
        self.live_terminal_env_for(workspace, cwd, session, Some(session))
    }

    fn live_terminal_env_for(
        &self,
        workspace: &str,
        cwd: &Path,
        browser_caller: &str,
        task_caller: Option<&str>,
    ) -> Result<Vec<(OsString, OsString)>, String> {
        let file = self.process_root().join("workspaces.json");
        let mut env: Vec<(OsString, OsString)> = match std::fs::read(&file) {
            Ok(bytes) => {
                let mut file = serde_json::from_slice::<
                    gitterm_core::workspace_config::WorkspacesFile,
                >(&bytes)
                .map_err(|error| {
                    format!("read workspace environment {}: {error}", file.display())
                })?;
                file.normalize_repos();
                file.workspace_env(workspace, Some(cwd))
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(format!(
                    "read workspace environment {}: {error}",
                    file.display()
                ));
            }
        };
        let servers = self.servers.as_ref().ok_or(SHUT_DOWN)?;
        if let Some(browser) = self.browser_connection() {
            env.extend(
                browser
                    .terminal_environment(Some(browser_caller))
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into())),
            );
        }
        if servers.task_available {
            env.extend(
                servers
                    .task_mcp
                    .as_ref()
                    .ok_or(SHUT_DOWN)?
                    .terminal_environment(task_caller)
                    .map(|(k, v)| (k.into(), v.into())),
            );
        }
        Ok(env)
    }

    /// Live worker lifecycle tick, separate from the delivery poll. Imported
    /// records carry no process authority and are never adopted or stopped.
    pub(crate) fn live_worker_tick(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() || self.is_shut_down() {
            return;
        }
        if !crate::safe_mode::active(cx) {
            self.poll_live_plan_limits(cx);
        }
        self.flush_task_progress(cx);
        self.persist_live_worker_identities();
        self.expire_live_worker_limits(cx);
        self.poll_task_watchdogs(cx);
        self.close_live_final_workers(cx);
        self.promote_queued_tasks(cx);
    }

    fn discard_unpublished_worker(
        &mut self,
        process: gitterm_core::worker_process::WorkerProcess,
    ) -> Result<(), String> {
        // Reap completed cleanups while retaining every grace period at quit.
        let mut pending = Vec::new();
        for stop in self.unpublished_stops.drain(..) {
            if stop.is_finished() {
                match stop.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => eprintln!("[tasks] stop unpublished worker: {error}"),
                    Err(_) => eprintln!("[tasks] unpublished worker shutdown panicked"),
                }
            } else {
                pending.push(stop);
            }
        }
        self.unpublished_stops = pending;
        if let Some(stop) = process.discard_unpublished()? {
            self.unpublished_stops.push(stop);
        }
        Ok(())
    }

    /// Iced's poll_plan_limits: same state, cadence, rollout source and
    /// serialized jobs. Admission reads this state even before a save completes.
    pub(super) fn poll_live_plan_limits(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.plan_limits.as_mut() else {
            return;
        };
        let Some(servers) = self.servers.as_mut() else {
            return;
        };
        state.evaluate(&[], chrono::Utc::now().timestamp());
        if let Some(job) = state.begin_scheduled_codex_read(std::time::Instant::now()) {
            let (done, result) = tokio::sync::oneshot::channel();
            servers.limits_jobs.retain(|job| !job.is_finished());
            servers.limits_jobs.push(servers.runtime.spawn(async move {
                _ = done.send(job.run().await);
            }));
            cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                let event = result.await.unwrap_or_else(|error| {
                    eprintln!("[plan-limits] Codex job failed: {error}");
                    gitterm_core::limits::PlanLimitsEvent::CodexRead(None)
                });
                _ = owner.update(cx, |owner, cx| owner.update_live_plan_limits(event, cx));
            })
            .detach();
        }
        self.save_live_plan_limits(cx);
    }

    pub(super) fn observe_claude_rate_limit(
        &mut self,
        reading: &gitterm_core::chat::types::RateLimitReading,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.plan_limits.as_mut()
            && state.observe_claude_rate_limit(reading)
        {
            state.evaluate(&[], chrono::Utc::now().timestamp());
            self.save_live_plan_limits(cx);
        }
    }

    fn save_live_plan_limits(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.plan_limits.as_mut() else {
            return;
        };
        let Some(servers) = self.servers.as_mut() else {
            return;
        };
        let path = gitterm_core::plan_limits::PlanLimitsFile::path_in(&self.iced_config);
        let Some(job) = state.begin_save(path) else {
            return;
        };
        let receipt = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .ok_or_else(|| "Live plan limits store unavailable".to_string())
            .and_then(|store| job.submit_to(&store.0));
        let (done, result) = tokio::sync::oneshot::channel();
        servers.limits_jobs.retain(|job| !job.is_finished());
        servers.limits_jobs.push(servers.runtime.spawn(async move {
            let saved = match receipt {
                Ok(receipt) => tokio::task::spawn_blocking(move || receipt.wait())
                    .await
                    .unwrap_or_else(|error| Err(format!("plan limits save task failed: {error}"))),
                Err(error) => Err(error),
            };
            _ = done.send(gitterm_core::limits::PlanLimitsEvent::Saved(saved));
        }));
        cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
            let event = result.await.unwrap_or_else(|error| {
                gitterm_core::limits::PlanLimitsEvent::Saved(Err(error.to_string()))
            });
            _ = owner.update(cx, |owner, cx| owner.update_live_plan_limits(event, cx));
        })
        .detach();
    }

    pub(crate) fn routing_pin_changed(
        &mut self,
        pin: Option<gitterm_core::plan_limits::RoutingPin>,
        cx: &mut Context<Self>,
    ) -> Option<gitterm_core::plan_limits::PlanLimitsFile> {
        self.update_live_plan_limits(gitterm_core::limits::PlanLimitsEvent::PinChanged(pin), cx);
        cx.notify();
        self.plan_limits.as_ref().map(|state| state.file().clone())
    }

    pub(super) fn update_live_plan_limits(
        &mut self,
        event: gitterm_core::limits::PlanLimitsEvent,
        cx: &mut Context<Self>,
    ) {
        if self.is_shut_down() {
            return;
        }
        let Some(state) = self.plan_limits.as_mut() else {
            return;
        };
        let before = state.file().clone();
        let drain = state.complete_event(
            event,
            &gitterm_core::plan_limits::PlanLimitsFile::path_in(&self.iced_config),
            chrono::Utc::now().timestamp(),
        );
        let changed = state.file() != &before;
        if drain {
            self.save_live_plan_limits(cx);
        }
        if changed {
            cx.notify();
        }
    }

    pub(super) fn persist_live_worker_identities(&mut self) {
        let Some(store) = self.host.store_mut().as_mut() else {
            return;
        };
        for (session, launched) in &mut self.launched {
            let Some(process) = &mut launched.process else {
                continue;
            };
            if process.persisted_identity.is_some() {
                continue;
            }
            let saved = (|| {
                let Some(identity) = process.launch_identity()? else {
                    return Ok(());
                };
                gitterm_core::worker_process::persist_identity_record(
                    store,
                    &launched.task_id,
                    session,
                    &identity,
                )?;
                process.persisted_identity = Some(identity);
                Ok::<_, String>(())
            })();
            if let Err(error) = saved {
                eprintln!("[tasks] persist worker launch for {session}: {error}");
            }
        }
    }

    fn expire_live_worker_limits(&mut self, cx: &mut Context<Self>) {
        let now = chrono::Utc::now();
        let Some(store) = self.host.store().as_ref() else {
            return;
        };
        let expired: Vec<_> = store.delegations().iter().filter_map(|delegation| {
            let gitterm_core::tasks::DelegationChild::TaskSession { task_id, task_session_id: Some(session), .. } = &delegation.child else { return None; };
            if !self.launched.contains_key(session) { return None; }
            let expired = match store.worker_time_limit(&delegation.delegation_id) {
                Ok(Some(timer)) => timer.remaining(now.timestamp_millis()).is_zero(),
                Ok(None) => false,
                Err(error) => { eprintln!("[delegation] cannot restore worker time limit: {error}; stopping worker"); true }
            };
            let place = store.get(task_id).and_then(|task| task.worktree.path.as_deref());
            expired.then(|| (delegation.delegation_id.clone(),
                gitterm_core::delegations::time_limit_message(delegation.options.time_limit_minutes.unwrap_or_default(), place, true),
                delegation.parent.session_uid.clone()))
        }).collect();
        for (id, message, parent) in expired {
            eprintln!("[delegation] {id}: {message}");
            if let Err(error) = self.writable_store().and_then(|store| {
                store
                    .stop_delegation_at_time_limit(&id, message, &now.to_rfc3339())
                    .map_err(|e| e.to_string())
            }) {
                eprintln!("[delegation] {id}: {error}");
            }
            cx.defer(move |cx| crate::notifications::worker_time_limit_reached(&parent, cx));
            self.request_finished_task_prs(&id, cx);
        }
    }

    /// Iced's request_finished_task_prs: invalidate only this recent task branch.
    pub(super) fn request_finished_task_prs(&self, id: &str, cx: &App) {
        let Some(prs) = cx.try_global::<crate::pr_live::LivePrs>() else {
            return;
        };
        let Some(store) = self.host.store().as_ref() else {
            return;
        };
        let Some(delegation) = store.delegation(id) else {
            return;
        };
        let uid_to_chat = self
            .delivery_chats(cx)
            .into_iter()
            .filter_map(|chat| Some((chat.session_uid, chat.chat_session_id?)))
            .collect();
        if let Some((_, branch)) = gitterm_core::work::pr_discovery::task_branch(
            store,
            delegation,
            chrono::Utc::now(),
            &uid_to_chat,
        ) {
            prs.request_task_branch(&branch);
        }
    }

    fn close_live_final_workers(&mut self, cx: &mut Context<Self>) {
        let ready = self
            .host
            .final_workers_ready(&self.delivery_chats(cx), self.auto_tell());
        let closing = self.start_final_worker_closes(&ready);
        let sessions: Vec<_> = closing
            .iter()
            .filter_map(|target| target.task_session_id.clone())
            .collect();
        let ended = self.host.store().as_ref().map_or_else(Vec::new, |store| {
            gitterm_core::task_host::closed_worker_task_outcomes(store, &sessions)
        });
        for (task, state) in ended {
            if self.task_live_besides_closing(&task) {
                continue;
            }
            if let Err(error) = self.writable_store().and_then(|store| {
                store
                    .record_lifecycle_signal(&task, state, None, &chrono::Utc::now().to_rfc3339())
                    .map_err(|error| error.to_string())
            }) {
                eprintln!("[tasks] finalize worker task {task}: {error}");
            }
        }
        for target in closing {
            let Some(session) = target.task_session_id.clone() else {
                continue;
            };
            let process = self
                .launched
                .get_mut(&session)
                .and_then(|launched| launched.process.take());
            cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        match process {
                            Some(process) => process.stop(),
                            None => {
                                Err("refuse worker shutdown: no launch record for this tab".into())
                            }
                        }
                    })
                    .await;
                let _ = owner.update(cx, |owner, cx| {
                    if owner.is_shut_down() {
                        return;
                    }
                    if let Err(error) = result {
                        if let Some(launched) = owner.launched.get_mut(&session) {
                            launched.closing = false;
                            launched.shutdown_refused = true;
                        }
                        eprintln!("[tasks] keep final worker {session} open: {error}");
                    } else if owner.terminals.contains_key(&session) {
                        owner.session_closed(&session, cx);
                    } else {
                        cx.emit(FinalWorkerClose { target });
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// The whole environment a task terminal's child gets: the fixture
    /// child environment naming `session_id`, with the terminal's own
    /// TERM/COLORTERM. The trust checks read this same list.
    fn terminal_child_env(
        &self,
        fixture: &Path,
        session_id: &str,
    ) -> Result<Vec<(OsString, OsString)>, String> {
        let mut env = self.fixture_child_env(fixture, Some(session_id))?;
        #[cfg(test)]
        if let Some(path) = &self.codex_search_path {
            env.retain(|(name, _)| name != "PATH");
            env.push(("PATH".into(), path.clone()));
        }
        // Every GPUI terminal gets the backend's TERM/COLORTERM (an agent
        // CLI needs TERM), so the child env is the same whatever the parent
        // has.
        env.retain(|(name, _)| !TERMINAL_SET.iter().any(|(set, _)| name == *set));
        env.extend(
            TERMINAL_SET
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into())),
        );
        Ok(env)
    }

    /// Iced's `create_tab_with_session_uid` command steps for a task launch:
    /// the provider's trust check and write against the environment the
    /// child gets (for Claude, the trust file its pinned CLAUDE_CONFIG_DIR
    /// names), then
    /// the guidelines and Claude in Chrome as the task's saved workspace
    /// sets it (Iced's `saved_ws` fallback; off unless switched on).
    fn runtime_command(
        &self,
        command: &str,
        worktree: &Path,
        env: &[(OsString, OsString)],
        task: &TaskRecord,
        cx: &App,
    ) -> Result<String, String> {
        let readable: Vec<(String, String)> = env
            .iter()
            .filter_map(|(name, value)| Some((name.to_str()?.into(), value.to_str()?.into())))
            .collect();
        let home = if self.is_live() {
            dirs::home_dir().ok_or("Cannot locate home for worker trust")?
        } else {
            runs::value_of(env, "HOME")
                .map(PathBuf::from)
                .ok_or("the fixture child has no HOME")?
        };
        let roots = self.trust_roots(cx);
        let command = command.trim();
        let command = if self.is_live() {
            gitterm_core::workers::task_trust_command(command, worktree, &home, &roots, &readable)?
        } else {
            match provider_for_command(command) {
                // Iced's validate_claude_trust_launch refuses any
                // CLAUDE_CONFIG_DIR, and the preview pins one so a fixture child
                // never reads the real ~/.claude: Iced's checks against the file
                // it pins, then Iced's trust write into that file, never outside
                // the preview root.
                WorkerProvider::Claude => {
                    let config =
                        gitterm_core::workers::claude_pinned_trust_file(command, &readable)?;
                    let config = self.roots.scoped(&config).map_err(|error| {
                        format!("the fixture's Claude trust file is outside the preview: {error}")
                    })?;
                    if let Some(main) =
                        gitterm_core::workers::claude_task_trust(worktree, &roots, &config)?
                    {
                        eprintln!(
                            "[tasks] accepted Claude workspace trust for {} in $CLAUDE_CONFIG_DIR/.claude.json",
                            main.display()
                        );
                    }
                    command.to_string()
                }
                WorkerProvider::Codex => {
                    gitterm_core::workers::validate_codex_trust_home(&home, &readable, |_| None)?;
                    match gitterm_core::workers::codex_task_trust(
                        command,
                        worktree,
                        &roots,
                        &home.join(".codex/config.toml"),
                    )? {
                        Some(value) => gitterm_core::workers::with_codex_trust(command, &value)?,
                        None => command.to_string(),
                    }
                }
                WorkerProvider::Other | WorkerProvider::Antigravity => command.to_string(),
            }
        };
        let command = if gitterm_core::guidelines::starts_a_harness(&command) {
            match self.launch_instructions(
                worktree,
                gitterm_core::guidelines::instruction_file_for_command(&command),
                &task.workspace.name,
                true,
                cx,
            ) {
                Some(guidelines) => {
                    gitterm_core::guidelines::configure_terminal_command(&command, &guidelines)
                }
                None => command,
            }
        } else {
            command
        };
        let chrome =
            saved_workspace(&task.workspace.name, cx).is_some_and(|ws| ws.claude_in_chrome);
        let command = gitterm_core::harness::claude::configure_terminal_chrome(&command, chrome);
        gitterm_core::task_host::command::worker_startup_command(&command)
    }

    /// Iced's `launch_instructions`: the change guidelines, the documents
    /// note of a work (TRU-191, from its saved workspace entry, as Iced
    /// reads a workspace that is not open) and, for an agent with the task
    /// tools, the Codex tools note. The note only names the work's folders;
    /// nothing is written there. The guidelines settings and file, and the
    /// combined file, live under the preview root (a missing guidelines
    /// file is written there from the default), so Iced's config dir is
    /// never written.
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
        if self.is_live()
            && let Some(places) = &places
            && let Err(error) = std::fs::create_dir_all(&places.docs_dir)
        {
            eprintln!(
                "[guidelines] cannot create the work's docs folder {}: {error}",
                places.docs_dir.display()
            );
        }
        gitterm_core::guidelines::launch_instructions(
            gitterm_core::guidelines::for_launch(root, cwd, workspace_off, instruction_file),
            places.as_ref(),
            task_tools,
            if self.is_live() { &instance_root } else { root },
        )
    }

    /// Iced's `write_task_brief`, under `<preview root>/task-briefs`.
    fn write_brief(
        &self,
        session_id: &str,
        task: &TaskRecord,
        report_back: Option<&str>,
    ) -> Result<PathBuf, String> {
        if self.is_live() {
            return gitterm_core::task_host::command::write_task_brief(
                self.process_root(),
                session_id,
                task,
                report_back,
            );
        }
        let dir = self.roots.root().join(BRIEFS);
        let path = dir.join(format!("{session_id}.md"));
        if path.display().to_string().contains('\'') {
            return Err(format!(
                "brief path {} contains a single quote and cannot be shell-quoted",
                path.display()
            ));
        }
        self.roots
            .create_private_dir(&dir)
            .map_err(|error| format!("create {}: {error}", dir.display()))?;
        let path = self
            .roots
            .scoped(&path)
            .map_err(|error| format!("brief {}: {error}", path.display()))?;
        std::fs::write(
            &path,
            format!(
                "{}\n\nGitTerm task session: {session_id}\n",
                gitterm_core::tasks::task_handoff_prompt(task, report_back),
            ),
        )
        .map_err(|error| format!("write {}: {error}", path.display()))?;
        Ok(path)
    }

    /// Iced's task facts for a launch, from Iced's settings and this host's
    /// sessions.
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
            slot_holders: self.slot_holders(cx),
            queue: self
                .host
                .launch_queue()
                .iter()
                .map(|entry| entry.task_id.clone())
                .collect(),
            concurrency_limit: settings.max_concurrent_local_tasks,
            directories: self.host.store().as_ref().map_or_else(Vec::new, |store| {
                store
                    .tasks()
                    .iter()
                    .filter_map(|task| task.worktree.path.as_ref())
                    .filter(|path| path.is_dir())
                    .cloned()
                    .collect()
            }),
            ..Default::default()
        }
    }

    /// Iced's `local_slot_holders`: running local tasks with a live session.
    fn slot_holders(&self, cx: &App) -> Vec<String> {
        let Some(store) = self.host.store().as_ref() else {
            return Vec::new();
        };
        let mut holders: Vec<String> = self
            .launched
            .iter()
            .filter(|(session, launched)| {
                self.session_live(session, cx)
                    && (!self.is_live() || self.live_session_working(session, launched))
            })
            .filter_map(|(_, launched)| store.get(&launched.task_id))
            .filter(|task| {
                task.executor == ExecutorTarget::Local && task.lifecycle == TaskLifecycle::Running
            })
            .map(|task| task.task_id.clone())
            .collect();
        holders.sort();
        holders.dedup();
        holders
    }

    /// Match Iced's worker_info: saved tab presence is not a live harness signal.
    pub(crate) fn worker_tab(
        &self,
        task: &str,
        session: Option<&str>,
        cx: &App,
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
        let launched = session
            .and_then(|id| self.launched.get(id))
            .filter(|launched| launched.task_id == task)?;
        Some(if launched.view.upgrade().is_none() {
            WorkerTab::Closed
        } else if session.is_some_and(|session| self.session_live(session, cx)) {
            match launched.live {
                Some(TaskSessionLiveState::AwaitingInput) => WorkerTab::AwaitingInput,
                Some(TaskSessionLiveState::Working) => WorkerTab::Working,
                None => WorkerTab::Idle,
            }
        } else {
            WorkerTab::Idle
        })
    }

    /// Whether launched session `session_id` still has a running terminal.
    pub(super) fn session_live(&self, session_id: &str, cx: &App) -> bool {
        self.launched
            .get(session_id)
            .and_then(|launched| launched.view.upgrade())
            .is_some_and(|view| view.read(cx).backend().state() == SessionState::Running)
    }

    /// Live launched sessions spending `provider`, for the plan limits.
    pub(super) fn running_workers(&self, provider: Provider, cx: &App) -> usize {
        self.launched
            .iter()
            .filter(|(session, launched)| {
                launched.provider == Some(provider)
                    && self.session_live(session, cx)
                    && (!self.is_live() || self.live_session_working(session, launched))
            })
            .count()
    }

    fn live_session_working(&self, session: &str, launched: &Launched) -> bool {
        gitterm_core::task_host::worker_session_is_working(
            self.host.store().as_ref(),
            &gitterm_core::task_host::WorkerSession {
                task_id: Some(&launched.task_id),
                task_session_id: Some(session),
                closing: launched.closing,
                shutdown_refused: launched.shutdown_refused,
                live: launched.live,
            },
        )
    }

    pub(super) fn owns_live_worker_session(&self, task: &str, session: &str) -> bool {
        self.launched
            .get(session)
            .is_some_and(|launched| launched.task_id == task && launched.view.upgrade().is_some())
    }

    /// Iced resolves a terminal caller through its owning workspace, even
    /// when the task worktree lives outside that workspace's home directory.
    pub(super) fn live_terminal_caller(
        &self,
        uid: &str,
        cx: &App,
    ) -> Option<gitterm_core::delegation_state::Caller> {
        if !self.is_live() {
            return None;
        }
        self.host
            .require_issued_caller(Some(uid), "Terminal")
            .ok()?;
        if let Some(caller) = self
            .terminal_callers
            .iter()
            .find(|c| c.target.session_uid == uid)
        {
            return Some(caller.clone());
        }
        let (session, launched) = self.launched.iter().find(|(_, launched)| {
            launched.target.session_uid == uid && launched.view.upgrade().is_some()
        })?;
        let task = self.host.store().as_ref()?.get(&launched.task_id)?;
        let WorkspaceLocationIdentity::Local { directory } = &task.workspace.location else {
            return None;
        };
        let workspace = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| {
                source
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.name == task.workspace.name)
            });
        let home = workspace.map_or_else(
            || directory.clone(),
            |workspace| PathBuf::from(workspace.home_dir()),
        );
        Some(gitterm_core::delegation_state::Caller {
            tab: gitterm_core::delegations::CallerTab {
                session_uid: uid.to_string(),
                chat_session_id: task
                    .sessions
                    .iter()
                    .find(|record| &record.task_session_id == session)
                    .and_then(|record| record.conversation.as_ref())
                    .map(|conversation| conversation.session_id.clone()),
                workspace: task.workspace.name.clone(),
                cwd: task.worktree.path.clone()?,
                remote: false,
                home: home.clone(),
                repos: workspace.map_or_else(Vec::new, |workspace| {
                    workspace.repos.iter().map(PathBuf::from).collect()
                }),
            },
            target: launched.target.clone(),
            workspace_uid: crate::layout::stable_path_hash(&home),
            local_root: Some(home),
        })
    }

    /// The local folders of Iced's workspaces, whose repositories a worker
    /// may be trusted in.
    fn trust_roots(&self, cx: &App) -> Vec<PathBuf> {
        cx.try_global::<crate::work_sidebar::IcedWorkSource>()
            .map_or(&[][..], |source| &source.workspaces[..])
            .iter()
            .filter(|ws| {
                matches!(
                    ws.location,
                    None | Some(
                        gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. }
                    )
                )
            })
            .flat_map(|ws| std::iter::once(&ws.dir).chain(&ws.repos))
            .map(PathBuf::from)
            .collect()
    }

    /// Quit: kill each unadopted terminal's process group, then reap the
    /// killed children on `reap`'s thread with the other runs.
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

/// Starts the child: `/bin/sh -c <command>` (a shell for a plain
/// terminal) with exactly `env` ([`TaskHostOwner::terminal_child_env`]).
/// Every inherited variable not in `env` is removed, and so are the ones
/// the PTY launcher would add.
fn spawn_terminal(
    cwd: &Path,
    command: Option<String>,
    env: Vec<(OsString, OsString)>,
    owner: gpui::WeakEntity<TaskHostOwner>,
    session_id: &str,
    needs_input: &Arc<AtomicBool>,
    cx: &mut App,
) -> Result<HostTerminal, String> {
    let mut overlay: HashMap<String, Option<String>> = HashMap::new();
    for (name, value) in env {
        let name = name
            .into_string()
            .map_err(|_| "the fixture child environment has a non-UTF-8 name".to_string())?;
        let value = value
            .into_string()
            .map_err(|_| format!("the fixture child variable {name} is not UTF-8"))?;
        overlay.insert(name, Some(value));
    }
    for (name, _) in std::env::vars_os() {
        let name = name
            .into_string()
            .map_err(|_| "an inherited variable has a non-UTF-8 name".to_string())?;
        overlay.entry(name).or_insert(None);
    }
    for name in LAUNCHER_SET {
        overlay.entry(name.into()).or_insert(None);
    }
    let launch = TerminalLaunch {
        cwd: Some(cwd.to_path_buf()),
        env: overlay,
        program: "/bin/sh".into(),
        args: command.map_or_else(Vec::new, |command| vec!["-c".into(), command]),
        ..Default::default()
    };
    spawn_terminal_launch(cwd, launch, owner, session_id, needs_input, cx)
}

#[cfg(test)]
fn spawn_terminal_launch(
    cwd: &Path,
    launch: TerminalLaunch,
    owner: gpui::WeakEntity<TaskHostOwner>,
    session_id: &str,
    needs_input: &Arc<AtomicBool>,
    cx: &mut App,
) -> Result<HostTerminal, String> {
    let view = make_host_terminal(
        |cx| crate::terminal_setup::launch(launch, crate::terminal_setup::Placement::Main, cx),
        owner,
        session_id,
        needs_input,
        cx,
    );
    let backend = view.read(cx).backend();
    if backend.child_pid().is_none() {
        let error = backend
            .status_message()
            .unwrap_or_else(|| "the task terminal did not start".into());
        return Err(format!(
            "Prepared {}, but the agent terminal could not start: {error}",
            cwd.display()
        ));
    }
    let group = backend.child_group().cloned();
    Ok(HostTerminal { view, group })
}

#[cfg(not(test))]
fn spawn_terminal_launch(
    _cwd: &Path,
    _launch: TerminalLaunch,
    _owner: gpui::WeakEntity<TaskHostOwner>,
    _session_id: &str,
    _needs_input: &Arc<AtomicBool>,
    _cx: &mut App,
) -> Result<HostTerminal, String> {
    Err("Task terminals require the owning GitTerm agent".into())
}

fn make_host_terminal(
    open: impl FnOnce(&mut Context<TerminalView>) -> TerminalView,
    owner: gpui::WeakEntity<TaskHostOwner>,
    session_id: &str,
    needs_input: &Arc<AtomicBool>,
    cx: &mut App,
) -> Entity<TerminalView> {
    // The pane that adopts the terminal delivers its events, so the exit
    // reaches the host once adopted. Deferred: the host reads the view.
    // shortcut: an unadopted terminal's exit is not seen (nothing delivers
    // its events); deliver them from the host if a launch can stay unadopted.
    let session_id = session_id.to_string();
    // Iced clears a tab's input-needed attention on any input written to it,
    // and the host sees the input ([`TaskHostOwner::terminal_input`]). The
    // callback has no context, so the input reaches the host over a
    // channel that closes with the view.
    let typed = needs_input.clone();
    let (input, mut inputs) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (input_owner, input_session) = (owner.clone(), session_id.clone());
    cx.spawn(async move |cx| {
        while inputs.recv().await.is_some() {
            if input_owner
                .update(cx, |owner, cx| owner.terminal_input(&input_session, cx))
                .is_err()
            {
                return;
            }
        }
    })
    .detach();
    let title_owner = owner.clone();
    let title_session = session_id.clone();
    cx.new(|cx| {
        open(cx)
            .with_exit_callback(move |_, cx| {
                let owner = owner.clone();
                let session_id = session_id.clone();
                cx.defer(move |cx| {
                    _ = owner.update(cx, |owner, cx| owner.terminal_exited(&session_id, cx));
                });
            })
            .with_title_callback(move |_, cx, title| {
                let title = title.to_string();
                let owner = title_owner.clone();
                let session = title_session.clone();
                cx.defer(move |cx| {
                    _ = owner.update(cx, |owner, cx| owner.terminal_title(&session, &title, cx));
                });
            })
            .with_input_callback(move || {
                typed.store(false, Ordering::Relaxed);
                _ = input.send(());
            })
    })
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

/// Iced's stored `startup_command` for a launched task tab (main.rs, after
/// `create_tab_with_session_uid`): a pre-assigned Claude session persists
/// as its resume command, so a restart reconnects instead of creating the
/// session again, and a worker keeps its model, effort and folders; any
/// other launch persists its brief-free command, so a restart never
/// re-submits the objective. A plain terminal has none.
fn persisted_startup_command(
    chat_session_id: Option<&str>,
    worker_model: Option<&str>,
    options: &gitterm_core::tasks::DelegationRunOptions,
    pre_injection: Option<String>,
) -> Option<String> {
    let Some(chat_session_id) = chat_session_id else {
        return pre_injection;
    };
    let model = worker_model
        .map(|model| format!("--model {model} "))
        .unwrap_or_default();
    let resume = format!("claude {model}--resume {chat_session_id}");
    Some(
        gitterm_core::workers::with_launch_options(&resume, options.effort, &options.add_dirs)
            .unwrap_or_else(|error| {
                // The launch command took the same options, so this cannot
                // refuse; Iced keeps the plain resume if it ever does.
                eprintln!("[tasks] worker resume command for {chat_session_id}: {error}");
                resume
            }),
    )
}

/// The extra folders of `command`, when a fixture restore may run it
/// (issue 86): only in the form GPUI's own launch saves
/// ([`persisted_startup_command`]) or the restore rewrite returns. The
/// executable is the plain word `claude`, `codex` or `pi`, never a path,
/// a quoted name or a wrapper such as `env`; the other words are one of
/// `presets`' own arguments for that executable plus only the options
/// GPUI writes, in the forms it writes them, each written as GPUI writes
/// it ([`gitterm_core::workers::shell_word`]). Preset arguments that could
/// name a folder outside the restored one (a `/`, `\` or `..`) are refused,
/// not checked: the restore cannot tell which of them are folders. Any
/// other command is an error, so the restore keeps a plain shell.
fn restorable_add_dirs(
    command: &str,
    presets: &[&str],
    task_id: &str,
    session_id: &str,
) -> Result<Vec<PathBuf>, String> {
    // Plain shell words only, so the split below is the shell's.
    let add_dirs = gitterm_core::workers::launch_add_dirs(command)
        .map_err(|error| format!("its extra folders cannot be checked: {error}"))?;
    let not_gpuis = || "it is not in the form GPUI saves".to_string();
    let executable = command.split_whitespace().next().unwrap_or_default();
    if !["claude", "codex", "pi"].contains(&executable) {
        return Err(not_gpuis());
    }
    let words = shell_words::split(command).map_err(|_| not_gpuis())?;
    let args = &words[1..];
    // The preset's own arguments sit together among GPUI's options, as the
    // preset's own text; a restore rewrite may have none of them.
    let mut rests = vec![(Vec::new(), "")];
    rests.extend(presets.iter().filter_map(|preset| {
        let preset_words = shell_words::split(preset).ok()?;
        let (first, text) = preset.trim().split_once(char::is_whitespace)?;
        // A comment-only preset parses to no words at all.
        let rest = preset_words.get(1..)?.to_vec();
        let may_name_a_folder = rest
            .iter()
            .any(|word| word.contains(['/', '\\']) || word.contains(".."));
        (first == executable && !rest.is_empty() && !may_name_a_folder).then(|| (rest, text.trim()))
    }));
    let written = |words: &[&str]| -> Vec<String> {
        words
            .iter()
            .map(|word| gitterm_core::workers::shell_word(word))
            .collect()
    };
    for (rest, text) in rests {
        let starts: Vec<usize> = if rest.is_empty() {
            vec![0]
        } else {
            (0..args.len().saturating_sub(rest.len() - 1))
                .filter(|&start| args[start..start + rest.len()] == rest[..])
                .collect()
        };
        for start in starts {
            let before: Vec<&str> = args[..start].iter().map(String::as_str).collect();
            let after: Vec<&str> = args[start + rest.len()..]
                .iter()
                .map(String::as_str)
                .collect();
            let mut as_written = vec![executable.to_string()];
            as_written.extend(written(&before));
            as_written.extend((!text.is_empty()).then(|| text.to_string()));
            as_written.extend(written(&after));
            let others = [before, after].concat();
            if as_written.join(" ") == command.trim()
                && gpui_options(executable, &others, task_id, session_id)
            {
                return Ok(add_dirs);
            }
        }
    }
    Err(not_gpuis())
}

/// Whether `args` are only options GPUI writes on an `executable` command:
/// `--add-dir <absolute folder>` ([`gitterm_core::workers::with_launch_options`],
/// one folder each), the model ([`gitterm_core::workers::with_model_flag`]),
/// the effort, Claude's `--resume`/`--session-id <id>`, pi's
/// `--session <id>`, Codex's `resume <id>` last and its notify hook
/// ([`gitterm_core::task_mcp::configure_codex_notify`] for this task
/// session). Each but `--add-dir` at most once.
fn gpui_options(executable: &str, args: &[&str], task_id: &str, session_id: &str) -> bool {
    use gitterm_core::tasks::ReasoningEffort::{High, Low, Max, Medium, Xhigh};
    let is_id = |id: &str| {
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    let mut seen = Vec::new();
    for (index, pair) in args.chunks(2).enumerate() {
        let (option, value) = (pair[0], pair.get(1).copied().unwrap_or(""));
        let known = match (executable, option) {
            (_, "--add-dir") => Path::new(value).is_absolute(),
            ("claude", "--model") | ("codex", "-m") => gitterm_core::workers::is_model_name(value),
            ("claude", "--effort") => [Low, Medium, High, Xhigh, Max]
                .iter()
                .any(|effort| value == effort.label()),
            ("codex", "-c") => [Low, Medium, High, Xhigh]
                .iter()
                .any(|effort| value == effort.codex_config_value()),
            ("claude", "--resume" | "--session-id") | ("pi", "--session") => is_id(value),
            ("codex", "resume") => (index + 1) * 2 == args.len() && is_id(value),
            ("codex", "--config") => is_gpui_codex_notify(value, task_id, session_id),
            _ => false,
        };
        if !known || (option != "--add-dir" && seen.contains(&option)) {
            return false;
        }
        seen.push(option);
    }
    !(seen.contains(&"--resume") && seen.contains(&"--session-id"))
}

/// Whether `id` is in the form GPUI makes task and task session ids
/// ([`TaskRecord::fresh_id`]): a lowercase hyphenated UUID.
fn is_gpui_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_digit() || matches!(c, 'a'..='f'),
        })
}

/// Whether `value` is the `notify=[…]` override
/// [`gitterm_core::task_mcp::configure_codex_notify`] writes for this task
/// session, with any loopback notify endpoint (each run has its own port).
fn is_gpui_codex_notify(value: &str, task_id: &str, session_id: &str) -> bool {
    const ENDPOINT: &str = "GITTERMNOTIFYENDPOINT";
    let written =
        gitterm_core::task_mcp::configure_codex_notify("codex", ENDPOINT, task_id, session_id);
    let Some((before, after)) = shell_words::split(&written)
        .ok()
        .and_then(|words| words.get(2).cloned())
        .and_then(|word| {
            let (before, after) = word.split_once(ENDPOINT)?;
            Some((before.to_string(), after.to_string()))
        })
    else {
        return false;
    };
    let Some(endpoint) = value
        .strip_prefix(before.as_str())
        .and_then(|rest| rest.strip_suffix(after.as_str()))
    else {
        return false;
    };
    ["http://127.0.0.1:", "http://[::1]:"].iter().any(|host| {
        endpoint
            .strip_prefix(host)
            .and_then(|rest| rest.strip_suffix("/notify"))
            .is_some_and(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
    })
}

/// Iced's `claude_session_exists`, under the fixture child's Claude
/// `projects` dir instead of ~/.claude: Claude writes
/// `<projects>/<cwd-slug>/<id>.jsonl` on the first message. An id that is
/// not a plain name never names a file.
pub(super) fn claude_transcript_exists(projects: &Path, session_id: &str) -> bool {
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return false;
    }
    let file = format!("{session_id}.jsonl");
    std::fs::read_dir(projects).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().join(&file).is_file())
    })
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

/// Iced's `command_accepts_initial_prompt`.
fn accepts_initial_prompt(command: &str, backend: Option<HarnessConversationBackend>) -> bool {
    backend.is_some() || provider_for_command(command) == WorkerProvider::Antigravity
}

/// Iced's `command_with_initial_prompt`: only the brief's quote-checked
/// path is embedded.
fn command_with_initial_prompt(command: &str, brief: &Path) -> String {
    let flag = if provider_for_command(command) == WorkerProvider::Antigravity {
        " --prompt-interactive"
    } else {
        ""
    };
    format!("{command}{flag} \"$(cat '{}')\"", brief.display())
}

/// Iced's `with_preassigned_session_id`: a new Claude launch gets a session
/// id, and a preset naming one keeps it.
pub(crate) fn with_preassigned_session_id(command: &str) -> (String, Option<String>) {
    gitterm_core::workers::with_preassigned_session_id(command)
}

#[cfg(test)]
impl TaskHostOwner {
    pub(crate) fn test_set_terminal_needs_input(&mut self, session: &str, needs_input: bool) {
        self.launched[session]
            .needs_input
            .store(needs_input, Ordering::Relaxed);
    }
    pub(crate) fn test_plan_limits(&mut self) -> &mut gitterm_core::limits::PlanLimitsState {
        self.plan_limits.as_mut().unwrap()
    }
    pub(crate) fn test_reset_plan_limits(&mut self, root: &Path) {
        self.plan_limits = Some(gitterm_core::limits::PlanLimitsState::load(root));
    }
    pub(crate) fn test_claude_limit(
        &mut self,
        reading: &gitterm_core::chat::types::RateLimitReading,
        cx: &mut Context<Self>,
    ) {
        self.observe_claude_rate_limit(reading, cx);
    }
    pub(crate) fn test_set_terminal_idle(&mut self, session: &str) {
        self.launched.get_mut(session).unwrap().live = None;
    }
    pub(crate) fn test_terminal_input(&mut self, session: &str, cx: &mut Context<Self>) {
        self.terminal_input(session, cx);
    }
    pub(crate) fn test_terminal_exited(&mut self, session: &str, cx: &mut Context<Self>) {
        self.terminal_exited(session, cx);
    }
    pub(crate) fn test_worker_counts(&self, cx: &App) -> (usize, usize) {
        (
            self.slot_holders(cx).len(),
            self.running_workers(Provider::Codex, cx),
        )
    }

    /// Stores `delegation` as this host's own worker, as DelegateTask will.
    pub(crate) fn own_worker(&mut self, delegation: gitterm_core::tasks::Delegation) {
        let targets: Vec<PathBuf> = match &delegation.child {
            gitterm_core::tasks::DelegationChild::TaskSession { task_id, .. } => {
                self.task_worktree(task_id)
            }
            _ => Vec::new(),
        };
        let authorized = self
            .authorize_process("task_launch_session", &targets)
            .expect("the worker's task is in a fixture");
        let id = delegation.delegation_id.clone();
        self.writable_store()
            .unwrap()
            .insert_delegation(delegation)
            .unwrap();
        self.own_delegations.insert(id, authorized);
    }
    /// Sessions whose terminal the host still owns.
    pub(crate) fn pause_live_worker_tick(&mut self) {
        self._workers = None;
    }

    pub(crate) fn test_worker_identity(
        &mut self,
        session: &str,
        replace_birth: Option<&str>,
    ) -> bool {
        let Some(launched) = self.launched.get_mut(session) else {
            return false;
        };
        let Some(identity) = launched
            .process
            .as_mut()
            .and_then(|process| process.persisted_identity.as_mut())
        else {
            return false;
        };
        if let Some(birth) = replace_birth {
            identity.birth = birth.into();
        }
        true
    }

    pub(crate) fn test_worker_stop_refused(&self, session: &str) -> bool {
        self.launched
            .get(session)
            .is_some_and(|launched| launched.shutdown_refused)
    }

    pub(crate) fn host_terminals(&self) -> Vec<String> {
        self.terminals.keys().cloned().collect()
    }
    /// The environment a launch of `session` in `worktree` gives its child.
    pub(crate) fn launch_env(&self, worktree: &Path, session: &str) -> Vec<(String, String)> {
        let fixture = self.fixture_of(worktree, "test").unwrap();
        let env = self.terminal_child_env(&fixture, session).unwrap();
        env.into_iter()
            .map(|(name, value)| (name.into_string().unwrap(), value.into_string().unwrap()))
            .collect()
    }
}

/// Iced main.rs:4411/20817: restore oldest queued tasks, fail missing presets.
pub(super) fn restore_task_launch_queue(host: &mut TaskHost, config: &Path) -> Result<()> {
    let presets = crate::workspace_config::load_iced_settings_from(config).agent_presets;
    let store = host.store_mut().as_mut().context(STORE_UNAVAILABLE)?;
    if !presets.iter().any(|preset| preset.name == "Gemini") {
        store.migrate_queued_gemini_presets()?;
    }
    let mut queued: Vec<_> = store
        .tasks()
        .iter()
        .filter(|task| task.lifecycle == TaskLifecycle::Queued)
        .map(|task| {
            (
                task.task_id.clone(),
                task.updated_at.clone(),
                task.harness.clone(),
            )
        })
        .collect();
    queued.sort_by(|a, b| a.1.cmp(&b.1));
    let mut launches = Vec::new();
    for (task_id, _, harness) in queued {
        let index = match harness.as_ref().map(|harness| &harness.kind) {
            Some(HarnessKind::TerminalPreset { preset_name }) => presets.iter()
                .position(|preset| &preset.name == preset_name)
                .ok_or_else(|| format!("Queued task agent preset {preset_name:?} is unavailable; select an agent to restart it")),
            _ => Err("Queued task has no supported terminal preset; select an agent to restart it".into()),
        };
        match index {
            Ok(index) => launches.push(gitterm_core::task_host::QueuedTaskLaunch {
                task_id,
                preset_idx: Some(index),
                origin: TaskLaunchOrigin::Agent,
                user_model_choice: false,
            }),
            Err(error) => {
                store.record_lifecycle_signal(
                    &task_id,
                    TaskLifecycle::Failed,
                    Some(error),
                    &chrono::Utc::now().to_rfc3339(),
                )?;
            }
        }
    }
    host.restore_launch_queue(launches);
    Ok(())
}

#[cfg(test)]
mod saved_form_tests {
    use super::*;
    use gitterm_core::tasks::{DelegationRunOptions, ReasoningEffort};

    const ENDPOINT: &str = "http://127.0.0.1:4242/notify";

    fn check(command: &str) -> Result<Vec<PathBuf>, String> {
        restorable_add_dirs(command, &["claude", "codex --yolo", "pi"], "t-1", "s-1")
    }

    /// Issue 86: what GPUI's launch saves and the restore rewrite returns
    /// runs, with its folders.
    #[test]
    fn gpui_saved_forms_are_restorable() {
        let options = DelegationRunOptions {
            effort: Some(ReasoningEffort::High),
            add_dirs: vec![PathBuf::from("/w/notes"), PathBuf::from("/w/my notes")],
            ..Default::default()
        };
        let claude = persisted_startup_command(Some("abc"), Some("opus"), &options, None).unwrap();
        assert_eq!(
            check(&claude),
            Ok(vec![
                PathBuf::from("/w/notes"),
                PathBuf::from("/w/my notes")
            ])
        );
        let codex = gitterm_core::workers::with_model_flag("codex --yolo", "gpt-6").unwrap();
        let codex =
            gitterm_core::workers::with_launch_options(&codex, options.effort, &options.add_dirs)
                .unwrap();
        let codex = gitterm_core::task_mcp::configure_codex_notify(&codex, ENDPOINT, "t-1", "s-1");
        assert_eq!(check(&codex).map(|dirs| dirs.len()), Ok(2));
        let resume = gitterm_core::task_mcp::configure_codex_notify(
            "codex resume x-1",
            ENDPOINT,
            "t-1",
            "s-1",
        );
        for command in [
            "claude",
            "claude --session-id abc",
            "claude --resume abc",
            "claude --model opus",
            "codex",
            "codex --yolo",
            "pi",
            "pi --session p-1",
            &resume,
        ] {
            assert_eq!(check(command), Ok(vec![]), "{command}");
        }
    }

    /// Issue 86 F1: a wrapper, a quoted or pathed executable, an option GPUI
    /// never writes, or a notify hook for another session or host is not
    /// restorable.
    #[test]
    fn other_forms_are_not_restorable() {
        let elsewhere =
            gitterm_core::task_mcp::configure_codex_notify("codex", ENDPOINT, "t-1", "s-2");
        let remote = gitterm_core::task_mcp::configure_codex_notify(
            "codex",
            "http://example.test:80/notify",
            "t-1",
            "s-1",
        );
        for command in [
            "env codex --cd /outside",
            "co'dex'",
            "\"codex\"",
            "/usr/bin/codex",
            "codex --cd /outside",
            "codex -C /outside",
            "codex --add-dir /a /b",
            "codex --add-dir relative",
            "codex --model gpt-6",
            "codex resume x-1 --cd /outside",
            "codex resume x-1 -m gpt-6",
            "codex --yolo --yolo",
            "claude --model opus --model sonnet",
            "claude --resume a --session-id b",
            "claude --effort extreme",
            "claude --dangerously-skip-permissions",
            "pi --resume",
            elsewhere.as_str(),
            remote.as_str(),
        ] {
            assert!(check(command).is_err(), "{command}");
        }
    }

    /// F2: preset arguments that could name a folder outside the restored
    /// one are refused, not checked; others still restore.
    #[test]
    fn preset_arguments_that_may_name_a_folder_are_not_restorable() {
        for preset in [
            "pi --session-dir /outside",
            "codex -C ../up",
            "claude --settings 'a\\b'",
        ] {
            assert!(
                restorable_add_dirs(preset, &[preset], "t-1", "s-1").is_err(),
                "{preset}"
            );
        }
        assert_eq!(
            restorable_add_dirs(
                "pi --no-tools --session p-1",
                &["pi --no-tools"],
                "t-1",
                "s-1"
            ),
            Ok(vec![])
        );
    }

    /// A comment-only preset parses to no words; it is skipped, not a panic.
    #[test]
    fn a_comment_only_preset_is_skipped() {
        assert_eq!(
            restorable_add_dirs("codex", &["codex # disabled"], "t-1", "s-1"),
            Ok(vec![])
        );
        assert_eq!(
            restorable_add_dirs("codex", &["# disabled preset"], "t-1", "s-1"),
            Ok(vec![])
        );
    }

    /// F3: a word GPUI writes bare (or quotes only as `shell_word` does)
    /// but saved quoted another way is not GPUI's saved form.
    #[test]
    fn a_form_quoted_unlike_gpui_is_not_restorable() {
        for command in [
            "claude --resume 'abc'",
            "claude --model \"opus\"",
            "codex --add-dir '/w/notes'",
            "pi --session p\\-1",
        ] {
            assert!(check(command).is_err(), "{command}");
        }
    }
}
