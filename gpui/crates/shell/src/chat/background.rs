//! Iced's turn-end title refresh and snapshot housekeeping, independent of selection.
use super::*;
use std::{
    cell::RefCell,
    collections::HashSet,
    time::{Duration, Instant},
};

const SNAPSHOT_SWEEP: Duration = Duration::from_secs(3600);

fn snapshot_job(
    root: PathBuf,
    workspaces: Vec<gitterm_core::workspace_config::WorkspaceConfig>,
    chats: Option<Vec<String>>,
) -> FactsJob {
    Box::new(move || {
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
            .block_on(gitterm_core::turn_snapshots::maintain(
                &roots,
                gitterm_core::chat_facts::facts_dir(&root),
                dirs,
                chats,
            ))
    })
}

impl RuntimeShutdown {
    fn enqueue_snapshot_maintenance(&self, job: FactsJob) -> Result<(), String> {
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
            .map(|s| s.workspaces.clone())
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
                source.workspaces.clone(),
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
            let titles = titles.clone();
            self._subscriptions.push(cx.subscribe_in(
                &chat,
                window,
                move |shell, chat, _: &TurnEnded, window, cx| {
                    let chat = chat.read(cx);
                    if chat.is_remote() {
                        return;
                    }
                    if chat.chat_session_id().is_none() {
                        return;
                    }
                    let uid = chat.target().session_uid;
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
                    if let Some(session) = workspace.sessions.iter_mut().find(|s| s.id == id)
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
