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

use std::{collections::HashMap, time::Duration};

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
        let worker = executor
            .spawn(self.run(tx, current, acknowledgements))
            .abort_handle();
        (Watch { worker, view, ack }, rx)
    }

    async fn run(
        self,
        tx: mpsc::Sender<Update>,
        mut view: watch::Receiver<View>,
        mut acknowledgements: mpsc::UnboundedReceiver<String>,
    ) {
        let mut cursor = None;
        let mut previous_error = None;
        let minimum = Duration::from_secs(1);
        let mut retry = minimum;
        let mut pending_ack = None;
        loop {
            let result = self
                .serve(
                    &mut cursor,
                    &tx,
                    &mut view,
                    (&mut acknowledgements, &mut pending_ack),
                    &mut previous_error,
                )
                .await;
            let error = result.unwrap_err();
            if previous_error.is_none() {
                retry = minimum;
            }
            let terminal = stops_reconnecting(&error);
            let detail = match error.code() {
                Code::Unimplemented => "Update agent".into(),
                _ => error.message().to_owned(),
            };
            if previous_error.as_ref() != Some(&detail) {
                previous_error = Some(detail.clone());
                if tx.send(Update::Unavailable(detail)).await.is_err() {
                    return;
                }
            }
            if terminal {
                return;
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
        (acks, pending_ack): (&mut mpsc::UnboundedReceiver<String>, &mut Option<String>),
        previous_error: &mut Option<String>,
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
            .map_err(unavailable)?;
        let mut client = AttentionClient::new(channel);
        let mut stream = client.watch(request).await?.into_inner();
        let (live, ready) = oneshot::channel();
        let read = async {
            let mut live = Some(live);
            loop {
                let frame = stream
                    .message()
                    .await?
                    .ok_or_else(|| Status::unavailable("Attention stream ended"))?;
                let (Some(next), Some(event)) = (frame.cursor, frame.event) else {
                    return Err(Status::data_loss(
                        "Attention event is missing its cursor or payload",
                    ));
                };
                let snapshot = matches!(event, Event::Snapshot(_));
                tx.send(Update::Event(event))
                    .await
                    .map_err(|_| Status::cancelled("Attention client closed"))?;
                *cursor = Some(next);
                *previous_error = None;
                if snapshot {
                    if let Some(live) = live.take() {
                        _ = live.send(());
                    }
                }
            }
        };
        let controls = async {
            ready
                .await
                .map_err(|_| Status::unavailable("Attention stream ended before its snapshot"))?;
            let mut applied = View {
                notify,
                front: Front::default(),
            };
            let next = view.borrow_and_update().clone();
            self.apply_view(&mut client, &mut applied, next).await?;
            if let Some(id) = pending_ack.as_ref() {
                self.acknowledge(&mut client, id.clone()).await?;
                *pending_ack = None;
            }
            loop {
                tokio::select! {
                    changed = view.changed() => {
                        changed.map_err(|_| Status::cancelled("Attention client closed"))?;
                        let next = view.borrow_and_update().clone();
                        self.apply_view(&mut client, &mut applied, next).await?;
                    }
                    ack = acks.recv() => {
                        let id = ack.ok_or_else(|| Status::cancelled("Attention client closed"))?;
                        *pending_ack = Some(id.clone());
                        self.acknowledge(&mut client, id).await?;
                        *pending_ack = None;
                    }
                }
            }
        };
        // A task acknowledgement can wait for the executor. Keep draining the
        // stream in parallel so it cannot delay an unrelated notice.
        tokio::select! {
            biased;
            result = read => result,
            result = controls => result,
        }
    }

    fn request<T>(&self, body: T) -> Result<Request<T>, Status> {
        let mut request = Request::new(body);
        self.backend
            .authorize_stage7(&mut request)
            .map_err(unavailable)?;
        Ok(request)
    }

    async fn apply_view(
        &self,
        client: &mut AttentionClient<Channel>,
        applied: &mut View,
        next: View,
    ) -> Result<(), Status> {
        if applied.notify != next.notify {
            let mut request = self.request(pb::AttentionSetNotifyRequest {
                viewer_id: self.viewer_id.clone(),
                enabled: next.notify,
                request_id: request_id(),
            })?;
            request.set_timeout(Duration::from_secs(3));
            client.set_notify(request).await?;
            applied.notify = next.notify;
        }
        if applied.front != next.front {
            let mut request = self.request(pb::AttentionSetFrontRequest {
                viewer_id: self.viewer_id.clone(),
                request_id: request_id(),
                workspace_uid: next.front.workspace_uid.clone(),
                session_uid: next.front.session_uid.clone(),
                task_id: next.front.task_id.clone(),
            })?;
            request.set_timeout(Duration::from_secs(3));
            match client.set_front(request).await {
                Ok(_) => {
                    if let Some(id) = next
                        .front
                        .session_uid
                        .as_ref()
                        .filter(|_| applied.front.session_uid != next.front.session_uid)
                    {
                        let mut request = self.request(pb::AttentionVisitRequest {
                            request_id: request_id(),
                            session_uid: id.clone(),
                        })?;
                        request.set_timeout(Duration::from_secs(3));
                        match client.visit(request).await {
                            Err(error)
                                if !matches!(
                                    error.code(),
                                    Code::Unimplemented | Code::PermissionDenied | Code::NotFound
                                ) =>
                            {
                                return Err(error)
                            }
                            _ => (),
                        }
                    }
                    applied.front = next.front;
                }
                // A selected tab can close on the host before its catalog delta arrives.
                Err(error) if matches!(error.code(), Code::PermissionDenied | Code::NotFound) => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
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
        request.set_timeout(Duration::from_secs(3));
        client.ack(request).await.map(|_| ())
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

fn unavailable(error: super::client::RemoteAgentClientError) -> Status {
    Status::unavailable(error.to_string())
}

fn stops_reconnecting(error: &Status) -> bool {
    matches!(error.code(), Code::Unimplemented | Code::InvalidArgument)
        || (error.code() == Code::Aborted && error.message() == "viewer replaced")
}

pub struct Watch {
    worker: tokio::task::AbortHandle,
    view: watch::Sender<View>,
    ack: mpsc::UnboundedSender<String>,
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
    Unavailable(String),
}

#[derive(Default)]
pub struct Rows(HashMap<String, pb::SessionAttention>);

impl Rows {
    pub fn apply(&mut self, event: Event) -> Vec<String> {
        match event {
            Event::Snapshot(snapshot) => {
                let previous = std::mem::take(&mut self.0);
                self.0.extend(
                    snapshot
                        .sessions
                        .into_iter()
                        .map(|row| (row.session_uid.clone(), row)),
                );
                previous
                    .keys()
                    .filter(|id| !self.0.contains_key(*id))
                    .chain(
                        self.0
                            .iter()
                            .filter_map(|(id, row)| (previous.get(id) != Some(row)).then_some(id)),
                    )
                    .cloned()
                    .collect()
            }
            Event::Session(row) if self.0.get(&row.session_uid) != Some(&row) => {
                let id = row.session_uid.clone();
                self.0.insert(id.clone(), row);
                vec![id]
            }
            Event::RemovedSessionUid(id) if self.0.remove(&id).is_some() => vec![id],
            _ => Vec::new(),
        }
    }

    pub fn get(&self, session_uid: &str) -> Option<&pb::SessionAttention> {
        self.0.get(session_uid)
    }

    pub fn iter(&self) -> impl Iterator<Item = &pb::SessionAttention> {
        self.0.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_rows_report_only_the_sessions_that_changed() {
        let mut rows = Rows::default();
        let row = pb::SessionAttention {
            session_uid: "one".into(),
            ..Default::default()
        };
        assert_eq!(rows.apply(Event::Session(row.clone())), ["one"]);
        assert!(rows.apply(Event::Session(row.clone())).is_empty());
        let other = pb::SessionAttention {
            session_uid: "two".into(),
            running: true,
            ..Default::default()
        };
        let snapshot = Event::Snapshot(pb::AttentionSnapshot {
            sessions: vec![row.clone(), other],
            reset: true,
        });
        assert_eq!(rows.apply(snapshot), ["two"]);
        assert_eq!(rows.get("one"), Some(&row));
        assert_eq!(rows.iter().count(), 2);
        assert_eq!(rows.apply(Event::RemovedSessionUid("one".into())), ["one"]);
        assert!(rows.get("one").is_none());
        assert_eq!(
            rows.apply(Event::Snapshot(pb::AttentionSnapshot::default())),
            ["two"]
        );
    }

    #[test]
    fn attention_viewer_replacement_stops_reconnects() {
        assert!(stops_reconnecting(&Status::aborted("viewer replaced")));
        assert!(!stops_reconnecting(&Status::aborted("scope changed")));
        assert!(!stops_reconnecting(&Status::unavailable("agent down")));
    }
}
