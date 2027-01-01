use gitterm_core::remote::catalog::HostWorkspace;
use tokio::time::{self, MissedTickBehavior};

use super::{
    poll::{self, Feed, Pollers},
    workers::{Selection, WorkerLease, WorkerSample, Workers},
    *,
};
use crate::agentd::workspace_catalog::{Activation, Snapshot};

#[derive(Default)]
pub(super) struct Attention(Pollers<Uuid, (), ()>);

impl Attention {
    pub async fn watch(
        &self,
        workers: &Workers,
        remote: Remote,
        device: String,
        request: pb::AttentionWatchRequest,
    ) -> Result<Stream<pb::AttentionWatchEvent>, Status> {
        let hub = remote.transport.link.attention.clone();
        let lease = self
            .0
            .subscribe(remote.transport.link.generation, (), |feed| {
                let summaries = workers.subscribe(remote.clone(), Selection::All);
                run(feed, remote, summaries)
            });
        let mut ready = lease.feed.samples.subscribe();
        poll::next(&mut ready).await?;
        let stream = hub.remote_watch(device, request)?;
        Ok(Stream::new(futures_util::stream::unfold(
            Some((lease, stream, ready)),
            |state| async move {
                use futures_util::StreamExt;
                let (lease, mut stream, mut ready) = state?;
                tokio::select! {
                    biased;
                    change = ready.changed() => {
                        let status = match change {
                            Ok(()) => ready.borrow_and_update().as_ref().and_then(|sample| sample.as_ref().err()).cloned(),
                            Err(_) => Some(Status::unavailable("remote attention stopped")),
                        };
                        status.map(|status| (Err(status), None))
                    },
                    event = stream.next() => event.map(|event| (event, Some((lease, stream, ready)))),
                }
            },
        )))
    }
}

type ChatResponse = pb::ListClaudeChatsResponse;

async fn run(
    feed: Arc<Feed<(), ()>>,
    remote: Remote,
    summaries: WorkerLease,
) -> Result<(), Status> {
    let mut source = remote.transport.link.native_attention.subscribe();
    if *source.borrow_and_update() {
        return Err(Status::unavailable("Remote Attention source changed"));
    }
    tokio::select! {
        biased;
        _ = source.changed() => Err(Status::unavailable("Remote Attention source changed")),
        result = poll_legacy(feed, remote, summaries) => result,
    }
}

async fn poll_legacy(
    feed: Arc<Feed<(), ()>>,
    remote: Remote,
    summaries: WorkerLease,
) -> Result<(), Status> {
    let mut workers = summaries.feed.samples.subscribe();
    let mut schedule = time::interval(INTERVAL);
    schedule.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut retry = Retry::new(&remote);
    let mut chats: Option<ChatResponse> = None;
    let mut sample: Option<Arc<WorkerSample>> = workers.borrow_and_update().clone().transpose()?;
    loop {
        let mut changed = false;
        tokio::select! {
            biased;
            () = retry.tick(&mut schedule) => {
                match remote.agent().list_claude_chats(remote.request(pb::ListClaudeChatsRequest {})).await {
                    Ok(response) => {
                        retry.reset();
                        remote.verify_if_needed().await;
                        let row = response.into_inner();
                        if Some(&row) != chats.as_ref() {
                            chats = Some(row);
                            changed = true;
                        }
                    }
                    Err(status) => schedule.reset_after(retry.next(&remote, status)?),
                }
            }
            update = workers.changed() => {
                update.map_err(|_| Status::unavailable("remote worker feed stopped"))?;
                sample = Some(poll::next(&mut workers).await?);
                changed = true;
            }
        }
        if changed {
            if let (Some(chats), Some(sample)) = (&chats, &sample) {
                if sample.rows.len() != sample.workspaces.len() {
                    continue;
                }
                let closed = chats.closed_session_uids.iter().cloned().collect();
                let chats = chats.chats.clone();
                let sample = sample.clone();
                let hub = remote.transport.link.attention.clone();
                let catalog_id = remote.transport.link.id().to_owned();
                tokio::task::spawn_blocking(move || {
                    let catalog = scope(catalog_id, sample.workspaces.values());
                    let rows = sample.rows.iter().flat_map(|(uid, rows)| {
                        rows.values().map(|row| (uid.clone(), row.clone()))
                    });
                    hub.remote_observations(Arc::new(catalog), chats, closed, rows);
                })
                .await
                .map_err(|_| Status::internal("remote attention projection stopped"))?;
                feed.publish(());
            }
        }
    }
}

fn scope<'a>(id: String, rows: impl Iterator<Item = &'a HostWorkspace>) -> Snapshot {
    let mut snapshot = Snapshot {
        catalog_id: id,
        revision: 0,
        activation: Activation {
            source: Default::default(),
            source_identity: None,
            backup: None,
            source_file: None,
            replaces: None,
        },
        document: serde_json::Map::from_iter([("workspaces".into(), serde_json::Value::Array(
            rows.map(|row| serde_json::json!({ "workspace_uid": row.workspace_uid, "name": row.name })).collect(),
        ))]),
        row_positions: Default::default(),
        phone_rows: Ok(Arc::from([])),
        listed_chat_owners: Default::default(),
        task_workspaces: Err(crate::agentd::workspace_catalog::CatalogError::Inactive),
    };
    snapshot.index_workspace_rows();
    snapshot
}
