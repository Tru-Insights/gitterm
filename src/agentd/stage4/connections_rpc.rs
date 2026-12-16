use std::sync::Arc;
use std::time::Duration;

use gitterm_core::remote::{client::PROTOCOL_VERSION, metadata};
use tonic::{Request, Response, Status};

use super::connection_credentials::REENTER;
use super::connections::ConnectionsStore;
use super::relay::watch_device;
use super::rpc::{handoff_status, writer_status, EventStream, Stage4Services};
use crate::agentd::protocol::v6 as pb;
use pb::connections_event::Event;

pub struct ConnectionsRpc(pub Arc<Stage4Services>);

#[allow(clippy::result_large_err)]
impl ConnectionsRpc {
    fn store(&self) -> Result<Arc<ConnectionsStore>, Status> {
        self.0
            .host
            .connections()
            .ok_or_else(|| Status::failed_precondition("Connections have not moved"))
    }
}

#[tonic::async_trait]
impl pb::connections_server::Connections for ConnectionsRpc {
    async fn list(
        &self,
        request: Request<pb::ConnectionsListRequest>,
    ) -> Result<Response<pb::ConnectionsSnapshot>, Status> {
        self.0.principal(&request).await?.device()?;
        Ok(Response::new(self.store()?.snapshot()))
    }

    async fn upsert(
        &self,
        request: Request<pb::ConnectionUpsertRequest>,
    ) -> Result<Response<pb::ConnectionReceipt>, Status> {
        let device = self
            .0
            .principal(&request)
            .await?
            .device()?
            .device_id
            .clone();
        let store = self.store()?;
        let request = request.into_inner();
        let receipt = store
            .jobs
            .clone()
            .run(move || store.upsert(&device, request))
            .await
            .map_err(writer_status)?
            .map_err(handoff_status)?;
        Ok(Response::new(receipt))
    }

    async fn test(
        &self,
        request: Request<pb::ConnectionTestRequest>,
    ) -> Result<Response<pb::ConnectionTestResult>, Status> {
        self.0.principal(&request).await?.device()?;
        let id = request.into_inner().id;
        let store = self.store()?;
        let row = store
            .row(&id)
            .ok_or_else(|| Status::not_found("Connection is unavailable"))?;
        let token = row.credential.resolve(store.root()).await;
        let mut result = pb::ConnectionTestResult::default();
        let mut credential_failed = token.is_none();
        if let Some(token) = token {
            let mut request = Request::new(pb::HandshakeRequest {
                client_name: "GitTerm V6 desktop".into(),
                client_version: env!("CARGO_PKG_VERSION").into(),
                protocol_version: PROTOCOL_VERSION,
            });
            if let Ok(mut bearer) = format!("Bearer {token}")
                .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            {
                bearer.set_sensitive(true);
                request
                    .metadata_mut()
                    .insert(metadata::AUTHORIZATION, bearer);
                if let Ok(channel) = self.0.relay.channel(&id, &row.endpoint) {
                    let mut client = pb::git_term_agent_client::GitTermAgentClient::new(channel);
                    match tokio::time::timeout(Duration::from_secs(5), client.handshake(request))
                        .await
                    {
                        Ok(Ok(hello)) => {
                            let hello = hello.into_inner();
                            result.ok = true;
                            result.agent_name = hello.agent_name.replace(&token, "[redacted]");
                            result.agent_version =
                                hello.agent_version.replace(&token, "[redacted]");
                        }
                        Ok(Err(status)) => {
                            credential_failed = status.code() == tonic::Code::Unauthenticated;
                        }
                        Err(_) => {}
                    }
                }
            } else {
                credential_failed = true;
            }
        }
        if !result.ok {
            result.error = if credential_failed {
                REENTER
            } else {
                "Remote agent is unavailable"
            }
            .into();
        }
        let verified = result
            .ok
            .then(|| chrono::Utc::now().timestamp().max(0) as u64);
        store
            .jobs
            .clone()
            .run(move || store.record_test(&id, row.revision, verified, credential_failed))
            .await
            .map_err(writer_status)?
            .map_err(handoff_status)?;
        Ok(Response::new(result))
    }

    type WatchStream = EventStream<pb::ConnectionsEvent>;

    async fn watch(
        &self,
        request: Request<pb::ConnectionsWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let (_, mut revoked, _) = watch_device(&self.0, request).await?;
        let store = self.store()?;
        let mut changes = store.subscribe();
        let first = store.snapshot();
        let (send, receive) = tokio::sync::mpsc::channel(1);
        tokio::spawn(async move {
            let mut seen = first.revision;
            if send
                .send(Ok(pb::ConnectionsEvent {
                    event: Some(Event::Snapshot(first)),
                }))
                .await
                .is_err()
            {
                return;
            }
            loop {
                let next = tokio::select! {
                    _ = revoked.changed() => return,
                    _ = send.closed() => return,
                    change = changes.recv() => change,
                };
                let event = match next {
                    Ok(row) if row.revision <= seen => continue,
                    Ok(row) if row.revision == seen + 1 => {
                        seen = row.revision;
                        Event::Delta(row)
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let snapshot = store.snapshot();
                        seen = snapshot.revision;
                        Event::Reset(snapshot)
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                tokio::select! {
                    _ = revoked.changed() => return,
                    sent = send.send(Ok(pb::ConnectionsEvent { event: Some(event) })) => {
                        if sent.is_err() { return; }
                    }
                }
            }
        });
        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(receive),
        )))
    }
}
