//! Review marks are available to enrolled local devices and, through the
//! existing bearer listener, to peers within that host's catalog grants.
use std::sync::Arc;

use futures_util::{stream, StreamExt};
use tonic::{Request, Response, Status};

use super::{
    relay,
    review_marks::{self, ReviewMarks},
    rpc::{handoff_status, writer_status, EventStream, Stage4Services},
};
use crate::agentd::protocol::v6 as pb;
use crate::agentd::workspace_catalog::CatalogWriter;

#[derive(Clone)]
pub struct ReviewMarksRpc {
    pub services: Arc<Stage4Services>,
    // Only the bearer-authenticated listener constructs this variant.
    pub shared: bool,
}

#[derive(Clone)]
struct CheckoutAccess {
    catalog: CatalogWriter,
    catalog_id: String,
    checkout: String,
    shared: bool,
}

#[allow(clippy::result_large_err)]
impl CheckoutAccess {
    fn resolve(&self) -> Result<String, Status> {
        let catalog = self
            .catalog
            .snapshot()
            .map_err(|_| Status::failed_precondition("the workspace catalog is not active"))?;
        review_marks::resolve(&catalog, &self.catalog_id, &self.checkout, self.shared)
    }
}

#[allow(clippy::result_large_err)]
impl ReviewMarksRpc {
    fn access(&self, catalog_id: String, checkout: String) -> CheckoutAccess {
        CheckoutAccess {
            catalog: self.services.catalog.clone(),
            catalog_id,
            checkout,
            shared: self.shared,
        }
    }

    fn store(&self) -> Result<Arc<ReviewMarks>, Status> {
        self.services
            .host
            .marks()
            .ok_or_else(|| Status::failed_precondition("review marks are not active on this agent"))
    }

    async fn principal<T>(&self, request: &Request<T>) -> Result<String, Status> {
        if self.shared {
            Ok("shared-bearer".into())
        } else {
            let principal = self.services.principal(request).await?;
            Ok(format!("device:{}", principal.device()?.device_id))
        }
    }
}

#[tonic::async_trait]
#[allow(clippy::result_large_err)] // Keep tonic status codes and details through the writer queue.
impl pb::review_marks_server::ReviewMarks for ReviewMarksRpc {
    type WatchStream = EventStream<pb::ReviewMarksEvent>;

    async fn get(
        &self,
        request: Request<pb::ReviewMarksRequest>,
    ) -> Result<Response<pb::ReviewMarksSnapshot>, Status> {
        self.principal(&request).await?;
        let request = request.into_inner();
        let access = self.access(request.catalog_id, request.checkout);
        let store = self.store()?;
        let snapshot = store
            .jobs
            .clone()
            .run(move || store.get(&access.resolve()?).map_err(handoff_status))
            .await
            .map_err(writer_status)??;
        Ok(Response::new(snapshot))
    }

    async fn patch(
        &self,
        request: Request<pb::ReviewMarksPatchRequest>,
    ) -> Result<Response<pb::ReviewMarksReceipt>, Status> {
        let principal = self.principal(&request).await?;
        let request = request.into_inner();
        let access = self.access(request.catalog_id, request.checkout);
        let store = self.store()?;
        let receipt = store
            .jobs
            .clone()
            .run(move || {
                store.patch(
                    &access.resolve()?,
                    &principal,
                    request.request_id,
                    request.changes,
                )
            })
            .await
            .map_err(writer_status)??;
        Ok(Response::new(receipt))
    }

    async fn watch(
        &self,
        request: Request<pb::ReviewMarksRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        use pb::review_marks_event::Event;
        use tokio::sync::broadcast::error::RecvError;
        let (request, revoked) = if self.shared {
            (request.into_inner(), None)
        } else {
            let (_, revoked, request) = relay::watch_device(&self.services, request).await?;
            (request, Some(revoked))
        };
        let access = self.access(request.catalog_id, request.checkout);
        let store = self.store()?;
        let started = store
            .jobs
            .clone()
            .run({
                let (store, access) = (store.clone(), access.clone());
                move || {
                    let checkout = access.resolve()?;
                    store.watch(&checkout).map_err(handoff_status)
                }
            })
            .await
            .map_err(writer_status)??;
        let checkout = started.initial.checkout.clone();
        let initial = started.initial.clone();
        let updates = stream::unfold(
            (started, revoked, store, access, checkout),
            |(mut watch, mut revoked, store, access, checkout)| async move {
                let update = tokio::select! {
                    biased;
                    _ = async {
                        if let Some(revoked) = &mut revoked {
                            let _ = revoked.changed().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => return None,
                    update = watch.updates.recv() => update,
                };
                let result = store
                    .jobs
                    .clone()
                    .run({
                        let (store, access, checkout) =
                            (store.clone(), access.clone(), checkout.clone());
                        move || {
                            if access.resolve()? != checkout {
                                return Err(Status::permission_denied(
                                    "checkout moved; reopen its marks",
                                ));
                            }
                            Ok(match update {
                                Ok(delta) => Some(Event::Delta((*delta).clone())),
                                Err(RecvError::Lagged(_)) => Some(Event::Reset(
                                    store.get(&checkout).map_err(handoff_status)?,
                                )),
                                Err(RecvError::Closed) => None,
                            })
                        }
                    })
                    .await
                    .map_err(writer_status)
                    .and_then(|result| result);
                let event = match result {
                    Ok(Some(event)) => Ok(pb::ReviewMarksEvent { event: Some(event) }),
                    Ok(None) => return None,
                    Err(error) => Err(error),
                };
                Some((event, (watch, revoked, store, access, checkout)))
            },
        );
        // After a reset there can be older queued deltas. Skip those cursors.
        let updates = updates
            .scan(initial.revision, |cursor, event| {
                let keep = event
                    .as_ref()
                    .ok()
                    .and_then(|event| event.event.as_ref())
                    .is_none_or(|event| {
                        let snapshot = match event {
                            Event::Snapshot(snapshot)
                            | Event::Delta(snapshot)
                            | Event::Reset(snapshot) => snapshot,
                        };
                        let keep = matches!(event, Event::Reset(_)) || snapshot.revision > *cursor;
                        *cursor = (*cursor).max(snapshot.revision);
                        keep
                    });
                std::future::ready(Some(keep.then_some(event)))
            })
            .filter_map(std::future::ready);
        Ok(Response::new(Box::pin(
            stream::iter([Ok(pb::ReviewMarksEvent {
                event: Some(Event::Snapshot(initial)),
            })])
            .chain(updates),
        )))
    }
}
