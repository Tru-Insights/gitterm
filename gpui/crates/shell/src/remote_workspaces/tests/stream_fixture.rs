//! Scripted gRPC streams for the shell's production remote-watch clients.
use gitterm_core::remote::{catalog::HostWorkspace, client::AgentWorkspace, protocol::v6 as pb};
use std::{
    net::TcpListener,
    task::{Context, Poll},
};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{
    Request, Response, Status,
    body::BoxBody,
    codec::ProstCodec,
    codegen::{BoxFuture, Service, http},
    server::{Grpc, NamedService, ServerStreamingService},
    transport::Server,
};

pub(super) fn listener() -> TcpListener {
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        if !(8797..=8799).contains(&listener.local_addr().unwrap().port()) {
            listener.set_nonblocking(true).unwrap();
            return listener;
        }
    }
}

pub(super) async fn serve(
    listener: TcpListener,
    host: AgentWorkspace,
    online: watch::Receiver<bool>,
    opened: Option<mpsc::UnboundedSender<&'static str>>,
) {
    let uid = host.workspace_uid.unwrap();
    let catalog = pb::CatalogWatchEvent {
        event: Some(pb::catalog_watch_event::Event::Snapshot(
            pb::CatalogDocument {
                catalog_id: "fixture".into(),
                revision: 1,
                document_json: serde_json::to_vec(
                    &serde_json::json!({"workspaces": [HostWorkspace {
                        workspace_uid: uid.clone(),
                        name: host.name,
                        dir: host.dir,
                        repos: host.repos,
                        color: host.color,
                        state: "open".into(),
                    }]}),
                )
                .unwrap(),
                ..Default::default()
            },
        )),
    };
    let workers = pb::WatchWorkerSummariesEvent {
        snapshot: true,
        rows: vec![pb::WorkerSummaryChange {
            workspace_uid: uid,
            row_id: "fixture-worker".into(),
            row: Some(pb::WorkerSummary {
                title: "Fixture worker".into(),
                parent_session_uid: "idle".into(),
                delegation_status: "completed".into(),
                ..Default::default()
            }),
        }],
        ..Default::default()
    };
    Server::builder()
        .add_service(FixtureStream {
            initial: catalog,
            online: online.clone(),
            opened: opened.clone(),
        })
        .add_service(FixtureStream {
            initial: workers,
            online,
            opened,
        })
        .serve_with_incoming(TcpListenerStream::new(
            tokio::net::TcpListener::from_std(listener).unwrap(),
        ))
        .await
        .unwrap();
}

#[derive(Clone)]
struct FixtureStream<E> {
    initial: E,
    online: watch::Receiver<bool>,
    opened: Option<mpsc::UnboundedSender<&'static str>>,
}

impl NamedService for FixtureStream<pb::CatalogWatchEvent> {
    const NAME: &'static str = pb::workspace_catalog_server::SERVICE_NAME;
}

impl NamedService for FixtureStream<pb::WatchWorkerSummariesEvent> {
    const NAME: &'static str = pb::git_term_agent_server::SERVICE_NAME;
}

impl Service<http::Request<BoxBody>> for FixtureStream<pb::CatalogWatchEvent> {
    type Response = http::Response<BoxBody>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
        let stream = self.clone();
        Box::pin(async move {
            let mut grpc = Grpc::new(ProstCodec::<_, pb::CatalogSnapshotRequest>::default());
            Ok(grpc.server_streaming(stream, request).await)
        })
    }
}

impl Service<http::Request<BoxBody>> for FixtureStream<pb::WatchWorkerSummariesEvent> {
    type Response = http::Response<BoxBody>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
        let stream = self.clone();
        Box::pin(async move {
            let mut grpc = Grpc::new(ProstCodec::<_, pb::WatchWorkerSummariesRequest>::default());
            Ok(grpc.server_streaming(stream, request).await)
        })
    }
}

impl<Q, E: Clone + Send + 'static> ServerStreamingService<Q> for FixtureStream<E>
where
    Self: NamedService,
{
    type Response = E;
    type ResponseStream = ReceiverStream<Result<E, Status>>;
    type Future = std::future::Ready<Result<Response<Self::ResponseStream>, Status>>;

    fn call(&mut self, _: Request<Q>) -> Self::Future {
        let mut online = self.online.clone();
        if !*online.borrow_and_update() {
            return std::future::ready(Err(Status::internal("fixture stream interrupted")));
        }
        let (send, receive) = mpsc::channel(1);
        assert!(send.try_send(Ok(self.initial.clone())).is_ok());
        if let Some(opened) = &self.opened {
            let _ = opened.send(Self::NAME);
        }
        tokio::spawn(async move {
            tokio::select! {
                () = send.closed() => {}
                change = online.changed() => {
                    if change.is_ok() {
                        let _ = send.send(Err(Status::internal("fixture stream interrupted"))).await;
                    }
                }
            }
        });
        std::future::ready(Ok(Response::new(ReceiverStream::new(receive))))
    }
}
