//! Iced's turn-end title refresh and snapshot housekeeping, independent of selection.
use super::*;
use std::{
    cell::RefCell,
    collections::HashSet,
    path::Path,
    time::{Duration, Instant},
};

const SNAPSHOT_SWEEP: Duration = Duration::from_secs(3600);

#[cfg(test)]
#[path = "quit_tests.rs"]
mod quit_tests;

fn snapshot_job(
    root: PathBuf,
    workspaces: Vec<gitterm_core::workspace_config::WorkspaceConfig>,
    chats: Option<Vec<String>>,
) -> SnapshotJob {
    Box::new(move |control| {
        let roots = gitterm_core::turn_snapshots::SnapshotRoots::new(
            root.join("turn-snapshots"),
            std::env::temp_dir(),
        )?;
        let dirs = workspaces
            .iter()
            .filter(|w| {
                !w.is_legacy_remote()
                    && matches!(
                        w.location,
                        None | Some(
                            gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. }
                        )
                    )
            })
            .flat_map(|w| &w.tabs)
            .map(|t| PathBuf::from(t.repo_dir.as_ref().unwrap_or(&t.dir)))
            .collect();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("snapshot maintenance runtime: {e}"))?
            .block_on(gitterm_core::turn_snapshots::maintain_cancellable(
                &roots,
                gitterm_core::chat_facts::facts_dir(&root),
                dirs,
                chats,
                control,
            ))
    })
}

impl RuntimeShutdown {
    fn enqueue_snapshot_maintenance(&self, job: SnapshotJob) -> Result<(), String> {
        self.sender
            .send(ShutdownCommand::SnapshotMaintenance(job))
            .map_err(|_| "snapshot maintenance queue stopped".to_string())
    }
}

impl ChatPane {
    pub(super) fn cleanup_turn_snapshots(&self, cx: &gpui::App) {
        if !self.controller.live || self.remote.is_some() {
            return;
        }
        let Some(tab) = &self.live_tab else {
            return;
        };
        let Some(id) = self.chat_session_id() else {
            return;
        };
        let workspaces = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .map(|s| s.workspaces.to_vec())
            .unwrap_or_default();
        if let Err(error) = self.shutdown.enqueue_snapshot_maintenance(snapshot_job(
            tab.services.state_root().into(),
            workspaces,
            Some(vec![id]),
        )) {
            eprintln!("[turns] cleanup failed: {error}");
        }
    }
}

#[derive(Default)]
struct TitleRefresh {
    loaded_at: Option<Instant>,
    loading: bool,
}
impl TitleRefresh {
    fn begin(&mut self, now: Instant) -> bool {
        if self.loading
            || self
                .loaded_at
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(30))
        {
            return false;
        }
        self.loading = true;
        true
    }
}

impl crate::Shell {
    pub(crate) fn watch_chat_background(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live_chat_enabled(cx) {
            return;
        }
        let watched = Rc::new(RefCell::new(HashSet::new()));
        let titles = Rc::new(RefCell::new(TitleRefresh::default()));
        self.watch_turn_titles(&watched, &titles, window, cx);
        let owner = self.owner.clone();
        self._subscriptions
            .push(cx.observe_in(&owner, window, move |shell, _, window, cx| {
                shell.watch_turn_titles(&watched, &titles, window, cx);
            }));
        if crate::safe_mode::active(cx) {
            return;
        }
        self.sweep_turn_snapshots(cx);
        cx.spawn(async move |shell, cx| {
            loop {
                cx.background_executor().timer(SNAPSHOT_SWEEP).await;
                if shell
                    .update(cx, |shell, cx| shell.sweep_turn_snapshots(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    /// Iced's mark_parked_done also cleans saved chats with no loaded pane.
    pub(crate) fn cleanup_done_snapshots(
        &self,
        saved: &crate::workspace_config::LiveWorkspaceSaved,
        cx: &gpui::App,
    ) {
        let workspace = &saved.workspace;
        if workspace.done_at.is_none()
            || workspace.is_legacy_remote()
            || !matches!(
                workspace.location,
                None | Some(gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. })
            )
        {
            return;
        }
        let Some(source) = cx.try_global::<crate::work_sidebar::IcedWorkSource>() else {
            return;
        };
        let chats: Vec<_> = workspace
            .chats
            .iter()
            .cloned()
            .chain(workspace.tabs.iter().filter_map(|tab| {
                tab.chat_session_id.clone().or_else(|| {
                    matches!(
                        tab.agent_config,
                        Some(gitterm_core::chat::types::AgentBackendConfig::Pi { .. })
                    )
                    .then(|| tab.session_uid.clone())
                    .flatten()
                })
            }))
            .collect();
        for chat in self.owner.read(cx).chats.values() {
            let chat = chat.read(cx);
            let owns_tab = workspace
                .tabs
                .iter()
                .any(|tab| tab.session_uid.as_deref() == Some(&chat.controller.target.session_uid));
            if (owns_tab || chat.chat_session_id().is_some_and(|id| chats.contains(&id)))
                && let Some(runtime) = &chat.controller.runtime
            {
                runtime.close_turn_snapshots();
            }
        }
        let mut workspaces = source.workspaces.to_vec();
        workspaces.extend(saved.closed.clone());
        workspaces.push(workspace.clone());
        if let Err(error) = self
            .owner
            .read(cx)
            .chat_shutdown
            .enqueue_snapshot_maintenance(snapshot_job(
                source.config.clone(),
                workspaces,
                Some(chats),
            ))
        {
            eprintln!("[turns] cleanup failed: {error}");
        }
    }

    fn sweep_turn_snapshots(&self, cx: &gpui::App) {
        let Some(source) = cx.try_global::<crate::work_sidebar::IcedWorkSource>() else {
            return;
        };
        if let Err(error) = self
            .owner
            .read(cx)
            .chat_shutdown
            .enqueue_snapshot_maintenance(snapshot_job(
                source.config.clone(),
                source.workspaces.to_vec(),
                None,
            ))
        {
            eprintln!("[turns] cleanup failed: {error}");
        }
    }

    fn watch_turn_titles(
        &mut self,
        watched: &Rc<RefCell<HashSet<gpui::EntityId>>>,
        titles: &Rc<RefCell<TitleRefresh>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chats: Vec<_> = self.owner.read(cx).chats.values().cloned().collect();
        for chat in chats {
            if !watched.borrow_mut().insert(chat.entity_id()) {
                continue;
            }
            self._subscriptions
                .push(cx.observe_in(&chat, window, move |shell, chat, _, cx| {
                    let (uid, current) = {
                        let chat = chat.read(cx);
                        (chat.target().session_uid, chat.chat_session_id())
                    };
                    shell.sync_chat_title_identity(&uid, current, cx);
                }));
            let titles = titles.clone();
            self._subscriptions.push(cx.subscribe_in(
                &chat,
                window,
                move |shell, chat, _: &TurnEnded, window, cx| {
                    let (remote, uid, current) = {
                        let chat = chat.read(cx);
                        (
                            chat.is_remote(),
                            chat.target().session_uid,
                            chat.chat_session_id(),
                        )
                    };
                    shell.sync_chat_title_identity(&uid, current.clone(), cx);
                    if remote || current.is_none() {
                        return;
                    }
                    let untitled =
                        shell
                            .workspaces
                            .iter()
                            .flat_map(|w| w.panes.values())
                            .any(|pane| {
                                let pane = pane.read(cx);
                                pane.session.as_ref().is_some_and(|t| t.session_uid == uid)
                                    && pane.notification_chat_title.is_none()
                            });
                    if !untitled || !titles.borrow_mut().begin(Instant::now()) {
                        return;
                    }
                    #[cfg(not(test))]
                    let home = dirs::home_dir();
                    #[cfg(test)]
                    let home = shell.find_home.clone();
                    shell.refresh_turn_titles(home, titles.clone(), window, cx);
                },
            ));
        }
    }

    fn sync_chat_title_identity(&mut self, uid: &str, current: Option<String>, cx: &mut gpui::App) {
        for workspace in &mut self.workspaces {
            for session in &mut workspace.sessions {
                let Some(pane) = workspace.panes.get(&crate::session_pane_id(session.id)) else {
                    continue;
                };
                if !pane
                    .read(cx)
                    .session
                    .as_ref()
                    .is_some_and(|t| t.session_uid == uid)
                    || pane.read(cx).chat_session_id == current
                {
                    continue;
                }
                let fallback = match &pane.read(cx).content {
                    crate::pane::PaneContent::PreviewChat(chat) => {
                        let chat = chat.read(cx);
                        let dir = chat
                            .live_tab
                            .as_ref()
                            .map_or(chat.cwd(), |tab| Path::new(&tab.tab.dir));
                        gitterm_core::checkout_name::repo_name(dir)
                    }
                    _ => continue,
                };
                session.title = fallback.clone();
                pane.update(cx, |pane, cx| {
                    pane.chat_session_id = current.clone();
                    pane.notification_chat_title = None;
                    pane.title = fallback;
                    cx.notify();
                });
            }
        }
    }

    fn refresh_turn_titles(
        &mut self,
        home: Option<PathBuf>,
        state: Rc<RefCell<TitleRefresh>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = cx.try_global::<crate::work_sidebar::IcedWorkSource>() else {
            state.borrow_mut().loading = false;
            return;
        };
        let config = source.config.clone();
        let mut bindings = Vec::new();
        for workspace in &self.workspaces {
            for session in &workspace.sessions {
                let Some(pane) = workspace.panes.get(&crate::session_pane_id(session.id)) else {
                    continue;
                };
                let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
                    continue;
                };
                if chat.read(cx).is_remote() {
                    continue;
                }
                if let Some(id) = chat.read(cx).chat_session_id() {
                    bindings.push((
                        workspace.workspace.id,
                        session.id,
                        pane.clone(),
                        session.title.clone(),
                        id,
                    ));
                }
            }
        }
        cx.spawn_in(window, async move |shell, cx| {
            let titles = cx
                .background_executor()
                .spawn(async move {
                    home.map(|home| crate::workspace_config::read_iced_chat_index(&config, &home))
                        .unwrap_or_default()
                        .into_iter()
                        .map(|entry| (entry.id, entry.title))
                        .collect::<HashMap<_, _>>()
                })
                .await;
            state.borrow_mut().loading = false;
            state.borrow_mut().loaded_at = Some(Instant::now());
            _ = shell.update_in(cx, |shell, _, cx| {
                for (workspace, id, pane, previous, conversation) in bindings {
                    let Some(title) = titles.get(&conversation) else {
                        continue;
                    };
                    let Some(workspace) = shell
                        .workspaces
                        .iter_mut()
                        .find(|w| w.workspace.id == workspace)
                    else {
                        continue;
                    };
                    if workspace.panes.get(&crate::session_pane_id(id)) != Some(&pane) {
                        continue;
                    }
                    let current = match &pane.read(cx).content {
                        crate::pane::PaneContent::PreviewChat(chat) => {
                            chat.read(cx).chat_session_id()
                        }
                        _ => None,
                    };
                    if let Some(session) = workspace.sessions.iter_mut().find(|s| s.id == id)
                        && current.as_deref() == Some(&conversation)
                        && session.title == previous
                    {
                        session.title = title.clone();
                        pane.update(cx, |pane, cx| {
                            pane.title = title.clone();
                            pane.notification_chat_title = Some(title.clone());
                            cx.notify();
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
