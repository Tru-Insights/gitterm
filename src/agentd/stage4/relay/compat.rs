//! Read-only adapters for older agents. All requests use the existing relay
//! channel and bearer, and the resulting streams retain their Stage 4 slots.
#![allow(clippy::result_large_err)] // Return typed tonic errors through the relay.

mod attention;
pub(super) mod poll;
mod repo;
mod workers;

use std::{future::Future, time::Duration};

use tonic::{
    codec::ProstCodec,
    server::{Grpc, ServerStreamingService, UnaryService},
    Response,
};
use uuid::Uuid;

use super::{health::Hello, *};
use crate::agentd::stage7_stream::Stream;

const INTERVAL: Duration = Duration::from_secs(3);

struct Retry {
    delay: Duration,
    recovered: tokio::sync::watch::Receiver<()>,
    used_recovery: bool,
}

impl Retry {
    fn new(remote: &Remote) -> Self {
        Self {
            delay: INTERVAL,
            recovered: remote.transport.link.recoveries(),
            used_recovery: false,
        }
    }

    fn next(&mut self, remote: &Remote, status: Status) -> Result<Duration, Status> {
        use tonic::Code;
        match status.code() {
            Code::Unavailable | Code::DeadlineExceeded => {
                self.recovered.borrow_and_update();
                remote.transport.link.lost(health::OFFLINE);
            }
            Code::Unknown | Code::Internal | Code::ResourceExhausted | Code::Cancelled => {
                self.recovered.borrow_and_update();
            }
            _ => return Err(status),
        }
        Ok(next_retry(&mut self.delay))
    }

    fn reset(&mut self) {
        self.delay = INTERVAL;
        self.used_recovery = false;
    }

    fn backing_off(&self) -> bool {
        self.delay != INTERVAL
    }

    async fn recovered(&mut self) {
        if self.recovered.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    async fn tick(&mut self, schedule: &mut tokio::time::Interval) {
        tokio::select! {
            biased;
            () = self.recovered(), if self.backing_off() && !self.used_recovery => {
                self.used_recovery = true;
                schedule.reset();
            }
            _ = schedule.tick() => {}
        }
    }
}

pub(super) enum Method {
    Workers,
    Attention(&'static str),
    Repo(&'static str),
    Find,
    CatalogWatch,
}

#[derive(Clone, Copy)]
pub(super) enum Fallback {
    Workers,
    Attention,
    AttentionFront,
    AttentionNotify,
    AttentionAck,
    Status,
    StatusDemand,
    Catalog,
}

impl Method {
    pub fn is_attention_watch(&self) -> bool {
        matches!(self, Self::Attention("Watch"))
    }

    pub fn from_path(path: &str) -> Option<Self> {
        let (service, method) = path.strip_prefix('/')?.split_once('/')?;
        match (service, method) {
            (AGENT_SERVICE, "WatchWorkerSummaries") => Some(Self::Workers),
            (ATTENTION_SERVICE, "Watch") => Some(Self::Attention("Watch")),
            (ATTENTION_SERVICE, "SetFront") => Some(Self::Attention("SetFront")),
            (ATTENTION_SERVICE, "SetNotify") => Some(Self::Attention("SetNotify")),
            (ATTENTION_SERVICE, "Ack") => Some(Self::Attention("Ack")),
            (ATTENTION_SERVICE, _) => Some(Self::Attention("Visit")),
            (REPO_SERVICE, "WatchCheckout") => Some(Self::Repo("WatchCheckout")),
            (REPO_SERVICE, "SetDemand") => Some(Self::Repo("SetDemand")),
            (REPO_SERVICE, _) => Some(Self::Repo("Read")),
            (FIND_SERVICE, _) => Some(Self::Find),
            (CATALOG_SERVICE, "Watch") => Some(Self::CatalogWatch),
            _ => None,
        }
    }

    pub fn requires_metadata(&self) -> bool {
        !matches!(self, Self::CatalogWatch)
    }

    pub fn fallback(&self, hello: &Hello) -> Result<Option<Fallback>, Status> {
        use crate::agentd::{attention_service, find_service, repo_feed, server::worker_summaries};
        let fallback = match self {
            Self::Workers if !hello.has(worker_summaries::watch::CAPABILITY) => Fallback::Workers,
            Self::Attention(method) if !hello.has(attention_service::CLOSE_CAPABILITY) => {
                match *method {
                    "Watch" => Fallback::Attention,
                    "SetFront" => Fallback::AttentionFront,
                    "SetNotify" => Fallback::AttentionNotify,
                    "Ack" => Fallback::AttentionAck,
                    _ => return Err(update_agent()),
                }
            }
            Self::Repo(method) if !hello.has(repo_feed::CAPABILITY) => match *method {
                "WatchCheckout" => Fallback::Status,
                "SetDemand" => Fallback::StatusDemand,
                _ => return Err(update_agent()),
            },
            Self::Find if !hello.has(find_service::CAPABILITY) => return Err(update_agent()),
            Self::CatalogWatch if !hello.has(gitterm_core::remote::catalog::CAPABILITY) => {
                Fallback::Catalog
            }
            _ => return Ok(None),
        };
        Ok(Some(fallback))
    }
}

fn update_agent() -> Status {
    Status::with_details(
        tonic::Code::FailedPrecondition,
        "Update agent",
        Bytes::from_static(b"update_required"),
    )
}

#[derive(Default)]
pub(super) struct Feeds {
    workers: workers::Workers,
    repo: repo::Repos,
    attention: attention::Attention,
    catalog: workers::Catalogs,
}

impl Feeds {
    pub async fn serve(
        &self,
        fallback: Fallback,
        device: String,
        remote: Remote,
        request: http::Request<BoxBody>,
    ) -> http::Response<BoxBody> {
        match fallback {
            Fallback::Workers => {
                streaming(request, move |request| self.workers.watch(remote, request)).await
            }
            Fallback::Attention => {
                streaming(request, move |request| async move {
                    self.attention
                        .watch(&self.workers, remote, device, request)
                        .await
                })
                .await
            }
            Fallback::AttentionFront => {
                unary(request, move |request| async move {
                    remote
                        .transport
                        .link
                        .attention
                        .remote_front(device, request)
                })
                .await
            }
            Fallback::AttentionNotify => {
                unary(request, move |request| async move {
                    remote
                        .transport
                        .link
                        .attention
                        .remote_notify(device, request)
                })
                .await
            }
            Fallback::AttentionAck => {
                unary(request, move |request| async move {
                    remote.transport.link.attention.remote_ack(device, request)
                })
                .await
            }
            Fallback::Status => {
                streaming(request, move |request| {
                    self.repo.watch(remote, device, request)
                })
                .await
            }
            Fallback::StatusDemand => {
                unary(request, move |request| async move {
                    self.repo
                        .demand(remote.transport.link.generation, &device, request)
                })
                .await
            }
            Fallback::Catalog => {
                streaming(request, move |request| self.catalog.watch(remote, request)).await
            }
        }
    }
}

// Use tonic's normal framing, compression rejection and message limits for
// adapters. Requests on current agents stay byte-for-byte relayed.
struct Once<F>(Option<F>);

impl<A, B, F, Fut> ServerStreamingService<A> for Once<F>
where
    F: FnOnce(A) -> Fut,
    Fut: Future<Output = Result<Stream<B>, Status>>,
{
    type Response = B;
    type ResponseStream = Stream<B>;
    type Future = futures_util::future::MapOk<Fut, fn(Stream<B>) -> Response<Stream<B>>>;

    fn call(&mut self, request: Request<A>) -> Self::Future {
        use futures_util::TryFutureExt;
        self.0.take().unwrap()(request.into_inner()).map_ok(Response::new)
    }
}

impl<A, B, F, Fut> UnaryService<A> for Once<F>
where
    F: FnOnce(A) -> Fut,
    Fut: Future<Output = Result<B, Status>>,
{
    type Response = B;
    type Future = futures_util::future::MapOk<Fut, fn(B) -> Response<B>>;

    fn call(&mut self, request: Request<A>) -> Self::Future {
        use futures_util::TryFutureExt;
        self.0.take().unwrap()(request.into_inner()).map_ok(Response::new)
    }
}

async fn streaming<A, B, F, Fut>(
    request: http::Request<BoxBody>,
    method: F,
) -> http::Response<BoxBody>
where
    A: prost::Message + Default + Send + 'static,
    B: prost::Message + Send + 'static,
    F: FnOnce(A) -> Fut,
    Fut: Future<Output = Result<Stream<B>, Status>>,
{
    Grpc::new(ProstCodec::default())
        .server_streaming(Once(Some(method)), request)
        .await
}

async fn unary<A, B, F, Fut>(request: http::Request<BoxBody>, method: F) -> http::Response<BoxBody>
where
    A: prost::Message + Default + Send + 'static,
    B: prost::Message + Send + 'static,
    F: FnOnce(A) -> Fut,
    Fut: Future<Output = Result<B, Status>>,
{
    Grpc::new(ProstCodec::default())
        .unary(Once(Some(method)), request)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn retry_link_recovery_wakes_once_and_rpc_success_resets_delay() {
        let relay = Relay::default();
        let target = Target {
            endpoint: "http://127.0.0.1:1".into(),
            credential: Default::default(),
            revision: 1,
            credential_failed: false,
            changed: Arc::default(),
        };
        let remote = Remote {
            transport: relay.link("fixture", &target, false).await.unwrap(),
            bearer: "Bearer fixture".parse().unwrap(),
            header: "Bearer fixture".parse().unwrap(),
            token: "fixture".into(),
        };
        let mut retry = Retry::new(&remote);
        let (recovered, signal) = tokio::sync::watch::channel(());
        retry.recovered = signal;
        let mut schedule = tokio::time::interval(INTERVAL);
        let error = || Status::unavailable("fixture RPC failed");

        assert!(!retry.backing_off());
        assert_eq!(retry.next(&remote, error()).unwrap(), INTERVAL);
        assert_eq!(retry.next(&remote, error()).unwrap(), INTERVAL * 2);
        let now = tokio::time::Instant::now();
        schedule.reset_at(now + INTERVAL * 2);
        recovered.send_replace(());
        retry.tick(&mut schedule).await;
        assert_eq!(tokio::time::Instant::now(), now);
        assert!(retry.backing_off());
        assert_eq!(retry.next(&remote, error()).unwrap(), INTERVAL * 4);

        schedule.reset_at(now + INTERVAL * 4);
        recovered.send_replace(());
        retry.tick(&mut schedule).await;
        assert_eq!(tokio::time::Instant::now(), now + INTERVAL * 4);
        retry.reset();
        assert!(!retry.backing_off());
        assert_eq!(retry.next(&remote, error()).unwrap(), INTERVAL);
        let now = tokio::time::Instant::now();
        schedule.reset_at(now + INTERVAL);
        recovered.send_replace(());
        retry.tick(&mut schedule).await;
        assert_eq!(tokio::time::Instant::now(), now);
        assert_eq!(
            retry
                .next(&remote, Status::permission_denied("fixture"))
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied,
        );
    }
}
