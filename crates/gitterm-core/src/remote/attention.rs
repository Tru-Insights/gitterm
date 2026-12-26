//! One Attention subscription per open host, independent of the visible views.
//!
//! `Host::new` binds a local or relayed backend to this device and host identity.
//! `Host::watch` starts the subscription and returns its ordered updates. Keep
//! the `Watch` until the host's last workspace closes. The worker holds its
//! cursor through reconnects and ends permanently if the viewer is replaced.
//! Apply snapshots, deltas and removals with `Rows::apply`, then use `Rows::get`
//! or `Rows::iter` to read the current host rows, including the last rows while
//! disconnected. Only the session IDs returned by `apply` changed.
//! `Watch::set_front` and `Watch::set_notify` report this desktop's focus and
//! mute. `Watch::ack` acknowledges a notice after the platform accepted it.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    time::{Duration, Instant},
};

use tokio::sync::{mpsc, oneshot, watch};
use tonic::{transport::Channel, Code, Request, Status};

use super::{
    client::RemoteAgentBackend,
    protocol::v6::{self as pb, attention_client::AttentionClient, attention_watch_event::Event},
};

#[derive(Clone)]
pub struct Host {
    backend: RemoteAgentBackend,
    viewer_id: String,
}

#[allow(clippy::result_large_err)] // Preserve the generated gRPC status across transport calls.
impl Host {
    pub fn new(backend: RemoteAgentBackend, device_id: &str, host_id: &str) -> Self {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        for id in [device_id, host_id] {
            digest.update(&(id.len() as u64).to_be_bytes());
            digest.update(id.as_bytes());
        }
        let viewer_id = digest
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self { backend, viewer_id }
    }

    pub fn watch(
        self,
        executor: &tokio::runtime::Handle,
        notify: bool,
    ) -> (Watch, mpsc::Receiver<Update>) {
        let (tx, rx) = mpsc::channel(32);
        let (view, current) = watch::channel(View {
            notify,
            front: Front::default(),
        });
        let (ack, acknowledgements) = mpsc::unbounded_channel();
        let (capability, capability_changes) = watch::channel(());
        let worker = executor
            .spawn(self.run(tx, current, acknowledgements, capability_changes))
            .abort_handle();
        (
            Watch {
                worker,
                view,
                ack,
                capability,
            },
            rx,
        )
    }

    async fn run(
        self,
        tx: mpsc::Sender<Update>,
        mut view: watch::Receiver<View>,
        mut acknowledgements: mpsc::UnboundedReceiver<String>,
        mut capability: watch::Receiver<()>,
    ) {
        let mut cursor = None;
        let minimum = Duration::from_secs(1);
        let mut retry = minimum;
        let mut pending_acks = VecDeque::new();
        let mut unavailable = None;
        loop {
            capability.borrow_and_update();
            let mut retry_clean_end = false;
            let end = self
                .serve(
                    &mut cursor,
                    &tx,
                    &mut view,
                    (&mut acknowledgements, &mut pending_acks),
                    &mut unavailable,
                    &mut retry_clean_end,
                )
                .await;

            let error = match end {
                // Scope resets end a live stream without an error on earlier agents.
                Ok(()) if retry_clean_end => continue,
                Ok(()) => Status::unavailable("Attention stream ended"),
                Err(error)
                    if error.code() == Code::Aborted && error.message() == "scope changed" =>
                {
                    continue;
                }
                Err(error) => error,
            };
            if error.code() == Code::Aborted && error.message() == "viewer replaced" {
                return;
            }
            let missing = error.code() == Code::Unimplemented;
            let detail = if missing {
                "Update agent"
            } else {
                "Agent unavailable"
            };
            if unavailable != Some(detail) {
                if unavailable.is_none() {
                    retry = minimum;
                }
                unavailable = Some(detail);
                if tx.send(Update::Unavailable(detail)).await.is_err() {
                    return;
                }
            }
            if missing {
                // The host feed or local handshake will wake us after an upgrade.
                tokio::select! {
                    _ = tx.closed() => return,
                    result = capability.changed() => if result.is_err() { return; },
                }
                continue;
            }
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(retry) => (),
            }
            retry = (retry * 2).min(Duration::from_secs(30));
        }
    }

    async fn serve(
        &self,
        cursor: &mut Option<pb::AttentionCursor>,
        tx: &mpsc::Sender<Update>,
        view: &mut watch::Receiver<View>,
        (acks, pending_acks): (&mut mpsc::UnboundedReceiver<String>, &mut VecDeque<String>),
        unavailable: &mut Option<&'static str>,
        retry_clean_end: &mut bool,
    ) -> Result<(), Status> {
        let notify = view.borrow().notify;
        let request = self.request(pb::AttentionWatchRequest {
            viewer_id: self.viewer_id.clone(),
            notify,
            from: cursor.clone(),
        })?;
        let channel: Channel = self
            .backend
            .stream_channel(None)
            .await
            .map_err(unavailable_status)?;
        let mut client = AttentionClient::new(channel);
        let mut stream = client.watch(request).await?.into_inner();
        let (live, ready) = oneshot::channel();
        let (progress, mut events) = watch::channel(());
        let read = async {
            let mut live = Some(live);
            while let Some(frame) = stream.message().await? {
                let Some((next, event)) = attention_payload(frame, cursor)? else {
                    continue;
                };
                let snapshot = matches!(event, Event::Snapshot(_));
                tx.send(Update::Event(event))
                    .await
                    .map_err(|_| Status::cancelled("Attention client closed"))?;
                *cursor = Some(next);
                if snapshot {
                    *unavailable = None;
                    *retry_clean_end = true;
                    if let Some(live) = live.take() {
                        _ = live.send(());
                    }
                }
                progress.send_replace(());
            }
            Ok(())
        };
        let controls = async {
            if ready.await.is_err() {
                return;
            }
            let mut applied = AppliedView {
                notify,
                front: None,
                visit: None,
            };
            loop {
                events.borrow_and_update();
                let next = view.borrow_and_update().clone();
                self.apply_view(&mut client, &mut applied, next).await;
                for _ in 0..pending_acks.len() {
                    let id = pending_acks.front().unwrap().clone();
                    if self.acknowledge(&mut client, id).await.is_err() {
                        break;
                    }
                    pending_acks.pop_front();
                }
                tokio::select! {
                    result = view.changed() => if result.is_err() { break; },
                    result = events.changed() => if result.is_err() { break; },
                    ack = acks.recv() => match ack {
                        Some(id) => pending_acks.push_back(id),
                        None => break,
                    }
                }
            }
        };
        // A task acknowledgement can wait for the executor. Keep draining the
        // stream in parallel so it cannot delay an unrelated notice.
        tokio::select! {
            biased;
            result = read => result,
            _ = controls => Err(Status::cancelled("Attention client closed")),
        }
    }

    fn request<T>(&self, body: T) -> Result<Request<T>, Status> {
        let mut request = Request::new(body);
        self.backend
            .authorize_stage7(&mut request)
            .map_err(unavailable_status)?;
        Ok(request)
    }

    async fn apply_view(
        &self,
        client: &mut AttentionClient<Channel>,
        applied: &mut AppliedView,
        next: View,
    ) {
        if let Some(Ok(mut request)) = (applied.notify != next.notify).then(|| {
            self.request(pb::AttentionSetNotifyRequest {
                viewer_id: self.viewer_id.clone(),
                enabled: next.notify,
                request_id: request_id(),
            })
        }) {
            request.set_timeout(CONTROL_TIMEOUT);
            if control(client.set_notify(request)).await {
                applied.notify = next.notify;
            }
        }
        if let Some(Ok(mut request)) = (applied.front.as_ref() != Some(&next.front)).then(|| {
            self.request(pb::AttentionSetFrontRequest {
                viewer_id: self.viewer_id.clone(),
                request_id: request_id(),
                workspace_uid: next.front.workspace_uid.clone(),
                session_uid: next.front.session_uid.clone(),
                task_id: next.front.task_id.clone(),
            })
        }) {
            request.set_timeout(CONTROL_TIMEOUT);
            if control(client.set_front(request)).await {
                if applied
                    .front
                    .as_ref()
                    .and_then(|front| front.session_uid.as_ref())
                    != next.front.session_uid.as_ref()
                {
                    applied.visit = next.front.session_uid.clone();
                }
                applied.front = Some(next.front);
            } else {
                applied.front = None;
                applied.visit = None;
            }
        }
        if let Some(Ok(mut request)) = applied.visit.as_ref().map(|id| {
            self.request(pb::AttentionVisitRequest {
                request_id: request_id(),
                session_uid: id.clone(),
            })
        }) {
            request.set_timeout(CONTROL_TIMEOUT);
            if control(client.visit(request)).await {
                applied.visit = None;
            }
        }
    }

    async fn acknowledge(
        &self,
        client: &mut AttentionClient<Channel>,
        id: String,
    ) -> Result<(), Status> {
        let mut request = self.request(pb::AttentionAckRequest {
            request_id: id.clone(),
            viewer_id: self.viewer_id.clone(),
            notice_ids: vec![id],
        })?;
        request.set_timeout(CONTROL_TIMEOUT);
        if control(client.ack(request)).await {
            Ok(())
        } else {
            Err(Status::unavailable("Attention acknowledgement failed"))
        }
    }
}

#[allow(clippy::result_large_err)] // Preserve the gRPC stream error.
fn attention_payload(
    frame: pb::AttentionWatchEvent,
    cursor: &mut Option<pb::AttentionCursor>,
) -> Result<Option<(pb::AttentionCursor, Event)>, Status> {
    let next = frame
        .cursor
        .ok_or_else(|| Status::data_loss("Attention event is missing its cursor"))?;
    if let Some(event) = frame.event {
        Ok(Some((next, event)))
    } else {
        // Protobuf skips oneof variants this client predates.
        *cursor = Some(next);
        Ok(None)
    }
}

fn request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Front {
    pub workspace_uid: Option<String>,
    pub session_uid: Option<String>,
    pub task_id: Option<String>,
}

#[derive(Clone)]
struct View {
    notify: bool,
    front: Front,
}

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);

async fn control<T>(rpc: impl Future<Output = Result<T, Status>>) -> bool {
    tokio::time::timeout(CONTROL_TIMEOUT, rpc)
        .await
        .is_ok_and(|result| result.is_ok())
}

struct AppliedView {
    notify: bool,
    front: Option<Front>,
    visit: Option<String>,
}

fn unavailable_status(error: super::client::RemoteAgentClientError) -> Status {
    Status::unavailable(error.to_string())
}

pub struct Watch {
    worker: tokio::task::AbortHandle,
    view: watch::Sender<View>,
    ack: mpsc::UnboundedSender<String>,
    capability: watch::Sender<()>,
}

impl Watch {
    pub fn set_front(&self, front: Front) {
        self.view.send_if_modified(|view| {
            if view.front == front {
                return false;
            }
            view.front = front;
            true
        });
    }

    pub fn set_notify(&self, notify: bool) {
        self.view.send_if_modified(|view| {
            if view.notify == notify {
                return false;
            }
            view.notify = notify;
            true
        });
    }

    /// Retry unapplied controls after a catalog change.
    pub fn catalog_changed(&self) {
        self.view.send_modify(|_| {});
    }

    /// Wake a subscription suspended by a missing Watch capability.
    pub fn host_changed(&self) {
        self.capability.send_replace(());
    }

    pub fn ack(&self, notice_id: String) {
        _ = self.ack.send(notice_id);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

pub enum Update {
    Event(Event),
    Unavailable(&'static str),
}

/// Attention owns running, reason, pending and waiting age. A removed row
/// means Attention no longer reports it. Use the owning host's catalog (and
/// its closed-tab metadata) to tell a closed tab from one with no row yet.
#[derive(Default)]
pub struct Rows(HashMap<String, Row>);

struct Row {
    data: pb::SessionAttention,
    received: Instant,
}

pub struct RowChange {
    pub session_uid: String,
    pub previous: Option<pb::SessionAttention>,
}

impl Rows {
    pub fn apply(&mut self, event: Event) -> Vec<RowChange> {
        let received = Instant::now();
        match event {
            Event::Snapshot(snapshot) => {
                let mut previous = std::mem::take(&mut self.0);
                let mut changes = Vec::new();
                for data in snapshot.sessions {
                    let id = data.session_uid.clone();
                    let old = previous.remove(&id);
                    let (row, change) = Self::replace(old, data, received);
                    self.0.insert(id, row);
                    changes.extend(change);
                }
                changes.extend(previous.into_iter().map(|(session_uid, row)| RowChange {
                    session_uid,
                    previous: Some(row.data),
                }));
                changes
            }
            Event::Session(data) => {
                use std::collections::hash_map::Entry;
                match self.0.entry(data.session_uid.clone()) {
                    Entry::Occupied(mut entry) if Self::same(&entry.get().data, &data) => {
                        if entry.get().data.age_ms == 0 && data.age_ms != 0 {
                            entry.insert(Row { data, received });
                        }
                        Vec::new()
                    }
                    Entry::Occupied(mut entry) => {
                        let session_uid = entry.key().clone();
                        let previous = entry.insert(Row { data, received });
                        vec![RowChange {
                            session_uid,
                            previous: Some(previous.data),
                        }]
                    }
                    Entry::Vacant(entry) => {
                        let session_uid = entry.key().clone();
                        entry.insert(Row { data, received });
                        vec![RowChange {
                            session_uid,
                            previous: None,
                        }]
                    }
                }
            }
            Event::RemovedSessionUid(session_uid) => self
                .0
                .remove(&session_uid)
                .map(|row| RowChange {
                    session_uid,
                    previous: Some(row.data),
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    fn replace(
        old: Option<Row>,
        data: pb::SessionAttention,
        received: Instant,
    ) -> (Row, Option<RowChange>) {
        match old {
            Some(old) if Self::same(&old.data, &data) => {
                if old.age() >= Duration::from_millis(data.age_ms) {
                    (old, None)
                } else {
                    (Row { data, received }, None)
                }
            }
            old => {
                let change = RowChange {
                    session_uid: data.session_uid.clone(),
                    previous: old.map(|row| row.data),
                };
                (Row { data, received }, Some(change))
            }
        }
    }

    fn same(left: &pb::SessionAttention, right: &pb::SessionAttention) -> bool {
        left.since == right.since
            && left.session_uid == right.session_uid
            && left.workspace_uid == right.workspace_uid
            && left.reason == right.reason
            && left.delegation_kind == right.delegation_kind
            && left.pending == right.pending
            && left.running == right.running
    }

    pub fn get(&self, session_uid: &str) -> Option<&pb::SessionAttention> {
        Some(&self.0.get(session_uid)?.data)
    }

    pub fn waiting(&self, session_uid: &str) -> Duration {
        self.0.get(session_uid).map_or(Duration::ZERO, Row::age)
    }

    pub fn iter(&self) -> impl Iterator<Item = &pb::SessionAttention> {
        self.0.values().map(|row| &row.data)
    }
}

impl Row {
    fn age(&self) -> Duration {
        if self.data.since == 0 {
            return Duration::ZERO;
        }
        Duration::from_millis(self.data.age_ms).saturating_add(self.received.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_attention_event_advances_cursor() {
        use prost::Message;

        let next = pb::AttentionCursor {
            seq: 42,
            ..Default::default()
        };
        let mut wire = pb::AttentionWatchEvent {
            cursor: Some(next.clone()),
            event: None,
        }
        .encode_to_vec();
        wire.extend_from_slice(&[0x7a, 0x01, b'x']);
        let unknown = pb::AttentionWatchEvent::decode(wire.as_slice()).unwrap();
        let mut cursor = None;
        assert!(attention_payload(unknown, &mut cursor).unwrap().is_none());
        assert_eq!(cursor, Some(next));
    }

    #[test]
    fn attention_rows_report_only_the_sessions_that_changed() {
        let mut rows = Rows::default();
        let ids = |changes: Vec<RowChange>| {
            changes
                .into_iter()
                .map(|change| change.session_uid)
                .collect::<Vec<_>>()
        };
        let row = pb::SessionAttention {
            session_uid: "one".into(),
            ..Default::default()
        };
        assert_eq!(ids(rows.apply(Event::Session(row.clone()))), ["one"]);
        assert!(rows.apply(Event::Session(row.clone())).is_empty());
        let other = pb::SessionAttention {
            session_uid: "two".into(),
            running: true,
            ..Default::default()
        };
        let snapshot = Event::Snapshot(pb::AttentionSnapshot {
            sessions: vec![row.clone(), other],
            reset: true,
            ..Default::default()
        });
        assert_eq!(ids(rows.apply(snapshot)), ["two"]);
        assert_eq!(rows.get("one"), Some(&row));
        assert_eq!(rows.iter().count(), 2);
        assert_eq!(
            ids(rows.apply(Event::RemovedSessionUid("one".into()))),
            ["one"]
        );
        assert!(rows.get("one").is_none());
        assert_eq!(
            ids(rows.apply(Event::Snapshot(pb::AttentionSnapshot::default()))),
            ["two"]
        );
    }
}
