//! Work is served only on the local-owner listener and only to an enrolled
//! device. An interest update belongs to that device's live stream.

use std::sync::Arc;

use futures_util::stream;
use gitterm_core::remote::local_owner::DEVICE_METADATA;
use tonic::{Request, Response, Status};

use super::{
    rpc::{EventStream, Stage4Services},
    work_jobs::{self, WorkJobs},
};
use crate::agentd::protocol::v6 as pb;

pub struct WorkRpc(
    pub Arc<Stage4Services>,
    pub tokio::sync::broadcast::Sender<std::path::PathBuf>,
);

#[allow(clippy::result_large_err)]
fn inactive() -> Status {
    Status::failed_precondition("Work is not active on this agent")
}

#[allow(clippy::result_large_err)]
impl WorkRpc {
    fn work(&self) -> Result<Arc<WorkJobs>, Status> {
        self.0.host.work().ok_or_else(inactive)
    }
}

#[tonic::async_trait]
impl pb::work_server::Work for WorkRpc {
    type WatchStream = EventStream<pb::WorkEvent>;

    async fn watch(
        &self,
        request: Request<pb::WorkWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        self.0.principal(&request).await?.device()?;
        let identity = self.0.identity.clone().ok_or_else(inactive)?;
        let proof = request
            .metadata()
            .get(DEVICE_METADATA)
            .and_then(|proof| proof.to_str().ok())
            .map(str::to_owned);
        let (device, revoked) =
            tokio::task::spawn_blocking(move || identity.watch(proof.as_deref()).map_err(Box::new))
                .await
                .map_err(|error| Status::internal(format!("watch desktop identity: {error}")))?
                .map_err(|status| *status)?;
        let request = request.into_inner();
        let keys = work_jobs::interest(request.interest_keys)?;
        let work = self.work()?;
        let mut watcher = work.watch(device.device_id, keys);
        if let Some(uid) = request.documents_workspace_uid {
            let documents = self
                .0
                .work_task_owner()
                .ok_or_else(|| "Work document owner is unavailable.".to_owned())
                .and_then(|host| {
                    work.documents
                        .watch(uid, self.0.catalog.clone(), host, self.1.subscribe())
                });
            watcher = watcher.with_documents(documents);
        }
        let events = stream::unfold(
            (watcher, revoked),
            |(mut watcher, mut revoked)| async move {
                tokio::select! {
                    biased;
                    _ = revoked.changed() => None,
                    event = watcher.next() => event.map(|event| (Ok(event), (watcher, revoked))),
                }
            },
        );
        Ok(Response::new(Box::pin(events)))
    }

    async fn set_interest(
        &self,
        request: Request<pb::WorkSetInterestRequest>,
    ) -> Result<Response<pb::WorkSetInterestResponse>, Status> {
        let principal = self.0.principal(&request).await?;
        let device = principal.device()?;
        let request = request.into_inner();
        let keys = work_jobs::interest(request.keys)?;
        let work = self.work()?;
        let queued = work.set_interest(&request.stream_id, &device.device_id, keys)?;
        if request.refresh_documents {
            work.refresh_documents(&request.stream_id, &device.device_id);
        }
        let applied = tokio::select! {
            _ = work.stopping.cancelled() => return Err(Status::unavailable("agent is stopping")),
            reply = queued => reply.map_err(|_| Status::not_found("Work stream has closed"))?,
        };
        Ok(Response::new(pb::WorkSetInterestResponse { applied }))
    }
}
