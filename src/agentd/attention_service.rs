//! Agent-owned attention projections and per-desktop notice streams.
#![allow(clippy::result_large_err)] // Keep gRPC status codes at the boundary.

mod sources;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) use tests::bench_hub;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use gitterm_core::{
    attention::AttentionReason,
    attention_notifications::{
        NeedsYouNotifier, NeedsYouObservation, INPUT_REQUIRED, WORKER_BLOCKED,
    },
    tasks::DelegationKind,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::{
    device_identity::DeviceSignal,
    protocol::v6::{self as pb, attention_server::Attention},
    server::GitTermAgentService,
    workspace_catalog::{CatalogWriter, Snapshot},
};
use pb::{attention_target::Target, attention_watch_event::Event};

pub(super) const CAPABILITY: &str = "attention_v1";
pub(super) const CLOSE_CAPABILITY: &str = "attention_close_v1";
const WINDOW: Duration = Duration::from_secs(600);
const QUEUE: usize = 256;
const MAX_VIEWERS: usize = 16;
const MAX_RECEIPTS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Principal {
    Owner(String),
    Shared,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ViewerKey {
    principal: Principal,
    id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TargetId {
    Session(String),
    Task(String),
    Workspace(String),
}

impl TargetId {
    fn wire(&self) -> pb::AttentionTarget {
        pb::AttentionTarget {
            target: Some(match self {
                Self::Session(id) => Target::SessionUid(id.clone()),
                Self::Task(id) => Target::TaskId(id.clone()),
                Self::Workspace(id) => Target::WorkspaceUid(id.clone()),
            }),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Front {
    workspace: Option<String>,
    session: Option<String>,
    task: Option<String>,
}

impl Front {
    fn contains(&self, target: &TargetId) -> bool {
        match target {
            TargetId::Session(id) => self.session.as_ref() == Some(id),
            TargetId::Task(id) => self.task.as_ref() == Some(id),
            TargetId::Workspace(_) => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Projection {
    workspace: String,
    title: String,
    task: Option<String>,
    reason: Option<AttentionReason>,
    notice_only: Option<&'static str>,
    pending: u32,
    running: bool,
    requires_work: bool,
    since: u64,
}

impl Projection {
    fn has_attention(&self) -> bool {
        self.reason.is_some() || self.notice_only.is_some()
    }

    fn label(&self) -> Option<&'static str> {
        self.notice_only.or_else(|| {
            self.reason
                .map(AttentionReason::label)
                .filter(|label| matches!(*label, INPUT_REQUIRED | WORKER_BLOCKED))
        })
    }

    fn observation(&self) -> (&str, Option<&str>, Option<&str>, bool, bool, bool) {
        (
            &self.workspace,
            self.task.as_deref(),
            self.label(),
            self.running,
            self.requires_work,
            self.has_attention(),
        )
    }

    fn wire(&self, id: &str) -> pb::SessionAttention {
        use pb::SessionAttentionReason as Reason;
        let (reason, kind) = match self.reason {
            None => (Reason::Unspecified, None),
            Some(AttentionReason::HumanInputRequired) => (Reason::HumanInputRequired, None),
            Some(AttentionReason::AgentFailed) => (Reason::AgentFailed, None),
            Some(AttentionReason::CompletedUnread) => (Reason::CompletedUnread, None),
            Some(AttentionReason::DelegationReady(kind)) => (Reason::DelegationReady, Some(kind)),
            Some(AttentionReason::DelegationFailed(kind)) => (Reason::DelegationFailed, Some(kind)),
            Some(AttentionReason::DelegationBlocked(kind)) => {
                (Reason::DelegationBlocked, Some(kind))
            }
        };
        let kind = match kind {
            None => pb::AttentionDelegationKind::Unspecified,
            Some(DelegationKind::Review) => pb::AttentionDelegationKind::Review,
            Some(DelegationKind::Consult) => pb::AttentionDelegationKind::Consult,
            Some(DelegationKind::Implement) => pb::AttentionDelegationKind::Implement,
        };
        pb::SessionAttention {
            session_uid: id.into(),
            workspace_uid: self.workspace.clone(),
            reason: reason.into(),
            delegation_kind: kind.into(),
            pending: self.pending,
            since: self.since,
            running: self.running,
            age_ms: 0,
        }
    }

    fn age(row: &mut pb::SessionAttention, now: Time) {
        if row.since != 0 {
            row.age_ms = now.millis.saturating_sub(row.since);
        }
    }
}

#[derive(Clone, Copy)]
struct Time {
    monotonic: Instant,
    millis: u64,
}

impl Time {
    fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            millis: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        }
    }
}

struct Retained {
    notice: pb::AttentionNotice,
    target: TargetId,
    workspace: String,
    raised: Instant,
    seq: u64,
}

struct Connection {
    id: Uuid,
    tx: mpsc::Sender<pb::AttentionWatchEvent>,
    ended: oneshot::Sender<WatchEnd>,
}

enum WatchEnd {
    Detached,
    ScopeChanged,
    Replaced,
}

struct Viewer {
    history: String,
    seq: u64,
    floor: u64,
    scope_floor: u64,
    quiet_until: Instant,
    notifier: NeedsYouNotifier<TargetId>,
    notify: bool,
    front: Front,
    task_ack_pending: Option<Uuid>,
    notices: VecDeque<Retained>,
    closes: VecDeque<(u64, String)>,
    connection: Option<Connection>,
    disconnected: Option<Instant>,
}

impl Viewer {
    fn new(notify: bool, now: Time) -> Self {
        Self {
            history: Uuid::new_v4().to_string(),
            seq: 0,
            floor: 1,
            scope_floor: 1,
            quiet_until: now.monotonic,
            notifier: NeedsYouNotifier::new(now.monotonic),
            notify,
            front: Front::default(),
            task_ack_pending: None,
            notices: VecDeque::new(),
            closes: VecDeque::new(),
            connection: None,
            disconnected: None,
        }
    }

    fn cursor(&self, epoch: &str) -> pb::AttentionCursor {
        pb::AttentionCursor {
            agent_epoch: epoch.into(),
            seq: self.seq,
            history: self.history.clone(),
        }
    }

    fn frame(&mut self, epoch: &str, event: Event) -> pb::AttentionWatchEvent {
        self.seq += 1;
        pb::AttentionWatchEvent {
            cursor: Some(self.cursor(epoch)),
            event: Some(event),
        }
    }

    fn detach(&mut self, now: Time, end: WatchEnd) {
        if let Some(connection) = self.connection.take() {
            let _ = connection.ended.send(end);
            self.disconnected = Some(now.monotonic);
            self.front = Front::default();
            self.task_ack_pending = None;
        }
    }

    fn set_notify(&mut self, enabled: bool) -> bool {
        let was_enabled = std::mem::replace(&mut self.notify, enabled);
        if !enabled {
            self.notices.clear();
        }
        enabled && !was_enabled
    }

    fn send(&mut self, event: pb::AttentionWatchEvent, now: Time) {
        if let Some(connection) = &self.connection {
            if connection.tx.try_send(event).is_err() {
                self.detach(now, WatchEnd::Detached);
            }
        }
    }

    fn close(&mut self, epoch: &str, uid: &str, now: Time) {
        let frame = self.frame(epoch, Event::ClosedSessionUid(uid.to_owned()));
        if self.closes.len() == QUEUE {
            if let Some((seq, _)) = self.closes.pop_front() {
                self.floor = self.floor.max(seq + 1);
            }
        }
        self.closes.push_back((self.seq, uid.to_owned()));
        self.send(frame, now);
    }

    fn notice(
        &mut self,
        epoch: &str,
        now: Time,
        target: TargetId,
        workspace: String,
        mut notice: pb::AttentionNotice,
    ) {
        notice.notice_id = Uuid::new_v4().to_string();
        notice.target = Some(target.wire());
        notice.raised_at = now.millis;
        notice.expires_at = now.millis + WINDOW.as_millis() as u64;
        let frame = self.frame(epoch, Event::Notice(notice.clone()));
        self.notices
            .retain(|entry| now.monotonic.duration_since(entry.raised) < WINDOW);
        if self.notices.len() == QUEUE {
            if let Some(first) = self.notices.pop_front() {
                self.floor = self.floor.max(first.seq + 1);
            }
        }
        self.notices.push_back(Retained {
            notice,
            target,
            workspace,
            raised: now.monotonic,
            seq: self.seq,
        });
        self.send(frame, now);
    }

    fn observe(
        &mut self,
        epoch: &str,
        now: Time,
        inputs: &[(&TargetId, &Projection)],
        rows: &HashMap<TargetId, Projection>,
    ) {
        let nudges = self.notifier.observe(
            now.monotonic,
            self.notify,
            inputs.iter().map(|(id, row)| NeedsYouObservation {
                target: (*id).clone(),
                needs_you: row.label(),
                running: row.running,
                front: now.monotonic < self.quiet_until || self.front.contains(id),
                requires_work: row.requires_work,
            }),
        );
        for nudge in nudges {
            if let Some(row) = rows.get(&nudge.target) {
                self.notice(
                    epoch,
                    now,
                    nudge.target,
                    row.workspace.clone(),
                    pb::AttentionNotice {
                        label: nudge.label.into(),
                        title: row.title.clone(),
                        body: nudge.label.into(),
                        ..Default::default()
                    },
                );
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Mutation {
    Front,
    Notify,
    Visit,
    Ack,
}

#[derive(Default)]
struct State {
    rows: HashMap<TargetId, Projection>,
    task_workspaces: HashMap<String, String>,
    seeded_catalog: Option<String>,
    chats: HashMap<String, sources::Chat>,
    terminals: HashMap<String, Projection>,
    removed_catalog_chats: HashMap<String, String>,
    closed_catalog_chats: HashSet<String>,
    workers: HashMap<String, sources::Worker>,
    delegation_status: HashMap<String, gitterm_core::tasks::DelegationStatus>,
    viewers: HashMap<ViewerKey, Viewer>,
    legacy_closes: HashSet<String>,
    pending_front_edges: HashSet<Uuid>,
    receipts: HashSet<(Principal, Mutation, String)>,
    receipt_order: VecDeque<(Principal, Mutation, String)>,
}

impl State {
    fn expire(&mut self, now: Time) {
        self.viewers.retain(|_, viewer| {
            viewer
                .disconnected
                .is_none_or(|at| now.monotonic.duration_since(at) < WINDOW)
        });
    }

    fn received(&self, principal: &Principal, mutation: Mutation, id: &str) -> bool {
        self.receipts
            .contains(&(principal.clone(), mutation, id.into()))
    }

    fn record(&mut self, principal: Principal, mutation: Mutation, id: String) {
        if self.receipt_order.len() == MAX_RECEIPTS {
            if let Some(expired) = self.receipt_order.pop_front() {
                self.receipts.remove(&expired);
            }
        }
        let receipt = (principal, mutation, id);
        self.receipts.insert(receipt.clone());
        self.receipt_order.push_back(receipt);
    }

    fn inputs<'a>(
        rows: &'a HashMap<TargetId, Projection>,
        catalog: &Snapshot,
    ) -> Vec<(&'a TargetId, &'a Projection)> {
        let mut tabbed: HashSet<&str> = rows
            .iter()
            .filter(|(id, row)| {
                matches!(id, TargetId::Session(_))
                    && row.has_attention()
                    && admitted(catalog, &row.workspace)
            })
            .filter_map(|(_, row)| row.task.as_deref())
            .collect();
        // Ordinary catalog tabs can carry task bindings too. Visit each
        // workspace with a raised task once, regardless of its session count.
        let task_workspaces: HashSet<_> = rows
            .iter()
            .filter_map(|(id, row)| {
                matches!(id, TargetId::Task(_)).then_some(row.workspace.as_str())
            })
            .collect();
        for uid in task_workspaces
            .into_iter()
            .filter(|uid| admitted(catalog, uid))
        {
            if let Some(tabs) = catalog
                .workspace_row(uid)
                .and_then(|row| row["tabs"].as_array())
            {
                tabbed.extend(tabs.iter().filter_map(|tab| {
                    let task = tab["task_id"].as_str()?;
                    let session = tab["session_uid"].as_str()?;
                    let row = rows.get(&TargetId::Session(session.into()))?;
                    (row.workspace == uid && row.has_attention()).then_some(task)
                }));
            }
        }
        rows.iter()
            .filter(|(id, row)| {
                admitted(catalog, &row.workspace)
                    && !matches!(id, TargetId::Task(task) if tabbed.contains(task.as_str()))
            })
            .collect()
    }
}

pub(super) struct AttentionHub {
    epoch: String,
    state: Mutex<State>,
    catalog: OnceLock<CatalogWriter>,
    local_host: OnceLock<std::sync::Weak<super::local_host::LocalHost>>,
    remote_catalog: std::sync::RwLock<Option<Arc<Snapshot>>>,
    stop_catalog: CancellationToken,
    #[cfg(test)]
    observation_passes: std::sync::atomic::AtomicUsize,
}

impl Default for AttentionHub {
    fn default() -> Self {
        Self {
            epoch: Uuid::new_v4().to_string(),
            state: Mutex::default(),
            catalog: OnceLock::new(),
            local_host: OnceLock::new(),
            remote_catalog: std::sync::RwLock::default(),
            stop_catalog: CancellationToken::new(),
            #[cfg(test)]
            observation_passes: Default::default(),
        }
    }
}

impl Drop for AttentionHub {
    fn drop(&mut self) {
        self.stop_catalog.cancel();
    }
}

fn admitted(catalog: &Snapshot, uid: &str) -> bool {
    catalog.workspace_row(uid).is_some_and(|row| {
        row["remote_session"].is_null()
            && (row["location"].is_null() || row["location"]["kind"].as_str() == Some("local"))
    })
}

fn validate_id(id: &str) -> Result<(), Status> {
    if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return Err(Status::invalid_argument("invalid Attention identifier"));
    }
    Ok(())
}

struct Watch {
    lease: Lease,
    initial: Vec<pb::AttentionWatchEvent>,
    events: mpsc::Receiver<pb::AttentionWatchEvent>,
    ended: oneshot::Receiver<WatchEnd>,
}

impl Watch {
    fn into_stream(
        self,
        signal: Option<watch::Receiver<DeviceSignal>>,
    ) -> super::stage7_stream::Stream<pb::AttentionWatchEvent> {
        let Self {
            lease,
            initial,
            events,
            ended,
        } = self;
        let initial = initial.into_iter();
        let stream = futures_util::stream::unfold(
            Some((lease, initial, events, ended, signal)),
            |state| async move {
                let (lease, mut initial, mut events, mut ended, mut signal) = state?;
                let next = tokio::select! {
                    biased;
                    _ = revoked(&mut signal) => return None,
                    end = &mut ended => return match end {
                        Ok(WatchEnd::Replaced) => Some((Err(Status::aborted("viewer replaced")), None)),
                        Ok(WatchEnd::ScopeChanged) => Some((Err(Status::aborted("scope changed")), None)),
                        _ => None,
                    },
                    next = async {
                        match initial.next() {
                            Some(event) => Some(event),
                            None => events.recv().await,
                        }
                    } => next,
                };
                next.map(|event| (Ok(event), Some((lease, initial, events, ended, signal))))
            },
        );
        super::stage7_stream::Stream::new(stream)
    }
}

struct Lease {
    hub: Arc<AttentionHub>,
    key: ViewerKey,
    connection: Uuid,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.hub.state.lock().unwrap();
        if let Some(viewer) = state.viewers.get_mut(&self.key) {
            if viewer
                .connection
                .as_ref()
                .is_some_and(|c| c.id == self.connection)
            {
                viewer.detach(Time::now(), WatchEnd::Detached);
            }
        }
    }
}

impl AttentionHub {
    #[cfg(test)]
    pub(super) fn observation_passes(&self) -> usize {
        self.observation_passes
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    pub(super) fn served(&self) -> bool {
        self.catalog.get().is_some()
    }

    pub(super) fn install_catalog(self: &Arc<Self>, writer: CatalogWriter) {
        let mut changes = writer.subscribe();
        let mut previous = writer.snapshot().ok();
        assert!(
            self.catalog.set(writer).is_ok(),
            "Attention catalog already installed"
        );
        let weak = Arc::downgrade(self);
        let stopped = self.stop_catalog.clone();
        tokio::spawn(async move {
            loop {
                let delta = tokio::select! {
                    biased;
                    _ = stopped.cancelled() => break,
                    delta = changes.recv() => match delta {
                        Ok(delta) => Some(delta),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => None,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                };
                let Some(hub) = weak.upgrade() else {
                    break;
                };
                previous = match tokio::task::spawn_blocking(move || {
                    let next = hub.catalog().ok();
                    if let (Some(old), Some(new)) = (&previous, &next) {
                        if old.catalog_id == new.catalog_id && old.revision == new.revision {
                            return next;
                        }
                        let changed: HashSet<_> = match delta.as_deref() {
                            Some(delta)
                                if old.catalog_id == new.catalog_id
                                    && old.revision == delta.from_revision
                                    && new.revision == delta.revision =>
                            {
                                delta
                                    .removed
                                    .iter()
                                    .map(String::as_str)
                                    .chain(delta.rows.iter().map(|row| row.workspace_uid.as_str()))
                                    .collect()
                            }
                            _ => old
                                .row_positions
                                .keys()
                                .chain(new.row_positions.keys())
                                .map(String::as_str)
                                .collect(),
                        };
                        let now = Time::now();
                        if old.catalog_id != new.catalog_id
                            || changed
                                .iter()
                                .any(|uid| admitted(old, uid) != admitted(new, uid))
                        {
                            hub.reset_scope(Some(old), Some(new), now);
                        }
                        hub.reconcile_catalog_chats(old, new, &changed, now);
                    } else if previous.is_some() || next.is_some() {
                        hub.reset_scope(previous.as_deref(), next.as_deref(), Time::now());
                    }
                    // Keep the last good catalog to reconcile changes after a temporary outage.
                    next.or(previous)
                })
                .await
                {
                    Ok(next) => next,
                    Err(error) => {
                        eprintln!("[attention] reconcile workspace catalog: {error}");
                        break;
                    }
                };
            }
        });
    }

    fn reset_scope(&self, old: Option<&Snapshot>, new: Option<&Snapshot>, now: Time) {
        let mut state = self.state.lock().unwrap();
        let changed = |uid: &str| {
            old.is_some_and(|catalog| admitted(catalog, uid))
                != new.is_some_and(|catalog| admitted(catalog, uid))
        };
        let replaced = old
            .zip(new)
            .is_some_and(|(old, new)| old.catalog_id != new.catalog_id);
        if !replaced
            && !state.rows.values().any(|row| changed(&row.workspace))
            && !state.viewers.values().any(|viewer| {
                viewer.front.workspace.as_deref().is_some_and(changed)
                    || viewer.notices.iter().any(|entry| changed(&entry.workspace))
            })
        {
            return;
        }
        // Queued deltas can still mention a removed workspace. End those
        // streams and force a fresh scoped snapshot on reconnect.
        for viewer in state.viewers.values_mut() {
            viewer.scope_floor = viewer.seq + 1;
            viewer.notices.clear();
            viewer.detach(now, WatchEnd::ScopeChanged);
        }
    }

    pub(super) fn needs_task_seed(&self) -> bool {
        let state = self.state.lock().unwrap();
        self.catalog()
            .is_ok_and(|catalog| state.seeded_catalog.as_ref() != Some(&catalog.catalog_id))
    }

    fn catalog(&self) -> Result<Arc<Snapshot>, Status> {
        self.catalog
            .get()
            .and_then(|writer| writer.snapshot().ok())
            .or_else(|| self.remote_catalog.read().unwrap().clone())
            .ok_or_else(|| Status::unavailable("Attention catalog is unavailable"))
    }

    pub(super) fn install_close_source(&self, host: &Arc<super::local_host::LocalHost>) {
        assert!(self.local_host.set(Arc::downgrade(host)).is_ok());
    }

    fn publish_close(&self, state: &mut State, uid: &str, now: Time) {
        state.expire(now);
        for viewer in state.viewers.values_mut() {
            viewer.close(&self.epoch, uid, now);
        }
    }

    fn watch(
        self: &Arc<Self>,
        key: ViewerKey,
        request: pb::AttentionWatchRequest,
        now: Time,
    ) -> Result<Watch, Status> {
        let mut state = self.state.lock().unwrap();
        let catalog = self.catalog()?;
        state.expire(now);
        if !state.viewers.contains_key(&key) && state.viewers.len() == MAX_VIEWERS {
            return Err(Status::resource_exhausted("Attention viewer limit reached"));
        }
        let State {
            rows,
            viewers,
            legacy_closes,
            ..
        } = &mut *state;
        let mut closed_session_uids = self
            .local_host
            .get()
            .and_then(std::sync::Weak::upgrade)
            .map_or_else(
                || legacy_closes.iter().cloned().collect(),
                |host| host.closed_session_uids(),
            );
        closed_session_uids.sort_unstable();
        let inputs = State::inputs(rows, &catalog);
        let viewer = viewers
            .entry(key.clone())
            .or_insert_with(|| Viewer::new(request.notify, now));
        let matching_cursor = request.from.as_ref().filter(|cursor| {
            cursor.agent_epoch == self.epoch
                && cursor.history == viewer.history
                && (1..=viewer.seq).contains(&cursor.seq)
        });
        // A cursor below the replay floor can still identify this notifier.
        let resume = matching_cursor.is_some_and(|cursor| cursor.seq >= viewer.floor);
        let replacing = viewer.connection.is_some();
        let scoped = matching_cursor.is_some_and(|cursor| cursor.seq < viewer.scope_floor);
        viewer.detach(now, WatchEnd::Replaced);
        if replacing && matching_cursor.is_none() {
            viewer.quiet_until = now.monotonic + NeedsYouNotifier::<TargetId>::LAUNCH_GRACE;
        }
        if !resume {
            if matching_cursor.is_none() && !replacing {
                *viewer = Viewer::new(request.notify, now);
                viewer.observe(&self.epoch, now, &inputs, rows);
            } else {
                viewer.floor = viewer.seq + 1;
                viewer.notices.clear();
                viewer.closes.clear();
            }
        }
        let enabled = viewer.set_notify(request.notify);
        let (tx, events) = mpsc::channel(QUEUE);
        let (end, ended) = oneshot::channel();
        let connection = Uuid::new_v4();
        viewer.connection = Some(Connection {
            id: connection,
            tx,
            ended: end,
        });
        viewer.disconnected = None;
        let mut sessions: Vec<_> = inputs
            .iter()
            .filter_map(|(id, row)| match id {
                TargetId::Session(id) => {
                    let mut wire = row.wire(id);
                    Projection::age(&mut wire, now);
                    Some(wire)
                }
                _ => None,
            })
            .collect();
        sessions.sort_unstable_by(|a, b| a.session_uid.cmp(&b.session_uid));
        let replayed_closes = matching_cursor
            .filter(|_| resume && !scoped)
            .into_iter()
            .flat_map(|cursor| {
                viewer
                    .closes
                    .iter()
                    .filter(move |(seq, _)| *seq > cursor.seq)
            })
            .filter(|(_, uid)| closed_session_uids.binary_search(uid).is_ok())
            .map(|(_, uid)| uid.clone())
            .collect::<Vec<_>>();
        let mut initial = vec![viewer.frame(
            &self.epoch,
            Event::Snapshot(pb::AttentionSnapshot {
                sessions,
                closed_session_uids,
                reset: request.from.is_some() && (!resume || scoped),
            }),
        )];
        initial.extend(
            replayed_closes
                .into_iter()
                .map(|uid| viewer.frame(&self.epoch, Event::ClosedSessionUid(uid))),
        );
        if resume && viewer.notify {
            let replay: Vec<_> = viewer
                .notices
                .iter()
                .filter(|entry| {
                    now.monotonic.duration_since(entry.raised) < WINDOW
                        && admitted(&catalog, &entry.workspace)
                })
                .map(|entry| pb::AttentionNotice {
                    replayed: true,
                    ..entry.notice.clone()
                })
                .collect();
            initial.extend(
                replay
                    .into_iter()
                    .map(|notice| viewer.frame(&self.epoch, Event::Notice(notice))),
            );
        }
        if enabled {
            viewer.observe(&self.epoch, now, &inputs, rows);
        }
        Ok(Watch {
            lease: Lease {
                hub: self.clone(),
                key,
                connection,
            },
            initial,
            events,
            ended,
        })
    }

    // Returns whether the observation changed. Deltas carry only visible
    // session facts; a title-only change can affect a future notice.
    fn set_row(&self, state: &mut State, id: TargetId, row: Option<Projection>, now: Time) -> bool {
        let before = state.rows.get(&id);
        if before == row.as_ref() {
            return false;
        }
        let changed =
            before.map(Projection::observation) != row.as_ref().map(Projection::observation);
        if !state.viewers.is_empty() {
            if let Ok(catalog) = self.catalog() {
                let delta = match &id {
                    TargetId::Session(uid) => {
                        let previous = before
                            .filter(|row| admitted(&catalog, &row.workspace))
                            .map(|row| row.wire(uid));
                        let next = row
                            .as_ref()
                            .filter(|row| admitted(&catalog, &row.workspace))
                            .map(|row| row.wire(uid));
                        match (previous, next) {
                            (old, Some(mut next)) if old.as_ref() != Some(&next) => {
                                Projection::age(&mut next, now);
                                Some(Event::Session(next))
                            }
                            (Some(_), None) => Some(Event::RemovedSessionUid(uid.clone())),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(delta) = delta {
                    state.expire(now);
                    for viewer in state
                        .viewers
                        .values_mut()
                        .filter(|viewer| viewer.connection.is_some())
                    {
                        let frame = viewer.frame(&self.epoch, delta.clone());
                        viewer.send(frame, now);
                    }
                }
            }
        }
        match row {
            Some(row) => {
                state.rows.insert(id, row);
            }
            None => {
                state.rows.remove(&id);
            }
        }
        changed
    }

    fn observe(&self, state: &mut State, now: Time) {
        #[cfg(test)]
        self.observation_passes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        state.expire(now);
        if state.viewers.is_empty() {
            return;
        }
        let Ok(catalog) = self.catalog() else {
            return;
        };
        let inputs = State::inputs(&state.rows, &catalog);
        let raised: HashMap<_, _> = inputs
            .iter()
            .filter_map(|(id, row)| {
                row.label()
                    .map(|label| (*id, (label, row.workspace.as_str())))
            })
            .collect();
        for viewer in state.viewers.values_mut() {
            viewer.notices.retain(|entry| {
                now.monotonic.duration_since(entry.raised) < WINDOW
                    && match &entry.target {
                        TargetId::Workspace(uid) => admitted(&catalog, uid),
                        _ => {
                            raised.get(&entry.target)
                                == Some(&(entry.notice.label.as_str(), entry.workspace.as_str()))
                        }
                    }
            });
            viewer.observe(&self.epoch, now, &inputs, &state.rows);
        }
    }
}

#[derive(Clone)]
pub(super) struct AttentionService {
    agent: GitTermAgentService,
    hub: Arc<AttentionHub>,
    shared: bool,
}

impl AttentionService {
    pub(super) fn new(agent: GitTermAgentService, hub: Arc<AttentionHub>, shared: bool) -> Self {
        Self { agent, hub, shared }
    }

    async fn access<T: Send>(
        &self,
        request: Request<T>,
    ) -> Result<(Principal, Option<watch::Receiver<DeviceSignal>>, T), Status> {
        if request
            .metadata()
            .get(gitterm_core::remote::metadata::STAGE7_CAPABILITY)
            .map(|value| value.as_bytes())
            != Some(b"v1")
        {
            return Err(Status::failed_precondition(
                "Attention requires gitterm-stage7: v1",
            ));
        }
        if self.shared {
            // This instance is behind the desktop bearer interceptor.
            return Ok((Principal::Shared, None, request.into_inner()));
        }
        let stage4 = self
            .agent
            .stage4()
            .ok_or_else(|| Status::unavailable("local device verification unavailable"))?;
        let (id, signal, body) = super::stage4::relay::watch_device(&stage4, request).await?;
        Ok((Principal::Owner(id), Some(signal), body))
    }
}

async fn revoked(signal: &mut Option<watch::Receiver<DeviceSignal>>) {
    match signal {
        Some(signal) => {
            let _ = signal.changed().await;
        }
        None => std::future::pending().await,
    }
}

#[tonic::async_trait]
impl Attention for AttentionService {
    type WatchStream = super::stage7_stream::Stream<pb::AttentionWatchEvent>;

    async fn watch(
        &self,
        request: Request<pb::AttentionWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let (principal, signal, request) = self.access(request).await?;
        validate_id(&request.viewer_id)?;
        let key = ViewerKey {
            principal,
            id: request.viewer_id.clone(),
        };
        if self.hub.needs_task_seed() {
            if let Some(host) = self.agent.task_host() {
                let hub = self.hub.clone();
                tokio::task::spawn_blocking(move || host.seed_attention(&hub))
                    .await
                    .map_err(|_| Status::internal("Attention task snapshot worker failed"))?;
            }
        }
        let hub = self.hub.clone();
        let watch = tokio::task::spawn_blocking(move || hub.watch(key, request, Time::now()))
            .await
            .map_err(|_| Status::internal("Attention snapshot worker failed"))??;
        Ok(Response::new(watch.into_stream(signal)))
    }

    async fn set_front(
        &self,
        request: Request<pb::AttentionSetFrontRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        let (principal, signal, request) = self.access(request).await?;
        validate_id(&request.viewer_id)?;
        let front = Front {
            workspace: request.workspace_uid,
            session: request.session_uid,
            task: request.task_id,
        };
        let key = ViewerKey {
            principal,
            id: request.viewer_id,
        };
        let hub = self.hub.clone();
        let host = self.agent.task_host();
        tokio::task::spawn_blocking(move || {
            if signal
                .as_ref()
                .is_some_and(|signal| signal.has_changed().unwrap_or(true))
            {
                return Err(Status::permission_denied("Attention device was revoked"));
            }
            if let Some(host) = host {
                host.set_attention_front(&hub, key, request.request_id, front)?;
            } else if hub.set_front(key, request.request_id, front)?.is_some() {
                return Err(Status::unavailable("Attention task owner is unavailable"));
            }
            Ok(Response::new(pb::AttentionReceipt {}))
        })
        .await
        .map_err(|_| Status::internal("Attention SetFront worker failed"))?
    }

    async fn set_notify(
        &self,
        request: Request<pb::AttentionSetNotifyRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        let (principal, _, request) = self.access(request).await?;
        let key = ViewerKey {
            principal,
            id: request.viewer_id,
        };
        self.hub
            .mutate_viewer(key, Mutation::Notify, request.request_id, |viewer| {
                viewer.set_notify(request.enabled)
            })
    }

    async fn visit(
        &self,
        request: Request<pb::AttentionVisitRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        let (principal, _, request) = self.access(request).await?;
        validate_id(&request.session_uid)?;
        validate_id(&request.request_id)?;
        self.hub.visit(principal, request, Time::now())?;
        Ok(Response::new(pb::AttentionReceipt {}))
    }

    async fn ack(
        &self,
        request: Request<pb::AttentionAckRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        let (principal, _, request) = self.access(request).await?;
        if request.notice_ids.len() > QUEUE {
            return Err(Status::invalid_argument("too many Attention notice IDs"));
        }
        let ids: HashSet<_> = request.notice_ids.into_iter().collect();
        for id in &ids {
            validate_id(id)?;
        }
        let key = ViewerKey {
            principal,
            id: request.viewer_id,
        };
        self.hub
            .mutate_viewer(key, Mutation::Ack, request.request_id, |viewer| {
                viewer
                    .notices
                    .retain(|entry| !ids.contains(&entry.notice.notice_id));
                false
            })
    }
}

fn active_viewer<'a>(state: &'a mut State, key: &ViewerKey) -> Result<&'a mut Viewer, Status> {
    state
        .viewers
        .get_mut(key)
        .filter(|viewer| viewer.connection.is_some())
        .ok_or_else(|| Status::failed_precondition("Attention Watch is required"))
}

impl AttentionHub {
    fn mutate_viewer(
        &self,
        key: ViewerKey,
        mutation: Mutation,
        id: String,
        apply: impl FnOnce(&mut Viewer) -> bool,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        validate_id(&key.id)?;
        validate_id(&id)?;
        let mut state = self.state.lock().unwrap();
        if !state.received(&key.principal, mutation, &id) {
            if apply(active_viewer(&mut state, &key)?) {
                let State { rows, viewers, .. } = &mut *state;
                if let Ok(catalog) = self.catalog() {
                    let inputs = State::inputs(rows, &catalog);
                    viewers
                        .get_mut(&key)
                        .unwrap()
                        .observe(&self.epoch, Time::now(), &inputs, rows);
                }
            }
            state.record(key.principal, mutation, id);
        }
        Ok(Response::new(pb::AttentionReceipt {}))
    }

    pub(super) fn set_front(
        &self,
        key: ViewerKey,
        id: String,
        mut front: Front,
    ) -> Result<Option<FrontAcknowledgement>, Status> {
        let mut state = self.state.lock().unwrap();
        if state.received(&key.principal, Mutation::Front, &id) {
            return Ok(None);
        }
        active_viewer(&mut state, &key)?;
        let mut validate = || {
            for id in std::iter::once(&id)
                .chain(&front.workspace)
                .chain(&front.session)
                .chain(&front.task)
            {
                validate_id(id)?;
            }
            let catalog = self.catalog()?;
            let mapped_task = front
                .task
                .as_ref()
                .and_then(|task| state.task_workspaces.get(task));
            if front.workspace.is_none() {
                front.workspace = front
                    .session
                    .as_ref()
                    .and_then(|session| {
                        state
                            .rows
                            .get(&TargetId::Session(session.clone()))
                            .map(|row| row.workspace.clone())
                            .or_else(|| {
                                sources::workspace_for_session(&catalog, session).map(str::to_owned)
                            })
                    })
                    .or_else(|| mapped_task.cloned());
            }
            let workspace = front.workspace.as_deref();
            if mapped_task.map(String::as_str) != workspace || mapped_task.is_none() {
                front.task = None;
            }
            if workspace.is_some_and(|uid| !admitted(&catalog, uid))
                || front.session.as_ref().is_some_and(|session| {
                    state
                        .rows
                        .get(&TargetId::Session(session.clone()))
                        .is_none_or(|row| Some(row.workspace.as_str()) != workspace)
                        && !sources::catalog_session(&catalog, workspace, session)
                        && !state.workers.get(session).is_some_and(|worker| {
                            worker.belongs_to(workspace, front.task.as_deref())
                        })
                })
            {
                return Err(Status::permission_denied(
                    "Attention focus is outside the host catalog",
                ));
            }
            Ok(())
        };
        if let Err(error) = validate() {
            let viewer = active_viewer(&mut state, &key)?;
            viewer.front = Front::default();
            viewer.task_ack_pending = None;
            return Err(error);
        }
        let viewer = active_viewer(&mut state, &key)?;
        if viewer.front.task != front.task {
            viewer.task_ack_pending = front.task.as_ref().map(|_| Uuid::new_v4());
        }
        let task = front.task.clone();
        viewer.front = front;
        if let Some((task, pending)) = task.zip(viewer.task_ack_pending) {
            state.pending_front_edges.insert(pending);
            return Ok(Some(FrontAcknowledgement {
                key,
                id,
                task,
                pending,
            }));
        }
        state.record(key.principal, Mutation::Front, id);
        Ok(None)
    }

    // The executor serializes store writes. A later selection can leave this
    // task while the executor is busy, but the earlier visit still counts.
    pub(super) fn acknowledge_front(
        &self,
        ack: FrontAcknowledgement,
        acknowledge: impl FnOnce(&str) -> Result<(), Status>,
    ) -> Result<(), Status> {
        let current = |state: &State| {
            state
                .viewers
                .get(&ack.key)
                .and_then(|viewer| viewer.task_ack_pending)
                == Some(ack.pending)
        };
        let needs_ack = {
            let state = self.state.lock().unwrap();
            state.pending_front_edges.contains(&ack.pending) || current(&state)
        };
        if needs_ack {
            if let Err(error) = acknowledge(&ack.task) {
                self.state
                    .lock()
                    .unwrap()
                    .pending_front_edges
                    .remove(&ack.pending);
                return Err(error);
            }
        }
        let mut state = self.state.lock().unwrap();
        state.pending_front_edges.remove(&ack.pending);
        if current(&state) {
            state.viewers.get_mut(&ack.key).unwrap().task_ack_pending = None;
        }
        if !state.received(&ack.key.principal, Mutation::Front, &ack.id) {
            state.record(ack.key.principal, Mutation::Front, ack.id);
        }
        Ok(())
    }
}

pub(super) struct FrontAcknowledgement {
    key: ViewerKey,
    id: String,
    task: String,
    pending: Uuid,
}

#[cfg(test)]
impl AttentionHub {
    pub(super) fn test_session(&self, id: &str) -> Option<pb::SessionAttention> {
        self.state
            .lock()
            .unwrap()
            .rows
            .get(&TargetId::Session(id.into()))
            .map(|row| row.wire(id))
    }

    pub(super) fn test_bind_worker(&self, id: &str, workspace: &str) {
        self.state
            .lock()
            .unwrap()
            .workers
            .insert(id.into(), sources::Worker::fixture(workspace));
    }
}
