//! Client-lifetime Attention watches and desktop notice presentation.
//!
//! `Notifications::rows` exposes the last Attention rows (running, reason,
//! pending and waiting age), including during reconnect. Subscribe to
//! `HostAttentionChanged` for per-host changes and removals. A missing row
//! alone does not mean a chat closed. The owning catalog supplies open tab
//! identities and closed-tab metadata, including for a hidden remote workspace.
#[cfg(test)]
#[path = "notifications/fixtures_tests.rs"]
mod fixtures;
mod presenter;
#[cfg(test)]
pub(crate) use fixtures::ChatAttention;

use crate::{
    Shell, WorkspaceDock,
    data::{SessionId, WorkspaceId},
    owner::WorkspaceOwner,
    workspace_bar::AttentionKind,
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
    time::{Duration, Instant},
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

struct TabVisibility {
    active: Option<(WorkspaceId, Option<SessionId>)>,
    task: Option<String>,
    bar: Vec<WorkspaceId>,
}

#[cfg_attr(not(test), allow(dead_code))] // Consumed by the host mirror cutover.
pub(crate) struct HostAttentionChanged {
    pub(crate) host: Option<String>,
    pub(crate) changed: Vec<String>,
    pub(crate) removed: Vec<String>,
}
impl gpui::EventEmitter<HostAttentionChanged> for WorkspaceOwner {}

const NOTICE_HISTORY: Duration = Duration::from_secs(600);

struct Host {
    watch: attention::Watch,
    _updates: gpui::Task<()>,
    rows: Rows,
    tabs: HashMap<String, Tab>,
    pulsing: HashSet<String>,
    unavailable: Option<&'static str>,
    active: bool,
    front: attention::Front,
    version: Option<(String, Vec<String>)>,
    posting: HashSet<String>,
    handled: HashSet<String>,
    discarded: HashSet<String>,
    presentation_order: VecDeque<(Instant, String)>,
}

impl Host {
    fn replace_tabs(&mut self, tabs: HashMap<String, Tab>) {
        if self.tabs != tabs {
            self.tabs = tabs;
            self.watch.catalog_changed();
            self.pulsing = self
                .tabs
                .keys()
                .filter(|uid| needs_input(self.rows.get(uid)))
                .cloned()
                .collect();
        }
    }

    fn apply(&mut self, event: Event) -> (AttentionChanged, Vec<String>, Vec<String>) {
        let mut chrome = AttentionChanged::default();
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        for change in self.rows.apply(event) {
            let uid = change.session_uid;
            let next = self.rows.get(&uid);
            if let Some(tab) = self.tabs.get(&uid) {
                if needs_input(next) {
                    self.pulsing.insert(uid.clone());
                } else {
                    self.pulsing.remove(&uid);
                }
                let previous = change.previous.as_ref();
                let before = previous.map(SessionAttention::from_row).unwrap_or_default();
                let after = next.map(SessionAttention::from_row).unwrap_or_default();
                chrome.spine |= before.reason != after.reason
                    || before.running != after.running
                    || previous.map_or(0, |row| row.since) != next.map_or(0, |row| row.since);
                chrome.bar |= tab.bar && before.kind != after.kind;
                chrome.strip |= tab.strip
                    && (before.kind != after.kind
                        || before.pending != after.pending
                        || before.running != after.running);
            }
            if next.is_some() {
                changed.push(uid);
            } else {
                removed.push(uid);
            }
        }
        (chrome, changed, removed)
    }

    fn replay_targets_front(&self, notice: &pb::AttentionNotice) -> bool {
        use pb::attention_target::Target;
        notice.replayed
            && match notice
                .target
                .as_ref()
                .and_then(|target| target.target.as_ref())
            {
                Some(Target::SessionUid(uid)) => self.front.session_uid.as_ref() == Some(uid),
                Some(Target::TaskId(id)) => self.front.task_id.as_ref() == Some(id),
                Some(Target::WorkspaceUid(uid)) => self.front.workspace_uid.as_ref() == Some(uid),
                None => false,
            }
    }

    fn forget_expired_notices(&mut self, now: Instant) {
        while self
            .presentation_order
            .front()
            .is_some_and(|(expires, _)| *expires <= now)
        {
            let (_, id) = self.presentation_order.pop_front().unwrap();
            self.handled.remove(&id);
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
    health_watch: Option<gpui::Task<()>>,
    presenter: Presenter,
    auth_revision: u64,
    authorization_in_progress: bool,
    hosts: HashMap<HostId, Host>,
    tab_visibility: Option<TabVisibility>,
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
            health_watch: None,
            presenter: Presenter::new(presenter::system_center()),
            auth_revision: 0,
            authorization_in_progress: false,
            hosts: HashMap::new(),
            tab_visibility: None,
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
            waiting: Duration::ZERO,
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

struct TabIdentity<'a> {
    session: Option<&'a str>,
    parent: Option<&'a str>,
    task: Option<&'a str>,
}

fn tab_identity<'a>(
    owner: &'a WorkspaceOwner,
    state: &'a WorkspaceDock,
    id: SessionId,
    cx: &'a App,
) -> TabIdentity<'a> {
    let tab = owner.iced_tab(state.workspace.id, id);
    let pane = state
        .panes
        .get(&crate::session_pane_id(id))
        .map(|pane| pane.read(cx));
    let target = pane.and_then(|pane| pane.session_target_ref(cx));
    let is_chat = tab.is_some_and(|tab| tab.tab_kind.as_deref() == Some("agent"))
        || pane
            .is_some_and(|pane| matches!(pane.content, crate::pane::PaneContent::PreviewChat(_)));
    // Worker terminal rows use the durable task session ID. Chats are
    // registered under the catalog session UID even when they belong to a task.
    let worker = (!is_chat)
        .then(|| {
            tab.and_then(|tab| tab.task_session_id.as_deref())
                .or_else(|| target.and_then(|target| target.task_session_id.as_deref()))
        })
        .flatten();
    let parent = tab
        .and_then(|tab| tab.session_uid.as_deref())
        .or_else(|| target.map(|target| target.session_uid.as_str()));
    TabIdentity {
        session: worker.or(parent),
        parent,
        task: tab
            .and_then(|tab| tab.task_id.as_deref())
            .or_else(|| target.and_then(|target| target.task_id.as_deref())),
    }
}

fn priority(kind: AttentionKind) -> u8 {
    match kind {
        AttentionKind::NeedsYou => 0,
        AttentionKind::Failed => 1,
        AttentionKind::Review => 2,
    }
}

fn strongest(left: Option<AttentionKind>, right: Option<AttentionKind>) -> Option<AttentionKind> {
    left.into_iter()
        .chain(right)
        .min_by_key(|kind| priority(*kind))
}

fn index_tasks(
    tasks: &[gitterm_core::tasks::TaskRecord],
) -> HashMap<&str, &gitterm_core::tasks::TaskAttention> {
    tasks
        .iter()
        .map(|task| (task.task_id.as_str(), &task.attention))
        .collect()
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
            return self.fixture_session_attention(state, id, cx);
        }
        let _ = (state, cx);
        snapshot.sessions.get(&id).cloned().unwrap_or_default()
    }

    pub(crate) fn session_waiting_age(
        &self,
        state: &WorkspaceDock,
        id: SessionId,
        cx: &App,
        facts: &SessionAttention,
    ) -> Duration {
        if facts.reason.is_none() {
            return Duration::ZERO;
        }
        let owner = self.owner.read(cx);
        let rows = owner.iced_workspace(state.workspace.id).and_then(|saved| {
            let host = workspace_host(saved).0;
            owner.notifications.as_ref()?.rows(host.as_deref())
        });
        if let Some(rows) = rows
            && let Some(uid) = tab_identity(owner, state, id, cx).session
        {
            return rows.waiting(uid);
        }
        facts.waiting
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
        #[cfg(test)]
        crate::typing_redraw_tests::DELEGATION_SCANS
            .set(crate::typing_redraw_tests::DELEGATION_SCANS.get() + 1);
        let owner = self.owner.read(cx);
        let store = crate::task_panel::host(cx)
            .filter(|host| !host.services().is_preview())
            .and_then(|host| host.store().as_ref());
        let tasks = index_tasks(
            store
                .map(|store| store.tasks())
                .or_else(|| {
                    self.roster_facts
                        .as_ref()
                        .map(|facts| facts.tasks.as_slice())
                })
                .unwrap_or_default(),
        );
        let workers = store
            .map(|store| store.delegations())
            .or_else(|| {
                self.roster_facts
                    .as_ref()
                    .map(|facts| facts.workers.as_slice())
            })
            .unwrap_or_default();
        let mut parent_markers = HashMap::new();
        for worker in workers {
            let uid = worker.parent.session_uid.as_str();
            if let Some(marker) =
                crate::session_strip::attention(None, std::slice::from_ref(worker), Some(uid))
            {
                parent_markers
                    .entry(uid)
                    .and_modify(|kind: &mut AttentionKind| {
                        *kind = strongest(Some(*kind), Some(marker)).unwrap();
                    })
                    .or_insert(marker);
            }
        }
        let mut snapshot = AttentionSnapshot::default();
        for workspace in &self.workspaces {
            let rows = owner
                .iced_workspace(workspace.workspace.id)
                .and_then(|saved| {
                    let host = workspace_host(saved).0;
                    owner.notifications.as_ref()?.rows(host.as_deref())
                });
            let sidebar_tasks = store
                .is_none()
                .then(|| self.work_sidebars.get(&workspace.workspace.id))
                .flatten()
                .map(|sidebar| index_tasks(sidebar.read(cx).tasks()));
            let tasks = sidebar_tasks.as_ref().unwrap_or(&tasks);
            for session in &workspace.sessions {
                #[cfg(test)]
                crate::typing_redraw_tests::ATTENTION
                    .set(crate::typing_redraw_tests::ATTENTION.get() + 1);
                let tab = tab_identity(owner, workspace, session.id, cx);
                let mut attention = tab
                    .session
                    .zip(rows)
                    .and_then(|(uid, rows)| rows.get(uid).map(SessionAttention::from_row))
                    .unwrap_or_default();
                let task_marker = crate::session_strip::attention(
                    tab.task.and_then(|id| tasks.get(id).copied()),
                    &[],
                    None,
                );
                let worker_marker = tab.parent.and_then(|uid| parent_markers.get(uid).copied());
                let merged = strongest(attention.kind, strongest(task_marker, worker_marker));
                if merged != attention.kind {
                    attention.kind = merged;
                    attention.reason = None;
                    attention.waiting = Duration::ZERO;
                }
                if attention.kind.is_some()
                    && let Some(task) = tab.task
                {
                    snapshot.task_sessions.insert(task.to_owned());
                }
                if attention != SessionAttention::default() {
                    snapshot.sessions.insert(session.id, attention);
                }
            }
        }
        snapshot
    }

    #[cfg(test)]
    pub(crate) fn session_attention(
        &self,
        state: &WorkspaceDock,
        id: SessionId,
        cx: &App,
    ) -> SessionAttention {
        self.fixture_session_attention(state, id, cx)
    }

    pub(crate) fn attention_pulse(&self, cx: &App) -> bool {
        self.owner
            .read(cx)
            .notifications
            .as_ref()
            .is_some_and(|s| s.pulse_bright)
    }

    pub(crate) fn sync_notification_panes(&self, cx: &mut Context<Self>) {
        self.sync_notification_view(true, cx);
    }

    pub(super) fn sync_notification_view(&self, refresh_bindings: bool, cx: &mut Context<Self>) {
        #[cfg(test)]
        crate::idle_redraw_tests::NOTIFICATION_SYNCS
            .set(crate::idle_redraw_tests::NOTIFICATION_SYNCS.get() + 1);
        let owner = self.owner.read(cx);
        let Some(notifications) = &owner.notifications else {
            return;
        };
        let active = self.active_workspace(cx);
        let active_tab = self
            .workspaces
            .iter()
            .find(|state| Some(state.workspace.id) == active)
            .map(|state| (state.workspace.id, state.active_session));
        let bar = || {
            self.workspaces
                .iter()
                .filter(|state| state.on_bar())
                .map(|state| state.workspace.id)
        };
        if !refresh_bindings
            && notifications
                .tab_visibility
                .as_ref()
                .is_some_and(|visibility| {
                    visibility.active == active_tab
                        && visibility.task == self.selected_task
                        && bar().eq(visibility.bar.iter().copied())
                })
        {
            return;
        }
        let session = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session);
        #[cfg(test)]
        let fake_hosts = cx.try_global::<tests::FixtureHosts>().cloned();
        let backend = |key: &HostId| {
            #[cfg(test)]
            if let Some(fake) = &fake_hosts {
                return fake.backend(key);
            }
            let session = session.as_ref()?;
            let target = session.repo_scope(String::new(), key.clone()).backend;
            let host_id = key.as_deref().unwrap_or(&session.installation_id);
            Some(attention::Host::new(target, &session.device_id, host_id))
        };
        let has_backend = session.is_some();
        #[cfg(test)]
        let has_backend = has_backend || fake_hosts.is_some();
        if !has_backend {
            #[cfg(test)]
            if owner
                .notifications
                .as_ref()
                .is_some_and(|state| state.hosts.is_empty())
            {
                self.sync_fixture_notification_panes(cx);
            }
            return;
        }
        let executor = owner.repo_executor();
        #[cfg(test)]
        let executor = fake_hosts
            .as_ref()
            .map(|fake| fake.runtime.clone())
            .or(executor);
        let Some(executor) = executor else {
            return;
        };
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
            let host_tabs = tabs.entry(host.clone()).or_default();
            let is_active = active == Some(id);
            if is_active {
                active_uid = Some(state.runtime_uid);
                active_host = Some(host.clone());
                front = Some((
                    host.clone(),
                    attention::Front {
                        workspace_uid: workspace_uid.clone(),
                        ..Default::default()
                    },
                ));
            }
            for session in &state.sessions {
                #[cfg(test)]
                crate::idle_redraw_tests::NOTIFICATION_BINDINGS
                    .set(crate::idle_redraw_tests::NOTIFICATION_BINDINGS.get() + 1);
                let tab = tab_identity(owner, state, session.id, cx);
                if let Some(uid) = tab.session {
                    host_tabs.insert(
                        uid.to_owned(),
                        Tab {
                            bar: state.on_bar(),
                            strip: is_active && tab.task == selected_task.as_deref(),
                        },
                    );
                }
                if is_active && state.active_session == Some(session.id) {
                    front = Some((
                        host.clone(),
                        attention::Front {
                            workspace_uid: workspace_uid.clone(),
                            session_uid: tab.session.map(str::to_owned),
                            task_id: tab.task.map(str::to_owned),
                        },
                    ));
                }
            }
        }
        let tab_visibility = TabVisibility {
            active: active_tab,
            task: selected_task,
            bar: bar().collect(),
        };
        self.owner.update(cx, |owner, cx| {
            let state = owner.notifications.as_mut().unwrap();
            state.tab_visibility = Some(tab_visibility);
            state.hosts.retain(|host, _| tabs.contains_key(host));
            if let Some(uid) = active_uid {
                state.woke.remove(&uid);
            }
            for (key, tabs) in tabs {
                if key.as_deref().is_some_and(|id| !remote_ids.contains(id))
                    && !state.hosts.contains_key(&key)
                {
                    continue;
                }
                let entry = state.hosts.entry(key.clone());
                let host = match entry {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let Some(target) = backend(&key) else {
                            continue;
                        };
                        let (watch, mut incoming) = target.watch(executor.handle(), state.enabled);
                        let key = key.clone();
                        let updates = cx.spawn(async move |owner, cx| {
                            while let Some(update) = incoming.recv().await {
                                if owner
                                    .update(cx, |owner, cx| {
                                        owner.attention_update(&key, update, cx)
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        });
                        entry.insert(Host {
                            watch,
                            _updates: updates,
                            rows: Rows::default(),
                            tabs: HashMap::new(),
                            pulsing: HashSet::new(),
                            unavailable: None,
                            active: false,
                            front: attention::Front::default(),
                            version: None,
                            posting: HashSet::new(),
                            handled: HashSet::new(),
                            discarded: HashSet::new(),
                            presentation_order: VecDeque::new(),
                        })
                    }
                };
                host.active = active_host.as_ref() == Some(&key);
                host.replace_tabs(tabs);
                let next_front = front
                    .as_ref()
                    .filter(|(id, _)| id == &key)
                    .map(|(_, front)| front.clone())
                    .unwrap_or_default();
                if host.front != next_front {
                    host.watch.set_front(next_front.clone());
                    host.front = next_front;
                }
            }
            if state.hosts.keys().all(Option::is_none) {
                state.health_watch = None;
            } else if let Some(session) = session
                .as_ref()
                .filter(|session| session.has_capability("hosts_v1"))
            {
                owner.watch_notification_hosts(session.clone(), cx);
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
    pub(crate) fn watch_notification_hosts(
        &mut self,
        session: gitterm_core::remote::stage4_client::Stage4Session,
        cx: &mut Context<Self>,
    ) {
        let Some(executor) = self.repo_executor() else {
            return;
        };
        let Some(state) = &mut self.notifications else {
            return;
        };
        if state.health_watch.is_some() || state.hosts.keys().all(Option::is_none) {
            return;
        }
        let (send, mut receive) = tokio::sync::mpsc::channel(8);
        executor.spawn(async move {
            let mut cursor = None;
            loop {
                let watching = async {
                    let mut stream = session.watch_hosts(cursor.clone()).await?;
                    while let Some(frame) = stream.message().await? {
                        cursor = frame.cursor;
                        if send.send(frame.rows).await.is_err() {
                            break;
                        }
                    }
                    Ok::<(), gitterm_core::remote::stage4_client::Stage4Error>(())
                };
                tokio::select! {
                    _ = send.closed() => return,
                    _ = watching => {}
                }
                tokio::select! {
                    _ = send.closed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
            }
        });
        state.health_watch = Some(cx.spawn(async move |owner, cx| {
            while let Some(rows) = receive.recv().await {
                if owner
                    .update(cx, |owner, _| {
                        for row in rows {
                            if row.state() == pb::HostConnectionState::Connected {
                                owner.notification_agent_version(
                                    Some(row.connection_id),
                                    row.agent_version,
                                    row.capabilities,
                                );
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub(crate) fn notification_agent_version(
        &mut self,
        host: HostId,
        version: String,
        capabilities: Vec<String>,
    ) {
        if let Some(host) = self
            .notifications
            .as_mut()
            .and_then(|state| state.hosts.get_mut(&host))
        {
            let next = (version, capabilities);
            if host.version.as_ref() != Some(&next) {
                host.version = Some(next);
                host.watch.host_changed();
            }
        }
    }

    pub(crate) fn notification_catalog_changed(&self, host: HostId) {
        if let Some(host) = self
            .notifications
            .as_ref()
            .and_then(|state| state.hosts.get(&host))
        {
            host.watch.catalog_changed();
        }
    }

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

    pub(crate) fn attention_status(&self, workspace: crate::WorkspaceId) -> Option<&'static str> {
        let (host, _) = workspace_host(self.iced_workspace(workspace)?);
        self.notifications.as_ref()?.hosts.get(&host)?.unavailable
    }

    pub(crate) fn notification_agent_unavailable(&self) -> bool {
        self.notifications
            .as_ref()
            .and_then(|state| state.hosts.get(&None))
            .is_some_and(|host| host.unavailable == Some("Agent unavailable"))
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
                let previous = host.unavailable.replace(detail);
                if key.is_none()
                    && (previous == Some("Agent unavailable")) != (detail == "Agent unavailable")
                {
                    cx.emit(NotificationPermissionChanged);
                }
                if host.active {
                    cx.emit(AttentionChanged {
                        strip: true,
                        ..Default::default()
                    });
                }
            }
            Update::Event(Event::Notice(notice)) => {
                let now = Instant::now();
                host.forget_expired_notices(now);
                if host.replay_targets_front(&notice) || host.handled.contains(&notice.notice_id) {
                    if host.handled.insert(notice.notice_id.clone()) {
                        host.presentation_order
                            .push_back((now + NOTICE_HISTORY, notice.notice_id.clone()));
                    }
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
                                    host.handled.insert(notice.notice_id.clone());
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
                let recovered = matches!(event, Event::Snapshot(_))
                    .then(|| host.unavailable.take())
                    .flatten();
                let (mut chrome, changed, removed) = host.apply(event);
                chrome.strip |= recovered.is_some() && host.active;
                if key.is_none() && recovered == Some("Agent unavailable") {
                    cx.emit(NotificationPermissionChanged);
                }
                if !changed.is_empty() || !removed.is_empty() {
                    cx.emit(HostAttentionChanged {
                        host: key.clone(),
                        changed,
                        removed,
                    });
                }
                if chrome.spine || chrome.bar || chrome.strip {
                    cx.emit(chrome);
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
pub(crate) mod tests;
