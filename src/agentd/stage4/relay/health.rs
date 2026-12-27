//! Connection health from the existing relay transport and its authenticated handshake.
use super::*;
use crate::agentd::{
    protocol::v6 as pb,
    stage7_stream::{require_stage7, Journal, Stream},
};
use gitterm_core::remote::client::PROTOCOL_VERSION;
use hyper_util::{client::legacy::connect::HttpConnector, rt::TokioIo};
use pb::HostConnectionState as State;
use std::{
    collections::BTreeSet,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    sync::{watch, Notify},
    time::{self, Instant},
};
use tonic::{Code, Response};
use uuid::Uuid;

use super::compat::poll::{Feed, Pollers};

pub(in crate::agentd) const CAPABILITY: &str = "hosts_v1";
pub(super) const OFFLINE: &str = "Remote agent is unavailable";
const FIRST_RETRY: Duration = Duration::from_secs(1);
pub(in crate::agentd) struct HostsRpc(pub Arc<Stage4Services>);
type HealthRows = Arc<Mutex<Journal<String, pb::HostConnectionHealth>>>;
pub(super) type Monitors = Pollers<Uuid, (), ()>;

#[derive(Default)]
struct LinkState {
    socket: u64,
    socket_open: bool,
    hello: Option<Arc<Hello>>,
}

pub(super) struct Link {
    pub generation: uuid::Uuid,
    pub attention: Arc<crate::agentd::attention_service::AttentionHub>,
    id: String,
    rows: HealthRows,
    state: Mutex<LinkState>,
    pub socket_opened: Notify,
    down: watch::Sender<bool>,
    recovered: watch::Sender<()>,
    pub native_attention: watch::Sender<bool>,
    probing: AtomicBool,
    probed: Arc<Notify>,
    pub changed: Arc<tokio_util::sync::CancellationToken>,
}

pub(super) struct Hello {
    capabilities: Vec<String>,
    agent_version: String,
}

impl Hello {
    pub fn has(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|value| value == cap)
    }
}

impl Link {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn new(
        id: String,
        rows: HealthRows,
        changed: Arc<tokio_util::sync::CancellationToken>,
    ) -> Self {
        Self {
            generation: uuid::Uuid::new_v4(),
            attention: Arc::default(),
            id,
            rows,
            changed,
            state: Mutex::default(),
            socket_opened: Notify::new(),
            down: watch::channel(false).0,
            recovered: watch::channel(()).0,
            native_attention: watch::channel(false).0,
            probing: AtomicBool::default(),
            probed: Arc::default(),
        }
    }

    pub fn publish(&self, state: State, error: &str) {
        let mut journal = self.rows.lock().unwrap();
        if self.changed.is_cancelled() {
            return;
        }
        let mut row = journal.rows.get(&self.id).map_or_else(
            || pb::HostConnectionHealth {
                connection_id: self.id.clone(),
                ..Default::default()
            },
            |row| (**row).clone(),
        );
        row.state = state.into();
        row.last_error = error.into();
        Self::save(&mut journal, row);
        self.set_down(state == State::Unavailable && error == OFFLINE);
    }

    fn set_down(&self, down: bool) {
        self.down.send_if_modified(|previous| {
            let changed = *previous != down;
            *previous = down;
            changed
        });
    }

    fn save(
        journal: &mut Journal<String, pb::HostConnectionHealth>,
        row: pb::HostConnectionHealth,
    ) {
        if let Some(edit) = journal.edit(row.connection_id.clone(), Some(Arc::new(row))) {
            journal.publish(journal.seq + 1, vec![edit]);
        }
    }

    pub fn recoveries(&self) -> watch::Receiver<()> {
        self.recovered.subscribe()
    }

    fn verified(&self, hello: &Hello) {
        let mut journal = self.rows.lock().unwrap();
        if self.changed.is_cancelled() {
            return;
        }
        let recovered = journal
            .rows
            .get(&self.id)
            .is_some_and(|row| row.state() != State::Connected);
        Self::save(
            &mut journal,
            pb::HostConnectionHealth {
                connection_id: self.id.clone(),
                state: State::Connected.into(),
                last_error: String::new(),
                capabilities: hello.capabilities.clone(),
                agent_version: hello.agent_version.clone(),
            },
        );
        self.set_down(false);
        if recovered {
            self.recovered.send_replace(());
        }
    }

    pub fn connecting(&self) {
        let mut state = self.state.lock().unwrap();
        state.socket += 1;
        state.socket_open = false;
        state.hello = None;
        self.publish(State::Connecting, "");
    }

    pub fn lost(&self, error: &str) {
        let mut state = self.state.lock().unwrap();
        state.hello = None;
        self.publish(State::Unavailable, error);
    }

    pub fn try_probe(self: &Arc<Self>, refresh: bool) -> Option<Probe> {
        let state = self.state.lock().unwrap();
        (!self.changed.is_cancelled()
            && (refresh || state.hello.is_none())
            && !self.probing.swap(true, Ordering::AcqRel))
        .then(|| Probe(self.clone()))
    }

    #[allow(clippy::result_large_err)] // Preserve gRPC admission and transport status.
    pub async fn hello(self: &Arc<Self>, remote: &Remote) -> Result<Arc<Hello>, Status> {
        loop {
            let notified = self.probed.clone().notified_owned();
            if let Some(hello) = self.state.lock().unwrap().hello.clone() {
                return Ok(hello);
            }
            if let Some(probe) = self.try_probe(false) {
                return probe.run(remote).await;
            }
            if self.changed.is_cancelled() {
                return Err(changed_connection());
            }
            notified.await;
        }
    }

    pub fn accept_hello(&self, response: &pb::HandshakeResponse, token: &str) -> Arc<Hello> {
        let hello = Arc::new(Hello {
            capabilities: response
                .capabilities
                .iter()
                .filter(|value| !value.contains(token))
                .cloned()
                .collect(),
            agent_version: response.agent_version.replace(token, "[redacted]"),
        });
        let mut state = self.state.lock().unwrap();
        if state.socket_open {
            let native = hello.has(crate::agentd::attention_service::CLOSE_CAPABILITY);
            self.native_attention.send_if_modified(|previous| {
                let changed = *previous != native;
                *previous = native;
                changed
            });
            self.verified(&hello);
            state.hello = Some(hello.clone());
            self.probed.notify_waiters();
        }
        hello
    }
}

pub(super) struct Probe(Arc<Link>);

impl Probe {
    #[allow(clippy::result_large_err)] // Preserve the handshake's gRPC status.
    pub async fn run(self, remote: &Remote) -> Result<Arc<Hello>, Status> {
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            remote
                .agent()
                .handshake(remote.request(pb::HandshakeRequest {
                    protocol_version: PROTOCOL_VERSION,
                    client_name: "GitTerm relay".into(),
                    client_version: env!("CARGO_PKG_VERSION").into(),
                })),
        )
        .await;
        let response = match response {
            Ok(Ok(response)) => response.into_inner(),
            Ok(Err(err))
                if matches!(err.code(), Code::Unauthenticated | Code::PermissionDenied) =>
            {
                self.0.lost(REENTER);
                return Err(Status::unauthenticated(REENTER));
            }
            _ => {
                self.0.lost(OFFLINE);
                return Err(unavailable());
            }
        };
        Ok(self.0.accept_hello(&response, &remote.token))
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.probing.store(false, Ordering::Release);
        self.0.probed.notify_waiters();
    }
}

pub(super) struct Connector {
    inner: HttpConnector,
    link: Weak<Link>,
}

impl Connector {
    pub fn new(link: &Arc<Link>) -> Self {
        let mut inner = HttpConnector::new();
        inner.enforce_http(false);
        inner.set_nodelay(true);
        Self {
            inner,
            link: Arc::downgrade(link),
        }
    }
}
impl Service<http::Uri> for Connector {
    type Response = TokioIo<Socket>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        let connect = self.inner.call(uri);
        let link = self.link.clone();
        Box::pin(async move {
            let tcp = match connect.await {
                Ok(io) => io.into_inner(),
                Err(error) => {
                    if let Some(link) = link.upgrade() {
                        link.lost(OFFLINE);
                    }
                    return Err(error.into());
                }
            };
            let socket = link.upgrade().map_or(0, |link| {
                let mut state = link.state.lock().unwrap();
                state.socket += 1;
                state.socket_open = true;
                state.hello = None;
                link.socket_opened.notify_waiters();
                state.socket
            });
            Ok(TokioIo::new(Socket { tcp, link, socket }))
        })
    }
}
pub(super) struct Socket {
    tcp: TcpStream,
    link: Weak<Link>,
    socket: u64,
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(link) = self.link.upgrade() {
            let mut state = link.state.lock().unwrap();
            if state.socket == self.socket {
                state.socket_open = false;
                state.hello = None;
                link.publish(State::Unavailable, OFFLINE);
            }
        }
    }
}

impl AsyncRead for Socket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

#[allow(clippy::result_large_err)] // Uses the shared stream job's gRPC error type.
async fn monitor(
    feed: Arc<Feed<(), ()>>,
    services: Arc<Stage4Services>,
    store: Arc<ConnectionsStore>,
    id: String,
    target: Target,
    link: Arc<Link>,
) -> Result<(), Status> {
    let mut viewers = feed.demand.subscribe();
    let mut seen: BTreeSet<_> = viewers.borrow_and_update().keys().copied().collect();
    let mut down = link.down.subscribe();
    let work = async {
        // Keep the channel for the watch, including between failed probes.
        let _transport = services.relay.link(&id, &target, false).await?;
        let mut retry = FIRST_RETRY;
        let mut retry_at = None;
        let mut probe = true;
        let mut refresh = true;
        loop {
            if probe {
                if let Ok(remote) = services.relay.remote(&store, &id, false).await {
                    if Arc::ptr_eq(&remote.transport.link, &link) {
                        if let Some(probe) = link.try_probe(refresh) {
                            let _ = probe.run(&remote).await;
                        } else {
                            let _ = link.hello(&remote).await;
                        }
                    }
                }
                retry_at = if *down.borrow_and_update() {
                    Some(Instant::now() + next_retry(&mut retry))
                } else {
                    retry = FIRST_RETRY;
                    None
                };
                refresh = false;
            }
            probe = tokio::select! {
                change = viewers.changed() => {
                    if change.is_err() {
                        return Ok(());
                    }
                    let next: BTreeSet<_> = viewers.borrow_and_update().keys().copied().collect();
                    let opened = !next.is_subset(&seen);
                    seen = next;
                    refresh = opened;
                    opened
                }
                _ = down.changed() => {
                    if *down.borrow_and_update() {
                        retry_at.get_or_insert_with(|| Instant::now() + next_retry(&mut retry));
                    } else {
                        retry_at = None;
                        retry = FIRST_RETRY;
                    }
                    false
                }
                _ = async {
                    match retry_at {
                        Some(at) => time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    retry_at = None;
                    *down.borrow()
                }
            };
        }
    };
    tokio::select! {
        biased;
        _ = link.changed.cancelled() => Ok(()),
        result = work => result,
    }
}

#[tonic::async_trait]
impl pb::hosts_server::Hosts for HostsRpc {
    type WatchStream = Stream<pb::HostsWatchEvent>;

    async fn watch(
        &self,
        request: Request<pb::HostsWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        require_stage7(request.metadata())?;
        let (_, mut revoked, request) = watch_device(&self.0, request).await?;
        let services = self.0.clone();
        let store = services
            .host
            .connections()
            .ok_or_else(|| Status::failed_precondition("Connections have not moved"))?;
        let mut changes = store.subscribe();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut updates = services.relay.health.lock().unwrap().changed.subscribe();
        tokio::spawn(async move {
            let epoch = &services.relay.epoch;
            let mut cursor = request.from;
            let mut seen = HashMap::new();
            let mut schedule = |id: String| {
                let Some(target) = store.target(&id) else {
                    return;
                };
                if seen
                    .get(&id)
                    .is_some_and(|(last, _)| Arc::ptr_eq(last, &target.changed))
                {
                    return;
                }
                let link = {
                    let mut channels = services.relay.channels.lock().unwrap();
                    let Ok(entry) = services.relay.entry(&mut channels, &id, &target) else {
                        return;
                    };
                    entry.link.clone()
                };
                let changed = target.changed.clone();
                let services = services.clone();
                let store = store.clone();
                let lease = services.relay.monitors.subscribe(link.generation, (), {
                    let services = services.clone();
                    let id = id.clone();
                    move |feed| monitor(feed, services, store, id, target, link)
                });
                seen.insert(id, (changed, lease));
            };
            let work = async {
                store.ids().into_iter().for_each(&mut schedule);
                loop {
                    updates.borrow_and_update();
                    let event = {
                        let state = services.relay.health.lock().unwrap();
                        let resume = cursor.as_ref().filter(|cursor| {
                            cursor.agent_epoch == *epoch
                                && (state.floor..=state.seq).contains(&cursor.seq)
                        });
                        if let Some(cursor) = resume {
                            state.history.iter().find(|(seq, _)| *seq > cursor.seq).map(
                                |(seq, edits)| pb::HostsWatchEvent {
                                    cursor: Some(pb::Stage7Cursor {
                                        agent_epoch: epoch.clone(),
                                        seq: *seq,
                                        ..Default::default()
                                    }),
                                    rows: edits
                                        .iter()
                                        .filter_map(|edit| edit.after.as_deref().cloned())
                                        .collect(),
                                    ..Default::default()
                                },
                            )
                        } else {
                            Some(pb::HostsWatchEvent {
                                cursor: Some(pb::Stage7Cursor {
                                    agent_epoch: epoch.clone(),
                                    seq: state.seq,
                                    ..Default::default()
                                }),
                                rows: state.rows.values().map(|row| (**row).clone()).collect(),
                                snapshot: true,
                                reset: cursor.is_some(),
                            })
                        }
                    };
                    if let Some(event) = event {
                        cursor.clone_from(&event.cursor);
                        if tx.send(Ok(event)).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    tokio::select! {
                        _ = updates.changed() => {},
                        change = changes.recv() => match change {
                            Ok(row) => schedule(row.id),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                store.ids().into_iter().for_each(&mut schedule);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        }
                    }
                }
            };
            tokio::select! {
                _ = tx.closed() => {},
                _ = revoked.changed() => {},
                _ = work => {},
            }
        });
        Ok(Response::new(Stream::new(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }
}
