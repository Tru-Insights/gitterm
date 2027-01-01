//! Runtime identities belong to panes, independently of saved layout IDs.
mod recreate;

use gitterm_core::session::{self, SavedIdentity, Target};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) enum PaneAction {
    Removed(Target),
    Resume,
    AgentUpdate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClosePersistence {
    Pending,
    Saved,
    Moved,
}

pub(crate) fn subscribe(
    pane: &gpui::Entity<crate::pane::Pane>,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<crate::Shell>,
) -> gpui::Subscription {
    cx.subscribe_in(
        pane,
        window,
        |shell, pane, event: &PaneAction, window, cx| {
            let target = match event {
                PaneAction::Removed(target) => target,
                PaneAction::Resume => {
                    shell.resume_terminal_pane(pane, window, cx);
                    return;
                }
                PaneAction::AgentUpdate => {
                    let workspace = pane.read(cx).workspace;
                    shell.open_settings_sheet(workspace, window, cx);
                    return;
                }
            };
            let missing = shell.workspaces.iter().any(|state| {
                state.store.terminals.is_some()
                    && state.sessions.iter().any(|session| {
                        state.panes.get(&crate::session_pane_id(session.id)) == Some(pane)
                    })
                    && state
                        .dock
                        .read(cx)
                        .panel(gpui_component::dock::PanelId::from(pane.entity_id()))
                        .is_none()
            });
            if missing {
                shell.close_target(target, window, cx);
            }
        },
    )
}

pub(crate) fn fresh_target() -> Target {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let tab_id = NEXT.fetch_add(1, Ordering::Relaxed);
    let identity = SavedIdentity::default()
        .open(|| format!("gpui-{}-{tab_id}", std::process::id()))
        .identity;
    Target {
        tab_id,
        session_uid: identity.session_uid,
        task_id: identity.task_id,
        task_session_id: identity.task_session_id,
    }
}

pub(crate) fn can_close(current: &Target, requested: &Target, last: bool) -> bool {
    let state = session::State {
        target: current.clone(),
        control: session::TurnControl::Terminal,
        task_live: false,
        last_tab: last,
    };
    matches!(
        state.reduce(session::Intent::Close {
            target: requested.clone(),
            confirmed: false,
        }),
        session::Effect::Close(_)
    )
}

impl crate::Shell {
    fn resume_terminal_pane(
        &mut self,
        pane: &gpui::Entity<crate::pane::Pane>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending || crate::safe_mode::active(cx) {
            return;
        }
        let view = pane.read(cx);
        let Some(session) = view.runtime_session else {
            return;
        };
        if !view.exited
            || view.transient_terminal
            || view
                .session
                .as_ref()
                .is_some_and(|target| target.task_id.is_some())
        {
            return;
        }
        let workspace = view.workspace;
        let bottom_source = self.workspace(workspace).store.bottom_source(session);
        let saved = self.owner.read(cx).iced_workspace(workspace);
        if saved.is_some_and(|saved| {
            saved.is_legacy_remote()
                || crate::workspace_config::workspace_remote_id(saved).is_some()
        }) {
            if Some(workspace) == self.active_workspace(cx) {
                self.open_remote_session_terminal(
                    gitterm_core::remote::launch::SessionKind::Shell,
                    window,
                    cx,
                );
            }
            return;
        }
        let old_bottom = saved.and_then(|saved| {
            let (dir, occurrence) = bottom_source.as_ref()?;
            let terminals = &saved.bottom_terminals;
            let uid = view
                .session
                .as_ref()
                .map(|target| target.session_uid.as_str())
                .or_else(|| view.bottom_extra.as_ref()?.get("session_uid")?.as_str());
            let found = terminals
                .iter()
                .enumerate()
                .find(|(_, terminal)| {
                    uid.is_some()
                        && terminal
                            .extra
                            .get("session_uid")
                            .and_then(serde_json::Value::as_str)
                            == uid
                })
                .or_else(|| {
                    terminals
                        .iter()
                        .enumerate()
                        .filter(|(_, terminal)| std::path::Path::new(&terminal.dir) == dir)
                        .nth(*occurrence)
                        .filter(|(_, terminal)| !terminal.extra.contains_key("session_uid"))
                });
            found.map(|(index, terminal)| (index, terminal.clone()))
        });
        let old_tab = saved.and_then(|saved| {
            crate::workspace_config::SavedTabTarget::of(
                self.owner.read(cx).iced_tab(workspace, session)?,
            )
            .index(&saved.tabs)
            .ok()
            .flatten()
        });
        let tab_id = self.workspace(workspace).store.layout_id(session);
        let mut saved_tab = old_tab.and_then(|index| Some(saved?.tabs.get(index)?.clone()));
        if bottom_source.is_none()
            && let Some(command) = view.startup_command.clone()
        {
            let Some(cwd) = view.task_folder(cx) else {
                return;
            };
            let Some(target) = &view.session else { return };
            let mut tab = saved_tab.clone().unwrap_or_else(|| {
                gitterm_core::workspace_config::WorkspaceTabConfig::from_terminal(
                    &cwd,
                    &cwd,
                    Some(&command),
                    target,
                    view.chat_session_id.clone(),
                    false,
                )
            });
            tab.dir = cwd.to_string_lossy().into_owned();
            tab.startup_command = Some(command);
            tab.chat_session_id = view.chat_session_id.clone().or(tab.chat_session_id);
            let replacing = match &view.content {
                crate::pane::PaneContent::Terminal(view) => Some(view.clone()),
                _ => None,
            };
            let name = self.workspace(workspace).workspace.name.clone();
            let host = cx
                .try_global::<crate::task_host::GpuiTaskHost>()
                .map(|host| host.0.clone());
            let launched = host
                .ok_or_else(|| "Live terminal host is unavailable".to_owned())
                .and_then(|host| {
                    host.update(cx, |host, cx| {
                        let launched =
                            host.resume_live_terminal(&name, tab, replacing.as_ref(), cx)?;
                        let terminal = host
                            .take_terminal(&launched.session_id)
                            .expect("new terminal");
                        Ok((launched, terminal))
                    })
                });
            match launched {
                Ok((launched, terminal)) => {
                    pane.update(cx, |pane, cx| pane.close_terminal(cx));
                    self.adopt_terminal_view(pane, terminal, launched.target, window, cx);
                    pane.update(cx, |pane, _| {
                        pane.terminal_cwd = Some(launched.cwd);
                        pane.terminal_saved_dir = None;
                        pane.terminal_title = None;
                        pane.startup_command = launched.startup_command;
                        pane.chat_session_id = launched.chat_session_id;
                    });
                }
                Err(error) => {
                    self.owner.update(cx, |owner, cx| {
                        owner.error = Some(format!("Resume terminal: {error}"));
                        cx.notify();
                    });
                    return;
                }
            }
        } else {
            pane.update(cx, |pane, cx| pane.resume_terminal(false, window, cx));
        }
        let view = pane.read(cx);
        let (Some(target), Some(cwd)) = (&view.session, view.task_folder(cx)) else {
            return;
        };
        let state = self.workspace_mut(workspace);
        if let Some(terminals) = &mut state.store.terminals
            && let Some(terminal) = terminals
                .iter_mut()
                .find(|terminal| Some(terminal.id) == tab_id)
        {
            terminal.session_uid = Some(target.session_uid.clone());
            terminal.startup_command = view.startup_command.clone();
            terminal.chat_session_id = view.chat_session_id.clone();
            terminal.cwd = cwd.clone();
        }
        let edit = match (old_bottom, old_tab) {
            (Some((index, expected)), _) => {
                gitterm_core::workspace_config::DesktopSessionEdit::ReplaceBottom {
                    index,
                    expected,
                    terminal: view
                        .bottom_terminal_config(cx)
                        .expect("bottom shell configuration"),
                }
            }
            (None, Some(index)) => {
                let mut tab = saved_tab.take().expect("saved tab selected by index");
                tab.dir = cwd.to_string_lossy().into_owned();
                tab.session_uid = Some(target.session_uid.clone());
                tab.startup_command = view.startup_command.clone();
                tab.chat_session_id = view.chat_session_id.clone();
                gitterm_core::workspace_config::DesktopSessionEdit::RefreshTabs(vec![(index, tab)])
            }
            _ => return,
        };
        self.save_live_session_edit(workspace, edit, None, cx);
        cx.notify();
    }

    pub(crate) fn remove_closed_chat(
        &mut self,
        target: &Target,
        tab: Option<(crate::WorkspaceId, crate::SessionId)>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.close_target_saved(target, true, ClosePersistence::Moved, tab, window, cx);
    }
    pub(crate) fn close_target(
        &mut self,
        requested: &Target,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        self.close_target_with(requested, false, window, cx);
    }

    /// Iced's `CloseSession`: `confirmed` once its running-task prompt was
    /// answered (or a final worker closes), so it is not asked again.
    pub(crate) fn close_target_with(
        &mut self,
        requested: &Target,
        confirmed: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if !confirmed && self.defer_activating_mirror_close(requested, cx) {
            return;
        }
        self.remote.mirrors.invalidate();
        self.close_target_saved(
            requested,
            confirmed,
            ClosePersistence::Pending,
            None,
            window,
            cx,
        );
    }

    fn close_target_saved(
        &mut self,
        requested: &Target,
        confirmed: bool,
        persistence: ClosePersistence,
        tab: Option<(crate::WorkspaceId, crate::SessionId)>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        let live = self.live_chat_enabled(cx);
        let Some((state, id)) = self.workspaces.iter_mut().find_map(|state| {
            let matches = |id| {
                state
                    .panes
                    .get(&crate::session_pane_id(id))
                    .is_some_and(|pane| pane.read(cx).session.as_ref() == Some(requested))
            };
            let id = match tab {
                Some((workspace, id)) if workspace == state.workspace.id => {
                    matches(id).then_some(id)
                }
                Some(_) => None,
                None => state
                    .sessions
                    .iter()
                    .find(|session| matches(session.id))
                    .map(|session| session.id),
            }?;
            Some((state, id))
        }) else {
            return;
        };
        let pane_id = crate::session_pane_id(id);
        let worker_attach = state.panes[&pane_id].read(cx).worker_attach;
        let moved = persistence == ClosePersistence::Moved;
        let detach = moved
            || worker_attach
            || self
                .owner
                .read(cx)
                .iced_workspace(state.workspace.id)
                .is_some_and(crate::remote_workspaces::detaches);
        let pane = &state.panes[&pane_id];
        let chat = match &pane.read(cx).content {
            crate::pane::PaneContent::PreviewChat(chat) => Some(chat.clone()),
            _ => None,
        };
        let mirror_working = self
            .owner
            .read(cx)
            .iced_workspace(state.workspace.id)
            .and_then(|w| {
                Some((
                    crate::workspace_config::workspace_remote_id(w)?,
                    crate::remote_workspaces::name(w)?,
                ))
            })
            .is_some_and(|(id, name)| {
                self.owner.read(cx).remote_attention_unknown(&id)
                    || self
                        .remote
                        .remotes
                        .iter()
                        .find(|remote| remote.id == id)
                        .is_some_and(|remote| {
                            self.remote.mirrors.chat_is_working(
                                remote,
                                name,
                                &requested.session_uid,
                            )
                        })
            });
        if !confirmed
            && !moved
            && !worker_attach
            && chat.as_ref().is_some_and(|chat| {
                self.owner
                    .read(cx)
                    .notification_session_running(state.workspace.id, &requested.session_uid)
                    || chat.read(cx).close_is_working(cx)
                    || mirror_working
            })
        {
            let workspace = state.workspace.id;
            self.show_session(workspace, id, true, window, cx);
            let answer = window.prompt(
                gpui::PromptLevel::Warning,
                "Stop and close?",
                None,
                &["Stop and close", "Cancel"],
                cx,
            );
            let requested = requested.clone();
            cx.spawn_in(window, async move |shell, cx| {
                if answer.await == Ok(0) {
                    _ = shell.update_in(cx, |shell, window, cx| {
                        shell.close_target_with(&requested, true, window, cx);
                    });
                }
            })
            .detach();
            return;
        }
        // Iced's running-task prompt (`TaskTabClose` → Stop and close / Keep open).
        if !confirmed
            && !worker_attach
            && chat.is_none()
            && crate::task_panel::close_needs_confirm(
                pane.read(cx).session.as_ref().unwrap(),
                requested,
                state.sessions.len() <= 1,
                cx,
            )
        {
            // The prompt shows the pane it asks about; the strip's active
            // session follows, so a Stop and close lands from it.
            let workspace = state.workspace.id;
            self.show_session(workspace, id, true, window, cx);
            let panel = self.ensure_task_panel(window, cx);
            panel.update(cx, |panel, cx| {
                panel.open_stop_and_close(requested.clone(), cx)
            });
            return;
        }
        if !can_close(
            pane.read(cx).session.as_ref().unwrap(),
            requested,
            state.sessions.len() <= 1
                && !detach
                && chat.is_none()
                && !crate::bottom_pane_ids(state, cx).contains(&pane_id),
        ) {
            // Dock removal precedes the close decision; keep a protected last tab visible.
            let workspace = state.workspace.id;
            self.show_session(workspace, id, true, window, cx);
            return;
        }
        if persistence == ClosePersistence::Pending && live {
            let workspace = state.workspace.id;
            let bottom = pane
                .read(cx)
                .bottom_extra
                .as_ref()
                .and_then(|extra| extra.get(gitterm_core::remote::catalog::CATALOG_TAB_ID))
                .and_then(serde_json::Value::as_str)
                .map(|uid| crate::owner::BottomTabTarget::CatalogId(uid.to_owned()))
                .or_else(|| {
                    state.store.bottom_source(id).map(|(dir, occurrence)| {
                        crate::owner::BottomTabTarget::LegacyPath(dir, occurrence)
                    })
                });
            let save =
                self.owner
                    .read(cx)
                    .close_live_tab(state.workspace.id, id, requested, bottom, cx);
            match save {
                Err(error) => {
                    self.owner.update(cx, |owner, cx| {
                        owner.error = Some(format!("Close terminal: {error}"));
                        cx.notify();
                    });
                    self.show_session(workspace, id, false, window, cx);
                    return;
                }
                Ok(Some(save)) => {
                    self.owner
                        .update(cx, |owner, _| owner.begin_workspace_save());
                    let work = cx.background_executor().spawn(async move {
                        crate::workspace_config::LiveWorkspaceSaved::wait_close(save)
                    });
                    let requested = requested.clone();
                    cx.spawn_in(window, async move |shell, cx| {
                        let result = work.await;
                        _ = shell.update_in(cx, |shell, window, cx| {
                            shell
                                .owner
                                .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                            match result {
                                Ok(saved) => {
                                    if let Some(saved) = saved {
                                        shell.owner.update(cx, |owner, cx| {
                                            owner.publish_workspace_for(
                                                saved,
                                                false,
                                                Some(workspace),
                                                cx,
                                            );
                                        });
                                    }
                                    shell.close_target_saved(
                                        &requested,
                                        true,
                                        ClosePersistence::Saved,
                                        Some((workspace, id)),
                                        window,
                                        cx,
                                    );
                                }
                                Err(error) => {
                                    shell.owner.update(cx, |owner, cx| {
                                        owner.error = Some(format!("Close terminal: {error}"));
                                        cx.notify();
                                    });
                                    shell.show_session(workspace, id, false, window, cx);
                                }
                            }
                        });
                    })
                    .detach();
                    return;
                }
                Ok(None) => {}
            }
        }
        let pane = &state.panes[&pane_id];
        pane.update(cx, |pane, cx| {
            if moved {
                pane.detach_target(requested, cx);
            } else {
                pane.stop_target(requested, cx);
            }
        });
        self.owner.update(cx, |owner, _| {
            owner.unbind_mounted_caller(state.workspace.id, &requested.session_uid);
            owner.chats.remove(&requested.session_uid);
        });
        let pane = state.panes.remove(&pane_id).unwrap();
        self.registry.borrow_mut().remove(&pane_id);
        if let Some(terminals) = &mut state.store.terminals {
            terminals.retain(|terminal| state.store.session_names.get(&terminal.id) != Some(&id));
        }
        state.store.forget_bottom_source(id);
        // Iced's `TabClose` keeps the closed tab's index, so the tab to its
        // right becomes active, or the last when it was the last.
        let closed_at = state.sessions.iter().position(|session| session.id == id);
        state.sessions.retain(|session| session.id != id);
        let was_active = state.active_session == Some(id);
        if was_active {
            state.active_session = closed_at
                .and_then(|at| state.sessions.get(at).or(state.sessions.last()))
                .map(|session| session.id);
        }
        state
            .dock
            .update(cx, |dock, cx| dock.remove_panel(pane, window, cx));
        crate::save_layout(state, cx);
        let workspace = state.workspace.id;
        self.cancel_strip_title_wait(id);
        match requested.task_id.clone() {
            // Iced's `close_task_tab` lands on a sibling task tab, else on
            // the task rail with the task selected.
            Some(task) => self.land_after_task_close(workspace, task, window, cx),
            None if was_active => {
                if let Some(next) = self.workspace(workspace).active_session {
                    self.show_session(workspace, next, !moved, window, cx);
                }
            }
            None => {}
        }
        if !moved {
            self.persist_remote_tabs(workspace, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// The destination and source removal already committed together. Only detach locally.
    pub(crate) fn detach_moved_chat(
        &mut self,
        target: &Target,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.close_target_saved(target, true, ClosePersistence::Moved, None, window, cx);
    }

    /// Iced's `close_task_tab` landing in `workspace` after a pane of `task`
    /// closed: the first remaining pane of the task, in strip order;
    /// otherwise the first non-task pane, the Tasks rail and the task
    /// selected (its overview). The strip's active session and the pane the
    /// dock shows agree after either.
    fn land_after_task_close(
        &mut self,
        workspace: crate::data::WorkspaceId,
        task: String,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let state = self.workspace(workspace);
        let sibling = state
            .sessions
            .iter()
            .map(|session| session.id)
            .find(|id| self.session_task(*id, cx).as_deref() == Some(task.as_str()));
        let general = state
            .sessions
            .iter()
            .map(|session| session.id)
            .find(|id| self.session_task(*id, cx).is_none());
        if self.active_workspace(cx) == Some(workspace) {
            let first = state.sessions.first().map(|session| session.id);
            match (sibling, general, first) {
                (Some(sibling), _, _) => self.select_session_id(sibling, window, cx),
                (None, Some(_), _) => {
                    self.selected_task = Some(task);
                    self.general_context(true, window, cx);
                }
                // Only other tasks' panes are left: Iced lands on its first
                // tab (`unwrap_or(0)`), with the Tasks rail and the closed
                // task selected.
                (None, None, Some(first)) => {
                    self.select_session_id(first, window, cx);
                    self.selected_task = Some(task);
                    self.show_task_rail(cx);
                }
                (None, None, None) => {
                    self.selected_task = Some(task);
                    self.general_context(true, window, cx);
                }
            }
            return;
        }
        // In another workspace, move only that workspace's active tab.
        let next = sibling
            .or(general)
            .or_else(|| state.sessions.first().map(|session| session.id));
        if let Some(next) = next {
            self.show_session(workspace, next, true, window, cx);
        }
    }

    /// Makes session `id` of `workspace` its active session and the pane
    /// its dock shows: the active workspace's through `select_session_id`.
    fn show_session(
        &mut self,
        workspace: crate::data::WorkspaceId,
        id: crate::data::SessionId,
        persist_selection: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.active_workspace(cx) == Some(workspace) {
            if persist_selection {
                self.select_session_id(id, window, cx);
            } else {
                self.activate_session_id(id, window, cx);
            }
        } else {
            self.workspace_mut(workspace).active_session = Some(id);
            self.show_workspace_pane(workspace, &crate::session_pane_id(id), window, cx);
        }
    }

    pub(crate) fn workspace(&self, id: crate::data::WorkspaceId) -> &crate::WorkspaceDock {
        self.workspaces
            .iter()
            .find(|state| state.workspace.id == id)
            .expect("closing workspace exists")
    }

    pub(crate) fn workspace_mut(
        &mut self,
        id: crate::data::WorkspaceId,
    ) -> &mut crate::WorkspaceDock {
        self.workspaces
            .iter_mut()
            .find(|state| state.workspace.id == id)
            .expect("closing workspace exists")
    }
}

impl crate::Shell {
    pub(crate) fn picker_inputs(
        &self,
        task: Option<crate::session_picker::TaskContext>,
        cx: &gpui::App,
    ) -> crate::session_picker::PickerInputs {
        crate::session_picker::PickerInputs {
            chat: gitterm_core::settings::ChatDefaults::default().new_chat_selection(),
            local_workspace: self.active_workspace(cx).is_some_and(|id| {
                self.owner.read(cx).iced_workspace(id).is_none_or(|saved| {
                    !saved.is_legacy_remote()
                        && !matches!(
                            saved.location,
                            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
                        )
                })
            }),
            acp_chats: if self.live_chat_enabled(cx) {
                crate::chat::live_acp_catalog(&self.chat_defaults)
            } else {
                vec![]
            },
            presets: self.agent_presets.clone(),
            task,
        }
    }
    pub(crate) fn open_session_picker(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.open_picker(None, window, cx)
    }
    /// The session picker, over a task when `task` is set (Iced `TaskChildAdd`).
    pub(crate) fn open_picker(
        &mut self,
        task: Option<crate::session_picker::TaskContext>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use gpui::AppContext as _;
        if self.active_workspace(cx).is_none()
            || self.park_sheet.is_some()
            || self.new_work_sheet.is_some()
            || self.settings_sheet.is_some()
        {
            return;
        }
        let inputs = self.picker_inputs(task, cx);
        let previous_focus = window.focused(cx).unwrap_or_else(|| self.focus.clone());
        let opening_workspace = self.active_workspace(cx);
        let picker = cx.new(|cx| crate::session_picker::SessionPicker::new(inputs.clone(), cx));
        self.picker_subscription = Some(cx.subscribe_in(
            &picker,
            window,
            move |shell, picker, event: &crate::session_picker::SessionPickerEvent, window, cx| {
                let label = match event {
                    crate::session_picker::SessionPickerEvent::Selected(outcome) => {
                        picker.read(cx).outcome_label(outcome)
                    }
                    _ => None,
                };
                shell.session_picker = None;
                shell.picker_subscription = None;
                shell.cover_sheet(false, window, cx);
                previous_focus.focus(window, cx);
                if opening_workspace == shell.active_workspace(cx)
                    && let crate::session_picker::SessionPickerEvent::Selected(outcome) = event
                {
                    shell.select_picker_outcome(
                        outcome,
                        label
                            .as_deref()
                            .expect("selected picker row has its Iced label"),
                        window,
                        cx,
                    );
                }
                cx.notify();
            },
        ));
        self.cover_sheet(true, window, cx);
        picker.update(cx, |picker, cx| picker.open(inputs, window, cx));
        self.session_picker = Some(picker);
        cx.notify();
    }
    pub(crate) fn select_picker_outcome(
        &mut self,
        outcome: &crate::session_picker::SessionPickerOutcome,
        label: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::session_picker::SessionPickerOutcome as O;
        match outcome {
            O::NewChat if self.local => self.new_claude_chat(None, window, cx),
            O::AcpChat { id } if self.local && self.live_chat_enabled(cx) => {
                self.new_acp_chat(*id, window, cx)
            }
            O::Terminal if self.local => self.new_terminal(window, cx),
            O::Cli { preset } if self.live_chat_enabled(cx) => {
                self.launch_agent_preset(*preset, window, cx)
            }
            O::CliResume { preset, .. } if self.live_chat_enabled(cx) => {
                self.launch_cli_preset(*preset, true, window, cx)
            }
            O::Continue { task_id, preset } => self.launch_task_child(task_id, *preset, window, cx),
            _ => {
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(format!("{label} · unavailable in preview"));
                    cx.notify();
                });
            }
        }
    }
    pub(crate) fn cover_sheet(
        &self,
        covered: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.content.update(cx, |content, cx| {
            content.picker = covered;
            content.sync_covers(window, cx);
        });
    }
    pub(crate) fn ensure_work_sidebars(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use gitterm_core::work::state::{Inputs, Intent, Source};
        use gpui::AppContext as _;
        let mut created = vec![];
        for workspace in &self.workspaces {
            let id = workspace.workspace.id;
            if self.work_sidebars.contains_key(&id) {
                continue;
            }
            let dir = self.data.terminal_cwd(id, cx).unwrap_or_default();
            // TODO(TRU-274 Work source slice): share the owner's Work reducer and
            // index when available. Until then this is a fixture-free empty pane.
            self.work_state
                .borrow_mut()
                .reduce(Intent::SetInputs(Inputs {
                    workspace: id.token(),
                    source: Source::Folder(dir.clone()),
                    tasks: vec![],
                    focus: Default::default(),
                }));
            created.push((id, dir.clone()));
            let facts = crate::work_sidebar::WorkspaceFacts {
                id: id.token(),
                name: workspace.workspace.name.clone(),
                home: dir.clone(),
                dir,
                local: self.local,
                repos: vec![],
                removed: vec![],
                auto_added: vec![],
                open_chats: Default::default(),
                owned_chats: vec![],
                chat_owners: Default::default(),
                selected_checkout: None,
            };
            let sidebar =
                cx.new(|_| crate::work_sidebar::WorkSidebar::new(facts, self.work_state.clone()));
            self.work_subscriptions.insert(
                id,
                cx.subscribe_in(
                    &sidebar,
                    window,
                    |shell, _, outcome: &crate::work_sidebar::WorkSidebarOutcome, window, cx| {
                        shell.work_outcome(outcome, window, cx);
                    },
                ),
            );
            self.work_sidebars.insert(id, sidebar);
        }
        for (id, dir) in created {
            self.ensure_agent_sidebar(id, dir, window, cx);
        }
    }
    /// Mark the branch row whose review is open; clear it once another viewer
    /// replaces it or the review closes.
    pub(crate) fn sync_review_selection(&mut self, cx: &mut gpui::Context<Self>) {
        for (id, sidebar) in &self.work_sidebars {
            let open = self.branch_reviews.get(id).filter(|checkout| {
                self.content.read(cx).is_visiting(
                    *id,
                    &format!("{}-branch-review", crate::content_pane_id(*id, checkout)),
                )
            });
            let open = open.cloned();
            sidebar.update(cx, |sidebar, cx| sidebar.set_review_checkout(open, cx));
        }
    }
    pub(crate) fn work_outcome(
        &mut self,
        outcome: &crate::work_sidebar::WorkSidebarOutcome,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::work_sidebar::WorkSidebarOutcome as O;
        match outcome {
            O::OpenChat { workspace, chat } => self.select_work_chat(*workspace, chat, window, cx),
            O::GoToChatOwner { chat } => {
                self.go_to_chat_owner(&gitterm_core::chats::ChatRef::local(chat), window, cx)
            }
            O::IndexOlderChats => self.index_older_chats(window, cx),
            O::Focus { workspace, focus } => {
                let Some(id) = self.owner.read(cx).resolve_workspace_token(*workspace) else {
                    return;
                };
                self.select_workspace_id(id, window, cx);
                if let Some(dir) = self.data.terminal_cwd(id, cx) {
                    self.work_state.borrow_mut().reduce(
                        gitterm_core::work::state::Intent::SetInputs(
                            gitterm_core::work::state::Inputs {
                                workspace: *workspace,
                                source: gitterm_core::work::state::Source::Folder(dir),
                                tasks: vec![],
                                focus: focus.clone(),
                            },
                        ),
                    );
                }
                cx.notify();
            }
            O::OpenReview { checkout, vs_base } => {
                if let Some(active) = self.active_workspace(cx) {
                    self.branch_reviews.insert(active, checkout.clone());
                }
                self.open_work_review(checkout.clone(), *vs_base, window, cx);
            }
            O::OpenFind => {
                if let Some(active) = self.active_workspace(cx)
                    && let Some(state) = self
                        .workspaces
                        .iter_mut()
                        .find(|w| w.workspace.id == active)
                {
                    state.store.regions.sidebar_mode = crate::layout::SidebarMode::Find;
                    state.store.regions.sidebar_collapsed = false;
                }
                self.sync_git_visibility(false, cx);
                cx.notify();
            }
            O::OpenAgentConfig { workspace } => {
                if let Some(id) = self.owner.read(cx).resolve_workspace_token(*workspace) {
                    self.show_agent_sidebar(id, true, cx);
                }
            }
            O::OpenPage { url, store } => self.open_page(url.clone(), store.clone(), window, cx),
            // Write/launch controls stop at the sidebar's preview notice.
            _ => {}
        }
    }
    pub(crate) fn select_work_chat(
        &mut self,
        workspace: u64,
        chat: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(workspace) = self.owner.read(cx).resolve_workspace_token(workspace) else {
            return;
        };
        let id = gitterm_core::chats::ChatRef::local(chat);
        let indexed = self.indexed_chat(&id, cx);
        let mode = if indexed.as_ref().is_some_and(|entry| {
            entry.backend == gitterm_core::chats::ChatBackend::Claude && !entry.dead_cwd
        }) {
            crate::find_sidebar::ResumeMode::Chat
        } else {
            crate::find_sidebar::ResumeMode::Session
        };
        if let Err(error) =
            self.resume_indexed_chat(&id, indexed, mode, Some(workspace), window, cx)
        {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!("Open chat: {error:#}"));
                cx.notify();
            });
        }
        if let Some(active) = self.active_workspace(cx) {
            self.workspace_mut(active).store.regions.sidebar_mode = crate::SidebarMode::Work;
            self.sync_git_visibility(false, cx);
        }
    }
}

impl crate::Shell {
    fn unavailable(&self, label: &str, cx: &mut gpui::Context<Self>) {
        self.owner.update(cx, |owner, cx| {
            owner.error = Some(format!("{label} · unavailable in preview"));
            cx.notify();
        });
    }
    pub(crate) fn bar_outcome(
        &mut self,
        outcome: crate::workspace_bar::Outcome,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::workspace_bar::Outcome as O;
        match outcome {
            O::SelectWorkspace(id) => self.pick_workspace_id(id, window, cx),
            O::NewWork => self.open_new_work_sheet(window, cx),
            O::OpenWork => self.open_recent_work_sheet(window, cx),
            O::OpenMachineWorkspace(id) => {
                self.open_recent_work_sheet(window, cx);
                if let Some(sheet) = &self.new_work_sheet {
                    sheet.update(cx, |sheet, cx| sheet.scroll_to_remote(id, cx));
                }
            }
            O::ToggleTerminal if self.active_workspace(cx).is_some() => {
                self.open_bottom_terminal(window, cx)
            }
            O::OpenSettings(id) => self.open_settings_sheet(id, window, cx),
            O::OpenReady => self.open_ready_list(window, cx),
            O::OpenParked => self.open_parked_list(window, cx),
            O::Browser(action) => self.browser_action(action, window, cx),
            O::OpenMoreMenu => self.unavailable("Help and browser actions", cx),
            O::ToggleTerminal => self.unavailable("Terminal", cx),
            O::AddWorkspace(key) => {
                let machine = key.strip_prefix("agent:").map(str::to_string);
                self.open_folder_picker(
                    crate::workspace_sheet::FolderPickerPurpose::NewWorkspace,
                    machine,
                    window,
                    cx,
                )
            }
            O::OpenFolder => {
                let machine = self.active_machine(cx);
                self.open_folder_picker(
                    crate::workspace_sheet::FolderPickerPurpose::OpenFolder,
                    machine,
                    window,
                    cx,
                )
            }
            O::ShowMachineChats(key) => self.show_machine_chats(&key, window, cx),
            O::PairPhone(key) => self.open_phone_panel(&key, window, cx),
            outcome => self.repo_bar_outcome(outcome, window, cx),
        }
    }
    pub(crate) fn spine_outcome(
        &mut self,
        outcome: crate::spine::Outcome,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::spine::Outcome as O;
        match outcome {
            O::SelectWorkspace(id) => self.pick_workspace_id(id, window, cx),
            O::Jump { workspace, target } => {
                let session = match &target {
                    crate::spine::Target::Tab(id) => self
                        .workspaces
                        .iter()
                        .find(|w| w.workspace.id == workspace)
                        .and_then(|w| w.resolve_session_token(*id)),
                    crate::spine::Target::Task(_) => None,
                };
                // A task here only shows its notice, which needs no waiting.
                if (session.is_some() || self.active_workspace(cx) != Some(workspace))
                    && self.keep_pick(workspace, session, cx)
                {
                    return;
                }
                self.select_workspace_id(workspace, window, cx);
                if self.active_workspace(cx) == Some(workspace) {
                    match target {
                        crate::spine::Target::Tab(id) => {
                            if let Some(session) = self.active(cx).resolve_session_token(id) {
                                self.select_session_id(session, window, cx);
                            }
                        }
                        crate::spine::Target::Task(_) => self.unavailable("Task", cx),
                    }
                }
            }
            O::ToggleUsage => self.unavailable("Usage", cx),
        }
    }
    pub(crate) fn strip_outcome(
        &mut self,
        outcome: crate::session_strip::Outcome,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::session_strip::Outcome as O;
        match outcome {
            O::SelectSession(id) => self.pick_session_id(id, window, cx),
            O::CloseSession(id) => {
                let target = self
                    .active(cx)
                    .panes
                    .get(&crate::session_pane_id(id))
                    .and_then(|p| p.read(cx).session.clone());
                if let Some(target) = target {
                    self.close_target(&target, window, cx);
                } else {
                    self.unavailable("Closing Iced sessions", cx);
                }
            }
            O::NewSession { workspace, .. } if self.active_workspace(cx) == Some(workspace) => {
                self.open_session_picker(window, cx)
            }
            O::CloseWorkspace(id) if self.active_workspace(cx) == Some(id) => {
                self.open_park_sheet(window, cx)
            }
            O::BackToWorkspace | O::TaskOverview => self.unavailable("Task overview", cx),
            O::ToggleWorktreeFollow => self.unavailable("Worktree follow", cx),
            _ => {}
        }
    }
    pub(crate) fn open_new_work_sheet(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.open_workspace_sheet(crate::workspace_sheet::Mode::New, window, cx);
    }

    fn open_workspace_sheet(
        &mut self,
        mode: crate::workspace_sheet::Mode,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        use gitterm_core::work::catalog::{NewWorkSheet, OpenWork, existing_work};
        use gpui::AppContext as _;
        self.session_picker = None;
        self.picker_subscription = None;
        self.park_sheet = None;
        self.park_subscription = None;
        self.settings_sheet = None;
        self.settings_subscription = None;
        let owner = self.owner.read(cx);
        let catalog = owner.iced_catalog();
        let ordered: Vec<_> = catalog
            .into_iter()
            .flat_map(|catalog| {
                catalog.ordered_ids().iter().filter_map(|&id| {
                    let row = catalog.get(id)?;
                    let state = self
                        .workspaces
                        .iter()
                        .find(|state| state.workspace.id == id)?;
                    state
                        .parked
                        .as_ref()
                        .is_none_or(|p| !p.done)
                        .then_some((id, row, state))
                })
            })
            .collect();
        let machines: Vec<_> = ordered
            .iter()
            .map(|(_, row, _)| crate::workspace_config::iced_group(row))
            .collect();
        let open: Vec<_> = ordered
            .iter()
            .zip(&machines)
            .map(|(&(id, w, state), machine)| OpenWork {
                machine,
                parked_at: w.parked.as_ref().map(|p| p.parked_at.as_str()),
                uid: id.token(),
                name: &w.name,
                dir: &w.dir,
                chats: &w.chats,
                claims_new_chats: catalog.is_some_and(|catalog| catalog.claims.contains(&id)),
                running_park: state.parked.is_some(),
            })
            .collect();
        let closed = catalog.map(|catalog| catalog.closed()).unwrap_or_default();
        let closed_machines: Vec<_> = closed
            .iter()
            .map(crate::workspace_config::iced_group)
            .collect();
        let closed: Vec<_> = closed
            .iter()
            .zip(&closed_machines)
            .filter(|(w, machine)| {
                !open.iter().any(|open| {
                    open.machine == *machine && open.name == w.name && open.dir == w.dir
                })
            })
            .map(|(w, machine)| gitterm_core::work::catalog::ClosedWork {
                machine,
                name: &w.name,
                dir: &w.dir,
                chats: &w.chats,
                active: w.active,
                parked_at: w.parked.as_ref().map(|p| p.parked_at.as_str()),
                done_at: w.done_at.as_deref(),
            })
            .collect();
        let existing = existing_work(&open, &closed);
        let targets: Vec<_> = catalog
            .into_iter()
            .flat_map(|catalog| catalog.all())
            .map(|(id, row)| {
                (
                    crate::workspace_config::iced_group(row),
                    row.name.clone(),
                    row.dir.clone(),
                    id,
                )
            })
            .collect();
        let previous_focus = window.focused(cx).unwrap_or_else(|| self.focus.clone());
        let sheet = cx.new(|cx| {
            let home = new_work_home(cx);
            let mut sheet = crate::workspace_sheet::WorkspaceSheet::new(
                mode,
                NewWorkSheet::default(),
                existing,
                home,
                window,
                cx,
            );
            sheet.set_workspace_targets(targets.into_iter());
            sheet.load_work_folders(cx);
            sheet
        });
        self.new_work_subscription = Some(cx.subscribe_in(
            &sheet,
            window,
            move |shell, _, outcome: &crate::workspace_sheet::WorkspaceSheetOutcome, window, cx| {
                shell.new_work_outcome(outcome, window, cx);
                if shell.new_work_sheet.is_none() {
                    previous_focus.focus(window, cx);
                }
            },
        ));
        self.new_work_sheet = Some(sheet);
        self.refresh_new_work_recents(cx);
        self.refresh_sheet_remote_groups(cx);
        self.cover_sheet(true, window, cx);
        cx.notify();
    }
    pub(crate) fn refresh_new_work_recents(&self, cx: &mut gpui::Context<Self>) {
        use crate::find_sidebar::{agent, search};
        let Some(sheet) = &self.new_work_sheet else {
            return;
        };
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let backend = search::backend(cx, &None).ok();
        let catalog = self.recent_repo_candidates(cx);
        let task_dirs: std::sync::Arc<std::collections::HashSet<_>> = self
            .workspaces
            .iter()
            .flat_map(|workspace| self.workspace_tasks(workspace.workspace.id, cx))
            .filter_map(|task| task.worktree.path.clone())
            .collect::<std::collections::HashSet<_>>()
            .into();
        let query = crate::content::client::FolderQuery::for_app(cx);
        let job = agent::Job(executor.spawn(async move {
            use crate::content::client::Agent;
            use gitterm_core::work::catalog::new_work_recent_repos;
            let owner_agent = match backend.as_ref() {
                Some(backend) => Agent::from_backend(backend.clone())
                    .await
                    .ok()
                    .filter(|agent| {
                        agent.has(gitterm_core::remote::content::FOLDER_FACTS_CAPABILITY)
                    }),
                None => None,
            };
            let filter = move |folders: Vec<std::path::PathBuf>| {
                let query = query.clone();
                let owner_agent = owner_agent.clone();
                let task_dirs = task_dirs.clone();
                async move {
                    let candidates: Vec<_> = folders
                        .into_iter()
                        .filter(|dir| !dir.ancestors().any(|ancestor| task_dirs.contains(ancestor)))
                        .collect();
                    let rows = if let Some(agent) = owner_agent {
                        agent.folder_facts(candidates.clone(), None, None).await
                    } else if let Ok(query) = query {
                        query.read(candidates.clone(), None).await
                    } else {
                        return Vec::new();
                    }
                    .unwrap_or_default();
                    new_work_recent_repos(candidates, |dir| {
                        rows.get(dir).is_some_and(|row| row.git_directory)
                    })
                }
            };
            let mut folders = Vec::new();
            if let Some(backend) = backend {
                let max = crate::folder_picker::MAX_RECENT_FOLDERS;
                let mut result = agent::recent_folders(&backend, max, filter.clone()).await;
                if result.as_ref().is_err_and(|error| {
                    error.code() == gitterm_core::remote::repo::Code::Unavailable
                }) && agent::wait_for_publication(&backend).await.is_ok()
                {
                    result = agent::recent_folders(&backend, max, filter.clone()).await;
                }
                folders = result.unwrap_or_default();
            }
            for repo in filter(catalog).await {
                if !folders.contains(&repo) {
                    folders.push(repo);
                }
            }
            folders
        }));
        sheet.update(cx, |sheet, cx| {
            sheet.recent_task = Some(cx.spawn(async move |sheet, cx| {
                let mut job = job;
                if let Ok(recent) = (&mut job.0).await {
                    _ = sheet.update(cx, |sheet, cx| sheet.update_recent(recent, cx));
                }
            }));
        });
    }

    pub(crate) fn new_work_outcome(
        &mut self,
        outcome: &crate::workspace_sheet::WorkspaceSheetOutcome,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::workspace_sheet::WorkspaceSheetOutcome as O;
        use gitterm_core::work::catalog::ExistingWorkAction as A;
        if self.owner.read(cx).workspace_save_pending
            && !matches!(
                outcome,
                O::OpenSaved { .. }
                    | O::OpenExisting {
                        id: A::Resume(_) | A::Reopen(_)
                    }
            )
        {
            return;
        }
        match outcome {
            O::Create { name, start }
                if cx
                    .try_global::<crate::workspace_config::LiveWorkspaces>()
                    .is_some() =>
            {
                if let Some(home) = new_work_home(cx) {
                    self.change_live_workspace(
                        crate::workspace_config::LiveWorkspaceAction::Create {
                            name: name.clone(),
                            start: start.clone(),
                            home,
                        },
                        WorkspaceCompletion::Open { created: true },
                        window,
                        cx,
                    );
                    return;
                } else if let Some(sheet) = &self.new_work_sheet {
                    sheet.update(cx, |sheet, cx| {
                        sheet.show_error("no home directory to put ~/Work in".into(), cx)
                    });
                }
            }
            O::Create { .. } => {
                if let Some(sheet) = &self.new_work_sheet {
                    sheet.update(cx, |sheet, cx| {
                        sheet.show_error("Creating work isn't available in the preview".into(), cx)
                    });
                }
            }
            O::OpenSaved { workspace, reopen }
                if cx
                    .try_global::<crate::workspace_config::LiveWorkspaces>()
                    .is_some() =>
            {
                self.resume_live_workspace_id(*workspace, *reopen, window, cx);
            }
            O::OpenSaved { workspace, .. } => {
                self.reopen_workspace(*workspace, window, cx);
            }
            O::AmbiguousWorkspace => {
                if let Some(sheet) = &self.new_work_sheet {
                    sheet.update(cx, |sheet, cx| {
                        sheet.show_error("Workspace identity is ambiguous".into(), cx)
                    });
                }
            }
            O::OpenExisting {
                id: A::Resume(key) | A::Reopen(key),
            } if cx
                .try_global::<crate::workspace_config::LiveWorkspaces>()
                .is_some() =>
            {
                let reopen = matches!(outcome, O::OpenExisting { id: A::Reopen(_) });
                self.resume_live_workspace(key.clone(), reopen, window, cx);
            }
            O::OpenExisting { id } => {
                let id = match id {
                    A::Switch(id) => self.owner.read(cx).resolve_workspace_token(*id),
                    A::Resume(key) | A::Reopen(key) => self
                        .workspaces
                        .iter()
                        .find(|w| {
                            w.workspace.name == key.name
                                && self
                                    .data
                                    .terminal_cwd(w.workspace.id, cx)
                                    .is_some_and(|d| d == std::path::Path::new(&key.dir))
                        })
                        .map(|w| w.workspace.id),
                };
                if let Some(id) = id.filter(|id| {
                    self.workspaces
                        .iter()
                        .any(|w| w.workspace.id == *id && w.on_bar())
                }) {
                    self.select_workspace_id(id, window, cx);
                } else if let Some(sheet) = &self.new_work_sheet {
                    sheet.update(cx, |sheet, cx| {
                        sheet.show_error("This work is unavailable in preview".into(), cx)
                    });
                }
            }
            O::OpenHost { remote_id, name } => {
                if self.live_chat_enabled(cx) {
                    self.open_host_workspace(remote_id, name, window, cx);
                } else if let Some(sheet) = &self.new_work_sheet {
                    sheet.update(cx, |sheet, cx| {
                        sheet.show_error(
                            "Opening host workspaces isn't available in the preview".into(),
                            cx,
                        )
                    });
                }
            }
            O::BrowseRemote { remote_id } => self.open_folder_picker(
                crate::workspace_sheet::FolderPickerPurpose::NewWorkspace,
                Some(remote_id.clone()),
                window,
                cx,
            ),
            O::Cancel => {
                self.new_work_sheet = None;
                self.new_work_subscription = None;
                self.cover_sheet(false, window, cx);
            }
            O::PickFolder { purpose } => self.open_folder_picker(*purpose, None, window, cx),
        }
        cx.notify();
    }

    pub(crate) fn load_active_iced_history(
        &mut self,
        selected_by_user: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        // Labels belong to every open tab, independently of history availability.
        self.refresh_strip_titles(false, window, cx);
        if self.live_chat_enabled(cx) {
            // Local background chats can receive delivery before a tab is
            // selected. Remote placeholders use their host's Attention rows
            // until the workspace is selected.
            let active_workspace = self.active_workspace(cx);
            let selected = active_workspace.and_then(|workspace| {
                let state = self
                    .workspaces
                    .iter()
                    .find(|state| state.workspace.id == workspace)?;
                Some((workspace, state.active_session?))
            });
            let mut tabs: Vec<_> = self
                .workspaces
                .iter()
                .flat_map(|state| {
                    state.sessions.iter().filter_map(|session| {
                        let pane = state.panes.get(&crate::session_pane_id(session.id))?;
                        if !matches!(
                            pane.read(cx).content,
                            crate::pane::PaneContent::IcedSession(_)
                        ) {
                            return None;
                        }
                        let tab = self
                            .data
                            .imported_chat(state.workspace.id, session.id, cx)?;
                        if Some(state.workspace.id) != active_workspace
                            && tab.agent_config.as_ref().is_some_and(|config| {
                                config.backend() == gitterm_core::chat::types::AgentBackend::Claude
                            })
                            && self
                                .owner
                                .read(cx)
                                .iced_workspace(state.workspace.id)
                                .and_then(crate::workspace_config::workspace_remote_id)
                                .is_some()
                        {
                            return None;
                        }
                        Some((state.workspace.id, session.id, tab))
                    })
                })
                .collect();
            // A saved conversation can appear in more than one tab. Keep the
            // selected tab's existing priority when resume reuses its pane.
            tabs.sort_by_key(|(workspace, id, _)| Some((*workspace, *id)) != selected);
            for (workspace, id, tab) in tabs {
                if let Err(error) =
                    self.mount_live_chat(workspace, tab, Some(id), false, window, cx)
                {
                    self.owner.update(cx, |owner, cx| {
                        owner.error = Some(format!(
                            "Resume chat in workspace {}: {error:#}",
                            workspace.token()
                        ));
                        cx.notify();
                    });
                }
            }
            if let Some((workspace, id)) = selected
                && let Some(pane) = self
                    .workspace(workspace)
                    .panes
                    .get(&crate::session_pane_id(id))
                && let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content
            {
                chat.clone().update(cx, |chat, cx| {
                    if selected_by_user {
                        chat.select_saved_history(cx);
                    } else {
                        chat.load_saved_history(cx);
                    }
                    chat.load_acp_history(cx);
                });
            }
            return;
        }
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let Some(state) = self.workspaces.iter().find(|w| w.workspace.id == workspace) else {
            return;
        };
        let Some(id) = state.active_session else {
            return;
        };
        let Some(tab) = self.data.imported_chat(workspace, id, cx) else {
            return;
        };
        let pane = state.panes[&crate::session_pane_id(id)].clone();
        if !matches!(
            pane.read(cx).content,
            crate::pane::PaneContent::IcedSession(_)
        ) {
            return;
        }
        // Read the task store with the transcript: the shell's roster facts may
        // not be loaded yet when a chat opens at launch.
        let card_source = self.owner.read(cx).iced_catalog().map(|catalog| {
            let source = catalog.source.clone();
            let tasks = crate::data::TaskSource::resolve(&source, cx);
            (catalog.clone(), tasks, tab.clone())
        });
        let Some(conversation) = tab.chat_session_id else {
            return;
        };
        let saved = self
            .owner
            .read(cx)
            .chat_history(Some(std::path::Path::new(&tab.dir)))
            .into_iter()
            .find(|s| s.session_id.as_deref() == Some(&conversation));
        let provider = self
            .owner
            .read(cx)
            .preview()
            .map(|p| p.provider())
            .unwrap_or_else(|| std::path::PathBuf::from("/unavailable"));
        let shutdown = self.owner.read(cx).chat_shutdown.clone();
        let backend = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session)
            .map(|session| session.stage7_backend(None));
        let executor = self.owner.read(cx).repo_executor();
        let history_id = conversation.clone();
        cx.spawn_in(window, async move |shell, cx| {
            let result =
                if let Some(saved) = saved {
                    Ok(saved)
                } else if let (Some(backend), Some(executor)) = (backend, executor) {
                    let id = conversation.clone();
                    let mut job = crate::find_sidebar::agent::Job(
                        executor.spawn(async move { backend.claude_chat_history(id).await }),
                    );
                    match (&mut job.0).await {
                        Ok(Ok(Some(timeline))) => {
                            cx.background_executor()
                                .spawn(async move {
                                    let delegations = card_source
                            .and_then(|(catalog, tasks, tab)| {
                                match crate::data::RosterFacts::read(&catalog, &tasks) {
                                    Ok(facts) => Some(chat_delegation_times(&facts, &tab)),
                                    Err(error) => {
                                        eprintln!("read Iced delegations for history: {error:#}");
                                        None
                                    }
                                }
                            })
                            .unwrap_or_default();
                                    Ok(iced_history_from_timeline(
                                        timeline,
                                        &conversation,
                                        &tab.dir,
                                        provider,
                                        &delegations,
                                    ))
                                })
                                .await
                        }
                        Ok(Ok(None)) => Err("Transcript not found".into()),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(_) => Err("Agent chat history request ended".into()),
                    }
                } else {
                    Err("Agent chat history unavailable".into())
                };
            _ = shell.update_in(cx, |shell, window, cx| {
                let Some(state) = shell
                    .workspaces
                    .iter_mut()
                    .find(|w| w.workspace.id == workspace)
                else {
                    return;
                };
                if state.panes.get(&crate::session_pane_id(id)) != Some(&pane)
                    || !matches!(
                        pane.read(cx).content,
                        crate::pane::PaneContent::IcedSession(_)
                    )
                {
                    return;
                }
                match result {
                    Ok(saved) => {
                        use gpui::AppContext as _;
                        let view = cx
                            .new(|cx| crate::chat::ChatPane::history(shutdown, saved, window, cx));
                        view.update(cx, |view, cx| view.bind_tab_context(workspace, id, cx));
                        // Imported history has no live target and is never registered
                        // as a preview-owned runtime or persisted as a preview chat.
                        pane.update(cx, |p, cx| {
                            p.replace_dictation_destination(
                                crate::pane::PaneContent::PreviewChat(view),
                                cx,
                            );
                            cx.notify();
                        });
                    }
                    Err(error) => pane.update(cx, |p, cx| {
                        p.replace_dictation_destination(
                            crate::pane::PaneContent::IcedSession(format!(
                                "{history_id}\nhistory unavailable in preview\n{error}"
                            )),
                            cx,
                        );
                        cx.notify();
                    }),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Iced's `delegation_times_for_tab`: the chat's delegations as
/// (id, created_at), oldest first, matched to their parent tab by core's rule.
fn chat_delegation_times(
    facts: &crate::data::RosterFacts,
    tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
) -> Vec<(String, String)> {
    let Some(this) = facts
        .tabs
        .iter()
        .position(|t| t.session_uid == tab.session_uid && t.chat_session_id == tab.chat_session_id)
    else {
        return Vec::new();
    };
    let tabs = facts.tabs.iter().enumerate().filter_map(|(index, t)| {
        (t.tab_kind.as_deref() == Some("agent")).then_some((
            index,
            t.session_uid.as_deref()?,
            t.chat_session_id.as_deref(),
            false,
        ))
    });
    facts
        .workers
        .iter()
        .rev()
        .filter(|d| gitterm_core::delegations::parent_tab_id(&d.parent, tabs.clone()) == Some(this))
        .map(|d| (d.delegation_id.clone(), d.created_at.clone()))
        .collect()
}

/// Use Iced's index rules (generated title, summary/first real user message),
/// even for tabs whose history has never been opened or cannot be imported.
#[cfg(test)]
fn read_iced_strip_titles(
    source: &crate::workspace_config::ChatFactsSource,
    home: Option<&std::path::Path>,
    conversations: &[String],
) -> std::collections::HashMap<String, String> {
    use gitterm_core::{chat_facts, chats::ChatBackend};
    let entries = home
        .map(crate::data::read_local_chat_index)
        .unwrap_or_default();
    let mut titles = std::collections::HashMap::new();
    let mut add_children = |facts: &chat_facts::ChatFacts| {
        for child in &facts.children {
            if let Some(title) = child
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                titles
                    .entry(child.session_id.clone())
                    .or_insert_with(|| title.to_owned());
            }
        }
    };
    // A facts file can also name a child whose transcript is absent.
    let ids = entries
        .iter()
        .map(|entry| (entry.backend, entry.id.clone()))
        .chain(conversations.iter().flat_map(|id| {
            ChatBackend::ALL
                .into_iter()
                .map(move |backend| (backend, id.clone()))
        }));
    match source.read(ids) {
        Ok(rows) => {
            for entry in &entries {
                if let Some(row) = rows.get(&(entry.backend, entry.id.clone())) {
                    add_children(&row.facts);
                }
            }
            for id in conversations {
                for backend in [ChatBackend::Claude, ChatBackend::Pi, ChatBackend::Codex] {
                    if let Some(row) = rows.get(&(backend, id.clone())) {
                        add_children(&row.facts);
                    }
                }
            }
        }
        Err(error) => eprintln!("[strip-titles] {error}"),
    }
    // A conversation's own indexed title wins over a parent's recorded brief.
    for entry in entries {
        titles.insert(entry.id, entry.title);
    }
    titles
}

#[cfg(test)]
fn read_iced_history(
    projects: &std::path::Path,
    conversation: &str,
    cwd: &str,
    provider: std::path::PathBuf,
    delegations: &[(String, String)],
) -> Result<crate::chat::SavedChat, String> {
    if conversation.is_empty()
        || !conversation
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("Invalid conversation identity".into());
    }
    let entries =
        std::fs::read_dir(projects).map_err(|e| format!("Read transcript projects: {e}"))?;
    let path = entries
        .filter_map(Result::ok)
        .map(|e| e.path().join(format!("{conversation}.jsonl")))
        .find(|p| p.is_file())
        .ok_or_else(|| "Transcript not found".to_string())?;
    let source = std::fs::read_to_string(&path)
        .map_err(|e| format!("Read transcript {}: {e}", path.display()))?;
    let timeline = gitterm_core::chat::history::parse_claude_transcript_timed(&source);
    Ok(iced_history_from_timeline(
        timeline,
        conversation,
        cwd,
        provider,
        delegations,
    ))
}

fn iced_history_from_timeline(
    timeline: Vec<gitterm_core::harness::transcript::TimedEntry>,
    conversation: &str,
    cwd: &str,
    provider: std::path::PathBuf,
    delegations: &[(String, String)],
) -> crate::chat::SavedChat {
    use gitterm_core::harness::transcript::TranscriptEntry;
    use gitterm_gpui_chat::events::{Entry, Record};
    // Reuse the core RFC3339 conversion so this importer follows history_timeline.
    let timestamp_ms = |at: Option<&str>| {
        let timed = gitterm_core::harness::transcript::TimedEntry {
            at: at.map(str::to_string),
            entry: TranscriptEntry::Harness(
                gitterm_core::chat::types::HarnessEvent::TurnCompleted {
                    status: gitterm_core::chat::types::TurnStatus::Completed,
                    usage: serde_json::Value::Null,
                    cost_usd: None,
                    rate_limit: None,
                },
            ),
        };
        gitterm_core::chat::history::history_timeline(vec![timed], &[])
            .into_iter()
            .find_map(|event| match event {
                gitterm_core::chat::history::HistoryEvent::Other(value)
                    if value["kind"] == "turn_timing" =>
                {
                    value["end_ms"]
                        .as_i64()
                        .and_then(|ms| u64::try_from(ms).ok())
                }
                _ => None,
            })
    };
    let mut records = Vec::new();
    let mut last_activity_ms = None;
    // Iced's history_timeline rule: each card goes back where it was requested;
    // a card with no place stays out here and lands at the end.
    let mut anchors = gitterm_core::chat::history::history_anchor_positions(&timeline, delegations)
        .into_iter()
        .peekable();
    let anchor = |id: String| Record {
        at_ms: None,
        entry: Entry::DisplayDelegation {
            id,
            title: String::new(),
            state: "requested".into(),
            body: String::new(),
        },
    };
    for (index, timed) in timeline.into_iter().enumerate() {
        while let Some((_, id)) = anchors.next_if(|(at, _)| *at == index) {
            records.push(anchor(id));
        }
        let at_ms = timestamp_ms(timed.at.as_deref());
        let entry = match timed.entry {
            TranscriptEntry::UserPrompt(text) => {
                last_activity_ms = None;
                Entry::UserPrompt(text)
            }
            TranscriptEntry::Harness(event) => {
                if matches!(
                    event,
                    gitterm_core::chat::types::HarnessEvent::TurnCompleted { .. }
                ) {
                    if let Some(end_ms) = last_activity_ms.take() {
                        records.push(Record {
                            at_ms: None,
                            entry: Entry::TurnTiming {
                                start_ms: None,
                                end_ms: Some(end_ms),
                                split_ms: None,
                            },
                        });
                    }
                } else if at_ms.is_some() {
                    last_activity_ms = at_ms;
                }
                Entry::Harness(event)
            }
        };
        let is_prompt = matches!(entry, Entry::UserPrompt(_));
        records.push(Record { at_ms, entry });
        // Match history_timeline: start timing markers follow their prompt.
        if is_prompt && let Some(start_ms) = at_ms {
            records.push(Record {
                at_ms: None,
                entry: Entry::TurnTiming {
                    start_ms: Some(start_ms),
                    end_ms: None,
                    split_ms: None,
                },
            });
        }
    }
    // A transcript with no usable entry is an empty chat, as in Iced.
    records.extend(anchors.map(|(_, id)| anchor(id)));
    crate::chat::SavedChat {
        uid: format!("iced-{conversation}"),
        cwd: cwd.into(),
        provider,
        session_id: Some(conversation.into()),
        records,
    }
}

impl crate::Shell {
    pub(crate) fn live_chat_enabled(&self, cx: &gpui::App) -> bool {
        self.owner.read(cx).preview().is_some_and(|preview| {
            matches!(
                crate::chat::policy::current(preview, cx),
                crate::chat::policy::ChatLaunchPolicy::Live { .. }
            )
        })
    }

    fn live_chat_location(
        &self,
        id: &str,
        remote_id: Option<&str>,
        cx: &gpui::App,
    ) -> Option<(crate::WorkspaceId, crate::data::SessionId, bool)> {
        self.workspaces.iter().find_map(|state| {
            if self
                .owner
                .read(cx)
                .iced_workspace(state.workspace.id)
                .and_then(crate::workspace_config::workspace_remote_id)
                .as_deref()
                != remote_id
            {
                return None;
            }
            state.sessions.iter().find_map(|session| {
                let pane = state
                    .panes
                    .get(&crate::session_pane_id(session.id))?
                    .read(cx);
                match &pane.content {
                    crate::pane::PaneContent::PreviewChat(view)
                        if view.read(cx).matches_chat(id) =>
                    {
                        Some((
                            state.workspace.id,
                            session.id,
                            view.read(cx).is_agent_local(),
                        ))
                    }
                    _ => None,
                }
            })
        })
    }

    pub(crate) fn mount_opened_live_chat(
        &mut self,
        workspace: crate::WorkspaceId,
        tab: gitterm_core::workspace_config::WorkspaceTabConfig,
        existing: Option<crate::data::SessionId>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> anyhow::Result<()> {
        self.mount_live_chat(workspace, tab, existing, true, window, cx)
    }

    /// One mounting path for restored tabs and saved conversations opened by either rail.
    pub(crate) fn mount_live_chat(
        &mut self,
        workspace: crate::WorkspaceId,
        tab: gitterm_core::workspace_config::WorkspaceTabConfig,
        existing: Option<crate::data::SessionId>,
        activate: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> anyhow::Result<()> {
        use gpui::AppContext as _;
        if let Some(id) = &tab.chat_session_id
            && let Some((workspace, session, _)) = self.live_chat_location(
                id,
                self.owner
                    .read(cx)
                    .iced_workspace(workspace)
                    .and_then(crate::workspace_config::workspace_remote_id)
                    .as_deref(),
                cx,
            )
        {
            if activate {
                self.reopen_workspace(workspace, window, cx);
                self.select_workspace_id(workspace, window, cx);
                self.select_session_id(session, window, cx);
            }
            return Ok(());
        }
        let owner = self.owner.read(cx);
        let saved = owner
            .iced_workspace(workspace)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Saved chat workspace unavailable"))?;
        let preview = owner
            .preview()
            .ok_or_else(|| anyhow::anyhow!("Chat context unavailable"))?;
        let shutdown = owner.chat_shutdown.clone();
        let fallback = crate::chat::SavedChat {
            uid: fresh_target().session_uid,
            cwd: tab.dir.clone().into(),
            provider: preview.provider(),
            session_id: tab.chat_session_id.clone(),
            records: vec![],
        };
        let acp = tab.agent_config.as_ref().is_some_and(|config| {
            matches!(
                config.backend(),
                gitterm_core::chat::types::AgentBackend::Acp(_)
            )
        });
        let remote = if acp {
            None
        } else {
            self.remote_chat_binding(workspace, cx)?
        };
        let claude = tab.agent_config.as_ref().is_some_and(|config| {
            config.backend() == gitterm_core::chat::types::AgentBackend::Claude
        });
        let local_claude = claude
            && !saved.is_legacy_remote()
            && crate::workspace_config::workspace_remote_id(&saved).is_none();
        let fresh_claude = claude
            && existing.is_none()
            && tab.chat_session_id.is_none()
            && !tab.extra.contains_key(crate::local_agent::CHAT_ID);
        let mut tab = tab;
        let remote = if local_claude {
            if let Some(uid) = &saved.workspace_uid {
                tab.extra
                    .entry(crate::local_agent::HOST_WORKSPACE_UID)
                    .or_insert_with(|| uid.clone().into());
            }
            crate::local_agent::ready_binding(cx)
        } else {
            remote
        };
        let mut error = None;
        let view = cx.new(|cx| {
            match crate::chat::ChatPane::resume_for_workspace(
                shutdown.clone(),
                preview,
                saved,
                tab,
                remote,
                Some(workspace),
                window,
                cx,
            ) {
                Ok(pane) => pane,
                Err(failure) => {
                    error = Some(failure);
                    crate::chat::ChatPane::history(shutdown, fallback, window, cx)
                }
            }
        });
        if let Some(error) = error {
            return Err(error);
        }
        self.install_live_pane(workspace, view.clone(), existing, activate, window, cx);
        if activate && !self.owner.read(cx).workspace_save_pending {
            view.update(cx, |pane, cx| {
                if fresh_claude && pane.load_launch_defaults(true, cx) {
                    return;
                }
                if let Err(error) = pane.save_durable_open(cx) {
                    pane.show_notice(format!("Save Claude tab: {error:#}"), cx);
                }
            });
        }
        Ok(())
    }

    fn install_live_pane(
        &mut self,
        workspace: crate::WorkspaceId,
        view: gpui::Entity<crate::chat::ChatPane>,
        existing: Option<crate::data::SessionId>,
        activate: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use gpui::AppContext as _;
        let target = view.read(cx).target();
        let title = view.read(cx).backend_label();

        let id = existing.unwrap_or_else(crate::SessionId::allocate);
        view.update(cx, |view, cx| view.bind_tab_context(workspace, id, cx));
        self.owner.update(cx, |owner, cx| {
            owner.bind_mounted_caller(workspace, target.session_uid.clone(), id);
            owner.chats.insert(target.session_uid.clone(), view.clone());
            cx.notify();
        });
        let pane_id = crate::session_pane_id(id);
        if let Some(pane) = self.workspace(workspace).panes.get(&pane_id) {
            pane.update(cx, |pane, cx| {
                pane.replace_dictation_destination(crate::pane::PaneContent::PreviewChat(view), cx);
                pane.session = Some(target.clone());
                cx.notify();
            });
        } else {
            let pane = cx.new(|cx| {
                crate::pane::Pane::new(
                    pane_id.clone(),
                    title.clone(),
                    crate::pane::PaneKind::PreviewChat(view),
                    workspace,
                    self.data.clone(),
                    window,
                    cx,
                )
                .with_runtime_session(id)
            });
            self._subscriptions.push(subscribe(&pane, window, cx));
            self.registry
                .borrow_mut()
                .insert(pane_id.clone(), pane.downgrade());
            let state = self
                .workspaces
                .iter_mut()
                .find(|state| state.workspace.id == workspace)
                .expect("selected workspace");
            state.panes.insert(pane_id.clone(), pane);
            state.sessions.push(crate::data::Session {
                id,
                title,
                kind: crate::data::SessionKind::Chat,
            });
        }
        if activate {
            self.reopen_workspace(workspace, window, cx);
            self.select_workspace_id(workspace, window, cx);
            self.select_session_id(id, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_saved_live_chat(
        &mut self,
        workspace: crate::WorkspaceId,
        id: &str,
        indexed: Option<gitterm_core::chats::ChatIndexEntry>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.live_chat_enabled(cx),
            "Conversation resume not available in preview"
        );
        if let Some((workspace, session, _)) = self.live_chat_location(
            id,
            self.owner
                .read(cx)
                .iced_workspace(workspace)
                .and_then(crate::workspace_config::workspace_remote_id)
                .as_deref(),
            cx,
        ) {
            self.reopen_workspace(workspace, window, cx);
            self.select_workspace_id(workspace, window, cx);
            self.select_session_id(session, window, cx);
            return Ok(());
        }
        let saved = self
            .owner
            .read(cx)
            .iced_workspace(workspace)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Saved chat workspace unavailable"))?;
        if let Some(tab) = saved
            .tabs
            .iter()
            .find(|tab| tab.chat_session_id.as_deref() == Some(id))
            .cloned()
        {
            let existing = self
                .owner
                .read(cx)
                .iced_sessions(workspace)
                .iter()
                .zip(&saved.tabs)
                .find(|(_, tab)| tab.chat_session_id.as_deref() == Some(id))
                .map(|(session, _)| session.id)
                .filter(|id| {
                    self.workspace(workspace)
                        .panes
                        .get(&crate::session_pane_id(*id))
                        .is_some_and(|pane| {
                            matches!(
                                pane.read(cx).content,
                                crate::pane::PaneContent::IcedSession(_)
                            )
                        })
                });
            return self.mount_opened_live_chat(workspace, tab, existing, window, cx);
        }
        // A closed tab can still carry the recorded configuration in another
        // workspace. Prefer it over the index's backend/cwd-only metadata.
        let recorded = self.owner.read(cx).iced_catalog().and_then(|catalog| {
            catalog.open().find_map(|(workspace_id, workspace)| {
                if workspace.is_legacy_remote() != saved.is_legacy_remote()
                    || crate::workspace_config::workspace_remote_id(workspace)
                        != crate::workspace_config::workspace_remote_id(&saved)
                {
                    return None;
                }
                workspace
                    .tabs
                    .iter()
                    .find(|tab| tab.chat_session_id.as_deref() == Some(id))
                    .cloned()
                    .map(|tab| (workspace_id, tab))
            })
        });
        if let Some((workspace, tab)) = recorded {
            return self.mount_opened_live_chat(workspace, tab, None, window, cx);
        }
        let indexed = indexed.or_else(|| {
            self.work_sidebars.get(&workspace).and_then(|sidebar| {
                sidebar
                    .read(cx)
                    .indexed_chats()
                    .iter()
                    .find(|entry| entry.id == id)
                    .cloned()
            })
        });
        let indexed = indexed
            .ok_or_else(|| anyhow::anyhow!("Saved conversation metadata unavailable: {id}"))?;
        let mut tab =
            crate::chat::resume::tab(&indexed.cwd, fresh_target().session_uid, Some(id.into()));
        match indexed.backend {
            gitterm_core::chats::ChatBackend::Codex
                if !saved.is_legacy_remote()
                    && crate::workspace_config::workspace_remote_id(&saved).is_none() =>
            {
                tab.agent_config = Some(gitterm_core::harness::acp_launch::new_chat_config(
                    &self.chat_defaults,
                    gitterm_core::chat::types::AcpAgent::Codex,
                ));
            }
            gitterm_core::chats::ChatBackend::Claude => {
                if let Some(source) = cx.try_global::<crate::work_sidebar::IcedWorkSource>() {
                    tab.agent_config = Some(gitterm_core::chats::new_claude_chat_config(
                        &crate::workspace_config::load_iced_settings_from(&source.config).chat,
                    ));
                }
            }
            _ => anyhow::bail!("Resume for this recorded backend is unavailable"),
        }
        self.mount_opened_live_chat(workspace, tab, None, window, cx)
    }
}

pub(crate) struct IndexedResume {
    pub id: gitterm_core::chats::ChatRef,
    pub entry: Option<gitterm_core::chats::ChatIndexEntry>,
    pub mode: crate::find_sidebar::ResumeMode,
    pub work_sidebar: bool,
}

pub(crate) enum WorkspaceCompletion {
    LocalFolder { new_workspace: bool },
    ResumeChat(Box<IndexedResume>),
    Park(gitterm_core::park::Effect),
    Open { created: bool },
}

impl crate::Shell {
    pub(crate) fn open_recent_work_sheet(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.open_workspace_sheet(crate::workspace_sheet::Mode::Open, window, cx);
    }
}

impl crate::Shell {
    pub(crate) fn use_local_folder(
        &mut self,
        purpose: crate::workspace_sheet::FolderPickerPurpose,
        dir: std::path::PathBuf,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let active = self.active_workspace(cx).and_then(|id| {
            self.owner.read(cx).iced_workspace(id).map(|saved| {
                let uid = self.workspace(id).active_session.and_then(|session| {
                    self.workspace(id)
                        .panes
                        .get(&crate::session_pane_id(session))
                        .and_then(|pane| {
                            pane.read(cx)
                                .session
                                .as_ref()
                                .map(|target| target.session_uid.clone())
                        })
                });
                (
                    gitterm_core::workspace_config::WorkspaceTarget::of(saved),
                    uid,
                )
            })
        });
        self.change_live_workspace(
            crate::workspace_config::LiveWorkspaceAction::LocalFolder {
                dir,
                new_workspace: purpose == crate::workspace_sheet::FolderPickerPurpose::NewWorkspace,
                active,
                session_uid: fresh_target().session_uid,
            },
            WorkspaceCompletion::LocalFolder {
                new_workspace: purpose == crate::workspace_sheet::FolderPickerPurpose::NewWorkspace,
            },
            window,
            cx,
        );
    }

    pub(crate) fn change_live_workspace(
        &mut self,
        action: crate::workspace_config::LiveWorkspaceAction,
        completion: WorkspaceCompletion,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.change_live_workspace_for(action, completion, None, window, cx);
    }

    pub(crate) fn change_live_workspace_for(
        &mut self,
        action: crate::workspace_config::LiveWorkspaceAction,
        completion: WorkspaceCompletion,
        target: Option<crate::WorkspaceId>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|s| s.0.clone())
        else {
            return;
        };
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        let binding = if let Some(target) = target {
            match self.owner.read(cx).saved_workspace_for_edit(target) {
                Ok(saved) => Some(crate::workspace_config::SavedWorkspaceTarget::of(saved)),
                Err(error) => {
                    self.owner.update(cx, |owner, cx| {
                        owner.error = Some(format!("Save workspace: {error}"));
                        cx.notify();
                    });
                    return;
                }
            }
        } else {
            None
        };
        let created = matches!(&completion, WorkspaceCompletion::Open { created: true });
        let shown_before: std::collections::HashSet<_> =
            if matches!(&completion, WorkspaceCompletion::Park(_)) {
                Default::default()
            } else {
                self.workspaces
                    .iter()
                    .filter(|w| w.on_bar())
                    .map(|w| w.workspace.id)
                    .collect()
            };
        if created && let Some(sheet) = &self.new_work_sheet {
            sheet.update(cx, |sheet, cx| sheet.begin_create(cx));
        }
        self.remote.mirrors.invalidate();
        self.owner
            .update(cx, |owner, _| owner.begin_workspace_save());
        let queued_pick = self.replaying_workspace_open;
        let selected = match &completion {
            WorkspaceCompletion::Open { .. }
            | WorkspaceCompletion::LocalFolder { .. }
            | WorkspaceCompletion::ResumeChat(_)
            | WorkspaceCompletion::Park(gitterm_core::park::Effect::Return {
                activate: true,
                ..
            }) if queued_pick.is_none() => None,
            _ => self
                .workspaces
                .iter()
                .find(|w| Some(w.workspace.id) == self.active_workspace(cx) && w.on_bar())
                .map(|w| {
                    let saved = self.owner.read(cx).iced_workspace(w.workspace.id);
                    crate::workspace_config::WorkspaceSaveSelection {
                        key: gitterm_core::park::Key {
                            name: w.workspace.name.clone(),
                            dir: saved.map(|row| row.dir.clone()).unwrap_or_default(),
                        },
                        workspace_uid: queued_pick
                            .and_then(|_| saved.and_then(|row| row.workspace_uid.clone())),
                    }
                }),
        };
        let keep_running = matches!(
            &completion,
            WorkspaceCompletion::Park(gitterm_core::park::Effect::Park {
                mode: gitterm_core::park::Mode::KeepRunning,
                ..
            })
        );
        let work_park_claim = target
            .filter(|_| {
                matches!(
                    &action,
                    crate::workspace_config::LiveWorkspaceAction::Park { .. }
                )
            })
            .and_then(|target| {
                let owner = self.owner.read(cx);
                owner
                    .iced_catalog()?
                    .claims
                    .contains(&target)
                    .then_some(())?;
                owner.iced_workspace(target)?.workspace_uid.clone()
            });
        let folder_client = crate::content::client::FolderQuery::for_app(cx);
        #[cfg(test)]
        let fixture = matches!(
            &folder_client,
            Ok(crate::content::client::FolderQuery::Fixture(_))
        );
        #[cfg(not(test))]
        let fixture = false;
        let save = cx.background_executor().spawn(async move {
            let legacy = if !fixture
                && !store.uses_agent_catalog()
                && let crate::workspace_config::LiveWorkspaceAction::Create { name, home, .. } =
                    &action
            {
                let client = folder_client?;
                let folder = client
                    .create_workspace_folder(home.join("Work"), name)
                    .await?;
                Some((client, folder))
            } else {
                None
            };
            let saved = crate::workspace_config::save_live_workspace_for(
                &store,
                action,
                selected,
                binding,
                keep_running,
                work_park_claim,
                legacy
                    .as_ref()
                    .map(|(_, folder)| std::path::PathBuf::from(&folder.directory)),
            );
            if let Some((client, folder)) = legacy {
                client
                    .finish_workspace_folder(folder.creation_id, saved.is_err())
                    .await;
            }
            saved
        });
        cx.spawn_in(window, async move |shell, cx| {
            let saved = save.await;
            let _ = shell.update_in(cx, |shell, window, cx| {
                shell
                    .owner
                    .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                match saved {
                    Err(error) => {
                        if let Some(sheet) = &shell.new_work_sheet {
                            if created {
                                sheet.update(cx, |sheet, cx| sheet.create_failed(error, cx));
                                return;
                            }
                            sheet.update(cx, |sheet, cx| sheet.show_error(error.clone(), cx));
                        }
                        shell.owner.update(cx, |owner, cx| {
                            owner.error = Some(format!("Save workspace: {error}"));
                            cx.notify();
                        });
                    }
                    Ok(saved) => {
                        if created && shell.new_work_sheet.take().is_some() {
                            shell.new_work_subscription = None;
                            shell.cover_sheet(false, window, cx);
                            shell.focus.focus(window, cx);
                            cx.notify();
                        }
                        shell.cleanup_done_snapshots(&saved, cx);
                        let select = shell.wants_workspace_open_selection(queued_pick)
                            && (shell.pending_workspace_opens.is_empty()
                                || shell.pending_pick.is_none());
                        // Register before publication: an immediate close must await summaries.
                        shell.load_activating_mirror_workers(&saved.workspace, window, cx);
                        let id = shell.owner.update(cx, |owner, cx| {
                            let current = if matches!(&completion, WorkspaceCompletion::Park(_)) {
                                None
                            } else {
                                owner.superseding_open_workspace(&saved)
                            };
                            if let WorkspaceCompletion::LocalFolder { new_workspace } = &completion {
                                owner.publish_folder_workspace(
                                    saved,
                                    *new_workspace,
                                    cx,
                                )
                            } else {
                                owner.publish_workspace_for(saved, created, target, cx)
                            }
                            .or(current)
                        });
                        shell.prune_mirror_workers(cx);
                        shell.sync_mirror_workers(cx);
                        match completion {
                            WorkspaceCompletion::Park(mut effect) => {
                                if !select
                                    && let gitterm_core::park::Effect::Return { activate, .. } = &mut effect
                                {
                                    *activate = false;
                                }
                                let close_sheet = matches!(
                                    effect,
                                    gitterm_core::park::Effect::Park { .. }
                                        | gitterm_core::park::Effect::Close { .. }
                                        | gitterm_core::park::Effect::Return { activate: true, .. }
                                );
                                let activate = match &effect {
                                    gitterm_core::park::Effect::Return {
                                        uid,
                                        activate: true,
                                        ..
                                    } => shell
                                        .workspaces
                                        .iter()
                                        .find(|w| w.runtime_uid == *uid)
                                        .map(|w| w.workspace.id),
                                    _ => None,
                                };
                                let already_woke =
                                    matches!(effect, gitterm_core::park::Effect::Park { .. })
                                        && id.or(target).is_some_and(|id| {
                                            shell
                                                .owner
                                                .read(cx)
                                                .iced_workspace(id)
                                                .is_some_and(|row| row.active)
                                        });
                                if !already_woke {
                                    shell.apply_park_to(effect, target, window, cx);
                                }
                                shell.select_bar_workspace(cx);
                                if let Some(id) = activate {
                                    shell.select_workspace_id(id, window, cx);
                                }
                                if close_sheet {
                                    shell.park_sheet = None;
                                    shell.park_subscription = None;
                                    shell.cover_sheet(false, window, cx);
                                }
                            }
                            completion @ (WorkspaceCompletion::Open { .. }
                            | WorkspaceCompletion::LocalFolder { .. }
                            | WorkspaceCompletion::ResumeChat(_)) => {
                                let local_folder =
                                    matches!(completion, WorkspaceCompletion::LocalFolder { .. });
                                let resume = match completion {
                                    WorkspaceCompletion::ResumeChat(request) => Some(request),
                                    _ => None,
                                };
                                let Some(id) = id else {
                                    if shell.owner.read(cx).error.is_none() {
                                        shell.bar_error(
                                            "Open workspace: The workspace is unavailable in the current catalog".into(),
                                            cx,
                                        );
                                    }
                                    return;
                                };
                                let shown = shell.workspaces.iter().any(|w| w.workspace.id == id && w.on_bar());
                                let reveal = !shown || created || local_folder;
                                if reveal {
                                    if shell.workspaces.iter().any(|w| {
                                        w.workspace.id == id
                                            && w.parked.as_ref().is_some_and(|p| !p.running)
                                    }) {
                                        shell.owner.update(cx, |owner, _| owner.resumed_workspace_order(id));
                                    }
                                    if let Err(error) = shell.show_reopened_workspace(id, window, cx) {
                                        shell.bar_error(format!("Open workspace: {error:#}"), cx);
                                        return;
                                    }
                                }
                                if select {
                                    shell.select_workspace_id(id, window, cx);
                                }
                                if resume.as_ref().is_some_and(|r| r.id.remote_id.is_some())
                                    && let Err(error) =
                                        shell.mount_remote_folder_browser(id, window, cx)
                                {
                                    shell.owner.update(cx, |owner, cx| {
                                        owner.error = Some(format!("Open workspace: {error:#}"));
                                        cx.notify();
                                    });
                                    return;
                                }
                                if local_folder {
                                    shell.reconcile_stopped_workspace(id, window, cx);
                                }
                                // The watch can mount the dock before the action receipt.
                                if reveal || !shown_before.contains(&id) {
                                    shell.restore_live_workspace_sessions(id, window, cx);
                                }
                                if let Some(request) = resume.filter(|_| select) {
                                    if let Err(error) = shell.resume_indexed_chat(
                                        &request.id,
                                        request.entry,
                                        request.mode,
                                        Some(id),
                                        window,
                                        cx,
                                    ) {
                                        shell.owner.update(cx, |owner, cx| {
                                            owner.error = Some(format!("Resume chat: {error:#}"));
                                            cx.notify();
                                        });
                                    }
                                    if request.work_sidebar
                                        && let Some(active) = shell.active_workspace(cx)
                                    {
                                        shell.workspace_mut(active).store.regions.sidebar_mode =
                                            crate::SidebarMode::Work;
                                    }
                                    let target_owner = shell.find_owner(cx);
                                    shell.find_state.borrow_mut().reduce(
                                        gitterm_core::find::state::Intent::ClosePreview(
                                            target_owner,
                                        ),
                                    );
                                }
                            }
                        }
                        if let Some(sheet) = &shell.park_sheet {
                            let rows = shell.parked_list_rows(cx);
                            sheet.update(cx, |sheet, cx| sheet.set_rows(rows, cx));
                        }
                        shell.refresh_saved_facts(cx);
                        shell.sync_git_visibility(false, cx);
                        shell.sync_content_selection(cx);
                        if select {
                            shell.focus.focus(window, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn show_reopened_workspace(
        &mut self,
        id: crate::WorkspaceId,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> anyhow::Result<()> {
        self.mount_workspace(id, window, cx)?;
        self.workspace_mut(id).parked = None;
        self.sync_workspace_machine_menu(id, cx);
        self.owner.update(cx, |owner, _| {
            owner.stopped_workspaces.remove(&id);
        });
        Ok(())
    }

    pub(crate) fn reconcile_stopped_workspace(
        &mut self,
        workspace: crate::WorkspaceId,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use gpui::AppContext as _;
        let mut sessions = self.data.sessions(workspace, cx);
        let active = self.data.active_session(workspace, cx);
        // A chat reopening Done work has discarded both saved inventories.
        // Do not retain stopped bottom panes that the new DTO no longer owns.
        let discard_done_bottom = self
            .workspace(workspace)
            .parked
            .as_ref()
            .is_some_and(|p| p.done)
            && self
                .owner
                .read(cx)
                .iced_workspace(workspace)
                .is_some_and(|w| w.bottom_terminals.is_empty());
        let bottom = if discard_done_bottom {
            vec![]
        } else {
            crate::bottom_pane_ids(self.workspace(workspace), cx)
        };
        let state = self
            .workspaces
            .iter_mut()
            .find(|w| w.workspace.id == workspace)
            .unwrap();
        // Stop clears runtime targets. Reconstruct missing main panes from the
        // filtered DTO identities, keeping bottom panes in their own inventory.
        let removed: Vec<_> = state
            .sessions
            .iter()
            .filter(|old| {
                !bottom.contains(&crate::session_pane_id(old.id))
                    && !sessions.iter().any(|s| s.id == old.id)
            })
            .map(|s| crate::session_pane_id(s.id))
            .collect();
        sessions.extend(
            state
                .sessions
                .iter()
                .filter(|s| bottom.contains(&crate::session_pane_id(s.id)))
                .cloned(),
        );
        state.sessions = sessions;
        state.active_session = active;
        for id in removed {
            if let Some(pane) = state.panes.remove(&id) {
                state
                    .dock
                    .update(cx, |dock, cx| dock.remove_panel(pane, window, cx));
            }
            self.registry.borrow_mut().remove(&id);
            self.run_tabs.remove(&id);
        }
        for session in &state.sessions {
            let id = crate::session_pane_id(session.id);
            if state.panes.contains_key(&id) {
                continue;
            }
            let text = self
                .data
                .imported_session(workspace, session.id, cx)
                .expect("saved session");
            let pane = cx.new(|cx| {
                crate::pane::Pane::new(
                    id.clone(),
                    session.title.clone(),
                    crate::pane::PaneKind::IcedSession(text),
                    workspace,
                    self.data.clone(),
                    window,
                    cx,
                )
                .with_runtime_session(session.id)
            });
            self._subscriptions.push(subscribe(&pane, window, cx));
            self._subscriptions
                .push(cx.observe_in(&pane, window, |shell, pane, window, cx| {
                    shell.wake_terminal(pane.clone(), window, cx);
                    cx.notify();
                }));
            self.registry
                .borrow_mut()
                .insert(id.clone(), pane.downgrade());
            state.panes.insert(id, pane.clone());
            state.dock.update(cx, |dock, cx| {
                dock.add_panel_view(
                    crate::panel_handle(pane),
                    gpui_component::dock::DockPlacement::Center,
                    None,
                    window,
                    cx,
                )
            });
        }
    }

    /// Saved terminal and chat DTOs remain the source of truth when a stopped
    /// workspace is restored. Keep-running parks never reconstruct these panes.
    pub(crate) fn restore_live_workspace_sessions(
        &mut self,
        workspace: crate::WorkspaceId,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.restore_live_workspace(workspace, true, window, cx);
    }

    pub(crate) fn restore_live_workspace(
        &mut self,
        workspace: crate::WorkspaceId,
        chats: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(saved) = self.owner.read(cx).iced_workspace(workspace).cloned() else {
            return;
        };
        let remote = saved.is_legacy_remote()
            || matches!(
                saved.location,
                Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
            );
        if remote && !crate::safe_mode::active(cx) {
            self.restore_remote_terminals(workspace, &saved, window, cx);
        }
        let imported = self.owner.read(cx).iced_sessions(workspace);
        if !remote
            && !crate::safe_mode::active(cx)
            && saved.done_at.is_none()
            && crate::bottom_pane_ids(self.workspace(workspace), cx).is_empty()
            && !saved.bottom_terminals.is_empty()
        {
            let bottom_visible = self.workspace(workspace).store.regions.bottom_visible;
            let selected = self.active_workspace(cx);
            self.owner.update(cx, |owner, cx| {
                owner.dispatch(
                    crate::workspace_status::Intent::Activate(workspace),
                    std::time::Instant::now(),
                    cx,
                )
            });
            let layout_key = self.workspace(workspace).workspace.layout_key.clone();
            for (index, terminal) in saved.bottom_terminals.iter().enumerate() {
                let session_uid =
                    crate::terminal_setup::bottom_terminal_uid(&layout_key, index, terminal);
                let mut extra = terminal.extra.clone();
                let reattach = crate::terminal_setup::reattach_saved_bottom(&extra);
                extra.insert("session_uid".into(), session_uid.clone().into());
                self.new_terminal_launch(
                    gpui_component::dock::DockPlacement::Bottom,
                    Some(terminal.dir.clone().into()),
                    Some(crate::PaneStart::RestoreBottom {
                        session_uid,
                        extra,
                        reattach,
                    }),
                    window,
                    cx,
                );
            }
            if let Some(first) = crate::bottom_pane_ids(self.workspace(workspace), cx).first() {
                self.show_workspace_pane(workspace, first, window, cx);
            }
            self.workspace_mut(workspace).store.regions.bottom_visible = bottom_visible;
            if let Some(selected) = selected {
                self.owner.update(cx, |owner, cx| {
                    owner.dispatch(
                        crate::workspace_status::Intent::Activate(selected),
                        std::time::Instant::now(),
                        cx,
                    )
                });
            }
        }
        let bottom = crate::bottom_pane_ids(self.workspace(workspace), cx);
        let active = self.workspace(workspace).active_session;
        let sessions = self.workspace(workspace).sessions.clone();
        for session in &sessions {
            let pane_id = crate::session_pane_id(session.id);
            let pane = self.workspace(workspace).panes[&pane_id].clone();
            if bottom.contains(&pane_id) && !crate::safe_mode::active(cx) {
                if !self.run_tabs.contains_key(&pane_id) {
                    pane.update(cx, |pane, cx| pane.resume_terminal(true, window, cx));
                }
                continue;
            }
            let target = pane.read(cx).task_session(cx);
            let tab = target
                .as_ref()
                .and_then(|target| {
                    saved
                        .tabs
                        .iter()
                        .find(|tab| tab.session_uid.as_deref() == Some(&target.session_uid))
                })
                .or_else(|| {
                    imported
                        .iter()
                        .position(|s| s.id == session.id)
                        .and_then(|i| saved.tabs.get(i))
                });
            let tab = tab.cloned().or_else(|| {
                // Iced restores an empty local inventory as one home shell.
                // Give that shell its caller before a later action saves it.
                (!remote
                    && saved.tabs.is_empty()
                    && imported.first().is_some_and(|s| s.id == session.id))
                .then(|| {
                    gitterm_core::workspace_config::WorkspaceTabConfig::from_terminal(
                        std::path::Path::new(&saved.dir),
                        std::path::Path::new(&saved.dir),
                        None,
                        &fresh_target(),
                        None,
                        false,
                    )
                })
            });
            let Some(tab) = tab else { continue };
            if tab.tab_kind.as_deref() == Some("agent") {
                if !chats {
                    continue;
                }
                if matches!(
                    &self.workspace(workspace).panes[&crate::session_pane_id(session.id)]
                        .read(cx)
                        .content,
                    crate::pane::PaneContent::PreviewChat(_)
                ) {
                    continue;
                }
                if let Err(error) =
                    self.mount_live_chat(workspace, tab, Some(session.id), false, window, cx)
                {
                    self.owner.update(cx, |owner, cx| {
                        owner.error = Some(format!("Resume chat: {error:#}"));
                        cx.notify();
                    });
                }
            } else if !remote && !crate::safe_mode::active(cx) {
                let pane =
                    self.workspace(workspace).panes[&crate::session_pane_id(session.id)].clone();
                if pane.read(cx).session.is_none() {
                    pane.update(cx, |pane, _| pane.imported_tab = Some(tab.clone()));
                    let host = cx
                        .try_global::<crate::task_host::GpuiTaskHost>()
                        .map(|h| h.0.clone());
                    let name = self.workspace(workspace).workspace.name.clone();
                    let result = host
                        .ok_or_else(|| "Live terminal host is unavailable".to_owned())
                        .and_then(|host| {
                            let launched = host.update(cx, |host, cx| {
                                host.open_live_terminal(&name, &tab, true, cx)
                            })?;
                            Ok((host, launched))
                        });
                    match result {
                        Ok((host, launched)) => {
                            if let Some(view) =
                                host.update(cx, |host, _| host.take_terminal(&launched.session_id))
                            {
                                self.adopt_terminal_view(&pane, view, launched.target, window, cx);
                                pane.update(cx, |pane, _| {
                                    pane.terminal_cwd = Some(launched.cwd);
                                    pane.exited = false;
                                    pane.startup_command = launched.startup_command;
                                    pane.chat_session_id = launched.chat_session_id;
                                });
                            }
                        }
                        Err(error) => pane.update(cx, |pane, cx| {
                            let identity = tab
                                .session_identity()
                                .open(|| fresh_target().session_uid)
                                .identity;
                            pane.session = Some(Target {
                                session_uid: identity.session_uid,
                                task_id: tab.task_id.clone(),
                                task_session_id: tab.task_session_id.clone(),
                                ..fresh_target()
                            });
                            pane.startup_command = tab.startup_command.clone();
                            pane.chat_session_id = tab.chat_session_id.clone();
                            pane.terminal_cwd = Some(tab.dir.clone().into());
                            pane.exited = true;
                            pane.replace_dictation_destination(
                                crate::pane::PaneContent::Error(format!(
                                    "Restore terminal: {error}"
                                )),
                                cx,
                            );
                            cx.notify();
                        }),
                    }
                }
            }
        }
        if let Some(active) = active {
            self.workspace_mut(workspace).active_session = Some(active);
            self.show_workspace_pane(workspace, &crate::session_pane_id(active), window, cx);
        }
    }
}

impl crate::Shell {
    pub(crate) fn launch_agent_preset(
        &mut self,
        index: usize,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.launch_cli_preset(index, false, window, cx);
    }

    fn launch_cli_preset(
        &mut self,
        index: usize,
        resume: bool,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending
            || !self.local
            || !self.workspaces.iter().any(|state| state.on_bar())
        {
            return;
        }
        if !self.live_chat_enabled(cx) {
            self.preview_unavailable("Launch agent preset", cx);
            return;
        }
        let Some(preset) = self.agent_presets.get(index).cloned() else {
            return;
        };
        let resume_command = if resume {
            Some(preset.resume_command.as_deref().unwrap_or(&preset.command))
        } else {
            None
        };
        if self.launch_remote_agent_preset(&preset.name, resume_command, window, cx) {
            return;
        }
        if self
            .active_workspace(cx)
            .and_then(|id| self.owner.read(cx).iced_workspace(id))
            .is_some_and(|saved| saved.is_legacy_remote())
        {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!(
                    "Configure a GitTerm agent for this host to open {}",
                    preset.name
                ));
                cx.notify();
            });
            return;
        }
        let Some(host) = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .map(|h| h.0.clone())
        else {
            return;
        };
        let state = self.active(cx);
        let cwd = state
            .active_session
            .and_then(|id| state.panes.get(&crate::session_pane_id(id)))
            .and_then(|pane| pane.read(cx).task_folder(cx))
            .or_else(|| self.data.terminal_cwd(state.workspace.id, cx));
        let Some(cwd) = cwd else {
            self.preview_unavailable("Remote terminal", cx);
            return;
        };
        let name = state.workspace.name.clone();
        let (command, chat_session_id) = if resume {
            (
                preset
                    .resume_command
                    .clone()
                    .unwrap_or_else(|| preset.command.clone()),
                None,
            )
        } else {
            gitterm_core::workers::with_preassigned_session_id(&preset.command)
        };
        let tab = gitterm_core::workspace_config::WorkspaceTabConfig {
            dir: cwd.to_string_lossy().into_owned(),
            startup_command: Some(command),
            chat_session_id: chat_session_id.clone(),
            extra: Default::default(),
            repo_dir: None,
            tab_kind: None,
            agent_config: None,
            task_id: None,
            task_session_id: None,
            worker_shutdown_refused: false,
            session_uid: None,
        };
        match host.update(cx, |host, cx| {
            host.open_live_terminal(&name, &tab, false, cx)
        }) {
            Ok(launched) => {
                if let Some(pane) = self.adopt_task_terminal(&host, &launched, window, cx) {
                    pane.update(cx, |pane, _| {
                        pane.startup_command = launched.startup_command;
                        pane.chat_session_id = launched.chat_session_id;
                        pane.title = preset.name;
                    });
                }
            }
            Err(error) => self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!("Launch {}: {error}", preset.name));
                cx.notify();
            }),
        }
    }

    pub(crate) fn live_workspace_bottom_terminals(
        &self,
        uid: u64,
        cx: &gpui::App,
    ) -> Vec<gitterm_core::workspace_config::BottomTerminalConfig> {
        let Some(state) = self.workspaces.iter().find(|w| w.runtime_uid == uid) else {
            return vec![];
        };
        let bottom = crate::bottom_pane_ids(state, cx);
        if bottom.is_empty()
            && let Some(saved) = self.owner.read(cx).iced_workspace(state.workspace.id)
            && (crate::safe_mode::active(cx)
                || saved.is_legacy_remote()
                || crate::workspace_config::workspace_remote_id(saved).is_some())
        {
            // Unmounted descriptors (remote or safe mode) retain their inventory
            // when the user parks or saves the workspace.
            return saved.bottom_terminals.clone();
        }
        bottom
            .into_iter()
            .filter(|id| !self.run_tabs.contains_key(id))
            .filter_map(|id| state.panes.get(&id)?.read(cx).bottom_terminal_config(cx))
            .collect()
    }

    pub(crate) fn live_workspace_tabs(
        &self,
        uid: u64,
        cx: &gpui::App,
    ) -> Vec<gitterm_core::workspace_config::WorkspaceTabConfig> {
        let Some(state) = self.workspaces.iter().find(|w| w.runtime_uid == uid) else {
            return vec![];
        };
        let Some(saved) = self.owner.read(cx).iced_workspace(state.workspace.id) else {
            return vec![];
        };
        let imported = self.owner.read(cx).iced_sessions(state.workspace.id);
        let bottom = crate::bottom_pane_ids(state, cx);
        state
            .sessions
            .iter()
            .filter(|session| {
                let id = crate::session_pane_id(session.id);
                !bottom.contains(&id) && !self.run_tabs.contains_key(&id)
            })
            .filter_map(|session| {
                let pane = state
                    .panes
                    .get(&crate::session_pane_id(session.id))?
                    .read(cx);
                let target = match &pane.content {
                    crate::pane::PaneContent::PreviewChat(view) => Some(view.read(cx).target()),
                    _ => pane.session.clone(),
                };
                let existing = target
                    .as_ref()
                    .and_then(|target| {
                        saved
                            .tabs
                            .iter()
                            .find(|tab| tab.session_uid.as_deref() == Some(&target.session_uid))
                    })
                    .cloned()
                    // Index-derived legacy ids change after closing an earlier tab.
                    // The original DTO stays owned by its runtime pane.
                    .or_else(|| pane.imported_tab.clone())
                    .or_else(|| {
                        imported
                            .iter()
                            .position(|s| s.id == session.id)
                            .and_then(|i| saved.tabs.get(i))
                            .cloned()
                    });
                let cwd = pane.task_folder(cx).unwrap_or_else(|| {
                    existing
                        .as_ref()
                        .map(|t| t.dir.clone())
                        .unwrap_or_else(|| saved.dir.clone())
                        .into()
                });
                let mut tab = if let Some(tab) = existing {
                    tab
                } else if let crate::pane::PaneContent::PreviewChat(view) = &pane.content {
                    crate::chat::resume::tab(
                        &cwd,
                        view.read(cx).target().session_uid,
                        view.read(cx).chat_session_id(),
                    )
                } else {
                    gitterm_core::workspace_config::WorkspaceTabConfig {
                        extra: Default::default(),
                        dir: cwd.to_string_lossy().into_owned(),
                        repo_dir: Some(if saved.is_legacy_remote() || matches!(saved.location, Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })) {
                            cwd.to_string_lossy().into_owned()
                        } else { saved.dir.clone() }),
                        startup_command: None,
                        tab_kind: None,
                        agent_config: None,
                        chat_session_id: None,
                        task_id: target.as_ref().and_then(|t| t.task_id.clone()),
                        task_session_id: target.as_ref().and_then(|t| t.task_session_id.clone()),
                        worker_shutdown_refused: false,
                        session_uid: target.as_ref().map(|t| t.session_uid.clone()),
                    }
                };
                if let Some(target) = target {
                    tab.session_uid = Some(target.session_uid);
                    tab.task_id = target.task_id;
                    tab.task_session_id = target.task_session_id;
                }
                let mounted_local_terminal = !saved.is_legacy_remote()
                    && crate::workspace_config::workspace_remote_id(saved).is_none()
                    && tab.tab_kind.as_deref() != Some("agent")
                    && pane.session.is_some();
                if mounted_local_terminal {
                    // Iced workspace_config projects a terminal's launch repo,
                    // including legacy records that had only a cwd, and omits
                    // the explicit terminal discriminator on its next save.
                    tab.repo_dir.get_or_insert_with(|| tab.dir.clone());
                    tab.tab_kind = None;
                    tab.agent_config = None;
                    tab.startup_command = pane.startup_command.clone();
                    tab.chat_session_id = pane.chat_session_id.clone();
                } else {
                    if pane.startup_command.is_some() {
                        tab.startup_command = pane.startup_command.clone();
                    }
                    if pane.chat_session_id.is_some() {
                        tab.chat_session_id = pane.chat_session_id.clone();
                    }
                }
                tab.dir = pane.terminal_saved_dir.as_ref().unwrap_or(&cwd).to_string_lossy().into_owned();
                if matches!(saved.location, Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })) && pane.startup_command.is_some() {
                    tab.repo_dir = Some(cwd.to_string_lossy().into_owned());
                    tab.tab_kind = None;
                    tab.agent_config = None;
                    tab.chat_session_id = pane.chat_session_id.clone();
                    tab.worker_shutdown_refused = false;
                }
                if let crate::pane::PaneContent::PreviewChat(view) = &pane.content {
                    tab.chat_session_id = view.read(cx).chat_session_id();
                    if view.read(cx).is_remote() { tab.agent_config = Some(view.read(cx).config().clone()); }
                }
                Some(tab)
            })
            .collect()
    }
}

impl crate::Shell {
    fn indexed_chat(
        &self,
        id: &gitterm_core::chats::ChatRef,
        cx: &gpui::App,
    ) -> Option<gitterm_core::chats::ChatIndexEntry> {
        crate::find_sidebar::entry(&self.find_state.borrow(), id)
            .cloned()
            .or_else(|| {
                id.remote_id
                    .is_none()
                    .then(|| {
                        self.work_sidebars.values().find_map(|sidebar| {
                            sidebar
                                .read(cx)
                                .indexed_chats()
                                .iter()
                                .find(|entry| entry.id == id.id)
                                .cloned()
                        })
                    })
                    .flatten()
            })
    }

    /// Iced's registry rule, shared by Work and all three Find resume modes.
    pub(crate) fn resume_indexed_chat(
        &mut self,
        id: &gitterm_core::chats::ChatRef,
        indexed: Option<gitterm_core::chats::ChatIndexEntry>,
        mode: crate::find_sidebar::ResumeMode,
        into: Option<crate::WorkspaceId>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> anyhow::Result<()> {
        use crate::find_sidebar::ResumeMode;
        use gitterm_core::chats::{ChatEntryResume, ChatMachine, can_resume_as_chat};
        anyhow::ensure!(
            self.live_chat_enabled(cx),
            "Conversation resume not available in preview"
        );
        let saving = self.owner.read(cx).workspace_save_pending;
        anyhow::ensure!(
            !saving || id.remote_id.is_none(),
            "Workspace save is still pending; try resume again"
        );
        let existing = self.workspaces.iter().find_map(|workspace| {
            workspace.sessions.iter().find_map(|session| {
                (self.find_conversation(workspace, session, cx).as_ref() == Some(id))
                    .then_some((workspace.workspace.id, session.id))
            })
        });
        if let Some((workspace, session)) = existing {
            if saving {
                self.queue_indexed_chat_resume(
                    crate::WorkspaceOpenTarget::Saved(workspace),
                    id.clone(),
                    indexed,
                    mode,
                    into,
                );
            } else if !self.workspace(workspace).on_bar() {
                self.reopen_workspace_for_chat(
                    workspace,
                    IndexedResume {
                        id: id.clone(),
                        entry: indexed,
                        mode,
                        work_sidebar: into.is_some(),
                    },
                    window,
                    cx,
                )?;
            } else if self.wants_workspace_open_selection(self.replaying_workspace_open) {
                self.select_workspace_id(workspace, window, cx);
                self.select_session_id(session, window, cx);
            }
            return Ok(());
        }
        if let Some(remote_id) = &id.remote_id {
            let entry = indexed
                .or_else(|| self.indexed_chat(id, cx))
                .ok_or_else(|| {
                    anyhow::anyhow!("cannot resume {}: not in {remote_id}'s index", id.id)
                })?;
            return self.resume_remote_indexed_chat(id, entry, mode, window, cx);
        }
        // ACP sessions have recorded tab configuration, not Claude index metadata.
        let acp_workspace = self.owner.read(cx).iced_catalog().and_then(|catalog| {
            catalog.open().find_map(|(workspace_id, workspace)| {
                (crate::workspace_config::workspace_remote_id(workspace).is_none()
                    && !workspace.is_legacy_remote()
                    && workspace.tabs.iter().any(|tab| {
                        tab.chat_session_id.as_deref() == Some(&id.id)
                            && tab.agent_config.as_ref().is_some_and(|config| {
                                matches!(
                                    config.backend(),
                                    gitterm_core::chat::types::AgentBackend::Acp(_)
                                )
                            })
                    }))
                .then_some(workspace_id)
            })
        });
        if let Some(workspace) = acp_workspace {
            if saving {
                self.queue_indexed_chat_resume(
                    crate::WorkspaceOpenTarget::Saved(workspace),
                    id.clone(),
                    indexed,
                    mode,
                    into,
                );
                return Ok(());
            }
            if !self
                .workspaces
                .iter()
                .any(|w| w.workspace.id == workspace && w.on_bar())
            {
                return self.reopen_workspace_for_chat(
                    workspace,
                    IndexedResume {
                        id: id.clone(),
                        entry: indexed,
                        mode,
                        work_sidebar: into.is_some(),
                    },
                    window,
                    cx,
                );
            }
            if self.wants_workspace_open_selection(self.replaying_workspace_open) {
                return self.open_saved_live_chat(workspace, &id.id, indexed, window, cx);
            }
            return Ok(());
        }
        let entry = indexed
            .or_else(|| self.indexed_chat(id, cx))
            .ok_or_else(|| anyhow::anyhow!("Saved conversation metadata unavailable: {}", id.id))?;
        if mode == ResumeMode::Chat {
            anyhow::ensure!(
                can_resume_as_chat(&entry, ChatMachine::Local, false),
                "Resume as Chat requires a Claude or Codex chat whose recorded directory exists"
            );
        }
        if mode == ResumeMode::RecreateDirectory {
            anyhow::ensure!(!saving, "Workspace save is still pending; try resume again");
            return self.recreate_indexed_directory(id, entry, into, window, cx);
        }
        anyhow::ensure!(
            !entry.dead_cwd,
            "Recorded directory {} is gone; use Recreate directory & resume",
            entry.cwd.display()
        );
        let catalog = self
            .owner
            .read(cx)
            .iced_catalog()
            .ok_or_else(|| anyhow::anyhow!("Workspace catalog unavailable"))?;
        let local = |w: &gitterm_core::workspace_config::WorkspaceConfig| {
            !w.is_legacy_remote()
                && w.location.as_ref().is_none_or(|l| {
                    matches!(
                        l,
                        gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. }
                    )
                })
        };
        let canonical = |path: &std::path::Path| {
            gitterm_core::task_host::canonical_task_workspace_directory(
                crate::task_panel::host(cx).and_then(|host| host.store().as_ref()),
                path,
            )
        };
        let cwd = canonical(&entry.cwd);
        let root = entry
            .repo_root
            .as_deref()
            .map(canonical)
            .unwrap_or_else(|| cwd.clone());
        let owns = |w: &gitterm_core::workspace_config::WorkspaceConfig| {
            local(w)
                && w.chats.iter().any(|owned| {
                    owned == &id.id || Some(owned.as_str()) == entry.root_id.as_deref()
                })
        };
        let mut owners = catalog.all().filter(|(_, w)| owns(w));
        let owner = owners.next();
        anyhow::ensure!(owners.next().is_none(), "Workspace identity is ambiguous");
        drop(owners);
        let mut folder = None;
        if owner.is_none() && into.is_none() {
            let mut best = None;
            let mut tied = false;
            for (id, row) in catalog.all().filter(|(_, w)| local(w)) {
                // An open project can be the chat's exact cwd even if it owns other chats.
                let exact = row.active && cwd == std::path::Path::new(&row.dir);
                if !exact
                    && (!row.chats.is_empty()
                        || !(cwd.starts_with(&row.dir) || root.starts_with(&row.dir)))
                {
                    continue;
                }
                let rank = (
                    exact,
                    row.active,
                    std::path::Path::new(&row.dir).components().count(),
                );
                if best.is_none_or(|previous| rank > previous) {
                    best = Some(rank);
                    folder = Some((id, row));
                    tied = false;
                } else if best == Some(rank) {
                    tied = true;
                }
            }
            anyhow::ensure!(!tied, "Workspace identity is ambiguous");
        }
        let into = into
            .map(|id| {
                catalog
                    .get(id)
                    .map(|row| (id, row))
                    .ok_or_else(|| anyhow::anyhow!("Workspace is no longer in the saved catalog"))
            })
            .transpose()?;
        let selected = owner.or(into).or(folder);
        if let Some((id, _)) = selected {
            anyhow::ensure!(!catalog.is_ambiguous(id), "Workspace identity is ambiguous");
        }
        if saving {
            let target = selected
                .map(|(id, _)| crate::WorkspaceOpenTarget::Saved(id))
                .unwrap_or_else(|| crate::WorkspaceOpenTarget::ChatFolder(root));
            self.queue_indexed_chat_resume(
                target,
                id.clone(),
                Some(entry),
                mode,
                into.map(|(id, _)| id),
            );
            return Ok(());
        }
        let target = selected.filter(|(_, w)| w.active).map(|(id, _)| id);
        let needs_open = target.is_none_or(|target| {
            !self
                .workspaces
                .iter()
                .any(|w| w.workspace.id == target && w.on_bar())
        });
        if needs_open {
            anyhow::ensure!(
                cx.try_global::<crate::workspace_config::LiveWorkspaces>()
                    .is_some(),
                "Live workspace persistence owner unavailable"
            );
            let name = entry.group_name();
            let request = IndexedResume {
                id: id.clone(),
                work_sidebar: into.is_some(),
                mode,
                entry: Some(entry),
            };
            if let Some((workspace, _)) = selected {
                return self.reopen_workspace_for_chat(workspace, request, window, cx);
            }
            self.change_live_workspace(
                crate::workspace_config::LiveWorkspaceAction::ChatFolder { name, dir: root },
                WorkspaceCompletion::ResumeChat(Box::new(request)),
                window,
                cx,
            );
            return Ok(());
        }
        if !self.wants_workspace_open_selection(self.replaying_workspace_open) {
            return Ok(());
        }
        let workspace = target.expect("open target");
        self.select_workspace_id(workspace, window, cx);
        if mode == ResumeMode::Chat {
            self.open_saved_live_chat(workspace, &id.id, Some(entry), window, cx)
        } else {
            let host = cx
                .try_global::<crate::task_host::GpuiTaskHost>()
                .ok_or_else(|| anyhow::anyhow!("Live task host unavailable"))?
                .0
                .clone();
            let tab = gitterm_core::workspace_config::WorkspaceTabConfig {
                startup_command: Some(entry.resume_command().map_err(anyhow::Error::msg)?),
                chat_session_id: Some(id.id.clone()),
                tab_kind: None,
                agent_config: None,
                ..crate::chat::resume::tab(&entry.cwd, fresh_target().session_uid, None)
            };
            let name = self.workspace(workspace).workspace.name.clone();
            let launched = host
                .update(cx, |host, cx| {
                    host.open_live_terminal(&name, &tab, false, cx)
                })
                .map_err(anyhow::Error::msg)?;
            self.adopt_task_terminal_in(workspace, &host, &launched, window, cx)
                .ok_or_else(|| anyhow::anyhow!("Resumed terminal could not be attached"))?;
            Ok(())
        }
    }

    fn queue_indexed_chat_resume(
        &mut self,
        target: crate::WorkspaceOpenTarget,
        id: gitterm_core::chats::ChatRef,
        indexed: Option<gitterm_core::chats::ChatIndexEntry>,
        mode: crate::find_sidebar::ResumeMode,
        into: Option<crate::WorkspaceId>,
    ) {
        self.queue_workspace_open(target, move |shell, window, cx| {
            if let Err(error) = shell.resume_indexed_chat(&id, indexed, mode, into, window, cx) {
                shell.bar_error(format!("Resume chat: {error:#}"), cx);
            }
        });
    }

    fn reopen_workspace_for_chat(
        &mut self,
        workspace: crate::WorkspaceId,
        request: IndexedResume,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            cx.try_global::<crate::workspace_config::LiveWorkspaces>()
                .is_some(),
            "Live workspace persistence owner unavailable"
        );
        if self.owner.read(cx).workspace_save_pending {
            self.queue_workspace_open(
                crate::WorkspaceOpenTarget::Saved(workspace),
                move |shell, window, cx| {
                    if let Err(error) =
                        shell.reopen_workspace_for_chat(workspace, request, window, cx)
                    {
                        shell.bar_error(format!("Open workspace: {error:#}"), cx);
                    }
                },
            );
            return Ok(());
        }
        let saved = self
            .owner
            .read(cx)
            .saved_workspace_for_edit(workspace)
            .map_err(anyhow::Error::msg)?;
        let key = gitterm_core::park::Key {
            name: saved.name.clone(),
            dir: saved.dir.clone(),
        };
        let open = self
            .workspaces
            .iter()
            .filter(|w| w.on_bar() || w.parked.as_ref().is_some_and(|p| p.running))
            .map(|w| w.park_key(cx))
            .collect();
        self.change_live_workspace_for(
            crate::workspace_config::LiveWorkspaceAction::Resume {
                key,
                reopen: true,
                for_chat: true,
                open,
            },
            WorkspaceCompletion::ResumeChat(Box::new(request)),
            Some(workspace),
            window,
            cx,
        );
        Ok(())
    }

    /// Iced `WorkspaceGoToChatOwner`: membership includes a child's root.
    pub(crate) fn go_to_chat_owner(
        &mut self,
        id: &gitterm_core::chats::ChatRef,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let result = (|| -> anyhow::Result<()> {
            anyhow::ensure!(
                self.live_chat_enabled(cx),
                "Go to owning workspace · not available in preview"
            );
            let entry = self.indexed_chat(id, cx).ok_or_else(|| {
                anyhow::anyhow!("Saved conversation metadata unavailable: {}", id.id)
            })?;
            let mode = if gitterm_core::chats::can_resume_as_chat(
                &entry,
                gitterm_core::chats::ChatMachine::Local,
                false,
            ) {
                crate::find_sidebar::ResumeMode::Chat
            } else {
                crate::find_sidebar::ResumeMode::Session
            };
            let catalog = self
                .owner
                .read(cx)
                .iced_catalog()
                .ok_or_else(|| anyhow::anyhow!("Workspace catalog unavailable"))?;
            let mut owners = catalog.all().filter(|(_, w)| {
                !w.is_legacy_remote()
                    && crate::workspace_config::workspace_remote_id(w).is_none()
                    && w.chats.iter().any(|owned| {
                        owned == &id.id || Some(owned.as_str()) == entry.root_id.as_deref()
                    })
            });
            let (workspace, saved) = owners
                .next()
                .ok_or_else(|| anyhow::anyhow!("No workspace owns chat {}", id.id))?;
            anyhow::ensure!(
                owners.next().is_none() && !catalog.is_ambiguous(workspace),
                "Workspace identity is ambiguous"
            );
            drop(owners);
            if saved.active
                && self
                    .workspaces
                    .iter()
                    .any(|w| w.workspace.id == workspace && w.on_bar())
            {
                self.select_workspace_id(workspace, window, cx);
                self.resume_indexed_chat(id, Some(entry), mode, Some(workspace), window, cx)
            } else {
                self.reopen_workspace_for_chat(
                    workspace,
                    IndexedResume {
                        id: id.clone(),
                        entry: Some(entry),
                        mode,
                        work_sidebar: false,
                    },
                    window,
                    cx,
                )
            }
        })();
        if let Err(error) = result {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!("Go to owning workspace: {error:#}"));
                cx.notify();
            });
        }
    }
}

impl crate::Shell {
    pub(crate) fn index_older_chats(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use gitterm_core::{
            chat_facts::runtime::BackfillReport,
            remote::client::{HostAction, IndexOlderChatsAction},
        };
        if !self.live_chat_enabled(cx) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Index older chats · not available in preview".into());
                cx.notify();
            });
            return;
        }
        if self.chat_backfill_running {
            return;
        }
        let link = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .ok_or_else(|| "Agent task host unavailable".to_string())
            .and_then(|host| host.0.read(cx).mirror_link());
        let link = match link {
            Ok(link) => link,
            Err(error) => {
                self.finish_chat_backfill(Err(error), window, cx);
                return;
            }
        };
        self.chat_backfill_running = true;
        self.chat_backfill_note = None;
        self.owner.update(cx, |owner, cx| {
            owner.error = Some("Indexing older chats…".into());
            cx.notify();
        });
        let job = cx.background_executor().spawn(async move {
            let reply = link.host_action(HostAction::IndexOlderChats(IndexOlderChatsAction {}))?;
            serde_json::from_value::<BackfillReport>(reply)
                .map_err(|e| format!("Read agent backfill result: {e}"))
        });
        cx.spawn_in(window, async move |shell, cx| {
            let result = job.await;
            _ = shell.update_in(cx, |shell, window, cx| {
                shell.finish_chat_backfill(result, window, cx);
            });
        })
        .detach();
    }

    fn finish_chat_backfill(
        &mut self,
        result: Result<gitterm_core::chat_facts::runtime::BackfillReport, String>,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.chat_backfill_running = false;
        let note = match result {
            Ok(report) => report.summary(),
            Err(error) => format!("Indexing failed: {error}"),
        };
        self.chat_backfill_note = Some(note.clone());
        self.owner.update(cx, |owner, cx| {
            owner.error = Some(note);
            cx.notify();
        });
        self.refresh_find(window, cx);
        cx.notify();
    }
}

impl crate::Shell {
    fn new_acp_chat(
        &mut self,
        agent: gitterm_core::chat::types::AcpAgent,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending
            || !gitterm_core::chat::types::AcpAgent::ALL.contains(&agent)
        {
            return;
        }
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let Some(cwd) = self.data.terminal_cwd(workspace, cx) else {
            return;
        };
        let mut tab = crate::chat::resume::tab(&cwd, uuid::Uuid::new_v4().to_string(), None);
        tab.agent_config = Some(gitterm_core::harness::acp_launch::new_chat_config(
            &self.chat_defaults,
            agent,
        ));
        if let Err(error) = self.mount_live_chat(workspace, tab, None, true, window, cx) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!("New {} chat: {error:#}", agent.label()));
                cx.notify();
            });
        }
    }
}

fn new_work_home(cx: &gpui::App) -> Option<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(fixture) = cx.try_global::<crate::content::client::FixtureFolders>() {
        return Some(fixture.0.join("home"));
    }
    let _ = cx;
    dirs::home_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[gpui::test]
    fn golive19_preview_remote_buttons_and_new_terminal_are_inert(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |document| {
            document["workspaces"][0]["remote_session"] = serde_json::json!({"label":"Placeholder","host_name":"Remote","ssh_target":"user@remote.example","identity_file":"/tmp/placeholder-key","session_name":"placeholder","remote_dir":"/srv/root"});
            document["workspaces"][0]["tabs"] = serde_json::json!([]);
        });
        let before = shell.read_with(cx, |shell, cx| shell.active(cx).sessions.len());
        shell.update_in(cx, |shell, window, cx| {
            for (kind, expected) in [
                (
                    gitterm_core::remote::launch::SessionKind::Shell,
                    "Shell · not available in preview",
                ),
                (
                    gitterm_core::remote::launch::SessionKind::Codex,
                    "Codex · not available in preview",
                ),
                (
                    gitterm_core::remote::launch::SessionKind::Claude,
                    "Claude · not available in preview",
                ),
            ] {
                shell.open_remote_session_terminal(kind, window, cx);
                assert_eq!(shell.owner.read(cx).error.as_deref(), Some(expected));
            }
            shell.new_terminal(window, cx);
        });
        shell.read_with(cx, |shell, cx| {
            assert_eq!(shell.active(cx).sessions.len(), before);
            assert!(
                shell
                    .owner
                    .read(cx)
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("preview")
            );
        });
    }

    #[gpui::test]
    fn golive10_preview_presets_remain_read_only(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |_| {});
        let before = shell.read_with(cx, |shell, cx| shell.active(cx).sessions.len());
        shell.update_in(cx, |shell, window, cx| {
            shell.launch_agent_preset(0, window, cx)
        });
        shell.read_with(cx, |shell, cx| {
            assert_eq!(shell.active(cx).sessions.len(), before);
            assert!(
                shell
                    .owner
                    .read(cx)
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("preview")
            );
        });
    }

    #[gpui::test]
    fn live_restore_keeps_selected_tab_when_background_tab_shares_conversation(
        cx: &mut gpui::TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let live = tempfile::tempdir().unwrap();
        let services = gitterm_core::preview::service::ServiceContext::production(
            live.path(),
            "restore-selection-test",
        )
        .unwrap();
        cx.update(|cx| crate::chat::policy::install_live(services, cx).unwrap());
        let (_root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
            file["active_workspace"] = serde_json::json!(1);
            for (index, uid) in [(0, "background-copy"), (1, "selected-original")] {
                file["workspaces"][index]["active_tab"] = serde_json::json!(0);
                file["workspaces"][index]["tabs"] = serde_json::json!([{
                    "dir": "/fixture/work", "tab_kind": "agent",
                    "agent_config": {"backend":"claude", "model":"default"},
                    "session_uid": uid, "chat_session_id": "same-conversation"
                }]);
            }
        });
        shell.read_with(cx, |shell, cx| {
            assert_eq!(
                shell.active_workspace(cx),
                Some(crate::WorkspaceId::fixture(2))
            );
            let state = shell.active(cx);
            let pane = state.panes[&crate::session_pane_id(state.active_session.unwrap())].read(cx);
            let crate::pane::PaneContent::PreviewChat(view) = &pane.content else {
                panic!("selected conversation must be mounted in its selected tab");
            };
            assert_eq!(view.read(cx).target().session_uid, "selected-original");
            assert!(shell.owner.read(cx).chats.contains_key("selected-original"));
            assert!(!shell.owner.read(cx).chats.contains_key("background-copy"));
        });
    }

    #[test]
    fn strip_fixture_resolves_all_saved_tabs_and_facts_without_loading_history() {
        use gitterm_core::workspace_config::WorkspacesFile;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("iced");
        let home = dir.path().join("home");
        let projects = home.join(".claude/projects/fixture");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::create_dir_all(config.join("chat-meta")).unwrap();
        // workspaces.json has identities/config, not a persisted chat-title field.
        let source = serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{
                "name": "Synthetic work", "abbrev": "SW", "dir": "/fixture/repo",
                "color": "lavender", "chats": ["parent"],
                "tabs": (["saved", "summary", "first", "facts-child", "uuid-only"]
                    .map(|id| serde_json::json!({
                        "dir": "/fixture/repo", "tab_kind": "agent",
                        "agent_config": {"backend": "claude", "model": "fixture"},
                        "chat_session_id": id
                    })))
            }]
        });
        let bytes = serde_json::to_vec(&source).unwrap();
        std::fs::write(config.join("workspaces.json"), &bytes).unwrap();
        let saved: WorkspacesFile = serde_json::from_slice(&bytes).unwrap();
        let transcripts = [
            (
                "saved",
                concat!(
                    "{\"type\":\"user\",\"cwd\":\"/fixture/repo\",\"message\":{\"content\":\"Original prompt\"}}\n",
                    "{\"type\":\"ai-title\",\"aiTitle\":\"Old title\"}\n",
                    "{\"type\":\"ai-title\",\"aiTitle\":\" Saved generated title \"}\n"
                ),
            ),
            (
                "summary",
                concat!(
                    "{\"type\":\"summary\",\"cwd\":\"/fixture/repo\",\"summary\":\"Summary title\"}\n",
                    "{\"type\":\"user\",\"message\":{\"content\":\"Later question\"}}\n"
                ),
            ),
            (
                "first",
                concat!(
                    "{\"type\":\"user\",\"cwd\":\"/fixture/repo\",\"isMeta\":true,\"message\":{\"content\":\"Skip metadata\"}}\n",
                    "{\"type\":\"user\",\"message\":{\"content\":\"<system-reminder>skip</system-reminder>\"}}\n",
                    "{\"type\":\"user\",\"message\":{\"content\":\"First real question\\nMore text\"}}\n"
                ),
            ),
        ];
        for (id, source) in &transcripts {
            std::fs::write(projects.join(format!("{id}.jsonl")), source).unwrap();
        }
        let facts = serde_json::json!({"children": [
            {"session_id": "facts-child", "kind": "worker", "title": "Recorded child title"},
            {"session_id": "saved", "kind": "worker", "title": "Older parent brief"}
        ]});
        let facts_bytes = serde_json::to_vec(&facts).unwrap();
        let facts_path = config.join("chat-meta/claude-parent.json");
        std::fs::write(&facts_path, &facts_bytes).unwrap();
        let workspace = &saved.workspaces[0];
        let conversations: Vec<_> = workspace
            .chats
            .iter()
            .cloned()
            .chain(
                workspace
                    .tabs
                    .iter()
                    .filter_map(|tab| tab.chat_session_id.clone()),
            )
            .collect();
        let titles = read_iced_strip_titles(
            &crate::workspace_config::ChatFactsSource::fixture(&config),
            Some(&home),
            &conversations,
        );
        assert_eq!(titles["saved"], "Saved generated title");
        assert_eq!(titles["summary"], "Summary title");
        assert_eq!(titles["first"], "First real question");
        assert_eq!(titles["facts-child"], "Recorded child title");
        assert!(!titles.contains_key("uuid-only"));
        assert_eq!(
            crate::session_strip::label(None, &workspace.tabs[4].dir, false, false),
            "repo"
        );
        assert_eq!(
            std::fs::read(config.join("workspaces.json")).unwrap(),
            bytes
        );
        assert_eq!(std::fs::read(facts_path).unwrap(), facts_bytes);
        for (id, source) in transcripts {
            assert_eq!(
                std::fs::read_to_string(projects.join(format!("{id}.jsonl"))).unwrap(),
                source
            );
        }
    }

    #[test]
    fn e03_a_transcript_with_no_usable_entry_opens_an_empty_chat() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("fixture-project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("fixture-empty.jsonl"),
            "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"Ignore metadata\"}}\n",
        )
        .unwrap();
        let saved = read_iced_history(
            dir.path(),
            "fixture-empty",
            "/fixture/cwd",
            "/fixture/provider".into(),
            &[],
        )
        .expect("an empty history is not an error");
        assert!(saved.records.is_empty());
    }

    #[test]
    fn imported_transcript_is_read_only_and_preserves_recorded_history() {
        use gitterm_gpui_chat::events::Entry;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("fixture-project");
        std::fs::create_dir(&project).unwrap();
        let path = project.join("fixture-chat.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"Ignore metadata\"}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"<system-reminder>skip</system-reminder>\"}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"Recorded question\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Recorded answer\"}]}}\n",
            "{\"type\":\"ai-title\",\"aiTitle\":\"Old title\"}\n",
            "{\"type\":\"ai-title\",\"aiTitle\":\" Current Iced title \"}\n"
        );
        std::fs::write(&path, source).unwrap();
        let saved = read_iced_history(
            dir.path(),
            "fixture-chat",
            "/fixture/cwd",
            "/fixture/provider".into(),
            &[],
        )
        .unwrap();
        assert_eq!(saved.session_id.as_deref(), Some("fixture-chat"));
        assert!(
            saved.records.iter().any(
                |r| matches!(&r.entry, Entry::UserPrompt(text) if text == "Recorded question")
            )
        );
        assert!(
            saved
                .records
                .iter()
                .any(|r| matches!(&r.entry, Entry::Harness(_)))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        assert!(
            read_iced_history(
                dir.path(),
                "../escape",
                "/fixture/cwd",
                "/fixture/provider".into(),
                &[]
            )
            .is_err()
        );
        assert!(
            read_iced_history(
                dir.path(),
                "missing",
                "/fixture/cwd",
                "/fixture/provider".into(),
                &[]
            )
            .is_err()
        );
        std::fs::write(
            project.join("empty.jsonl"),
            "{\"type\":\"ai-title\",\"aiTitle\":\"No history\"}\n",
        )
        .unwrap();
        // Iced opens an empty page for a transcript with no usable entry.
        assert!(
            read_iced_history(
                dir.path(),
                "empty",
                "/fixture/cwd",
                "/fixture/provider".into(),
                &[]
            )
            .unwrap()
            .records
            .is_empty()
        );
    }

    #[test]
    fn imported_transcript_puts_cards_where_they_were_requested() {
        use gitterm_gpui_chat::events::Entry;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("fixture-project");
        std::fs::create_dir(&project).unwrap();
        let source = concat!(
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T10:00:00Z\",\"message\":{\"content\":\"Question\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-01-01T10:00:05Z\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"tool-1\",\"name\":\"mcp__gitterm_tasks__delegate_task\",\"input\":{}}]}}\n",
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T10:00:06Z\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"tool-1\",\"content\":\"{\\\"delegation_id\\\":\\\"d-tool\\\"}\",\"is_error\":false}]}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-01-01T10:00:07Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Started a worker\"}]}}\n",
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T10:30:00Z\",\"message\":{\"content\":\"Later question\"}}\n"
        );
        std::fs::write(project.join("cards-chat.jsonl"), source).unwrap();
        let delegations = [
            ("d-tool".to_string(), "2026-01-01T10:00:05Z".to_string()),
            ("d-page".to_string(), "2026-01-01T10:10:00Z".to_string()),
            ("d-after".to_string(), "2026-01-02T00:00:00Z".to_string()),
        ];
        let saved = read_iced_history(
            dir.path(),
            "cards-chat",
            "/fixture/cwd",
            "/fixture/provider".into(),
            &delegations,
        )
        .unwrap();
        let model = gitterm_gpui_chat::model::ChatModel::from_records(&saved.records);
        assert!(
            model
                .rows
                .iter()
                .all(|row| row.kind != gitterm_gpui_chat::model::RowKind::Delegation),
            "imported unresolved anchors must not render stub cards"
        );
        let order: Vec<String> = saved
            .records
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::DisplayDelegation { id, .. } => Some(format!("card {id}")),
                Entry::UserPrompt(text) => Some(format!("prompt {text}")),
                Entry::Harness(gitterm_core::chat::types::HarnessEvent::ItemCompleted {
                    ..
                }) => Some("result".into()),
                _ => None,
            })
            .collect();
        assert_eq!(
            order,
            [
                "prompt Question",
                "result",
                "card d-tool",
                "card d-page",
                "prompt Later question",
                "card d-after",
            ]
        );
    }

    #[test]
    fn imported_transcript_keeps_real_work_timing_and_excludes_idle_time() {
        use gitterm_gpui_chat::events::Entry;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("fixture-project");
        std::fs::create_dir(&project).unwrap();
        let source = concat!(
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T10:00:00Z\",\"message\":{\"content\":\"Question\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-01-01T10:00:30Z\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"tool-1\",\"name\":\"Bash\",\"input\":{\"command\":\"work\"}}]}}\n",
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T10:02:00Z\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"tool-1\",\"content\":\"done\",\"is_error\":false}]}}\n",
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T10:30:00Z\",\"message\":{\"content\":\"Later question\"}}\n"
        );
        std::fs::write(project.join("timed-chat.jsonl"), source).unwrap();
        let saved = read_iced_history(
            dir.path(),
            "timed-chat",
            "/fixture/cwd",
            "/fixture/provider".into(),
            &[],
        )
        .unwrap();
        let mut timing = (None, None);
        for record in &saved.records {
            if let Entry::TurnTiming {
                start_ms, end_ms, ..
            } = &record.entry
            {
                timing.0 = timing.0.or(*start_ms);
                timing.1 = timing.1.or(*end_ms);
            }
        }
        assert_eq!(timing, (Some(1_767_261_600_000), Some(1_767_261_720_000)));
        assert!(saved.records.iter().any(|record| {
            matches!(&record.entry, Entry::Harness(_)) && record.at_ms.is_some()
        }));
        assert!(saved.records.iter().any(|record| {
            matches!(
                &record.entry,
                Entry::Harness(gitterm_core::chat::types::HarnessEvent::TurnCompleted { .. })
            ) && record.at_ms.is_none()
        }));
        let model = gitterm_gpui_chat::model::ChatModel::from_records(&saved.records);
        let duration = model.completed_turns[0].duration_ms.unwrap();
        assert_eq!(duration, 120_000);
    }
    #[test]
    fn runtime_replacement_and_every_stale_binding_are_rejected() {
        let current = fresh_target();
        assert!(can_close(&current, &current, false));
        assert!(!can_close(&current, &current, true));
        assert!(!can_close(&fresh_target(), &current, false));
        for field in 0..4 {
            let mut stale = current.clone();
            match field {
                0 => stale.tab_id += 1,
                1 => stale.session_uid.push('x'),
                2 => stale.task_id = Some("fixture".into()),
                _ => stale.task_session_id = Some("fixture".into()),
            }
            assert!(!can_close(&current, &stale, false));
        }
    }

    /// Issue 98: a replayed Claude transcript folds each finished turn, as Iced.
    /// The transcript is synthetic: prompt; text, tools, text, thinking, tools;
    /// a final text; then a second prompt and turn.
    #[gpui::test]
    fn replayed_claude_transcript_folds_each_finished_turn(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        use gpui::{AppContext as _, VisualTestContext};
        fn draw(cx: &mut VisualTestContext) {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        }
        let at = |s: u32| format!("2026-01-01T00:{:02}:{:02}.000Z", s / 60, s % 60);
        let assistant = |s: u32, content: serde_json::Value| serde_json::json!({"type":"assistant","timestamp":at(s),"message":{"content":content}});
        let user = |s: u32, content: serde_json::Value| serde_json::json!({"type":"user","timestamp":at(s),"message":{"content":content}});
        let result = |s: u32, id: &str| {
            user(
                s,
                serde_json::json!([{"type":"tool_result","tool_use_id":id,"content":"ok"}]),
            )
        };
        let bash = |id: &str| serde_json::json!({"type":"tool_use","id":id,"name":"Bash","input":{"command":id}});
        let lines = [
            user(0, "Check the build".into()),
            assistant(
                1,
                serde_json::json!([{"type":"text","text":"Looking at the build."}]),
            ),
            assistant(2, serde_json::json!([bash("one"), bash("two")])),
            result(3, "one"),
            result(4, "two"),
            assistant(
                5,
                serde_json::json!([{"type":"text","text":"Two checks pass."}]),
            ),
            assistant(
                6,
                serde_json::json!([{"type":"thinking","thinking":"Read the config"}]),
            ),
            assistant(
                7,
                serde_json::json!([bash("three"), {"type":"tool_use","id":"four","name":"Read","input":{"file_path":"a.toml"}}]),
            ),
            result(8, "three"),
            result(9, "four"),
            assistant(
                65,
                serde_json::json!([{"type":"text","text":"The build is fine."}]),
            ),
            user(70, "And the tests?".into()),
            assistant(
                71,
                serde_json::json!([{"type":"thinking","thinking":"Run them"}]),
            ),
            assistant(72, serde_json::json!([bash("five")])),
            result(80, "five"),
            assistant(81, serde_json::json!([{"type":"text","text":"They pass."}])),
        ];
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(projects.path().join("fixture")).unwrap();
        std::fs::write(
            projects.path().join("fixture/synthetic.jsonl"),
            lines.map(|line| line.to_string()).join("\n"),
        )
        .unwrap();
        let saved = read_iced_history(
            projects.path(),
            "synthetic",
            "/fixture/repo",
            projects.path().join("provider"),
            &[],
        )
        .unwrap();
        // The transcript has no turn markers: each prompt and the end of the
        // file end the turn before them, as in Iced's history replay.
        let model = gitterm_gpui_chat::model::ChatModel::from_records(&saved.records);
        assert_eq!(
            model
                .completed_turns
                .iter()
                .map(|turn| (turn.rows.clone(), turn.duration_ms))
                .collect::<Vec<_>>(),
            [(1..9, Some(65_000)), (10..13, Some(11_000))]
        );
        let (_root, shell, cx) = crate::h6_tests::sample(cx);
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(crate::app_menus::TabSelect { index: 0 }), cx)
        });
        draw(cx);
        cx.update(|window, cx| {
            let shutdown = shell.read(cx).owner.read(cx).chat_shutdown.clone();
            let preview = cx.new(|cx| crate::chat::ChatPane::history(shutdown, saved, window, cx));
            let state = shell.read(cx).active(cx);
            let pane = state.panes[&crate::session_pane_id(state.active_session.unwrap())].clone();
            pane.update(cx, |pane, cx| {
                pane.replace_dictation_destination(
                    crate::pane::PaneContent::PreviewChat(preview),
                    cx,
                );
                cx.notify();
            });
        });
        draw(cx);
        // Rows: 0 prompt, 1 text, 2-3 tools, 4 text, 5 thinking, 6-7 tools,
        // 8 final text, 9 prompt, 10 thinking, 11 tool, 12 final text.
        for fold in ["work-fold-1", "work-fold-10"] {
            assert!(cx.debug_bounds(fold).is_some(), "{fold} drawn");
        }
        for hidden in [2, 3, 4, 5, 6, 7, 11] {
            let selector = Box::leak(format!("transcript-row-{hidden}").into_boxed_str());
            assert!(cx.debug_bounds(selector).is_none(), "row {hidden} folded");
        }
        for shown in [0, 8, 9, 12] {
            let selector = Box::leak(format!("transcript-row-{shown}").into_boxed_str());
            assert!(cx.debug_bounds(selector).is_some(), "row {shown} shown");
        }
        let fold = cx.debug_bounds("work-fold-1").unwrap();
        cx.simulate_click(fold.center(), gpui::Modifiers::none());
        draw(cx);
        // Opened: narration as text, each tool run between paragraphs one line.
        for shown in ["transcript-row-4", "tool-run-2", "tool-run-5"] {
            assert!(cx.debug_bounds(shown).is_some(), "{shown} shown");
        }
        for hidden in ["transcript-row-3", "transcript-row-6", "transcript-row-7"] {
            assert!(cx.debug_bounds(hidden).is_none(), "{hidden} in its run");
        }
    }
    /// Issue 98: a real Claude turn's transcript shape (its text replaced by
    /// placeholders) folds into one closed "Worked for" row, as in Iced. The
    /// turn has thinking, narration, Bash calls among metadata lines, an
    /// answered AskUserQuestion, ToolSearch and MCP calls, a final text, a stop
    /// hook summary, and then a GitTerm delivery and the next turn.
    #[gpui::test]
    fn real_claude_turn_shape_folds_into_one_worked_row(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        use gitterm_gpui_chat::model::RowKind;
        use gpui::{AppContext as _, VisualTestContext};
        fn draw(cx: &mut VisualTestContext) {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
        }
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(projects.path().join("fixture")).unwrap();
        std::fs::write(
            projects.path().join("fixture/real-shape.jsonl"),
            include_str!("chat/fixtures/claude-turn-with-question.jsonl"),
        )
        .unwrap();
        let saved = read_iced_history(
            projects.path(),
            "real-shape",
            "/fixture/repo",
            projects.path().join("provider"),
            &[],
        )
        .unwrap();
        let model = gitterm_gpui_chat::model::ChatModel::from_records(&saved.records);
        // Rows: 0 prompt, 1..=50 the turn's work and narration, 51 its final
        // text, 52 the delivery card, 53..=57 the next turn, 58 the last prompt.
        let turn = &model.completed_turns[0];
        assert_eq!(turn.rows, 1..52);
        assert_eq!(turn.duration_ms, Some(470_458));
        let rows = &model.rows[1..52];
        // The answered question is an ordinary tool card, as Iced shows it.
        assert!(rows.iter().all(|row| matches!(
            row.kind,
            RowKind::Thinking | RowKind::Assistant | RowKind::Tool
        )));
        assert!(rows.iter().any(|row| {
            row.tool
                .as_ref()
                .is_some_and(|tool| tool.name == "AskUserQuestion")
        }));
        assert_eq!(model.rows[51].kind, RowKind::Assistant);
        assert!(model.rows[52].delivery.is_some());
        assert_eq!(model.rows[58].kind, RowKind::User);
        let (_root, shell, cx) = crate::h6_tests::sample(cx);
        cx.update(|window, cx| {
            window.dispatch_action(Box::new(crate::app_menus::TabSelect { index: 0 }), cx)
        });
        draw(cx);
        cx.update(|window, cx| {
            let shutdown = shell.read(cx).owner.read(cx).chat_shutdown.clone();
            let preview = cx.new(|cx| crate::chat::ChatPane::history(shutdown, saved, window, cx));
            let state = shell.read(cx).active(cx);
            let pane = state.panes[&crate::session_pane_id(state.active_session.unwrap())].clone();
            pane.update(cx, |pane, cx| {
                pane.replace_dictation_destination(
                    crate::pane::PaneContent::PreviewChat(preview),
                    cx,
                );
                cx.notify();
            });
        });
        draw(cx);
        let label = cx
            .debug_bounds("work-fold-label-1")
            .expect("one Worked row for the first turn");
        assert!(label.size.width > gpui::px(0.));
        assert!(cx.debug_bounds("work-fold-1").is_some());
        for hidden in 2..51 {
            let selector = Box::leak(format!("transcript-row-{hidden}").into_boxed_str());
            assert!(cx.debug_bounds(selector).is_none(), "row {hidden} folded");
            let fold = Box::leak(format!("work-fold-{hidden}").into_boxed_str());
            assert!(
                cx.debug_bounds(fold).is_none(),
                "no second fold at {hidden}"
            );
        }
        for shown in [0, 51] {
            let selector = Box::leak(format!("transcript-row-{shown}").into_boxed_str());
            assert!(cx.debug_bounds(selector).is_some(), "row {shown} shown");
        }
    }
}
