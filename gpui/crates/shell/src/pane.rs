use crate::{
    data::{SessionKind, ShellData, WorkspaceId},
    terminal_setup::{self, Placement},
    theme::Palette,
};
use gitterm_gpui_chat::{ChatView, events::parse_fixture};
use gitterm_terminal::{TerminalLaunch, TerminalView};
use gpui::*;
use gpui_component::button::Button;
use gpui_component::dock::{BasePanel, Panel, PanelEvent, PanelInfo, PanelState};
use std::rc::Rc;

#[path = "git_view.rs"]
pub(crate) mod git_view;

pub const PANEL_NAME: &str = "GitTermShellPane";
#[derive(Clone)]
pub enum PaneKind {
    IcedSession(String),
    Terminal,
    CenterTerminal(std::path::PathBuf, Option<(String, bool)>),
    BottomTerminal(std::path::PathBuf, Option<(String, bool)>),
    StoppedTerminal(std::path::PathBuf, bool),
    Chat,
    PreviewChat(Entity<crate::chat::ChatPane>),
    Git,
    Files,
    Content(Entity<crate::content::window::ContentWindow>),
    Review(Entity<gitterm_gpui_review::ReviewView>),
}
impl From<SessionKind> for PaneKind {
    fn from(kind: SessionKind) -> Self {
        match kind {
            SessionKind::Terminal => Self::Terminal,
            SessionKind::Chat => Self::Chat,
        }
    }
}
pub enum PaneContent {
    IcedSession(String),
    Terminal(Entity<TerminalView>),
    Chat(Entity<ChatView>),
    PreviewChat(Entity<crate::chat::ChatPane>),
    Git,
    Files,
    Content(Entity<crate::content::window::ContentWindow>),
    Review(Entity<gitterm_gpui_review::ReviewView>),
    Error(String),
}

enum PlainTerminalStart {
    Agent(gitterm_terminal::AgentTerminal),
    #[cfg(test)]
    Desktop(TerminalLaunch),
}
pub struct Pane {
    pub(crate) session: Option<gitterm_core::session::Target>,
    pub(crate) runtime_session: Option<crate::SessionId>,
    pub id: String,
    pub title: String,
    pub(crate) notification_chat_title: Option<String>,
    pub content: PaneContent,
    /// Imported DTO owned by this runtime pane, including unmounted native agents.
    pub(crate) imported_tab: Option<gitterm_core::workspace_config::WorkspaceTabConfig>,
    pub(crate) bottom_extra: Option<serde_json::Map<String, serde_json::Value>>,
    pub(crate) startup_command: Option<String>,
    pub(crate) chat_session_id: Option<String>,
    pub(crate) terminal_title: Option<String>,
    terminal_input_answered: bool,
    center_terminal: bool,
    /// This terminal owns an attach bridge, not the task worker.
    pub(crate) worker_attach: bool,
    pub(crate) transient_terminal: bool,
    pub(crate) exited: bool,
    pub(crate) exit_pending: bool,
    pub(crate) terminal_cwd: Option<std::path::PathBuf>,
    /// Iced's restored tracked cwd, until the local shell reports a new cwd.
    pub(crate) terminal_saved_dir: Option<std::path::PathBuf>,
    pub(crate) cwd_dirty: bool,
    pub(crate) browser_owner_label: Option<String>,
    pub(crate) workspace: WorkspaceId,
    data: Rc<dyn ShellData>,
    focus: FocusHandle,
    files: Option<Entity<crate::files_view::FilesView>>,
    pub(crate) git: Option<Entity<git_view::GitView>>,
    _terminal_events: Option<Subscription>,
    _quit: Subscription,
    _release: Subscription,
}
impl Pane {
    pub(crate) fn watch_terminal_input(view: &Entity<TerminalView>, cx: &mut Context<Self>) {
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        let watched = view.downgrade();
        view.update(cx, |view, _| {
            view.add_input_callback(move || {
                _ = send.send(());
            })
        });
        cx.spawn(async move |pane, cx| {
            while receive.recv().await.is_some() {
                if pane.update(cx, |pane, cx| {
                    if matches!(&pane.content, PaneContent::Terminal(view) if view.downgrade() == watched) { pane.terminal_input(cx); }
                }).is_err() { break; }
            }
        }).detach();
    }
    pub(crate) fn terminal_input(&mut self, cx: &mut Context<Self>) {
        self.terminal_input_answered = true;
        if let Some(owner) = self.data.local_owner()
            && let Some(session) = self.runtime_session
        {
            owner.update(cx, |owner, cx| {
                owner.dispatch(
                    crate::workspace_status::Intent::Input {
                        workspace: self.workspace,
                        session,
                    },
                    std::time::Instant::now(),
                    cx,
                )
            });
        }
        cx.notify();
    }
    #[cfg(test)]
    pub(crate) fn terminal_attention_reason(
        &self,
    ) -> Option<gitterm_core::attention::AttentionReason> {
        let reason = self
            .terminal_title
            .as_deref()
            .and_then(gitterm_core::attention::terminal_title_attention_reason);
        reason.filter(|reason| {
            !self.terminal_input_answered
                || *reason != gitterm_core::attention::AttentionReason::HumanInputRequired
        })
    }
    pub(crate) fn terminal_title_changed(&mut self, title: &str, cx: &mut Context<Self>) {
        self.terminal_input_answered = false;
        self.terminal_title = Some(title.into());
        if let Some(cwd) = title_directory(title, dirs::home_dir().as_deref()) {
            self.terminal_directory_changed(&cwd, cx);
        }
    }

    pub(crate) fn watch_launch_location(
        &self,
        view: &Entity<gitterm_terminal::TerminalView>,
        cx: &mut Context<Self>,
    ) {
        let target = self.session.clone();
        Self::watch_launch_target(target, view, cx);
    }

    fn watch_launch_target(
        target: Option<gitterm_core::session::Target>,
        view: &Entity<gitterm_terminal::TerminalView>,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe(
            view,
            move |pane, _, location: &gitterm_terminal::LaunchLocation, cx| {
                if pane.session != target {
                    return;
                }
                let mut changed = false;
                if pane.browser_owner_label.is_some() {
                    let label = crate::browser::bottom_label(
                        location.git_root.as_deref().unwrap_or(&location.cwd),
                    );
                    if pane.browser_owner_label.as_ref() != Some(&label) {
                        pane.browser_owner_label = Some(label);
                        changed = true;
                    }
                }
                if pane.terminal_cwd.as_ref() != Some(&location.cwd) {
                    pane.terminal_directory_changed(&location.cwd, cx);
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            },
        )
        .detach();
    }

    pub(crate) fn terminal_directory_changed(
        &mut self,
        cwd: &std::path::Path,
        cx: &mut Context<Self>,
    ) {
        self.cwd_dirty |= self.terminal_cwd.as_deref() != Some(cwd);
        self.terminal_cwd = Some(cwd.into());
        self.terminal_saved_dir = None;
        if let Some(owner) = self.data.local_owner()
            && let Some(session) = self.runtime_session
        {
            owner.update(cx, |owner, cx| {
                owner.terminal_directory_changed(self.workspace, session, cwd.into(), cx)
            });
        }
    }

    pub(crate) fn workspace_dir(&self, cx: &App) -> Option<std::path::PathBuf> {
        self.data
            .local_owner()
            .and_then(|owner| {
                owner
                    .read(cx)
                    .iced_workspace(self.workspace)
                    .map(|saved| saved.dir.clone().into())
            })
            .or_else(|| self.data.terminal_cwd(self.workspace, cx))
    }
    pub(crate) fn with_runtime_session(mut self, id: crate::SessionId) -> Self {
        self.runtime_session = Some(id);
        self
    }

    pub fn new(
        id: String,
        title: String,
        kind: PaneKind,
        workspace: WorkspaceId,
        data: Rc<dyn ShellData>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = matches!(
            kind,
            PaneKind::Terminal | PaneKind::CenterTerminal(..) | PaneKind::BottomTerminal(..)
        )
        .then(|| {
            let mut target = crate::sessions::fresh_target();
            // Restore the caller before launch env and callbacks capture it.
            if let PaneKind::CenterTerminal(_, Some((uid, _)))
            | PaneKind::BottomTerminal(_, Some((uid, _))) = &kind
            {
                target.session_uid = uid.clone();
            } else {
                target.session_uid = terminal_setup::fresh_terminal_uid();
            }
            target
        });
        let content = match kind.clone() {
            PaneKind::IcedSession(text) => PaneContent::IcedSession(text),
            PaneKind::StoppedTerminal(..) => PaneContent::Error("Terminal stopped".into()),
            PaneKind::Terminal | PaneKind::CenterTerminal(..) | PaneKind::BottomTerminal(..) => {
                let launch = TerminalLaunch {
                    cwd: match &kind {
                        PaneKind::CenterTerminal(cwd, _) | PaneKind::BottomTerminal(cwd, _) => {
                            Some(cwd.clone())
                        }
                        _ => data.terminal_cwd(workspace, cx).or_else(dirs::home_dir),
                    },
                    ..Default::default()
                };
                // Headless fixtures must not run host rc/session-restore scripts.
                #[cfg(test)]
                let launch = TerminalLaunch {
                    program: "/bin/zsh".into(),
                    args: vec!["-d".into(), "-f".into(), "-i".into()],
                    ..launch
                };
                let launch = if let Some(host) = cx
                    .try_global::<crate::task_host::GpuiTaskHost>()
                    .map(|h| h.0.clone())
                    .filter(|h| h.read(cx).is_live())
                {
                    let name = data
                        .workspaces(cx)
                        .into_iter()
                        .find(|w| w.id == workspace)
                        .map(|w| w.name)
                        .unwrap_or_default();
                    match host.read(cx).live_terminal_launch(
                        &name,
                        launch.cwd.as_deref().expect("local cwd"),
                        None,
                        session.as_ref().expect("terminal identity"),
                        matches!(kind, PaneKind::BottomTerminal(..)),
                        cx,
                    ) {
                        Ok(launch) => launch,
                        Err(error) => {
                            return Self::new(
                                id,
                                title,
                                PaneKind::IcedSession(format!("Terminal: {error}")),
                                workspace,
                                data,
                                window,
                                cx,
                            );
                        }
                    }
                } else {
                    launch
                };
                let preview = data
                    .local_owner()
                    .and_then(|owner| owner.read(cx).preview());
                if let Err(error) = crate::preview::executable(
                    preview.as_deref(),
                    gitterm_core::preview::Effect::Terminal,
                    launch
                        .cwd
                        .as_deref()
                        .unwrap_or(std::path::Path::new("<terminal>")),
                ) {
                    PaneContent::Error(error.to_string())
                } else if launch.cwd.is_none() {
                    PaneContent::Error(format!("Start terminal {title}: cannot resolve HOME"))
                } else {
                    let pane = cx.weak_entity();
                    let cwd_pane = pane.clone();
                    let exit_pane = pane.clone();
                    let title_target = session.clone();
                    let exit_target = session.clone();
                    let cwd_target = session.clone();
                    let (workspace_name, workspace_uid) = data
                        .local_owner()
                        .and_then(|owner| {
                            let saved = owner.read(cx).iced_workspace(workspace)?;
                            Some((saved.name.clone(), saved.workspace_uid.clone()))
                        })
                        .unwrap_or_else(|| (format!("gpui-workspace-{}", workspace.token()), None));
                    let uid = &session.as_ref().expect("terminal identity").session_uid;
                    let start_agent = |launch| {
                        let catalog_workspace = workspace_uid.is_some()
                            && cx
                                .try_global::<crate::workspace_config::LiveWorkspaces>()
                                .is_some_and(|live| live.0.uses_agent_catalog());
                        terminal_setup::managed_start(
                            launch,
                            workspace_uid.unwrap_or(workspace_name),
                            uid.clone(),
                            "shell".into(),
                            matches!(
                                kind,
                                PaneKind::CenterTerminal(_, Some((_, true)))
                                    | PaneKind::BottomTerminal(_, Some((_, true)))
                            ),
                            catalog_workspace,
                            crate::chat::policy::is_live(cx),
                        )
                        .map(|source| {
                            PlainTerminalStart::Agent(terminal_setup::local_pty(source, cx))
                        })
                    };
                    #[cfg(test)]
                    let view = if cx
                        .try_global::<terminal_setup::ExerciseAgentShell>()
                        .is_some()
                    {
                        start_agent(launch)
                    } else {
                        Ok(PlainTerminalStart::Desktop(launch))
                    };
                    #[cfg(not(test))]
                    let view = start_agent(launch);
                    let view = match view {
                        Ok(view) => view,
                        Err(error) => {
                            return Self::new(
                                id,
                                title,
                                PaneKind::IcedSession(format!("Terminal: {error}")),
                                workspace,
                                data,
                                window,
                                cx,
                            );
                        }
                    };
                    let placement = if matches!(kind, PaneKind::BottomTerminal(..)) {
                        Placement::Bottom
                    } else {
                        Placement::Main
                    };
                    PaneContent::Terminal(cx.new(|cx| {
                        match view {
                            PlainTerminalStart::Agent(terminal) => {
                                terminal_setup::launch_agent(terminal, placement, &title, cx)
                            }
                            #[cfg(test)]
                            PlainTerminalStart::Desktop(launch) => {
                                terminal_setup::launch(launch, Placement::Main, cx)
                            }
                        }
                        .with_title_callback(move |_, cx, title| {
                            let _ = pane.update(cx, |pane, cx| {
                                if pane.session != title_target {
                                    return;
                                }
                                pane.terminal_title_changed(title, cx);
                                cx.notify();
                            });
                        })
                        .with_exit_callback(move |_, cx| {
                            _ = exit_pane.update(cx, |pane, cx| {
                                if pane.session != exit_target {
                                    return;
                                }
                                pane.mark_exited(cx);
                                cx.notify();
                            });
                        })
                        .with_cwd_callback(move |_, cx, cwd| {
                            let _ = cwd_pane.update(cx, |pane, cx| {
                                if pane.session != cwd_target {
                                    return;
                                }
                                pane.terminal_directory_changed(cwd, cx);
                                cx.notify();
                            });
                        })
                    }))
                }
            }
            PaneKind::Chat => PaneContent::Chat(cx.new(|cx| {
                ChatView::new(
                    parse_fixture(include_str!("../../chat/fixtures/showcase.jsonl"))
                        .expect("bundled synthetic showcase fixture is valid"),
                    window,
                    cx,
                )
            })),
            PaneKind::PreviewChat(view) => PaneContent::PreviewChat(view),
            PaneKind::Git => PaneContent::Git,
            PaneKind::Files => PaneContent::Files,
            PaneKind::Content(view) => PaneContent::Content(view),
            PaneKind::Review(view) => PaneContent::Review(view),
        };
        if let PaneContent::Terminal(view) = &content {
            Self::watch_launch_target(session.clone(), view, cx);
        }
        let terminal_cwd = match &kind {
            PaneKind::CenterTerminal(cwd, _)
            | PaneKind::BottomTerminal(cwd, _)
            | PaneKind::StoppedTerminal(cwd, _) => Some(cwd.clone()),
            PaneKind::Terminal => data.terminal_cwd(workspace, cx).or_else(dirs::home_dir),
            _ => None,
        };
        if let PaneContent::Error(error) = &content {
            eprintln!("{error}");
        }
        if let PaneContent::Terminal(view) = &content {
            Self::watch_terminal_input(view, cx);
        }
        let terminal_events = if matches!(
            kind,
            PaneKind::CenterTerminal(..) | PaneKind::BottomTerminal(..) | PaneKind::Terminal
        ) {
            if let PaneContent::Terminal(view) = &content {
                Some(cx.observe_in(view, window, |_, view, window, cx| {
                    let view = view.clone();
                    // Callbacks update this pane, so deliver after its observer releases it.
                    window.defer(cx, move |window, cx| {
                        view.update(cx, |view, cx| view.process_events(window, cx));
                    });
                }))
            } else {
                None
            }
        } else {
            None
        };
        let bottom_extra = matches!(kind, PaneKind::BottomTerminal(..)).then(|| {
            serde_json::Map::from_iter([(
                "session_uid".to_owned(),
                session
                    .as_ref()
                    .expect("bottom terminal identity")
                    .session_uid
                    .clone()
                    .into(),
            )])
        });
        Self {
            runtime_session: None,
            session: match &kind {
                PaneKind::PreviewChat(view) => Some(view.read(cx).target()),
                _ => session,
            },
            _terminal_events: terminal_events,
            _release: cx.on_release(|pane: &mut Self, cx| pane.revoke_caller(cx)),
            _quit: cx.on_app_quit(|pane: &mut Self, cx| {
                pane.revoke_caller(cx);
                if let Some(barrier) = cx.try_global::<crate::lifetime::Barrier>().cloned()
                    && let PaneContent::Terminal(view) = &pane.content
                {
                    if pane.transient_terminal {
                        if let Some(completion) =
                            view.update(cx, |view, _| view.backend_mut().close_for_shutdown())
                        {
                            barrier.register("run-terminal", move || {
                                completion
                                    .recv_timeout(std::time::Duration::from_secs(10))?
                                    .map_err(anyhow::Error::msg)?;
                                Ok(())
                            });
                        }
                    } else {
                        let backend = view.update(cx, |view, _| {
                            std::mem::replace(
                                view.backend_mut(),
                                gitterm_terminal::Backend::empty(),
                            )
                        });
                        barrier.register("terminal-pty", move || {
                            drop(backend);
                            Ok(())
                        });
                    }
                }
                std::future::ready(())
            }),
            id,
            title,
            content,
            terminal_title: None,
            terminal_input_answered: false,
            imported_tab: None,
            bottom_extra,
            startup_command: None,
            chat_session_id: None,
            notification_chat_title: None,
            center_terminal: matches!(
                kind,
                PaneKind::CenterTerminal(..) | PaneKind::StoppedTerminal(_, true)
            ),
            worker_attach: false,
            transient_terminal: false,
            exited: matches!(kind, PaneKind::StoppedTerminal(..)),
            exit_pending: false,
            terminal_cwd,
            terminal_saved_dir: None,
            cwd_dirty: false,
            browser_owner_label: match &kind {
                PaneKind::BottomTerminal(cwd, _) => Some(crate::browser::bottom_label(cwd)),
                _ => None,
            },
            workspace,
            data: data.clone(),
            focus: cx.focus_handle(),
            git: matches!(kind, PaneKind::Git)
                .then(|| cx.new(|cx| git_view::GitView::new(workspace, data.clone(), cx))),
            files: matches!(kind, PaneKind::Files).then(|| {
                cx.new(|cx| crate::files_view::FilesView::new(workspace, data.clone(), cx))
            }),
        }
    }
    pub(crate) fn session_target(&self, cx: &App) -> Option<gitterm_core::session::Target> {
        self.session_target_ref(cx).cloned()
    }

    pub(crate) fn session_target_ref<'a>(
        &'a self,
        cx: &'a App,
    ) -> Option<&'a gitterm_core::session::Target> {
        match &self.content {
            PaneContent::PreviewChat(view) => Some(view.read(cx).target_ref()),
            _ => self.session.as_ref(),
        }
    }
    /// The task session this pane holds: a chat's live target, else the
    /// terminal's (a B10b task terminal).
    pub(crate) fn task_session(&self, cx: &App) -> Option<gitterm_core::session::Target> {
        self.session_target(cx)
            .filter(|target| target.task_id.is_some())
    }
    /// Iced's tab attention `HumanInputRequired` on the launched task
    /// terminal this pane holds.
    pub(crate) fn needs_input(&self, cx: &App) -> bool {
        self.session
            .as_ref()
            .and_then(|target| target.task_session_id.as_deref())
            .zip(cx.try_global::<crate::task_host::GpuiTaskHost>())
            .is_some_and(|(session, host)| host.0.read(cx).needs_input(session))
    }
    /// The dock tab's title: Iced's tab label leads with `● ` while its
    /// session needs input.
    pub(crate) fn dock_title(&self, cx: &App) -> String {
        let title = self.tab_title();
        if self.needs_input(cx) {
            format!("● {title}")
        } else {
            title
        }
    }
    /// The folder the pane's session runs in: a chat's working folder, else
    /// the terminal's.
    pub(crate) fn task_folder(&self, cx: &App) -> Option<std::path::PathBuf> {
        match &self.content {
            PaneContent::PreviewChat(view) => Some(view.read(cx).cwd().to_path_buf()),
            _ => self.terminal_cwd.clone(),
        }
    }
    fn revoke_caller(&self, cx: &App) {
        if let Some(target) = &self.session {
            crate::task_host::revoke_caller(&target.session_uid, cx);
            if let Some(session) = &target.task_session_id {
                crate::task_host::revoke_caller(session, cx);
            }
        }
    }
    /// An adopted terminal's child exited: as the exit callback of a pane's
    /// own terminal marks it.
    pub(crate) fn mark_exited(&mut self, cx: &App) {
        self.revoke_caller(cx);
        self.exited = true;
        self.exit_pending = true;
    }
    pub(crate) fn terminal_alive(&self) -> bool {
        matches!(self.content, PaneContent::Terminal(_)) && !self.exited
    }
    pub(crate) fn close_terminal(&mut self, cx: &mut App) {
        self.revoke_caller(cx);
        if let PaneContent::Terminal(view) = &self.content {
            view.update(cx, |view, _| view.backend_mut().cancel());
        }
    }
    /// Whole-session teardown, distinct from core's terminal StopTurn no-op.
    pub(crate) fn stop_target(&mut self, target: &gitterm_core::session::Target, cx: &mut App) {
        self.teardown_target(target, false, cx);
    }
    pub(crate) fn detach_target(&mut self, target: &gitterm_core::session::Target, cx: &mut App) {
        self.teardown_target(target, true, cx);
    }
    fn teardown_target(
        &mut self,
        target: &gitterm_core::session::Target,
        detach: bool,
        cx: &mut App,
    ) {
        if self.session.as_ref() != Some(target) {
            return;
        }
        if let PaneContent::PreviewChat(view) = &self.content {
            view.update(cx, |view, cx| {
                if detach {
                    view.detach_for_move(cx);
                } else {
                    view.close(cx);
                }
            });
        }
        if detach && let PaneContent::Terminal(view) = &self.content {
            self.revoke_caller(cx);
            view.update(cx, |view, _| view.backend_mut().detach());
        } else {
            self.close_terminal(cx);
        }
        self.session = None;
        self.content = PaneContent::Error("Terminal stopped".into());
        self._terminal_events = None;
        self.exited = true;
    }
    pub(crate) fn resume_terminal(
        &mut self,
        restore: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cwd) = self.terminal_cwd.clone() else {
            return;
        };
        if (restore && self.session.is_some())
            || (!restore
                && (!self.exited
                    || self.transient_terminal
                    || self
                        .session
                        .as_ref()
                        .is_some_and(|target| target.task_id.is_some())))
        {
            return;
        }
        if !restore {
            self.close_terminal(cx);
        }
        let mut bottom_extra = self.bottom_extra.take();
        let runtime_session = self.runtime_session;
        *self = Self::new(
            self.id.clone(),
            self.title.clone(),
            if self.center_terminal {
                PaneKind::CenterTerminal(cwd, None)
            } else {
                let saved_uid = bottom_extra
                    .as_ref()
                    .and_then(|extra| extra.get("session_uid"))
                    .and_then(serde_json::Value::as_str);
                let target = saved_uid.filter(|_| restore).map(|uid| (uid.into(), true));
                PaneKind::BottomTerminal(cwd, target)
            },
            self.workspace,
            self.data.clone(),
            window,
            cx,
        );
        self.runtime_session = runtime_session;
        if let Some(target) = &self.session
            && let Some(extra) = &mut bottom_extra
        {
            extra.insert("session_uid".into(), target.session_uid.clone().into());
        }
        if bottom_extra.is_some() {
            self.bottom_extra = bottom_extra;
        }
    }
    pub(crate) fn bottom_terminal_config(
        &self,
        cx: &App,
    ) -> Option<gitterm_core::workspace_config::BottomTerminalConfig> {
        let dir = self.task_folder(cx)?;
        let mut extra = self.bottom_extra.clone().unwrap_or_default();
        if let Some(target) = &self.session {
            extra.insert("session_uid".into(), target.session_uid.clone().into());
            // Only older caller IDs need a separate record that the agent
            // has taken ownership. New IDs already encode that provenance.
            if !target.session_uid.starts_with("pty-") && !target.session_uid.starts_with("bottom-")
            {
                extra.insert("agent_pty".into(), true.into());
            }
        }
        Some(gitterm_core::workspace_config::BottomTerminalConfig {
            extra,
            dir: dir.to_string_lossy().into_owned(),
        })
    }
    #[cfg(test)]
    pub(crate) fn status_view(&self, cx: &App) -> crate::data::GitStatus {
        self.data.status(self.workspace, cx)
    }
    pub(crate) fn notification_terminal_title(&self) -> Option<&str> {
        self.terminal_title.as_deref()
    }
    pub(crate) fn tab_title(&self) -> String {
        if matches!(self.content, PaneContent::Terminal(_)) {
            let title = self
                .terminal_title
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or(&self.title);
            if self.center_terminal {
                return if self.exited {
                    format!("{title} · Exited")
                } else {
                    title.to_string()
                };
            }
            match &self.terminal_cwd {
                Some(cwd) => format!("{title} · {}", cwd.display()),
                None => title.to_string(),
            }
        } else {
            self.title.clone()
        }
    }
}
impl Focusable for Pane {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.content {
            PaneContent::Terminal(view) => view.read(cx).focus_handle().clone(),
            PaneContent::Chat(view) => view.focus_handle(cx),
            PaneContent::PreviewChat(view) => view.focus_handle(cx),
            PaneContent::Review(view) => view.focus_handle(cx),
            _ => self.focus.clone(),
        }
    }
}
impl EventEmitter<PanelEvent> for Pane {}
impl EventEmitter<crate::sessions::PaneAction> for Pane {}
impl BasePanel for Pane {
    fn on_removed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = &self.session {
            cx.emit(crate::sessions::PaneAction::Removed(target.clone()));
        }
    }
    fn panel_name(&self) -> &'static str {
        PANEL_NAME
    }
    fn dump(&self, _: &App) -> PanelState {
        PanelState {
            panel_name: PANEL_NAME.into(),
            children: vec![],
            info: PanelInfo::panel(serde_json::json!(self.id)),
        }
    }
}
impl Panel for Pane {
    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.dock_title(cx)
    }
    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}
impl Render for Pane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        crate::idle_redraw_tests::PANE_RENDERS
            .with_borrow_mut(|counts| *counts.entry(cx.entity_id()).or_default() += 1);
        let p = Palette::current(cx);
        let body = div()
            .id("pane-body")
            .track_focus(&self.focus)
            .size_full()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .bg(rgb(p.base))
            .text_color(rgb(p.text));
        let update = matches!(&self.content, PaneContent::Terminal(view)
            if matches!(view.read(cx).backend().state(), gitterm_terminal::SessionState::Error(message)
                if message == gitterm_core::remote::content::UPDATE_AGENT));
        let resume = (self.exited
            && !update
            && !self.transient_terminal
            && self.terminal_cwd.is_some()
            && !matches!(&self.content, PaneContent::Terminal(view)
                if matches!(view.read(cx).backend().state(), gitterm_terminal::SessionState::ReadOnly(_)))
            && self
                .session
                .as_ref()
                .is_none_or(|target| target.task_id.is_none()))
        .then(|| {
            Button::new("resume-terminal")
                .label("Resume")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(crate::sessions::PaneAction::Resume)))
        });
        match &self.content {
            PaneContent::Terminal(view) => div()
                .id(SharedString::from(self.id.clone()))
                .debug_selector({
                    let id = self.id.clone();
                    move || id
                })
                .size_full()
                .min_h_0()
                .child({
                    let terminal_action = if update {
                        Some(
                            Button::new("terminal-agent-update")
                                .label("Update agent")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(crate::sessions::PaneAction::AgentUpdate)
                                })),
                        )
                    } else {
                        resume
                    };
                    match terminal_action {
                        None => view.clone().into_any_element(),
                        Some(resume) => div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .child(resume)
                            .child(div().flex_1().min_h_0().child(view.clone()))
                            .into_any_element(),
                    }
                }),
            PaneContent::PreviewChat(view) => div()
                .id("preview-chat-pane")
                .size_full()
                .min_h_0()
                .child(view.clone()),
            PaneContent::Chat(view) => div()
                .id(SharedString::from(self.id.clone()))
                .debug_selector({
                    let id = self.id.clone();
                    move || id
                })
                .size_full()
                .min_h_0()
                .child(view.clone()),
            PaneContent::Review(view) => div()
                .id("review-pane")
                .size_full()
                .min_h_0()
                .child(view.clone()),
            PaneContent::Content(view) => div().id("content-pane").size_full().min_h_0().child(
                crate::content::window::ContentWindow::body(view, &self.id, cx),
            ),
            PaneContent::IcedSession(text) => body.child(text.clone()),
            PaneContent::Error(error) => body
                .text_color(rgb(p.red))
                .child(error.clone())
                .children(resume),
            PaneContent::Git => div()
                .id("git-left-view")
                .size_full()
                .min_h_0()
                .children(self.git.clone()),
            PaneContent::Files => div()
                .id("files-left-view")
                .size_full()
                .min_h_0()
                .children(self.files.clone()),
        }
    }
}

impl crate::Shell {
    /// Mount the retained Git subview when the Work repo route is selected.
    pub(crate) fn git_sidebar(
        &self,
        sidebar: Stateful<Div>,
        state: &crate::WorkspaceDock,
    ) -> Stateful<Div> {
        sidebar.child(
            div().flex_1().min_h_0().child(
                state.panes[&format!("workspace-{}-git", state.workspace.layout_key)].clone(),
            ),
        )
    }
}

// Iced's TabState::extract_dir_from_title: only existing absolute/home paths.
fn title_directory(title: &str, home: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let try_path = |s: &str| {
        let s = s.trim();
        let path = if s == "~" {
            home?.to_path_buf()
        } else if let Some(rest) = s.strip_prefix("~/") {
            home?.join(rest)
        } else if s.starts_with('/') {
            s.into()
        } else {
            return None;
        };
        path.is_dir().then_some(path)
    };
    if let Some((start, _)) = title.split_once(" (")
        && let Some(path) = try_path(start)
    {
        return Some(path);
    }
    if let Some(path) = try_path(title) {
        return Some(path);
    }
    for sep in ['—', ':'] {
        for part in title.split(sep) {
            let part = part.split_once(" (").map_or(part, |(start, _)| start);
            if let Some(path) = try_path(part) {
                return Some(path);
            }
        }
    }
    None
}
