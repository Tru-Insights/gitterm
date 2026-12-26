//! Client-lifetime Attention watches and desktop notice presentation.
#[cfg(test)]
#[path = "notifications/fixtures_tests.rs"]
mod fixtures;
mod presenter;
#[cfg(test)]
pub(crate) use fixtures::ChatAttention;

#[cfg(test)]
pub(crate) fn start(cx: &mut Context<WorkspaceOwner>) -> gpui::Task<()> {
    cx.spawn(async |_, _| std::future::pending().await)
}

use crate::{
    Shell, WorkspaceDock, data::SessionId, owner::WorkspaceOwner, workspace_bar::AttentionKind,
};
use gitterm_core::{
    attention::{AttentionReason, PULSE_INTERVAL},
    remote::{
        attention::{self, Rows, Update},
        config::WorkspaceLocationConfig,
        protocol::v6::{self as pb, attention_watch_event::Event},
    },
    tasks::DelegationKind,
};
use gpui::{App, Context};
use presenter::{Authorization, Presenter};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) struct AttentionPulse;
impl gpui::EventEmitter<AttentionPulse> for WorkspaceOwner {}

pub(crate) struct NotificationPermissionChanged;
impl gpui::EventEmitter<NotificationPermissionChanged> for WorkspaceOwner {}

#[derive(Clone, Copy, Default)]
pub(crate) struct AttentionChanged {
    pub(crate) spine: bool,
    pub(crate) bar: bool,
    pub(crate) strip: bool,
}
impl gpui::EventEmitter<AttentionChanged> for WorkspaceOwner {}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Tab {
    bar: bool,
    strip: bool,
}

type HostId = Option<String>;
const NOTICE_HISTORY: Duration = Duration::from_secs(600);

struct Host {
    watch: attention::Watch,
    _updates: gpui::Task<()>,
    rows: Rows,
    tabs: HashMap<String, Tab>,
    pulsing: HashSet<String>,
    unavailable: Option<String>,
    active: bool,
    posting: HashSet<String>,
    presented: HashSet<String>,
    discarded: HashSet<String>,
    presentation_order: VecDeque<(Instant, String)>,
}

impl Host {
    fn replace_tabs(&mut self, tabs: HashMap<String, Tab>) {
        if self.tabs != tabs {
            self.tabs = tabs;
            self.pulsing = self
                .tabs
                .keys()
                .filter(|uid| needs_input(self.rows.get(uid)))
                .cloned()
                .collect();
        }
    }

    fn apply(&mut self, event: Event) -> AttentionChanged {
        let previous = match &event {
            Event::Session(row) => self.rows.get(&row.session_uid).cloned(),
            Event::RemovedSessionUid(uid) => self.rows.get(uid).cloned(),
            _ => None,
        };
        let snapshot = matches!(event, Event::Snapshot(_));
        let mut changed = AttentionChanged::default();
        for uid in self.rows.apply(event) {
            let Some(tab) = self.tabs.get(&uid) else {
                continue;
            };
            let next = self.rows.get(&uid);
            if needs_input(next) {
                self.pulsing.insert(uid);
            } else {
                self.pulsing.remove(&uid);
            }
            let before = previous
                .as_ref()
                .map(SessionAttention::from_row)
                .unwrap_or_default();
            let after = next.map(SessionAttention::from_row).unwrap_or_default();
            changed.spine |= snapshot
                || before.reason != after.reason
                || before.running != after.running
                || previous.as_ref().map_or(0, |row| row.since) != next.map_or(0, |row| row.since);
            changed.bar |= tab.bar && (snapshot || before.kind != after.kind);
            changed.strip |= tab.strip
                && (snapshot
                    || before.kind != after.kind
                    || before.pending != after.pending
                    || before.running != after.running);
        }
        changed
    }

    fn forget_expired_notices(&mut self, now: Instant) {
        while self
            .presentation_order
            .front()
            .is_some_and(|(expires, _)| *expires <= now)
        {
            let (_, id) = self.presentation_order.pop_front().unwrap();
            self.presented.remove(&id);
            self.discarded.remove(&id);
        }
    }
}

fn needs_input(row: Option<&pb::SessionAttention>) -> bool {
    row.is_some_and(|row| row.reason() == pb::SessionAttentionReason::HumanInputRequired)
}

pub(crate) struct Notifications {
    pub(crate) enabled: bool,
    initialized: bool,
    settings_watch: Option<gpui::Task<()>>,
    presenter: Presenter,
    auth_revision: u64,
    authorization_in_progress: bool,
    hosts: HashMap<HostId, Host>,
    pulse_bright: bool,
    pulse_task: Option<gpui::Task<()>>,
    pub(crate) woke: HashMap<u64, gitterm_core::park::WakeReason>,
    #[cfg(test)]
    fixture_panes: Vec<fixtures::PaneSnapshot>,
}

impl Notifications {
    pub(crate) fn new(_now: Instant) -> Self {
        Self {
            enabled: false,
            initialized: false,
            settings_watch: None,
            presenter: Presenter::new(presenter::system_center()),
            auth_revision: 0,
            authorization_in_progress: false,
            hosts: HashMap::new(),
            pulse_bright: false,
            pulse_task: None,
            woke: HashMap::new(),
            #[cfg(test)]
            fixture_panes: Vec::new(),
        }
    }

    /// Last known rows stay available to the mirror even after disconnect.
    pub(crate) fn rows(&self, remote: Option<&str>) -> Option<&Rows> {
        let host = remote.map(str::to_owned);
        Some(&self.hosts.get(&host)?.rows)
    }
}

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct SessionAttention {
    pub kind: Option<AttentionKind>,
    pub pending: usize,
    pub running: bool,
    pub reason: Option<AttentionReason>,
    pub waiting: Duration,
}

#[derive(Default)]
pub(crate) struct AttentionSnapshot {
    pub sessions: HashMap<SessionId, SessionAttention>,
    pub task_sessions: HashSet<String>,
}

fn kind(reason: AttentionReason) -> AttentionKind {
    match reason.priority() {
        0 => AttentionKind::NeedsYou,
        1 => AttentionKind::Failed,
        _ => AttentionKind::Review,
    }
}

impl SessionAttention {
    fn from_row(row: &pb::SessionAttention) -> Self {
        use pb::SessionAttentionReason as Reason;
        let delegation = match row.delegation_kind() {
            pb::AttentionDelegationKind::Review => Some(DelegationKind::Review),
            pb::AttentionDelegationKind::Consult => Some(DelegationKind::Consult),
            pb::AttentionDelegationKind::Implement => Some(DelegationKind::Implement),
            _ => None,
        };
        let reason = match row.reason() {
            Reason::Unspecified => None,
            Reason::HumanInputRequired => Some(AttentionReason::HumanInputRequired),
            Reason::AgentFailed => Some(AttentionReason::AgentFailed),
            Reason::CompletedUnread => Some(AttentionReason::CompletedUnread),
            Reason::DelegationReady => delegation.map(AttentionReason::DelegationReady),
            Reason::DelegationFailed => delegation.map(AttentionReason::DelegationFailed),
            Reason::DelegationBlocked => delegation.map(AttentionReason::DelegationBlocked),
        };
        Self {
            kind: reason.map(kind),
            pending: row.pending as usize,
            running: row.running,
            reason,
            waiting: if row.since == 0 {
                Duration::ZERO
            } else {
                Duration::from_millis(millis().saturating_sub(row.since))
            },
        }
    }
}

fn workspace_host(
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
) -> (HostId, Option<String>) {
    match &saved.location {
        Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id,
            workspace_id,
            ..
        }) => (Some(remote_id.clone()), Some(workspace_id.clone())),
        _ => (None, saved.workspace_uid.clone()),
    }
}

impl Shell {
    pub(crate) fn projected_session_attention(
        &self,
        state: &WorkspaceDock,
        id: SessionId,
        cx: &App,
        snapshot: &AttentionSnapshot,
    ) -> SessionAttention {
        #[cfg(test)]
        if crate::typing_redraw_tests::LEGACY_PROJECTION.get() {
            return self.session_attention(state, id, cx);
        }
        #[cfg(not(test))]
        let _ = (state, cx);
        snapshot.sessions.get(&id).cloned().unwrap_or_default()
    }

    pub(crate) fn attention_snapshot(&self, cx: &App) -> AttentionSnapshot {
        #[cfg(test)]
        if cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session)
            .is_none()
            && self
                .owner
                .read(cx)
                .notifications
                .as_ref()
                .is_none_or(|n| n.hosts.is_empty())
        {
            return self.fixture_attention_snapshot(cx);
        }
        let owner = self.owner.read(cx);
        let mut snapshot = AttentionSnapshot::default();
        for workspace in &self.workspaces {
            for session in &workspace.sessions {
                let attention = self.session_attention(workspace, session.id, cx);
                if attention.kind.is_some()
                    && let Some(task) = owner
                        .iced_tab(workspace.workspace.id, session.id)
                        .and_then(|tab| tab.task_id.clone())
                {
                    snapshot.task_sessions.insert(task);
                }
                if attention != SessionAttention::default() {
                    snapshot.sessions.insert(session.id, attention);
                }
            }
        }
        snapshot
    }

    pub(crate) fn session_attention(
        &self,
        state: &WorkspaceDock,
        id: SessionId,
        cx: &App,
    ) -> SessionAttention {
        let owner = self.owner.read(cx);
        #[cfg(test)]
        if cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session)
            .is_none()
            && owner
                .notifications
                .as_ref()
                .is_none_or(|n| n.hosts.is_empty())
        {
            return self.fixture_session_attention(state, id, cx);
        }
        let Some(saved) = owner.iced_workspace(state.workspace.id) else {
            return SessionAttention::default();
        };
        let (host, _) = workspace_host(saved);
        let uid = owner
            .iced_tab(state.workspace.id, id)
            .and_then(|tab| tab.session_uid.clone())
            .or_else(|| {
                state
                    .panes
                    .get(&crate::session_pane_id(id))?
                    .read(cx)
                    .task_session(cx)
                    .map(|target| target.session_uid)
            });
        uid.as_deref()
            .and_then(|uid| {
                owner
                    .notifications
                    .as_ref()?
                    .rows(host.as_deref())?
                    .get(uid)
            })
            .map(SessionAttention::from_row)
            .unwrap_or_default()
    }

    pub(crate) fn attention_pulse(&self, cx: &App) -> bool {
        self.owner
            .read(cx)
            .notifications
            .as_ref()
            .is_some_and(|s| s.pulse_bright)
    }

    pub(crate) fn sync_notification_panes(&self, cx: &mut Context<Self>) {
        #[cfg(test)]
        crate::idle_redraw_tests::NOTIFICATION_SYNCS
            .set(crate::idle_redraw_tests::NOTIFICATION_SYNCS.get() + 1);
        let owner = self.owner.read(cx);
        if owner.notifications.is_none() {
            return;
        }
        let Some(session) = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session)
        else {
            #[cfg(test)]
            if owner
                .notifications
                .as_ref()
                .is_some_and(|notifications| notifications.hosts.is_empty())
            {
                self.sync_fixture_notification_panes(cx);
            }
            return;
        };
        let Some(executor) = owner.repo_executor() else {
            return;
        };
        let active = self.active_workspace(cx);
        let selected_task = self.selected_task.clone();
        let mut tabs: HashMap<HostId, HashMap<String, Tab>> =
            HashMap::from([(None, HashMap::new())]);
        let mut front = None;
        let mut active_uid = None;
        let mut active_host = None;
        let remote_ids: HashSet<_> = self
            .remote
            .remotes
            .iter()
            .map(|remote| remote.id.as_str())
            .collect();
        for state in &self.workspaces {
            let id = state.workspace.id;
            let Some(saved) = owner.iced_workspace(id) else {
                continue;
            };
            if saved.is_legacy_remote() {
                continue;
            }
            let (host, workspace_uid) = workspace_host(saved);
            if host
                .as_deref()
                .is_some_and(|host| !remote_ids.contains(host))
            {
                continue;
            }
            let host_tabs = tabs.entry(host.clone()).or_default();
            let is_active = active == Some(id);
            if is_active {
                active_uid = Some(state.runtime_uid);
                active_host = Some(host.clone());
            }
            for session in &state.sessions {
                let tab = owner.iced_tab(id, session.id);
                let target = state
                    .panes
                    .get(&crate::session_pane_id(session.id))
                    .and_then(|pane| pane.read(cx).task_session(cx));
                let uid = tab
                    .and_then(|tab| tab.session_uid.clone())
                    .or_else(|| target.as_ref().map(|target| target.session_uid.clone()));
                let task = tab
                    .and_then(|tab| tab.task_id.clone())
                    .or_else(|| target.and_then(|target| target.task_id));
                if let Some(uid) = &uid {
                    host_tabs.insert(
                        uid.clone(),
                        Tab {
                            bar: state.on_bar(),
                            strip: is_active && task == selected_task,
                        },
                    );
                }
                if is_active && state.active_session == Some(session.id) {
                    front = Some((
                        host.clone(),
                        attention::Front {
                            workspace_uid: workspace_uid.clone(),
                            session_uid: uid,
                            task_id: task,
                        },
                    ));
                }
            }
        }
        self.owner.update(cx, |owner, cx| {
            let state = owner.notifications.as_mut().unwrap();
            state.hosts.retain(|host, _| tabs.contains_key(host));
            if let Some(uid) = active_uid {
                state.woke.remove(&uid);
            }
            for (key, tabs) in tabs {
                let host = state.hosts.entry(key.clone()).or_insert_with(|| {
                    let target = session.repo_scope(String::new(), key.clone()).backend;
                    let host_id = key.as_deref().unwrap_or(&session.installation_id);
                    let (watch, mut incoming) =
                        attention::Host::new(target, &session.device_id, host_id)
                            .watch(executor.handle(), state.enabled);
                    let key = key.clone();
                    let updates = cx.spawn(async move |owner, cx| {
                        while let Some(update) = incoming.recv().await {
                            if owner
                                .update(cx, |owner, cx| owner.attention_update(&key, update, cx))
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                    Host {
                        watch,
                        _updates: updates,
                        rows: Rows::default(),
                        tabs: HashMap::new(),
                        pulsing: HashSet::new(),
                        unavailable: Some("Connecting to agent".into()),
                        active: false,
                        posting: HashSet::new(),
                        presented: HashSet::new(),
                        discarded: HashSet::new(),
                        presentation_order: VecDeque::new(),
                    }
                });
                host.active = active_host.as_ref() == Some(&key);
                host.replace_tabs(tabs);
                host.watch.set_front(
                    front
                        .as_ref()
                        .filter(|(id, _)| id == &key)
                        .map(|(_, front)| front.clone())
                        .unwrap_or_default(),
                );
            }
            owner.sync_attention_pulse(cx);
        });
    }

    pub(crate) fn refresh_notification_permission(&self, cx: &mut Context<Self>) {
        self.owner.update(cx, |owner, cx| {
            owner.refresh_notification_authorization(false, cx)
        });
    }
}

impl WorkspaceOwner {
    pub(crate) fn watch_notification_setting(&mut self, cx: &mut Context<Self>) {
        let Some(state) = &mut self.notifications else {
            return;
        };
        let Some(live) = cx.try_global::<crate::stage4_live::Stage4Live>() else {
            return;
        };
        let mut updates = live.notification_changes();
        if state.settings_watch.is_none() {
            state.settings_watch = Some(cx.spawn(async move |owner, cx| {
                loop {
                    let enabled = *updates.borrow_and_update();
                    if owner
                        .update(cx, |owner, cx| owner.set_notifications_enabled(enabled, cx))
                        .is_err()
                        || updates.changed().await.is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    pub(crate) fn attention_status(&self, workspace: crate::WorkspaceId) -> Option<&str> {
        let (host, _) = workspace_host(self.iced_workspace(workspace)?);
        self.notifications
            .as_ref()?
            .hosts
            .get(&host)?
            .unavailable
            .as_deref()
    }

    pub(crate) fn notification_session_running(
        &self,
        workspace: crate::WorkspaceId,
        session_uid: &str,
    ) -> bool {
        self.iced_workspace(workspace).is_some_and(|workspace| {
            let (host, _) = workspace_host(workspace);
            self.notifications
                .as_ref()
                .and_then(|state| state.rows(host.as_deref()))
                .and_then(|rows| rows.get(session_uid))
                .is_some_and(|row| row.running)
        })
    }

    pub(crate) fn notification_settings_online(&self) -> bool {
        self.notifications
            .as_ref()
            .and_then(|state| state.hosts.get(&None))
            .is_some_and(|host| host.unavailable.is_none())
    }

    pub(crate) fn set_notifications_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(state) = &mut self.notifications else {
            return;
        };
        if state.initialized && state.enabled == enabled {
            return;
        }
        state.initialized = true;
        let request = enabled && !state.enabled;
        state.enabled = enabled;
        for host in state.hosts.values() {
            host.watch.set_notify(enabled);
        }
        if let Some(receive) = state.presenter.set_enabled(enabled) {
            self.await_notification_authorization(receive, request, cx);
        }
        cx.emit(NotificationPermissionChanged);
    }

    pub(crate) fn refresh_notification_authorization(
        &mut self,
        request: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(receive) = self
            .notifications
            .as_ref()
            .filter(|state| !state.authorization_in_progress)
            .and_then(|state| state.presenter.refresh(request))
        {
            self.await_notification_authorization(receive, request, cx);
        }
    }

    fn await_notification_authorization(
        &mut self,
        receive: tokio::sync::oneshot::Receiver<Authorization>,
        request: bool,
        cx: &mut Context<Self>,
    ) {
        let state = self.notifications.as_mut().unwrap();
        state.auth_revision += 1;
        state.authorization_in_progress = request;
        let revision = state.auth_revision;
        cx.spawn(async move |owner, cx| {
            let status = receive.await.ok();
            _ = owner.update(cx, |owner, cx| {
                if let Some(state) = &mut owner.notifications
                    && state.auth_revision == revision
                {
                    state.authorization_in_progress = false;
                    if let Some(status) = status
                        && state.presenter.status != status
                    {
                        state.presenter.status = status;
                        cx.emit(NotificationPermissionChanged);
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn notification_permission_hint(&self) -> Option<(&'static str, bool)> {
        match self.notifications.as_ref()?.presenter.status {
            Authorization::Denied => Some((
                "Notifications are off for GitTerm in macOS System Settings",
                true,
            )),
            Authorization::Unbundled => Some(("Notifications need the bundled app", false)),
            _ => None,
        }
    }

    fn attention_update(&mut self, key: &HostId, update: Update, cx: &mut Context<Self>) {
        let Some(state) = &mut self.notifications else {
            return;
        };
        let Some(host) = state.hosts.get_mut(key) else {
            return;
        };
        match update {
            Update::Unavailable(detail) => {
                host.unavailable = Some(detail);
                if host.active {
                    cx.emit(AttentionChanged {
                        strip: true,
                        ..Default::default()
                    });
                }
                if key.is_none() {
                    cx.emit(NotificationPermissionChanged);
                }
            }
            Update::Event(Event::Notice(notice)) => {
                let now = Instant::now();
                host.forget_expired_notices(now);
                if host.presented.contains(&notice.notice_id) {
                    host.watch.ack(notice.notice_id);
                } else if !host.posting.contains(&notice.notice_id)
                    && !host.discarded.contains(&notice.notice_id)
                {
                    let posted = host
                        .unavailable
                        .is_none()
                        .then(|| state.presenter.present(&notice))
                        .flatten();
                    let Some(posted) = posted else {
                        host.discarded.insert(notice.notice_id.clone());
                        host.presentation_order
                            .push_back((now + NOTICE_HISTORY, notice.notice_id));
                        return;
                    };
                    host.posting.insert(notice.notice_id.clone());
                    let key = key.clone();
                    cx.spawn(async move |owner, cx| {
                        let posted = posted.await.unwrap_or(false);
                        _ = owner.update(cx, |owner, _| {
                            if let Some(host) = owner
                                .notifications
                                .as_mut()
                                .and_then(|state| state.hosts.get_mut(&key))
                            {
                                host.posting.remove(&notice.notice_id);
                                if posted {
                                    host.presented.insert(notice.notice_id.clone());
                                    host.presentation_order.push_back((
                                        Instant::now() + NOTICE_HISTORY,
                                        notice.notice_id.clone(),
                                    ));
                                    host.watch.ack(notice.notice_id);
                                } else {
                                    eprintln!("Could not present the macOS notification");
                                }
                            }
                        });
                    })
                    .detach();
                }
            }
            Update::Event(event) => {
                let recovered =
                    matches!(event, Event::Snapshot(_)) && host.unavailable.take().is_some();
                let mut changed = host.apply(event);
                changed.strip |= recovered && host.active;
                if recovered && key.is_none() {
                    cx.emit(NotificationPermissionChanged);
                }
                if changed.spine || changed.bar || changed.strip {
                    cx.emit(changed);
                    self.sync_attention_pulse(cx);
                }
            }
        }
    }

    fn has_input_attention(&self, cx: &App) -> bool {
        #[cfg(not(test))]
        let _ = cx;
        self.notifications.as_ref().is_some_and(|state| {
            #[cfg(test)]
            if state.hosts.is_empty() {
                return fixtures::has_input_attention(state, cx);
            }
            state.hosts.values().any(|host| !host.pulsing.is_empty())
        })
    }

    pub(super) fn sync_attention_pulse(&mut self, cx: &mut Context<Self>) {
        let active = self.has_input_attention(cx);
        let Some(state) = self.notifications.as_mut() else {
            return;
        };
        if !active {
            if state.pulse_task.take().is_some() {
                cx.emit(AttentionPulse);
            }
        } else if state.pulse_task.is_none() {
            state.pulse_task = Some(cx.spawn(async move |owner, cx| {
                loop {
                    cx.background_executor().timer(PULSE_INTERVAL).await;
                    if !owner
                        .update(cx, |owner, cx| {
                            if !owner.has_input_attention(cx) {
                                if let Some(state) = &mut owner.notifications {
                                    state.pulse_task = None;
                                }
                                cx.emit(AttentionPulse);
                                return false;
                            }
                            if let Some(state) = &mut owner.notifications {
                                state.pulse_bright = !state.pulse_bright;
                                cx.emit(AttentionPulse);
                            }
                            true
                        })
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            }));
        }
    }
}

#[cfg(test)]
mod tests;
