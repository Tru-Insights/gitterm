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

fn snapshot_agent(
    cx: &gpui::App,
) -> Option<Result<Arc<dyn crate::local_agent::LocalAgentLink>, String>> {
    cx.try_global::<crate::pr_live::LivePrs>()
        .map(|live| live.link())
}

fn snapshot_job(
    root: PathBuf,
    workspaces: Vec<gitterm_core::workspace_config::WorkspaceConfig>,
    chats: Option<Vec<String>>,
    agent: Option<Result<Arc<dyn crate::local_agent::LocalAgentLink>, String>>,
) -> SnapshotJob {
    Box::new(move |control| {
        if (control.cancelled)() {
            return Err("snapshot maintenance cancelled at shutdown".into());
        }
        let roots = gitterm_core::turn_snapshots::SnapshotRoots::new(
            root.join("turn-snapshots"),
            std::env::temp_dir(),
        )?;
        let mut dirs: std::collections::BTreeSet<PathBuf> = workspaces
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
        if let Some(agent) = agent {
            match agent.and_then(|link| link.snapshot_checkouts()) {
                Ok(paths) => dirs.extend(paths.into_iter().map(PathBuf::from)),
                Err(error) => eprintln!("[turns] read recorded snapshot checkouts: {error}"),
            }
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("snapshot maintenance runtime: {e}"))?
            .block_on(
                gitterm_core::turn_snapshots::maintain_projected_cancellable(
                    &roots, dirs, chats, control,
                ),
            )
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
        if !self.controller.live || self.is_remote() {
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
            snapshot_agent(cx),
        )) {
            eprintln!("[turns] cleanup failed: {error}");
        }
    }
}

#[derive(Default)]
struct TitleRefresh(Option<Instant>);

impl TitleRefresh {
    fn begin(&mut self, now: Instant) -> bool {
        if self
            .0
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(30))
        {
            return false;
        }
        self.0 = Some(now);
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
                if let Some((_, pending)) = &mut shell.strip_title_wait {
                    pending.retain(|id, _| {
                        shell.workspaces.iter().any(|workspace| {
                            workspace.panes.contains_key(&crate::session_pane_id(*id))
                        })
                    });
                    if pending.is_empty() {
                        shell.strip_title_wait = None;
                    }
                }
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
                snapshot_agent(cx),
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
                snapshot_agent(cx),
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
            let mut watched_identity = {
                let pane = chat.read(cx);
                (pane.saved.uid.clone(), pane.saved.session_id.clone())
            };
            self._subscriptions.push(cx.observe_in(
                &chat,
                window,
                move |shell, chat, window, cx| {
                    let pane = chat.read(cx);
                    if (pane.saved.uid.as_str(), pane.saved.session_id.as_deref())
                        != (watched_identity.0.as_str(), watched_identity.1.as_deref())
                    {
                        watched_identity = (pane.saved.uid.clone(), pane.saved.session_id.clone());
                        shell.sync_chat_title_identity(&chat, cx);
                        shell.refresh_strip_titles(false, window, cx);
                    }
                },
            ));
            let titles = titles.clone();
            self._subscriptions.push(cx.subscribe_in(
                &chat,
                window,
                move |shell, chat, _: &TurnEnded, window, cx| {
                    let pane = chat.read(cx);
                    if pane.is_remote() || pane.saved.session_id.is_none() {
                        return;
                    }
                    shell.sync_chat_title_identity(chat, cx);
                    if !titles.borrow_mut().begin(Instant::now()) {
                        return;
                    }
                    shell.refresh_strip_titles(true, window, cx);
                },
            ));
        }
    }

    fn sync_chat_title_identity(&mut self, chat: &Entity<ChatPane>, cx: &mut gpui::App) {
        let view = chat.read(cx);
        let Some((workspace_id, session_id)) = view.tab_context() else {
            return;
        };
        let Some(workspace) = self
            .workspaces
            .iter_mut()
            .find(|w| w.workspace.id == workspace_id)
        else {
            return;
        };
        let Some(pane) = workspace.panes.get(&crate::session_pane_id(session_id)) else {
            return;
        };
        let stored = pane.read(cx);
        if !matches!(&stored.content, crate::pane::PaneContent::PreviewChat(current) if current == chat)
        {
            return;
        }
        if stored.chat_session_id == view.saved.session_id
            && stored
                .session
                .as_ref()
                .is_some_and(|t| t.session_uid == view.saved.uid)
        {
            return;
        }
        let fallback = view
            .live_tab
            .as_ref()
            .map_or(view.cwd(), |tab| Path::new(&tab.tab.dir));
        let fallback = gitterm_core::checkout_name::repo_name(fallback);
        let target = view.target();
        let id = view.saved.session_id.clone();
        if let Some(session) = workspace.sessions.iter_mut().find(|s| s.id == session_id) {
            session.title = fallback.clone();
        }
        pane.update(cx, |pane, cx| {
            pane.chat_session_id.clone_from(&id);
            pane.session = Some(target);
            pane.notification_chat_title = None;
            pane.title = fallback;
            cx.notify();
        });
        if self
            .strip_title_wait
            .as_ref()
            .and_then(|(_, pending)| pending.get(&session_id))
            .is_some_and(|pending| Some(pending) != id.as_ref())
        {
            self.cancel_strip_title_wait(session_id);
        }
    }

    pub(crate) fn cancel_strip_title_wait(&mut self, session: crate::SessionId) {
        if let Some((_, pending)) = &mut self.strip_title_wait {
            pending.remove(&session);
            if pending.is_empty() {
                self.strip_title_wait = None;
            }
        }
    }

    pub(crate) fn refresh_strip_titles(
        &mut self,
        wait: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::chat::types::AgentBackend;
        let Ok(backend) = crate::find_sidebar::search::backend(cx, &None) else {
            return;
        };
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let mut bindings = Vec::new();
        for workspace in &self.workspaces {
            let saved = self.owner.read(cx).iced_workspace(workspace.workspace.id);
            if saved.as_ref().is_some_and(|saved| {
                saved.is_legacy_remote()
                    || crate::workspace_config::workspace_remote_id(saved).is_some()
            }) {
                continue;
            }
            let catalog = self.owner.read(cx).iced_catalog();
            for session in &workspace.sessions {
                let Some(pane) = workspace.panes.get(&crate::session_pane_id(session.id)) else {
                    continue;
                };
                let model = pane.read(cx);
                let (id, uid, config) = if let crate::pane::PaneContent::PreviewChat(chat) =
                    &model.content
                {
                    let chat = chat.read(cx);
                    if chat.is_remote() {
                        continue;
                    }
                    (
                        chat.chat_session_id(),
                        Some(chat.saved.uid.clone()),
                        Some(chat.config().backend()),
                    )
                } else {
                    let tab = catalog
                        .and_then(|catalog| catalog.tab_index(workspace.workspace.id, session.id))
                        .and_then(|index| saved.as_ref()?.tabs.get(index))
                        .filter(|tab| tab.tab_kind.as_deref() == Some("agent"));
                    (
                        tab.and_then(|tab| tab.chat_session_id.clone()),
                        model
                            .session
                            .as_ref()
                            .map(|target| target.session_uid.clone()),
                        tab.and_then(|tab| {
                            tab.agent_config.as_ref().map(|config| config.backend())
                        }),
                    )
                };
                let Some(id) = id else { continue };
                let label = match config {
                    Some(AgentBackend::Acp(_)) => continue,
                    Some(AgentBackend::Pi) => "pi",
                    _ => "claude",
                };
                bindings.push(TitleBinding {
                    workspace: workspace.workspace.id,
                    session: session.id,
                    pane: pane.downgrade(),
                    previous: model.notification_chat_title.clone(),
                    uid,
                    key: format!("{label}:{id}"),
                    conversation: id,
                });
            }
        }
        if bindings.is_empty() {
            self.strip_title_wait = None;
            return;
        }
        let pending = bindings
            .iter()
            .map(|binding| (binding.session, binding.conversation.clone()))
            .collect();
        #[cfg(test)]
        if wait {
            self.strip_title_watch_active = false;
        }
        let task = cx.spawn_in(window, async move |shell, cx| {
            use crate::find_sidebar::agent;
            let mut updates = None;
            loop {
                let ids: Vec<_> = bindings.iter().map(|binding| binding.key.clone()).collect();
                let backend_for_query = backend.clone();
                let mut lookup = agent::Job(executor.spawn(async move {
                    let mut titles = HashMap::new();
                    for ids in ids.chunks(agent::PAGE_SIZE as usize) {
                        let result = backend_for_query.find_exact(ids.to_vec()).await;
                        if let Ok(page) = result {
                            titles.extend(page.entries.into_iter().filter_map(|row| {
                                let chat = row.chat?;
                                (!chat.title.trim().is_empty()).then_some((row.id, chat.title))
                            }));
                        }
                    }
                    titles
                }));
                let Ok(titles) = (&mut lookup.0).await else {
                    break;
                };
                let keep_waiting = shell
                    .update_in(cx, |shell, window, cx| {
                        let mut visible_changed = false;
                        let mut title_changed = false;
                        let active = shell.active_workspace(cx);
                        bindings.retain(|binding| {
                            let (missing, changed) = binding.apply(shell, &titles, cx);
                            if changed {
                                title_changed = true;
                                visible_changed |= active == Some(binding.workspace);
                                if !wait {
                                    shell.cancel_strip_title_wait(binding.session);
                                }
                            }
                            missing
                        });
                        if visible_changed {
                            shell.chrome.redraw_strip(cx);
                        }
                        if title_changed && shell.find_visible(cx) {
                            shell.refresh_find(window, cx);
                        }
                        if wait && let Some((_, pending)) = &mut shell.strip_title_wait {
                            *pending = bindings
                                .iter()
                                .map(|binding| (binding.session, binding.conversation.clone()))
                                .collect();
                        }
                        wait && !bindings.is_empty()
                    })
                    .unwrap_or(false);
                if !keep_waiting {
                    break;
                }
                let (_, incoming) = updates.get_or_insert_with(|| {
                    let backend = backend.clone();
                    agent::stream(executor.handle(), move || {
                        agent::watch(backend.clone(), agent::host_scope())
                    })
                });
                let ids: HashSet<_> = bindings
                    .iter()
                    .map(|binding| binding.key.as_str())
                    .collect();
                let mut changed = false;
                while let Some(event) = incoming.recv().await {
                    #[cfg(test)]
                    if event.is_ok() {
                        _ = shell.update(cx, |shell, _| shell.strip_title_watch_active = true);
                    }
                    if let Ok(event) = event
                        && (event.reset
                            || event.changed_ids.iter().any(|id| ids.contains(id.as_str())))
                    {
                        changed = true;
                        break;
                    }
                }
                if !changed {
                    break;
                }
            }
            if wait {
                _ = shell.update(cx, |shell, _| {
                    shell.strip_title_wait = None;
                    #[cfg(test)]
                    {
                        shell.strip_title_watch_active = false;
                    }
                });
            }
        });
        if wait {
            self.strip_title_wait = Some((task, pending));
        } else {
            task.detach();
        }
    }
}

struct TitleBinding {
    workspace: crate::WorkspaceId,
    session: crate::SessionId,
    pane: gpui::WeakEntity<crate::pane::Pane>,
    previous: Option<String>,
    uid: Option<String>,
    key: String,
    conversation: String,
}

impl TitleBinding {
    /// Whether this binding still needs a published title and whether it changed.
    fn apply(
        &self,
        shell: &mut crate::Shell,
        titles: &HashMap<String, String>,
        cx: &mut Context<crate::Shell>,
    ) -> (bool, bool) {
        let Some(workspace) = shell
            .workspaces
            .iter_mut()
            .find(|w| w.workspace.id == self.workspace)
        else {
            return (false, false);
        };
        let Some(pane) = self.pane.upgrade() else {
            return (false, false);
        };
        if workspace.panes.get(&crate::session_pane_id(self.session)) != Some(&pane) {
            return (false, false);
        }
        let Some(session) = workspace.sessions.iter_mut().find(|s| s.id == self.session) else {
            return (false, false);
        };
        let model = pane.read(cx);
        let (current, uid) = match &model.content {
            crate::pane::PaneContent::PreviewChat(chat) => {
                let chat = chat.read(cx);
                (chat.chat_session_id(), Some(chat.saved.uid.as_str()))
            }
            _ => (
                model.chat_session_id.clone(),
                model
                    .session
                    .as_ref()
                    .map(|target| target.session_uid.as_str()),
            ),
        };
        if current.as_deref() != Some(&self.conversation)
            || uid != self.uid.as_deref()
            || model.notification_chat_title != self.previous
        {
            return (false, false);
        }
        let Some(title) = titles.get(&self.key) else {
            return (
                model.notification_chat_title.is_none()
                    || model.chat_session_id.as_deref() != Some(&self.conversation),
                false,
            );
        };
        if model.notification_chat_title.as_ref() != Some(title) || session.title != *title {
            session.title = title.clone();
            pane.update(cx, |pane, _| {
                pane.title = title.clone();
                pane.notification_chat_title = Some(title.clone());
            });
            return (false, true);
        }
        (false, false)
    }
}
