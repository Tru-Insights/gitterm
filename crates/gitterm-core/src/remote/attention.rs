//! One Attention subscription per open host, independent of the visible views.
//!
//! `Host::new` binds a local or relayed backend to this device and host identity.
//! `Host::watch` starts the subscription and returns its ordered updates. Keep
//! the `Watch` until the host's last workspace closes. The worker holds its
//! cursor through reconnects and ends permanently if the viewer is replaced.
//! Apply snapshots, deltas and removals with `Rows::apply`, then use `Rows::get`
//! or `Rows::iter` to read the current host rows, including the last rows while
//! disconnected. Only the session IDs returned by `apply` changed.

use std::{collections::HashMap, time::Duration};

use tokio::sync::mpsc;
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
        let worker = executor.spawn(self.run(notify, tx)).abort_handle();
        (Watch { worker }, rx)
    }

    async fn run(self, notify: bool, tx: mpsc::Sender<Update>) {
        let mut cursor = None;
        let mut previous_error = None;
        let minimum = Duration::from_secs(1);
        let mut retry = minimum;
        loop {
            let error = self
                .serve(notify, &mut cursor, &tx, &mut previous_error, &mut retry)
                .await;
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
        notify: bool,
        cursor: &mut Option<pb::AttentionCursor>,
        tx: &mpsc::Sender<Update>,
        previous_error: &mut Option<String>,
        retry: &mut Duration,
    ) -> Status {
        let result: Result<(), Status> = async {
            let mut request = Request::new(pb::AttentionWatchRequest {
                viewer_id: self.viewer_id.clone(),
                notify,
                from: cursor.clone(),
            });
            self.backend
                .authorize_stage7(&mut request)
                .map_err(unavailable)?;
            let channel: Channel = self
                .backend
                .stream_channel(None)
                .await
                .map_err(unavailable)?;
            let mut stream = AttentionClient::new(channel)
                .watch(request)
                .await?
                .into_inner();
            while let Some(frame) = stream.message().await? {
                let (Some(next), Some(event)) = (frame.cursor, frame.event) else {
                    return Err(Status::data_loss(
                        "Attention event is missing its cursor or payload",
                    ));
                };
                if tx.send(Update::Event(event)).await.is_err() {
                    return Err(Status::cancelled("Attention client closed"));
                }
                *cursor = Some(next);
                *previous_error = None;
                *retry = Duration::from_secs(1);
            }
            Err(Status::unavailable("Attention stream ended"))
        }
        .await;
        result.unwrap_err()
    }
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
