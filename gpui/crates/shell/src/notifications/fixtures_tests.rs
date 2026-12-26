//! Synthetic pane projections for the existing Preview layout and redraw tests.
use super::*;
use crate::pane::{Pane, PaneContent};
use gitterm_core::{
    attention::harness_event_attention_reason,
    attention_notifications::{
        INPUT_REQUIRED as INPUT, NeedsYouNotifier, NeedsYouObservation, WORKER_BLOCKED as BLOCKED,
        terminal_title_shows_working,
    },
    chat::types::HarnessEvent,
    park::WakeReason,
};
use gpui::{Subscription, WeakEntity};

/// report replaces the prior reason; visiting acknowledges delegation results.
#[derive(Default)]
pub(crate) struct ChatAttention {
    reason: Option<AttentionReason>,
    front: bool,
    pending: HashSet<String>,
    acp: Option<(bool, bool)>,
    since: Option<Instant>,
    pub(crate) wake: Option<WakeReason>,
}
impl ChatAttention {
    #[cfg(test)]
    pub(crate) fn test_waiting_since(&mut self, since: Instant) {
        self.since = Some(since);
    }
    #[cfg(test)]
    pub(crate) fn test_reason(&self) -> Option<AttentionReason> {
        self.reason
    }
    pub(crate) fn event(&mut self, event: &HarnessEvent, pending: bool) {
        match event {
            HarnessEvent::RuntimeRequest { request_id, .. } => {
                self.pending.insert(request_id.clone());
            }
            HarnessEvent::RuntimeRequestResolved { request_id } => {
                self.pending.remove(request_id);
            }
            _ => {}
        }
        if !pending {
            self.pending.clear();
        }
        if let Some(reason) = harness_event_attention_reason(event) {
            if self.wake.is_none() {
                self.wake = WakeReason::for_attention(reason);
            }
            if reason == AttentionReason::CompletedUnread && self.front {
                self.reason = None;
                self.since = None;
            } else {
                self.set(reason);
            }
        } else if matches!(event, HarnessEvent::RuntimeRequestResolved { .. }) && !pending {
            self.working();
        }
    }
    pub(crate) fn acp_busy(&self) -> Option<bool> {
        self.acp.map(|(busy, _)| busy)
    }

    pub(crate) fn acp_state(
        &mut self,
        busy: bool,
        awaiting: bool,
        attention: Option<AttentionReason>,
        hidden: bool,
    ) -> bool {
        let old = self.acp.replace((busy, awaiting));
        let before = self.reason;
        if awaiting {
            let reason = AttentionReason::HumanInputRequired;
            if self.wake.is_none() {
                self.wake = WakeReason::for_attention(reason);
            }
            self.set(reason);
        } else {
            if old.is_some_and(|(_, awaiting)| awaiting) {
                self.pending.clear();
                self.working();
            }
        }
        if hidden && let Some(reason) = attention {
            if self.wake.is_none() {
                self.wake = WakeReason::for_attention(reason);
            }
            if reason == AttentionReason::CompletedUnread && self.front {
                self.reason = None;
                self.since = None;
            } else {
                self.set(reason);
            }
        }
        before != self.reason || (hidden && old.unwrap_or_default() != (busy, awaiting))
    }

    fn set(&mut self, reason: AttentionReason) {
        if self.reason != Some(reason) {
            self.since = Some(Instant::now());
        }
        self.reason = Some(reason);
    }

    fn needs_you(&self) -> Option<&'static str> {
        self.reason
            .map(AttentionReason::label)
            .filter(|reason| matches!(*reason, INPUT | BLOCKED))
    }
    pub(crate) fn working(&mut self) {
        if self.reason == Some(AttentionReason::HumanInputRequired) {
            self.reason = None;
        }
    }
    pub(crate) fn visit(&mut self) {
        if matches!(
            self.reason,
            Some(
                AttentionReason::CompletedUnread
                    | AttentionReason::DelegationReady(_)
                    | AttentionReason::DelegationFailed(_)
                    | AttentionReason::DelegationBlocked(_)
            )
        ) {
            self.reason = None;
        }
    }
}

pub(super) struct PaneSnapshot {
    pane: WeakEntity<Pane>,
    _attention: Option<Subscription>,
}
fn attention_priority(kind: AttentionKind) -> u8 {
    match kind {
        AttentionKind::NeedsYou => 0,
        AttentionKind::Failed => 1,
        AttentionKind::Review => 3,
    }
}
fn live_attention(pane: &Pane, cx: &App) -> SessionAttention {
    match &pane.content {
        PaneContent::PreviewChat(view) => {
            let chat = view.read(cx);
            let attention = &chat.notification_attention;
            SessionAttention {
                kind: attention.reason.map(kind),
                pending: attention.pending.len().max(usize::from(
                    attention.acp.is_some_and(|(_, awaiting)| awaiting),
                )),
                running: chat.is_working(),
                reason: attention.reason,
                waiting: attention
                    .since
                    .map(|since| since.elapsed())
                    .unwrap_or_default(),
            }
        }
        PaneContent::Terminal(_) => {
            let title = pane.notification_terminal_title();
            let reason = if pane.needs_input(cx) {
                Some(AttentionReason::HumanInputRequired)
            } else {
                pane.terminal_attention_reason()
            };
            SessionAttention {
                kind: reason.map(kind),
                reason,
                running: title.is_some_and(terminal_title_shows_working),
                ..Default::default()
            }
        }
        _ => SessionAttention::default(),
    }
}
impl Shell {
    pub(super) fn fixture_attention_snapshot(&self, cx: &App) -> AttentionSnapshot {
        #[cfg(test)]
        crate::typing_redraw_tests::DELEGATION_SCANS
            .set(crate::typing_redraw_tests::DELEGATION_SCANS.get() + 1);
        let owner = self.owner.read(cx);
        let live_store = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .map(|h| h.0.read(cx))
            .filter(|host| !host.host().services().is_preview())
            .and_then(|host| host.host().store().as_ref());
        let workers = live_store
            .map(|s| s.delegations())
            .or_else(|| self.roster_facts.as_ref().map(|f| f.workers.as_slice()))
            .unwrap_or_default();
        let mut worker_attention = HashMap::new();
        for worker in workers {
            let uid = worker.parent.session_uid.as_str();
            if let Some(kind) =
                crate::session_strip::attention(None, std::slice::from_ref(worker), Some(uid))
            {
                let prior = worker_attention.entry(uid).or_insert(kind);
                *prior = std::iter::once(*prior)
                    .chain(Some(kind))
                    .min_by_key(|k| attention_priority(*k))
                    .unwrap();
            }
        }
        let common_tasks = live_store
            .map(|s| s.tasks())
            .or_else(|| self.roster_facts.as_ref().map(|f| f.tasks.as_slice()))
            .unwrap_or_default();
        fn index(
            tasks: &[gitterm_core::tasks::TaskRecord],
        ) -> HashMap<&str, &gitterm_core::tasks::TaskAttention> {
            tasks
                .iter()
                .map(|t| (t.task_id.as_str(), &t.attention))
                .collect::<HashMap<_, _>>()
        }
        let common_tasks = index(common_tasks);
        let mut snapshot = AttentionSnapshot::default();
        for state in &self.workspaces {
            let sidebar_tasks = (live_store.is_none())
                .then(|| self.work_sidebars.get(&state.workspace.id))
                .flatten()
                .map(|s| index(s.read(cx).tasks()));
            let tasks = sidebar_tasks.as_ref().unwrap_or(&common_tasks);
            let tabs: HashMap<_, _> = owner
                .iced_workspace(state.workspace.id)
                .map(|saved| {
                    owner
                        .iced_sessions(state.workspace.id)
                        .into_iter()
                        .zip(&saved.tabs)
                        .map(|(s, t)| (s.id, t))
                        .collect()
                })
                .unwrap_or_default();
            for session in &state.sessions {
                #[cfg(test)]
                crate::typing_redraw_tests::ATTENTION
                    .set(crate::typing_redraw_tests::ATTENTION.get() + 1);
                let pane = state
                    .panes
                    .get(&crate::session_pane_id(session.id))
                    .map(|p| p.read(cx));
                let mut live = pane.map(|p| live_attention(p, cx)).unwrap_or_default();
                if pane.is_some_and(|p| p.needs_input(cx)) {
                    live.kind = Some(AttentionKind::NeedsYou);
                }
                let tab = tabs.get(&session.id).copied();
                let target = pane.and_then(|p| match &p.content {
                    PaneContent::PreviewChat(view) => Some(view.read(cx).target()),
                    _ => p.session.clone(),
                });
                let task_id = tab
                    .and_then(|t| t.task_id.as_deref())
                    .or_else(|| target.as_ref().and_then(|t| t.task_id.as_deref()));
                let uid = tab
                    .and_then(|t| t.session_uid.as_deref())
                    .or_else(|| target.as_ref().map(|t| t.session_uid.as_str()));
                let task_kind = crate::session_strip::attention(
                    task_id.and_then(|id| tasks.get(id).copied()),
                    &[],
                    None,
                );
                let durable = task_kind
                    .into_iter()
                    .chain(uid.and_then(|uid| worker_attention.get(uid).copied()))
                    .min_by_key(|k| attention_priority(*k));
                let live_kind = live.kind;
                live.kind = live
                    .kind
                    .into_iter()
                    .chain(durable)
                    .min_by_key(|k| attention_priority(*k));
                if live.kind != live_kind {
                    live.reason = None;
                    live.waiting = Duration::ZERO;
                }
                // Match session_task: pane identity, rather than the chat target,
                // is the fallback used to suppress a duplicate task row.
                if live.kind.is_some()
                    && let Some(id) = tab
                        .and_then(|t| t.task_id.as_ref())
                        .or_else(|| pane.and_then(|p| p.session.as_ref()?.task_id.as_ref()))
                {
                    snapshot.task_sessions.insert(id.clone());
                }
                snapshot.sessions.insert(session.id, live);
            }
        }
        snapshot
    }
    pub(super) fn fixture_session_attention(
        &self,
        state: &WorkspaceDock,
        id: SessionId,
        cx: &App,
    ) -> SessionAttention {
        #[cfg(test)]
        crate::typing_redraw_tests::ATTENTION.set(crate::typing_redraw_tests::ATTENTION.get() + 1);
        #[cfg(test)]
        crate::typing_redraw_tests::DELEGATION_SCANS
            .set(crate::typing_redraw_tests::DELEGATION_SCANS.get() + 1);
        let mut live = state
            .panes
            .get(&crate::session_pane_id(id))
            .map(|p| live_attention(p.read(cx), cx))
            .unwrap_or_default();
        if crate::session_needs_input(state, id, cx) {
            live.kind = Some(AttentionKind::NeedsYou);
        }
        let owner = self.owner.read(cx);
        let tab = owner.iced_workspace(state.workspace.id).and_then(|saved| {
            owner
                .iced_sessions(state.workspace.id)
                .iter()
                .position(|session| session.id == id)
                .and_then(|i| saved.tabs.get(i))
        });
        let sidebar = self
            .work_sidebars
            .get(&state.workspace.id)
            .map(|s| s.read(cx));
        // Acknowledgements reach chrome before the next Work facts refresh.
        let live_store = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .map(|h| h.0.read(cx))
            .filter(|host| !host.host().services().is_preview())
            .and_then(|host| host.host().store().as_ref());
        let tasks = live_store
            .map(|s| s.tasks())
            .or_else(|| sidebar.map(|s| s.tasks()))
            .or_else(|| self.roster_facts.as_ref().map(|f| f.tasks.as_slice()))
            .unwrap_or_default();
        let workers = live_store
            .map(|s| s.delegations())
            .or_else(|| self.roster_facts.as_ref().map(|f| f.workers.as_slice()))
            .unwrap_or_default();
        let target = state
            .panes
            .get(&crate::session_pane_id(id))
            .and_then(|pane| {
                let pane = pane.read(cx);
                match &pane.content {
                    PaneContent::PreviewChat(view) => Some(view.read(cx).target()),
                    _ => pane.session.clone(),
                }
            });
        let task_id = tab
            .and_then(|t| t.task_id.as_deref())
            .or_else(|| target.as_ref().and_then(|t| t.task_id.as_deref()));
        let task = task_id.and_then(|id| tasks.iter().find(|t| t.task_id == id));
        let durable = crate::session_strip::attention(
            task.map(|t| &t.attention),
            workers,
            tab.and_then(|t| t.session_uid.as_deref())
                .or_else(|| target.as_ref().map(|t| t.session_uid.as_str())),
        );
        let live_kind = live.kind;
        live.kind = live
            .kind
            .into_iter()
            .chain(durable)
            .min_by_key(|kind| match kind {
                AttentionKind::NeedsYou => 0,
                AttentionKind::Failed => 1,
                AttentionKind::Review => 3,
            });
        if live.kind != live_kind {
            live.reason = None;
            live.waiting = Duration::ZERO;
        }
        live
    }
}

impl Shell {
    pub(super) fn sync_fixture_notification_panes(&self, cx: &mut Context<Self>) {
        let active = self.owner.read(cx).model.active();
        let mut panes = Vec::new();
        for state in &self.workspaces {
            for session in &state.sessions {
                let Some(pane) = state.panes.get(&crate::session_pane_id(session.id)) else {
                    continue;
                };
                let chat = match &pane.read(cx).content {
                    PaneContent::PreviewChat(chat) => Some(chat.clone()),
                    _ => None,
                };
                let weak_pane = pane.downgrade();
                let front =
                    active == Some(state.workspace.id) && state.active_session == Some(session.id);
                let attention = chat.map(|chat| {
                    chat.update(cx, |chat, _| {
                        chat.notification_attention.front = front;
                        if front {
                            chat.notification_attention.visit();
                        }
                    });
                    let status = |chat: &crate::chat::ChatPane| {
                        let attention = &chat.notification_attention;
                        (
                            attention.reason,
                            attention.pending.len(),
                            attention.since,
                            attention.wake,
                            chat.is_working(),
                        )
                    };
                    let mut previous = status(chat.read(cx));
                    let mut find_revision = chat.read(cx).find_revision;
                    cx.observe(&chat, move |shell, chat, cx| {
                        let chat = chat.read(cx);
                        let current = status(chat);
                        let find_changed = find_revision != chat.find_revision;
                        find_revision = chat.find_revision;
                        if current == previous {
                            if find_changed && shell.active_workspace(cx).is_some() {
                                let regions = &shell.active(cx).store.regions;
                                if regions.sidebar_mode == crate::SidebarMode::Find
                                    && !regions.sidebar_collapsed
                                {
                                    cx.notify();
                                }
                            }
                            return;
                        }
                        previous = current;
                        // The dock's pane observer has the window needed to return
                        // a running park; delivery follows the chat's update.
                        if let Some(pane) = weak_pane.upgrade() {
                            pane.update(cx, |_, cx| cx.notify());
                        }
                        cx.notify();
                    })
                });
                panes.push(PaneSnapshot {
                    _attention: attention,
                    pane: pane.downgrade(),
                });
            }
        }
        self.owner.update(cx, |owner, cx| {
            let active_uid = self
                .workspaces
                .iter()
                .find(|w| Some(w.workspace.id) == active)
                .map(|w| w.runtime_uid);
            let state = owner.notifications.as_mut().unwrap();
            state.fixture_panes = panes;
            if let Some(uid) = active_uid {
                state.woke.remove(&uid);
            }
            owner.sync_attention_pulse(cx);
        });
    }
}

pub(super) fn has_input_attention(state: &Notifications, cx: &App) -> bool {
    state.fixture_panes.iter().any(|entry| {
        entry.pane.upgrade().is_some_and(|pane| {
            live_attention(pane.read(cx), cx).reason == Some(AttentionReason::HumanInputRequired)
        })
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::chat::types::{RuntimeRequestKind, TurnStatus};

    pub(super) fn request(id: &str, question: bool) -> HarnessEvent {
        HarnessEvent::RuntimeRequest {
            request_id: id.into(),
            tool_use_id: id.into(),
            kind: if question {
                RuntimeRequestKind::Question {
                    questions: serde_json::json!([{"question":"Fixture?"}]),
                }
            } else {
                RuntimeRequestKind::Permission {
                    tool_name: "fixture-tool".into(),
                    input: serde_json::json!({}),
                    suggestions: vec![],
                    decision_reason: None,
                }
            },
        }
    }

    #[test]
    fn attention_notifications_interrupted_turn_keeps_iced_attention_and_results_are_quiet() {
        let start = Instant::now();
        let mut attention = ChatAttention::default();
        let mut notifier = NeedsYouNotifier::new(start);
        attention.event(&request("question", true), true);
        let observe = |attention: &ChatAttention| NeedsYouObservation {
            target: 1u8,
            needs_you: attention.needs_you(),
            running: false,
            front: attention.front,
            requires_work: false,
        };
        assert_eq!(
            notifier
                .observe(start + Duration::from_secs(5), true, [observe(&attention)])
                .len(),
            1
        );
        let completed = |status| HarnessEvent::TurnCompleted {
            status,
            usage: serde_json::Value::Null,
            cost_usd: None,
            rate_limit: None,
        };
        attention.event(&completed(TurnStatus::Interrupted), false);
        assert_eq!(attention.needs_you(), Some(INPUT));
        assert!(
            notifier
                .observe(start + Duration::from_secs(70), true, [observe(&attention)])
                .is_empty()
        );
        attention.event(&completed(TurnStatus::Completed), false);
        assert_eq!(attention.reason, Some(AttentionReason::CompletedUnread));
        assert!(
            notifier
                .observe(start + Duration::from_secs(71), true, [observe(&attention)])
                .is_empty()
        );
        attention.visit();
        assert_eq!(attention.reason, None);
        attention.front = true;
        attention.event(&completed(TurnStatus::Completed), false);
        assert_eq!(attention.reason, None);
        attention.event(
            &completed(TurnStatus::Failed("fixture failure".into())),
            false,
        );
        assert!(attention.reason.is_some());
        attention.visit(); // Iced leaves failures raised on a visit.
        assert!(attention.reason.is_some());
        assert!(
            notifier
                .observe(start + Duration::from_secs(72), true, [observe(&attention)])
                .is_empty()
        );
    }

    #[test]
    fn attention_notifications_chat_keeps_input_until_all_requests_resolve() {
        let mut attention = ChatAttention::default();
        attention.event(&request("permission", false), true);
        attention.event(&request("question", true), true);
        attention.event(
            &HarnessEvent::RuntimeRequestResolved {
                request_id: "permission".into(),
            },
            true,
        );
        assert_eq!(attention.reason, Some(AttentionReason::HumanInputRequired));
        attention.event(
            &HarnessEvent::RuntimeRequestResolved {
                request_id: "question".into(),
            },
            false,
        );
        assert_eq!(attention.reason, None);
        attention.reason = Some(AttentionReason::DelegationBlocked(
            DelegationKind::Implement,
        ));
        attention.working();
        assert_eq!(
            attention.reason,
            Some(AttentionReason::DelegationBlocked(
                DelegationKind::Implement
            ))
        ); // Iced clears only HumanInputRequired
        attention.visit();
        assert_eq!(attention.reason, None);
    }
}
#[cfg(test)]
mod chrome_tests {
    use super::*;
    use crate::{
        chat::{ChatPane, SavedChat},
        data::SessionKind,
    };
    use gitterm_core::chat::{runtime::RuntimeEvent, types::TurnStatus};
    use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};

    fn fixture(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<Shell>,
        Entity<ChatPane>,
        &mut VisualTestContext,
    ) {
        cx.update(crate::install_app_menus);
        let (root, shell, cx) = crate::h2_tests::fixture_catalog(cx, false);
        let chat = cx.update(|window, cx| {
            let shutdown = shell.read(cx).owner.read(cx).chat_shutdown.clone();
            cx.new(|cx| {
                ChatPane::history(
                    shutdown,
                    SavedChat {
                        uid: "fixture-attention".into(),
                        cwd: root.path().into(),
                        provider: root.path().join("provider"),
                        session_id: Some("fixture-chat".into()),
                        records: vec![],
                    },
                    window,
                    cx,
                )
            })
        });
        shell.update(cx, |shell, cx| {
            let owner = shell.owner.clone();
            owner.update(cx, |owner, _| {
                owner.notifications = Some(Notifications::new(Instant::now()))
            });
            let state = &mut shell.workspaces[1];
            let session = &mut state.sessions[1];
            session.kind = SessionKind::Chat;
            state.panes[&crate::session_pane_id(session.id)].update(cx, |pane, _| {
                pane.content = PaneContent::PreviewChat(chat.clone());
            });
            shell.sync_notification_panes(cx);
        });
        (root, shell, chat, cx)
    }
    fn event(chat: &Entity<ChatPane>, event: HarnessEvent, cx: &mut VisualTestContext) {
        chat.update(cx, |chat, cx| {
            let source = chat.runtime_source();
            chat.receive_runtime_event(&source, RuntimeEvent::Harness(event), cx);
        });
    }
    fn completed(status: TurnStatus) -> HarnessEvent {
        HarnessEvent::TurnCompleted {
            status,
            usage: serde_json::Value::Null,
            cost_usd: None,
            rate_limit: None,
        }
    }

    #[gpui::test]
    fn tru274_pending_native_chat_lights_tab_chip_dot_and_ctrl_backtick(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, chat, cx) = fixture(cx);
        for question in [false, true] {
            event(&chat, super::tests::request("request", question), cx);
            cx.read(|cx| {
                let shell = shell.read(cx);
                let bar = shell.bar_input(cx);
                let chip = bar
                    .workspaces
                    .iter()
                    .find(|w| w.id == shell.workspaces[1].workspace.id)
                    .unwrap();
                assert_eq!(chip.attention.as_ref().unwrap().count, 1);
                assert_eq!(
                    chip.attention.as_ref().unwrap().kind,
                    AttentionKind::NeedsYou
                );
                let dot = shell
                    .spine_input(cx)
                    .dots(crate::workspace_bar::Colors::new(true))
                    .into_iter()
                    .find(|d| d.workspace == chip.id)
                    .unwrap();
                assert_eq!(dot.urgency, Some(crate::spine::Urgency::NeedsYou));
            });
            cx.update(|window, cx| {
                let focus = shell.read(cx).focus.clone();
                focus.focus(window, cx);
            });
            cx.simulate_keystrokes("ctrl-`");
            cx.run_until_parked();
            cx.read(|cx| {
                let shell = shell.read(cx);
                assert_eq!(
                    shell.active_workspace(cx),
                    Some(shell.workspaces[1].workspace.id)
                );
                let strip = shell.strip_input(cx);
                let tab = strip
                    .sessions
                    .iter()
                    .find(|s| s.id == strip.active.unwrap())
                    .unwrap();
                assert_eq!(tab.pending_requests, 1);
                assert_eq!(tab.attention, Some(AttentionKind::NeedsYou));
                assert_eq!(
                    tab.icon(true, true, crate::workspace_bar::Colors::new(true))
                        .0,
                    "● "
                );
            });
            event(
                &chat,
                HarnessEvent::RuntimeRequestResolved {
                    request_id: "request".into(),
                },
                cx,
            );
            shell.update_in(cx, |shell, window, cx| {
                shell.select_workspace_id(shell.workspaces[0].workspace.id, window, cx)
            });
        }
        for (status, expected) in [
            (TurnStatus::Completed, AttentionKind::Review),
            (TurnStatus::Failed("fixture".into()), AttentionKind::Failed),
        ] {
            event(&chat, completed(status), cx);
            cx.read(|cx| {
                assert_eq!(
                    shell.read(cx).chrome_workspaces(cx)[1]
                        .attention
                        .as_ref()
                        .unwrap()
                        .kind,
                    expected
                )
            });
            shell.update_in(cx, |s, window, cx| s.attention_jump(window, cx));
            cx.read(|cx| {
                assert_eq!(
                    shell.read(cx).strip_input(cx).active,
                    Some(shell.read(cx).workspaces[1].sessions[1].id)
                )
            });
            shell.update_in(cx, |s, window, cx| {
                s.select_workspace_id(s.workspaces[0].workspace.id, window, cx)
            });
        }
    }

    #[gpui::test]
    fn tru274_pulse_toggles_on_iced_500ms_interval(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, chat, cx) = fixture(cx);
        event(&chat, super::tests::request("request", false), cx);
        let owner = cx.read(|cx| shell.read(cx).owner.clone());
        let _task = owner.update(cx, |_, cx| start(cx));
        cx.run_until_parked();
        let owner_notifies = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = owner_notifies.clone();
        let _observer =
            cx.update(|_, cx| cx.observe(&owner, move |_, _| count.set(count.get() + 1)));
        let bright = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                let s = shell.read(cx);
                let values = [
                    s.strip_input(cx).pulse_bright,
                    s.chrome.bar_input(s, cx).pulse_bright,
                    s.spine_input(cx).pulse_bright,
                ];
                assert!(values.iter().all(|v| *v == values[0]));
                values[0]
            })
        };
        assert!(!bright(cx));
        cx.executor().advance_clock(Duration::from_millis(499));
        cx.run_until_parked();
        assert!(!bright(cx));
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(bright(cx));
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert!(!bright(cx));
        assert_eq!(
            owner_notifies.get(),
            0,
            "phase changes use the dedicated event"
        );
        event(
            &chat,
            HarnessEvent::RuntimeRequestResolved {
                request_id: "request".into(),
            },
            cx,
        );
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        event(&chat, super::tests::request("next", true), cx);
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(499));
        cx.run_until_parked();
        assert!(!bright(cx));
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(bright(cx), "new input restarts the full Iced interval");
        event(&chat, completed(TurnStatus::Failed("fixture".into())), cx);
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert!(
            bright(cx),
            "failed indicators leave the phase static like Iced"
        );
    }

    #[gpui::test]
    fn terminal_attention_edges_start_and_stop_the_dedicated_pulse(cx: &mut TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let (_root, shell, _chat, cx) = fixture(cx);
        let pane = shell.update(cx, |shell, cx| {
            let state = &shell.workspaces[1];
            let pane = state.panes[&crate::session_pane_id(state.sessions[0].id)].clone();
            pane.update(cx, |pane, cx| {
                pane.content = PaneContent::Terminal(cx.new(|cx| {
                    gitterm_terminal::TerminalView::new_deferred(
                        Default::default(),
                        Default::default(),
                        cx,
                    )
                }));
                pane.terminal_title = Some("✳ Fixture".into());
                cx.notify();
            });
            pane
        });
        cx.run_until_parked();
        assert!(!shell.read_with(cx, |shell, cx| shell.attention_pulse(cx)));
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert!(shell.read_with(cx, |shell, cx| shell.attention_pulse(cx)));
        pane.update(cx, |pane, cx| {
            pane.terminal_title = Some("◐ Fixture".into());
            cx.notify();
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert!(
            shell.read_with(cx, |shell, cx| shell.attention_pulse(cx)),
            "the stopped pulse retains its last phase"
        );
    }

    #[gpui::test]
    #[gpui::test]
    fn tru274_w6a_bg125_selecting_running_park_returns_existing_chat(cx: &mut TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let (_root, shell, chat, cx) = fixture(cx);
        shell.update_in(cx, |shell, window, cx| {
            let id = shell.workspaces[1].workspace.id;
            shell.workspaces[1].parked = Some(crate::park::Parked {
                info: gitterm_core::park::Info::new("placeholder", "placeholder".into()),
                running: true,
                done: false,
            });
            shell.select_workspace_id(id, window, cx);
            assert!(shell.workspaces[1].on_bar());
            assert_eq!(shell.active_workspace(cx), Some(id));
            assert!(shell.workspaces[1].panes.values().any(
                |p| matches!(&p.read(cx).content, PaneContent::PreviewChat(view) if view == &chat)
            ));
        });
    }

    #[gpui::test]
    fn tru274_parked_chat_wakes_with_iced_reason_badge(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, chat, cx) = fixture(cx);
        for (event_value, expected) in [
            (
                super::tests::request("request", false),
                WakeReason::NeedsYou,
            ),
            (completed(TurnStatus::Completed), WakeReason::Finished),
            (
                completed(TurnStatus::Failed("fixture".into())),
                WakeReason::Failed,
            ),
            (HarnessEvent::Error("fixture".into()), WakeReason::Failed),
        ] {
            shell.update(cx, |shell, _| {
                shell.workspaces[1].parked = Some(crate::park::Parked {
                    info: gitterm_core::park::Info::new("fixture", "fixture".into()),
                    running: true,
                    done: false,
                });
            });
            event(&chat, event_value, cx);
            cx.run_until_parked();
            shell.update_in(cx, |shell, window, cx| {
                assert!(shell.workspaces[1].on_bar());
                assert_eq!(shell.chrome_workspaces(cx)[1].woke, Some(expected));
                assert_eq!(
                    shell.active_workspace(cx),
                    Some(shell.workspaces[0].workspace.id),
                    "wake never steals focus"
                );
                shell.select_workspace_id(shell.workspaces[1].workspace.id, window, cx);
                shell.sync_notification_panes(cx);
                assert_eq!(shell.chrome_workspaces(cx)[1].woke, None);
                shell.select_workspace_id(shell.workspaces[0].workspace.id, window, cx);
            });
        }
    }

    #[gpui::test]
    fn tru274_cli_title_attention_reaches_same_chrome_and_jump(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (_root, shell, _chat, cx) = fixture(cx);
        shell.update_in(cx, |shell, window, cx| {
            let state = &shell.workspaces[1];
            let id = state.sessions[0].id;
            let pane = state.panes[&crate::session_pane_id(id)].clone();
            // A deferred terminal has no PTY and no process.
            pane.update(cx, |pane, cx| {
                pane.content = PaneContent::Terminal(cx.new(|cx| {
                    gitterm_terminal::TerminalView::new_deferred(
                        Default::default(),
                        Default::default(),
                        cx,
                    )
                }));
                pane.terminal_title = Some("✳ Fixture".into());
            });
            assert_eq!(
                shell.session_attention(&shell.workspaces[1], id, cx).kind,
                Some(AttentionKind::NeedsYou)
            );
            assert_eq!(
                shell.chrome_workspaces(cx)[1]
                    .attention
                    .as_ref()
                    .unwrap()
                    .count,
                1
            );
            shell.attention_jump(window, cx);
            assert_eq!(shell.strip_input(cx).active, Some(id));
            pane.update(cx, |pane, _| pane.terminal_title = Some("◐ Fixture".into()));
            assert!(
                shell
                    .session_attention(&shell.workspaces[1], id, cx)
                    .kind
                    .is_none()
            );
        });
    }
}
