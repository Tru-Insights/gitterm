use std::convert::Infallible;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gitterm_core::remote::{
    client::{RemoteAgentBackend, RemoteAgentClientConfig, TerminalRecv},
    local_owner,
    metadata::{self, AUTHORIZATION, CONNECTION},
    stage4_client::{self, LocalAgent, MemoryVault, Stage4Session},
};
use gitterm_core::stage4::CLIENT_STORES;
use http_body::Frame;
use prost::{bytes::BufMut, Message};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify, RwLock};
use tokio_stream::{Stream, StreamExt};
use tonic::body::{boxed, BoxBody};
use tonic::codegen::{http, Body, BoxFuture, Bytes, Context, Pin, Poll, Service};
use tonic::server::NamedService;
use tonic::transport::{Channel, Identity, Server, ServerTlsConfig};
use tonic::{Code, Request, Status};

use super::relay::{AGENT_SERVICE, CATALOG_SERVICE, STREAM_LIMIT};
use super::rpc_tests::{fixture_with, Fixture};
use crate::agentd::local_owner_server;
use crate::agentd::protocol::v6 as pb;
use crate::agentd::server::GitTermAgentService;
use crate::agentd::workspace_catalog::{import::ImportPaths, rpc::CatalogService};

#[path = "stage7_idle_budget_tests.rs"]
mod stage7_idle_budget_tests;

const LOCAL_TOKEN: &str = "synthetic-relay-owner";
pub(super) const REMOTE_TOKEN: &str = "synthetic-relay-upstream";
const ROTATED_TOKEN: &str = "synthetic-rotated-upstream";
const DEVICE: &str = metadata::DEVICE_METADATA;
const CHUNK: usize = 64 * 1024;
const BENCH_BYTES: usize = 256 * 1024 * 1024;

struct Running<T>(T, tokio::task::JoinHandle<()>);
impl<T> Drop for Running<T> {
    fn drop(&mut self) {
        self.1.abort();
    }
}

struct Local {
    fixture: Fixture,
    catalog: CatalogService,
    remote: RemoteAgentClientConfig,
}

impl Local {
    async fn new(address: std::net::SocketAddr) -> Self {
        let fixture = fixture_with(b"{}", true).await;
        let catalog = Self::catalog(&fixture, false).await;
        Self::with_catalog(address, fixture, catalog).await
    }

    async fn catalog(fixture: &Fixture, seed: bool) -> CatalogService {
        let root = fixture.services.host.root().parent().unwrap();
        let relay_catalog = root.join("relay-catalog");
        std::fs::create_dir(&relay_catalog).unwrap();
        if seed {
            let snapshot = fixture.services.catalog.snapshot().unwrap();
            crate::agentd::workspace_catalog::initialize(
                &relay_catalog,
                snapshot.activation.clone(),
                snapshot.document.clone(),
            )
            .unwrap();
        }
        CatalogService::start(
            ImportPaths {
                source: root.join("desktop"),
                agent: relay_catalog,
                legacy_live_record: root.join("gpui/live-activation.json"),
                backups: root.join("backups"),
            },
            Arc::new("synthetic-catalog-owner".into()),
            Arc::new("synthetic-catalog-remote".into()),
            None,
        )
        .await
        .unwrap()
    }

    async fn with_catalog(
        address: std::net::SocketAddr,
        fixture: Fixture,
        catalog: CatalogService,
    ) -> Self {
        let remote = RemoteAgentClientConfig {
            remote_id: "fixture".into(),
            name: "Fixture remote".into(),
            endpoint: format!("http://{address}"),
            token_ref: String::new(),
        };
        fixture.services.activate(None, true).await.unwrap();
        let store = fixture.services.host.connections().unwrap();
        store
            .upsert(
                "setup",
                pb::ConnectionUpsertRequest {
                    request_id: "fixture-connection".into(),
                    row: Some(pb::ConnectionRow {
                        name: "Fixture".into(),
                        endpoint: remote.endpoint.clone(),
                        ..Default::default()
                    }),
                    credential: Some(pb::connection_upsert_request::Credential::Token(
                        REMOTE_TOKEN.into(),
                    )),
                },
            )
            .unwrap();
        std::fs::write(fixture.services.host.root().join("token"), LOCAL_TOKEN).unwrap();
        Self {
            fixture,
            catalog,
            remote,
        }
    }

    async fn serve(&self) -> Running<std::net::SocketAddr> {
        self.serve_with_services().await.0
    }

    async fn serve_with_services(
        &self,
    ) -> (
        Running<std::net::SocketAddr>,
        Arc<super::rpc::Stage4Services>,
    ) {
        let (running, services, _) = self.serve_with_agent().await;
        (running, services)
    }

    async fn serve_with_agent(
        &self,
    ) -> (
        Running<std::net::SocketAddr>,
        Arc<super::rpc::Stage4Services>,
        GitTermAgentService,
    ) {
        self.serve_configured(|service| service).await
    }

    async fn serve_configured(
        &self,
        configure: impl FnOnce(GitTermAgentService) -> GitTermAgentService,
    ) -> (
        Running<std::net::SocketAddr>,
        Arc<super::rpc::Stage4Services>,
        GitTermAgentService,
    ) {
        let bound = local_owner_server::bind(self.fixture.services.host.root())
            .await
            .unwrap();
        let address = bound.local_addr().unwrap();
        let persisted = &self.fixture.services;
        let services = super::rpc::Stage4Services::new(
            persisted.host.clone(),
            persisted.presentation.clone(),
            persisted.identity.clone(),
            persisted.catalog.clone(),
            persisted.default_gpui_root.clone(),
            None,
        )
        .unwrap();
        let identity = services.identity.clone().unwrap();
        let service = GitTermAgentService::new("Local fixture".into())
            .with_local_host(self.fixture.services.host.root(), LOCAL_TOKEN.into())
            .unwrap()
            .with_stage4_fixture(services.clone(), Some(self.catalog.clone()))
            .with_attention_fixture(self.catalog.writer());
        let service = configure(service);
        let serving = service.clone();
        let task = tokio::spawn(async move {
            local_owner_server::serve(serving, identity, Arc::new(LOCAL_TOKEN.into()), bound)
                .await
                .unwrap()
        });
        (Running(address, task), services, service)
    }

    async fn open(&self) -> Stage4Session {
        let agent = LocalAgent::read(self.fixture.services.host.root()).unwrap();
        stage4_client::open(
            &agent,
            &MemoryVault::default(),
            CLIENT_STORES,
            false,
            "Relay fixture",
        )
        .await
        .unwrap()
    }
}

struct Upstream {
    seen: Mutex<Vec<http::HeaderMap>>,
    start: Instant,
    persistent_pty: Mutex<Option<PersistentPty>>,
    quiet: Duration,
    active: std::sync::atomic::AtomicUsize,
    title_bench: Mutex<Option<TitleBench>>,
    modern: bool,
    paths: Mutex<Vec<String>>,
    called: Notify,
    worker_reads: RwLock<()>,
    worker_error: Mutex<Option<Code>>,
    chat_error: Mutex<Option<Code>>,
    catalog_error: Mutex<Option<Code>>,
    status_error: Mutex<Option<Code>>,
    worker_changed: std::sync::atomic::AtomicBool,
    rotate: std::sync::atomic::AtomicBool,
    needs_input: std::sync::atomic::AtomicBool,
    find_completed: std::sync::atomic::AtomicUsize,
    chat_busy: std::sync::atomic::AtomicBool,
    chats_closed: std::sync::atomic::AtomicBool,
    old_attention: std::sync::atomic::AtomicBool,
    attention_closes: std::sync::atomic::AtomicBool,
    shutdown: tokio_util::sync::CancellationToken,
}

impl Upstream {
    async fn start(quiet: Duration) -> Running<(std::net::SocketAddr, Arc<Self>)> {
        Self::start_kind(quiet, false).await
    }

    async fn start_kind(
        quiet: Duration,
        modern: bool,
    ) -> Running<(std::net::SocketAddr, Arc<Self>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::serve(listener, quiet, modern)
    }

    fn serve(
        listener: TcpListener,
        quiet: Duration,
        modern: bool,
    ) -> Running<(std::net::SocketAddr, Arc<Self>)> {
        Self::serve_on(listener, quiet, modern, None)
    }

    fn serve_on(
        listener: TcpListener,
        quiet: Duration,
        modern: bool,
        tls: Option<Identity>,
    ) -> Running<(std::net::SocketAddr, Arc<Self>)> {
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Self {
            quiet,
            seen: Default::default(),
            start: Instant::now(),
            persistent_pty: Default::default(),
            active: Default::default(),
            title_bench: Default::default(),
            modern,
            paths: Default::default(),
            called: Default::default(),
            worker_reads: Default::default(),
            worker_error: Default::default(),
            chat_error: Default::default(),
            catalog_error: Default::default(),
            status_error: Default::default(),
            worker_changed: Default::default(),
            rotate: Default::default(),
            needs_input: Default::default(),
            find_completed: Default::default(),
            chat_busy: Default::default(),
            chats_closed: Default::default(),
            old_attention: Default::default(),
            attention_closes: modern.into(),
            shutdown: Default::default(),
        });
        let fixture = state.clone();
        let task = tokio::spawn(async move {
            let mut server = Server::builder();
            if let Some(identity) = tls {
                server = server
                    .tls_config(ServerTlsConfig::new().identity(identity))
                    .unwrap();
            }
            server
                .initial_connection_window_size(metadata::RELAY_CONNECTION_WINDOW)
                .initial_stream_window_size(metadata::RELAY_STREAM_WINDOW)
                .max_concurrent_streams(Some(1024))
                .add_service(WireAgent(fixture.clone()))
                .add_service(WireCatalog(fixture.clone()))
                .add_service(WireRepo(fixture.clone()))
                .add_service(WireAttention(fixture.clone()))
                .add_service(WireFind(fixture.clone()))
                .add_service(WireMarks(fixture.clone()))
                .serve_with_incoming_shutdown(
                    tokio_stream::wrappers::TcpListenerStream::new(listener),
                    fixture.shutdown.clone().cancelled_owned(),
                )
                .await
                .unwrap();
        });
        Running((address, state), task)
    }

    fn request(
        self: Arc<Self>,
        request: http::Request<BoxBody>,
    ) -> BoxFuture<http::Response<BoxBody>, Infallible> {
        Box::pin(async move {
            use std::sync::atomic::Ordering::Relaxed;
            let token = if self.rotate.load(Relaxed) {
                ROTATED_TOKEN
            } else {
                REMOTE_TOKEN
            };
            if request
                .headers()
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                != Some(format!("Bearer {token}").as_str())
            {
                return Ok(
                    Status::unauthenticated("fixture requires the shared bearer").into_http(),
                );
            }
            self.seen.lock().unwrap().push(request.headers().clone());
            let path = request.uri().path();
            self.paths.lock().unwrap().push(path.into());
            self.called.notify_waiters();
            let response = match path.rsplit('/').next().unwrap() {
                "Handshake" => {
                    let mut message = pb::HandshakeResponse {
                        agent_name: "Fixture upstream".into(),
                        protocol_version: 1,
                        agent_version: "fixture-version".into(),
                        capabilities: if self.modern {
                            [
                                "worker_summaries_watch_v1",
                                "repo_feed_v1",
                                "attention_v1",
                                "find_v1",
                                "workspace_catalog_v1",
                            ]
                            .map(str::to_owned)
                            .to_vec()
                        } else {
                            ["worker_summaries", "worker_summaries_batch"]
                                .map(str::to_owned)
                                .to_vec()
                        },
                        ..Default::default()
                    };
                    if self.old_attention.load(Relaxed) && !self.modern {
                        message.capabilities.push("attention_v1".into());
                    }
                    if self.attention_closes.load(Relaxed) {
                        message.capabilities.push("attention_close_v1".into());
                    }
                    response(tokio_stream::once(wire(&message)))
                }
                "ListWorkspaces" => {
                    if let Some(code) = *self.catalog_error.lock().unwrap() {
                        return Ok(Status::new(code, "fixture catalog error").into_http());
                    }
                    response(tokio_stream::once(wire(&pb::ListWorkspacesResponse {
                        workspaces: vec![pb::AgentWorkspace {
                            workspace_uid: Some("fixture-workspace".into()),
                            name: "Fixture".into(),
                            dir: "/fixture".into(),
                            color: "blue".into(),
                            agent_enabled: true,
                            ..Default::default()
                        }],
                    })))
                }
                "ListWorkerSummaries" => {
                    let _allow = self.worker_reads.read().await;
                    if let Some(code) = *self.worker_error.lock().unwrap() {
                        return Ok(Status::new(code, "fixture worker error").into_http());
                    }
                    response(tokio_stream::once(wire(&pb::ListWorkerSummariesResponse {
                        groups: vec![pb::WorkspaceWorkerSummaries {
                            workspace: "Fixture".into(),
                            workers: vec![pb::WorkerSummary {
                                task_id: "fixture-task".into(),
                                title: if self.worker_changed.load(Relaxed) {
                                    "Updated fixture worker"
                                } else {
                                    "Fixture worker"
                                }
                                .into(),
                                ..Default::default()
                            }],
                        }],
                        ..Default::default()
                    })))
                }
                "ListClaudeChats" => {
                    if let Some(code) = *self.chat_error.lock().unwrap() {
                        return Ok(Status::new(code, "fixture chat error").into_http());
                    }
                    let closed = self.chats_closed.load(Relaxed);
                    let chats = (!closed).then(|| pb::ClaudeChatInfo {
                        session_uid: "fixture-session".into(),
                        workspace: "Fixture".into(),
                        state: if self.needs_input.load(Relaxed) {
                            pb::ClaudeChatState::AwaitingInput
                        } else if self.chat_busy.load(Relaxed) {
                            pb::ClaudeChatState::TurnRunning
                        } else {
                            pb::ClaudeChatState::Idle
                        }
                        .into(),
                        ..Default::default()
                    });
                    response(tokio_stream::once(wire(&pb::ListClaudeChatsResponse {
                        chats: chats.into_iter().collect(),
                        closed_session_uids: closed
                            .then(|| "fixture-session".into())
                            .into_iter()
                            .collect(),
                    })))
                }
                "GitStatus" => {
                    if let Some(code) = *self.status_error.lock().unwrap() {
                        return Ok(Status::new(code, "fixture checkout error").into_http());
                    }
                    response(tokio_stream::once(wire(&pb::GitStatusResponse {
                        workspace_id: "fixture-workspace".into(),
                        root: "/fixture".into(),
                        branch_name: "fixture".into(),
                        is_git_repo: true,
                        ..Default::default()
                    })))
                }
                "WatchWorkerSummaries" => response(
                    tokio_stream::once(wire(&pb::WatchWorkerSummariesEvent {
                        snapshot: true,
                        ..Default::default()
                    }))
                    .chain(futures_util::stream::pending::<Bytes>()),
                ),
                "Query" => {
                    let mut input = request.into_body();
                    let frame = std::future::poll_fn(|cx| Pin::new(&mut input).poll_frame(cx))
                        .await
                        .unwrap()
                        .unwrap()
                        .into_data()
                        .unwrap();
                    let request = pb::FindQueryRequest::decode(&frame[5..]).unwrap();
                    let state = self.clone();
                    let messages = futures_util::stream::once(async move {
                        if request.text != "query 9" {
                            tokio::time::sleep(state.quiet).await;
                        }
                        state.find_completed.fetch_add(1, Relaxed);
                        wire(&pb::FindQueryResponse {
                            entries: vec![pb::FindEntry {
                                id: request.text,
                                ..Default::default()
                            }],
                            ..Default::default()
                        })
                    });
                    response_with(Box::pin(messages), None, Some(self))
                }
                "WatchCheckout" | "WatchBranches" | "WatchOverview" => response(
                    tokio_stream::once(wire(&pb::Stage7Cursor::default()))
                        .chain(futures_util::stream::pending::<Bytes>()),
                ),
                "Watch" if path.starts_with("/gitterm.agent.v6.Attention/") => response(
                    tokio_stream::once(wire(&pb::AttentionWatchEvent {
                        event: Some(pb::attention_watch_event::Event::Snapshot(
                            pb::AttentionSnapshot {
                                sessions: vec![pb::SessionAttention {
                                    session_uid: "fixture-session".into(),
                                    workspace_uid: "fixture-workspace".into(),
                                    running: self.chat_busy.load(Relaxed),
                                    ..Default::default()
                                }],
                                reset: true,
                                ..Default::default()
                            },
                        )),
                        cursor: Some(pb::AttentionCursor {
                            agent_epoch: "fixture-native-epoch".into(),
                            history: "fixture-native-history".into(),
                            seq: 1,
                        }),
                    }))
                    .chain(futures_util::stream::pending::<Bytes>()),
                ),
                "Watch" if !path.starts_with("/gitterm.agent.v6.WorkspaceCatalog/") => response(
                    tokio_stream::once(wire(&pb::Stage7Cursor::default()))
                        .chain(futures_util::stream::pending::<Bytes>()),
                ),
                "ReadFile" => {
                    Status::unavailable(format!("failure involved {REMOTE_TOKEN}")).into_http()
                }
                "Watch" => {
                    let start = self.start;
                    let every = self.quiet;
                    response(periodic(every, move |index| pb::CatalogWatchEvent {
                        event: Some(pb::catalog_watch_event::Event::DeltaJson(
                            Bytes::from(format!("{index}:{}", start.elapsed().as_nanos())).to_vec(),
                        )),
                    }))
                }
                "ClaudeChat" => {
                    let start = self.start;
                    response(periodic(self.quiet, move |seq| {
                        pb::ClaudeChatServerMessage {
                            event_json: start.elapsed().as_nanos().to_string(),
                            seq,
                            ..Default::default()
                        }
                    }))
                }
                "AttachTerminal" => {
                    let mut input = request.into_body();
                    let attach = match std::future::poll_fn(|cx| {
                        Pin::new(&mut input).poll_frame(cx)
                    })
                    .await
                    {
                        Some(Ok(frame)) => frame.into_data().ok().and_then(|frame| {
                            frame
                                .get(5..)
                                .and_then(|bytes| pb::TerminalInput::decode(bytes).ok())
                        }),
                        _ => None,
                    };
                    let Some(pb::terminal_input::Input::Attach(attach)) =
                        attach.and_then(|attach| attach.input)
                    else {
                        return Ok(Status::invalid_argument("fixture expected attach").into_http());
                    };
                    let fixture = self.clone();
                    let receive = tokio::spawn(async move {
                        while let Some(Ok(frame)) =
                            std::future::poll_fn(|cx| Pin::new(&mut input).poll_frame(cx)).await
                        {
                            if let Ok(data) = frame.into_data() {
                                if let Some(input) = data
                                    .get(5..)
                                    .and_then(|bytes| pb::TerminalInput::decode(bytes).ok())
                                {
                                    if let Some(pb::terminal_input::Input::Data(bytes)) =
                                        input.input
                                    {
                                        if let Some(pty) =
                                            fixture.persistent_pty.lock().unwrap().as_mut()
                                        {
                                            pty.input.write_all(&bytes).unwrap();
                                        }
                                    }
                                }
                            }
                        }
                    });
                    let output = if attach.session_id == "hot" {
                        pty_output(self.start, self.title_bench.lock().unwrap().clone())
                    } else {
                        let start = self.start;
                        let output = periodic(self.quiet, move |index| {
                            terminal_data(
                                format!("{index}:{}", start.elapsed().as_nanos()).into_bytes(),
                            )
                        });
                        let replay = wire(&pb::TerminalOutput {
                            output: Some(pb::terminal_output::Output::Replay(pb::TerminalReplay {
                                data: self
                                    .persistent_pty
                                    .lock()
                                    .unwrap()
                                    .as_ref()
                                    .map_or_else(Bytes::new, |pty| {
                                        pty.output.lock().unwrap().clone().into()
                                    }),
                                agent_instance: "remote-fixture".into(),
                                ..Default::default()
                            })),
                        });
                        Box::pin(tokio_stream::once(replay).chain(output))
                    };
                    response_with(output, Some(Running((), receive)), Some(self))
                }
                _ => Status::unimplemented("fixture method").into_http(),
            };
            Ok(response)
        })
    }

    fn calls(&self, method: &str) -> usize {
        self.paths
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.rsplit('/').next() == Some(method))
            .count()
    }

    async fn wait_for_calls(&self, method: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let called = self.called.notified();
                if self.calls(method) >= count {
                    return;
                }
                called.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {count} {method} calls"));
    }
}

pub(super) fn serve_tls_fixture(listener: TcpListener, identity: Identity) -> impl Drop {
    Upstream::serve_on(listener, Duration::from_secs(1), false, Some(identity))
}

struct PersistentPty {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    input: Box<dyn Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl PersistentPty {
    fn start() -> Self {
        let pair = portable_pty::native_pty_system()
            .openpty(Default::default())
            .unwrap();
        let child = pair
            .slave
            .spawn_command(portable_pty::CommandBuilder::new("/bin/cat"))
            .unwrap();
        let input = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let output = Arc::new(Mutex::new(Vec::new()));
        let replay = output.clone();
        std::thread::spawn(move || {
            let mut bytes = [0; 128];
            while let Ok(size) = reader.read(&mut bytes) {
                if size == 0 {
                    break;
                }
                replay.lock().unwrap().extend_from_slice(&bytes[..size]);
            }
        });
        Self {
            child,
            input,
            output,
            _master: pair.master,
        }
    }
}

impl Drop for PersistentPty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Payload = Pin<Box<dyn Stream<Item = Bytes> + Send>>;

fn terminal_data(buffer: Vec<u8>) -> pb::TerminalOutput {
    pb::TerminalOutput {
        output: Some(pb::terminal_output::Output::Data(buffer.into())),
    }
}

type TitleBench = (Arc<crate::agentd::attention_service::AttentionHub>, bool);

fn pty_output(start: Instant, titles: Option<TitleBench>) -> Payload {
    let (send, receive) = mpsc::channel(8);
    std::thread::spawn(move || {
        let pair = portable_pty::native_pty_system()
            .openpty(Default::default())
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new("/usr/bin/head");
        command.args(["-c", &BENCH_BYTES.to_string(), "/dev/zero"]);
        let mut child = pair.slave.spawn_command(command).unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        drop(pair.slave);
        let mut parser = titles.map(|(hub, enabled)| {
            crate::agentd::sessions::attention_bench_parser(enabled.then_some(hub))
        });
        for frame in 0..BENCH_BYTES / CHUNK {
            let mut buffer = vec![0; CHUNK + 8];
            if reader.read_exact(&mut buffer[8..]).is_err() {
                break;
            }
            buffer[..8].copy_from_slice(&(start.elapsed().as_nanos() as u64).to_le_bytes());
            if let Some(parser) = &mut parser {
                // A title edge every 4 MiB, carried in the same frame as output.
                if frame % 64 == 0 {
                    let osc = if frame % 128 == 0 {
                        "\x1b]0;◐ Fixture\x07"
                    } else {
                        "\x1b]2;✳ Fixture\x07"
                    };
                    buffer[8..8 + osc.len()].copy_from_slice(osc.as_bytes());
                }
                parser(&buffer[8..]);
            }
            if send.blocking_send(wire(&terminal_data(buffer))).is_err() {
                break;
            }
        }
        drop(reader);
        drop(pair.master);
        let _ = child.wait();
    });
    Box::pin(tokio_stream::wrappers::ReceiverStream::new(receive))
}

fn wire(message: &impl Message) -> Bytes {
    let mut frame = prost::bytes::BytesMut::with_capacity(message.encoded_len() + 5);
    frame.put_u8(0);
    frame.put_u32(message.encoded_len() as u32);
    message.encode(&mut frame).unwrap();
    frame.freeze()
}

fn periodic<T: Message>(
    every: Duration,
    message: impl Fn(u64) -> T + Send + 'static,
) -> impl Stream<Item = Bytes> + Send {
    let mut index = 0;
    tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(every)).map(move |_| {
        index += 1;
        wire(&message(index))
    })
}

struct FixtureBody {
    messages: Payload,
    trailers: bool,
    _input: Option<Running<()>>,
    active: Option<Arc<Upstream>>,
}

impl Drop for FixtureBody {
    fn drop(&mut self) {
        if let Some(state) = &self.active {
            state
                .active
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Body for FixtureBody {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        match self.messages.as_mut().poll_next(cx) {
            Poll::Ready(Some(data)) => Poll::Ready(Some(Ok(Frame::data(data)))),
            Poll::Ready(None) if !self.trailers => {
                self.trailers = true;
                let mut trailers = http::HeaderMap::new();
                trailers.insert("grpc-status", "0".parse().unwrap());
                Poll::Ready(Some(Ok(Frame::trailers(trailers))))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn response(messages: impl Stream<Item = Bytes> + Send + 'static) -> http::Response<BoxBody> {
    response_with(Box::pin(messages), None, None)
}

fn response_with(
    messages: Payload,
    input: Option<Running<()>>,
    active: Option<Arc<Upstream>>,
) -> http::Response<BoxBody> {
    if let Some(state) = &active {
        state
            .active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    http::Response::builder()
        .header("content-type", "application/grpc")
        .body(boxed(FixtureBody {
            messages,
            trailers: false,
            _input: input,
            active,
        }))
        .unwrap()
}

#[derive(Clone)]
struct WireAgent(Arc<Upstream>);
#[derive(Clone)]
struct WireCatalog(Arc<Upstream>);
impl NamedService for WireAgent {
    const NAME: &'static str = AGENT_SERVICE;
}
impl NamedService for WireCatalog {
    const NAME: &'static str = CATALOG_SERVICE;
}
#[derive(Clone)]
struct WireRepo(Arc<Upstream>);
#[derive(Clone)]
struct WireAttention(Arc<Upstream>);
#[derive(Clone)]
struct WireFind(Arc<Upstream>);
#[derive(Clone)]
struct WireMarks(Arc<Upstream>);
impl NamedService for WireRepo {
    const NAME: &'static str = "gitterm.agent.v6.Repo";
}
impl NamedService for WireAttention {
    const NAME: &'static str = "gitterm.agent.v6.Attention";
}
impl NamedService for WireFind {
    const NAME: &'static str = "gitterm.agent.v6.Find";
}
impl NamedService for WireMarks {
    const NAME: &'static str = "gitterm.agent.v6.ReviewMarks";
}

macro_rules! service {
    ($server:ty) => {
        impl Service<http::Request<BoxBody>> for $server {
            type Response = http::Response<BoxBody>;
            type Error = Infallible;
            type Future = BoxFuture<Self::Response, Self::Error>;
            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
            fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
                self.0.clone().request(request)
            }
        }
    };
}
service!(WireAgent);
service!(WireCatalog);
service!(WireRepo);
service!(WireAttention);
service!(WireFind);
service!(WireMarks);

fn selected<T>(message: T, proof: Option<&str>) -> Request<T> {
    let mut request = Request::new(message);
    let metadata = request.metadata_mut();
    metadata.insert(CONNECTION, "fixture".parse().unwrap());
    metadata.insert(
        gitterm_core::stage4::STORES_HEADER,
        "d,p,n".parse().unwrap(),
    );
    if let Some(proof) = proof {
        metadata.insert(DEVICE, proof.parse().unwrap());
    }
    request
}

fn direct(local: &Local) -> RemoteAgentBackend {
    RemoteAgentBackend::new(local.remote.clone(), |_| Ok(REMOTE_TOKEN.into()), "fixture")
}

async fn relayed(local: &Local) -> RemoteAgentBackend {
    let session = local.open().await;
    session
        .owner_backend(local.remote.clone())
        .for_connection(local.remote.clone())
        .unwrap()
}

#[tokio::test]
async fn prepare_image_crosses_relay_at_supported_sizes() {
    use crate::agentd::server::serve_bound;
    use base64::{engine::general_purpose::STANDARD, Engine};

    let root = tempfile::tempdir().unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = Local::new(upstream.local_addr().unwrap()).await;
    let agent =
        GitTermAgentService::new("Upstream fixture".into()).with_artifacts_fixture(root.path());
    let _upstream = Running(
        (),
        tokio::spawn(async move {
            serve_bound(
                agent,
                Arc::new(REMOTE_TOKEN.into()),
                Arc::new("fixture-upstream-owner".into()),
                upstream,
            )
            .await
            .unwrap();
        }),
    );
    let _relay = local
        .serve_configured(|agent| agent.with_artifacts_fixture(local.fixture.services.host.root()))
        .await;
    let backend = relayed(&local).await;

    for (width, height, noisy) in [(1100u16, 1100u16, true), (2800, 2808, false)] {
        let mut bytes = vec![0; 18 + usize::from(width) * usize::from(height) * 4];
        bytes[2] = 2;
        bytes[12..14].copy_from_slice(&width.to_le_bytes());
        bytes[14..16].copy_from_slice(&height.to_le_bytes());
        bytes[16..18].copy_from_slice(&[32, 0x28]);
        if noisy {
            // Generate an incompressible, translucent PNG larger than tonic's
            // default decoder limit but within the image payload budget.
            let mut seed = 1u32;
            for pixel in bytes[18..].as_chunks_mut::<4>().0 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *pixel = seed.to_le_bytes();
            }
        } else {
            assert!(bytes.len() > 30 * 1024 * 1024 - 20 * 1024);
        }
        let response = backend
            .prepare_image(pb::PrepareImageRequest {
                request_id: format!("fixture-{width}"),
                bytes,
                media_type: "image/png".into(),
            })
            .await
            .unwrap();
        assert_eq!(response.media_type, "image/png");
        if noisy {
            assert!(response.data.len() > 4 * 1024 * 1024);
        }
        let png = STANDARD.decode(response.data).unwrap();
        let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
        assert_eq!(
            image.width().max(image.height()),
            u32::from(height.min(1568))
        );
    }
}

#[tokio::test]
async fn relay_owner_only() {
    let upstream = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(upstream.0 .0).await;
    let serving = local.serve().await;
    let channel = local_owner::channel(serving.0, LOCAL_TOKEN.into(), None)
        .await
        .unwrap();
    let mut client = pb::git_term_agent_client::GitTermAgentClient::new(channel);
    let denied = client
        .handshake(selected(pb::HandshakeRequest::default(), None))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    let denied = client
        .handshake(selected(
            pb::HandshakeRequest::default(),
            Some("invalid-device"),
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::Unauthenticated);
    let bound = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = bound.local_addr().unwrap();
    let bearer_server = tokio::spawn(async move {
        crate::agentd::server::serve_bound(
            GitTermAgentService::new("Shared fixture".into()),
            Arc::new(REMOTE_TOKEN.into()),
            Arc::new(LOCAL_TOKEN.into()),
            bound,
        )
        .await
        .unwrap()
    });
    let _bearer_server = Running((), bearer_server);
    let channel = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(channel) =
                gitterm_core::remote::client::connect_channel(&format!("http://{public}")).await
            {
                break channel;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut bearer = pb::git_term_agent_client::GitTermAgentClient::new(channel);
    for token in [REMOTE_TOKEN, "synthetic-paired-phone", LOCAL_TOKEN] {
        let mut request = selected(
            pb::HandshakeRequest::default(),
            Some(&local.fixture.proofs[0]),
        );
        request
            .metadata_mut()
            .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        assert_eq!(
            bearer.handshake(request).await.unwrap_err().code(),
            Code::PermissionDenied
        );
    }
    assert!(upstream.0 .1.seen.lock().unwrap().is_empty());
    assert_eq!(
        relayed(&local).await.handshake().await.unwrap().agent_name,
        "Fixture upstream"
    );
}

#[tokio::test]
async fn relay_strips_credentials() {
    let upstream = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(upstream.0 .0).await;
    let serving = local.serve().await;
    let channel = local_owner::channel(serving.0, LOCAL_TOKEN.into(), None)
        .await
        .unwrap();
    let mut client = pb::git_term_agent_client::GitTermAgentClient::new(channel);
    let mut request = selected(
        pb::HandshakeRequest::default(),
        Some(&local.fixture.proofs[0]),
    );
    request.metadata_mut().insert(
        AUTHORIZATION,
        "Bearer fake-client-authorization".parse().unwrap(),
    );
    request.metadata_mut().insert(
        metadata::WORKSPACE_UID_SELECTOR,
        "fixture-workspace".parse().unwrap(),
    );
    request.metadata_mut().insert(
        metadata::PHONE_CAPABILITIES,
        "fixture-phone".parse().unwrap(),
    );
    request
        .metadata_mut()
        .insert(metadata::CHAT_EXTERNAL_RUNS_HEADER, "1".parse().unwrap());
    request
        .metadata_mut()
        .insert("fake-client-header", "discard".parse().unwrap());
    client.handshake(request).await.unwrap();
    let seen = upstream.0 .1.seen.lock().unwrap();
    let headers = seen
        .iter()
        .find(|headers| headers.contains_key(metadata::WORKSPACE_UID_SELECTOR))
        .unwrap();
    assert_eq!(headers.get_all(AUTHORIZATION).iter().count(), 1);
    assert_eq!(headers[AUTHORIZATION], "Bearer synthetic-relay-upstream");
    assert_eq!(
        headers[metadata::WORKSPACE_UID_SELECTOR],
        "fixture-workspace"
    );
    assert_eq!(headers[metadata::CHAT_EXTERNAL_RUNS_HEADER], "1");
    for key in [
        CONNECTION,
        DEVICE,
        metadata::PHONE_CAPABILITIES,
        "fake-client-header",
    ] {
        assert!(!headers.contains_key(key), "{key}");
    }
}

#[tokio::test]
async fn list_is_redacted() {
    let upstream = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(upstream.0 .0).await;
    let _serving = local.serve().await;
    let session = local.open().await;
    let list = session.connections().await.unwrap();
    let mut watch = session.watch_connections().await.unwrap();
    let event = watch.message().await.unwrap().unwrap();
    assert_eq!(list.rows.len(), 1);
    assert!(matches!(
        event.event,
        Some(pb::connections_event::Event::Snapshot(_))
    ));
    let backend = relayed(&local).await;
    let error = backend
        .read_file(
            "test".into(),
            "/fixture".into(),
            "/fixture/file".into(),
            100,
        )
        .await
        .unwrap_err();
    let error = error.to_string();
    assert!(error.contains("Remote agent request failed"), "{error}");
    for output in [format!("{list:?}"), format!("{event:?}"), error] {
        assert!(!output.contains(REMOTE_TOKEN));
        assert!(!output.contains(LOCAL_TOKEN));
    }
}

#[tokio::test]
async fn missing_endpoint() {
    let never = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = Local::new(never.local_addr().unwrap()).await;
    drop(never);
    let _serving = local.serve().await;
    let session = local.open().await;
    let result = session.test_connection("fixture".into()).await.unwrap();
    assert!(!result.ok);
    assert_eq!(result.error, "Remote agent is unavailable");
    assert_eq!(session.connections().await.unwrap().rows.len(), 1);
}

type OpenTerminal = (
    mpsc::Sender<pb::TerminalInput>,
    tonic::Streaming<pb::TerminalOutput>,
);

async fn open_terminals(channel: Channel, proof: &str, count: usize) -> Vec<OpenTerminal> {
    let mut client = pb::git_term_agent_client::GitTermAgentClient::new(channel);
    let mut streams = Vec::new();
    for _ in 0..count {
        let (send, input) = mpsc::channel(2);
        send.send(pb::TerminalInput {
            input: Some(pb::terminal_input::Input::Attach(pb::AttachRequest {
                placement: None,
                session_id: "quiet".into(),
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let input = tokio_stream::wrappers::ReceiverStream::new(input);
        let output = client.attach_terminal(selected(input, Some(proof))).await;
        if streams.len() == STREAM_LIMIT {
            assert_eq!(output.unwrap_err().code(), Code::ResourceExhausted);
            break;
        }
        streams.push((send, output.unwrap().into_inner()));
    }
    streams
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_stream_cap() {
    let upstream = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(upstream.0 .0).await;
    let serving = local.serve().await;
    let channel = local_owner::channel(serving.0, LOCAL_TOKEN.into(), None)
        .await
        .unwrap();
    let mut streams = open_terminals(channel, &local.fixture.proofs[0], STREAM_LIMIT + 1).await;
    assert_eq!(streams.len(), STREAM_LIMIT);
    for (_, stream) in &mut streams {
        assert!(stream.message().await.unwrap().is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_cap_slot_freed() {
    let upstream = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(upstream.0 .0).await;
    let serving = local.serve().await;
    let channel = local_owner::channel(serving.0, LOCAL_TOKEN.into(), None)
        .await
        .unwrap();
    let streams = open_terminals(channel.clone(), &local.fixture.proofs[0], STREAM_LIMIT + 1).await;
    drop(streams);
    drop(channel);
    tokio::time::timeout(Duration::from_secs(5), async {
        while upstream
            .0
             .1
            .active
            .load(std::sync::atomic::Ordering::Relaxed)
            != 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let channel = local_owner::channel(serving.0, LOCAL_TOKEN.into(), None)
        .await
        .unwrap();
    assert_eq!(
        open_terminals(channel, &local.fixture.proofs[0], STREAM_LIMIT + 1)
            .await
            .len(),
        STREAM_LIMIT
    );
}

#[tokio::test]
async fn relay_reattach_after_agent_restart() {
    let upstream = Upstream::start(Duration::from_millis(100)).await;
    *upstream.0 .1.persistent_pty.lock().unwrap() = Some(PersistentPty::start());
    let local = Local::new(upstream.0 .0).await;
    let serving = local.serve().await;
    let backend = relayed(&local).await;
    let (input, mut output) = backend
        .attach_terminal("fixture-pty".into(), 80, 25)
        .await
        .unwrap();
    assert!(matches!(
        output.next().await.unwrap().unwrap(),
        TerminalRecv::Replay { .. }
    ));
    input
        .send(gitterm_core::remote::client::TerminalSend::Data(
            b"kept PTY\n".to_vec(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let received = upstream
                .0
                 .1
                .persistent_pty
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .output
                .lock()
                .unwrap()
                .windows(8)
                .any(|bytes| bytes == b"kept PTY");
            if received {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(serving);
    tokio::time::timeout(Duration::from_secs(5), async {
        while output.next().await.is_some_and(|frame| frame.is_ok()) {}
    })
    .await
    .unwrap();
    drop(input);
    drop(output);
    let _restarted = local.serve().await;
    let (_, mut output) = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(attach) = backend.attach_terminal("fixture-pty".into(), 80, 25).await {
                break attach;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    match output.next().await.unwrap().unwrap() {
        TerminalRecv::Replay { data, .. } => {
            assert!(data.windows(8).any(|bytes| bytes == b"kept PTY"));
            let mut pty = upstream.0 .1.persistent_pty.lock().unwrap();
            assert!(pty.as_mut().unwrap().child.try_wait().unwrap().is_none());
        }
        _ => panic!("expected remote terminal replay"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "60-second sustained relay fixture"]
async fn relay_streams() {
    let upstream = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(upstream.0 .0).await;
    let _serving = local.serve().await;
    let backend = relayed(&local).await;
    let mut catalog = backend.watch_catalog().await.unwrap();
    let (_input, mut terminal) = backend
        .attach_terminal("quiet".into(), 80, 25)
        .await
        .unwrap();
    assert!(matches!(
        terminal.next().await.unwrap().unwrap(),
        TerminalRecv::Replay { .. }
    ));
    let start = Instant::now();
    for expected in 1..=61 {
        let event = catalog.message().await.unwrap().unwrap().event.unwrap();
        let pb::catalog_watch_event::Event::DeltaJson(payload) = event else {
            panic!("catalog event")
        };
        let TerminalRecv::Data(data) = terminal.next().await.unwrap().unwrap() else {
            panic!("terminal data")
        };
        let prefix = format!("{expected}:");
        assert!(data.starts_with(prefix.as_bytes()));
        assert!(payload.starts_with(prefix.as_bytes()));
    }
    assert!(start.elapsed() >= Duration::from_secs(60));
}

struct Bench {
    mb_per_second: f64,
    terminal_p95: f64,
    chat_p95: f64,
    quiet_p95: f64,
}

fn p95(samples: &mut [f64]) -> f64 {
    assert!(!samples.is_empty());
    samples.sort_by(f64::total_cmp);
    samples[(samples.len() * 95).div_ceil(100) - 1]
}

async fn bench(
    backend: &RemoteAgentBackend,
    mut chat: tonic::Streaming<pb::ClaudeChatServerMessage>,
    clock: Instant,
) -> Bench {
    let mut background = Vec::new();
    for _ in 0..67 {
        background.push(
            backend
                .attach_terminal("parked".into(), 80, 25)
                .await
                .unwrap(),
        );
    }
    let (_quiet_input, mut quiet) = backend
        .attach_terminal("quiet".into(), 80, 25)
        .await
        .unwrap();
    let (_hot_input, mut hot) = backend.attach_terminal("hot".into(), 80, 25).await.unwrap();
    let start = Instant::now();
    let start_offset = clock.elapsed().as_nanos();
    let mut received = 0;
    let mut terminal = Vec::new();
    let mut quiet_times = Vec::new();
    let mut chat_times = Vec::new();
    while received < BENCH_BYTES {
        tokio::select! {
            frame = hot.next() => {
                let TerminalRecv::Data(data) = frame.expect("hot stream ended").unwrap() else {
                    panic!("unexpected hot terminal frame");
                };
                let stamped = u64::from_le_bytes(data[..8].try_into().unwrap());
                terminal.push((clock.elapsed().as_nanos() - u128::from(stamped)) as f64 / 1e6);
                received += data.len() - 8;
            }
            frame = quiet.next() => {
                if let TerminalRecv::Data(data) = frame.expect("quiet stream ended").unwrap() {
                    let (_, stamp) = std::str::from_utf8(&data).unwrap().split_once(':').unwrap();
                    let stamp = stamp.parse::<u128>().unwrap();
                    if stamp >= start_offset {
                        quiet_times.push((clock.elapsed().as_nanos() - stamp) as f64 / 1e6);
                    }
                }
            }
            event = chat.message() => {
                let stamp = event.unwrap().unwrap().event_json.parse::<u128>().unwrap();
                if stamp >= start_offset {
                    chat_times.push((clock.elapsed().as_nanos() - stamp) as f64 / 1e6);
                }
            }
        }
    }
    assert_eq!(received, BENCH_BYTES);
    let mb_per_second = 256.0 / start.elapsed().as_secs_f64();
    drop(background);
    Bench {
        mb_per_second,
        terminal_p95: p95(&mut terminal),
        chat_p95: p95(&mut chat_times),
        quiet_p95: p95(&mut quiet_times),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measured loopback relay gate, run in isolation"]
async fn relay_bench() {
    let upstream = Upstream::start(Duration::from_millis(100)).await;
    let local = Local::new(upstream.0 .0).await;
    let serving = local.serve().await;
    let direct = direct(&local);
    let relayed = relayed(&local).await;
    let connect = || tokio_stream::pending::<pb::ClaudeChatClientMessage>();
    let direct_channel = gitterm_core::remote::client::connect_channel(&local.remote.endpoint)
        .await
        .unwrap();
    let mut direct_chat = pb::git_term_agent_client::GitTermAgentClient::new(direct_channel);
    let mut request = Request::new(connect());
    direct.authorize(&mut request).unwrap();
    let direct_events = direct_chat.claude_chat(request).await.unwrap().into_inner();
    let direct = bench(&direct, direct_events, upstream.0 .1.start).await;

    let channel = local_owner::channel(serving.0, LOCAL_TOKEN.into(), None)
        .await
        .unwrap();
    let mut relay_chat = pb::git_term_agent_client::GitTermAgentClient::new(channel);
    let relay_events = relay_chat
        .claude_chat(selected(connect(), Some(&local.fixture.proofs[0])))
        .await
        .unwrap()
        .into_inner();
    let relayed = bench(&relayed, relay_events, upstream.0 .1.start).await;
    let ratio = relayed.mb_per_second / direct.mb_per_second;
    eprintln!(
        "relay_bench (70 streams, 256 MiB PTY): direct {:.1} MiB/s, relay {:.1} MiB/s ({:.1}%); p95 ms direct/relay terminal {:.3}/{:.3}, chat {:.3}/{:.3}, quiet {:.3}/{:.3}",
        direct.mb_per_second, relayed.mb_per_second, ratio * 100.0,
        direct.terminal_p95, relayed.terminal_p95,
        direct.chat_p95, relayed.chat_p95,
        direct.quiet_p95, relayed.quiet_p95,
    );
    assert!(
        ratio >= 0.90,
        "relayed throughput was {:.1}% of direct",
        ratio * 100.0
    );
    for (direct, relayed) in [
        (direct.terminal_p95, relayed.terminal_p95),
        (direct.chat_p95, relayed.chat_p95),
        (direct.quiet_p95, relayed.quiet_p95),
    ] {
        assert!(
            relayed - direct <= 2.0,
            "relay added {:.3} ms at p95",
            relayed - direct
        );
    }
}

#[tokio::test]
async fn gpui_never_reads_token() {
    let upstream = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(upstream.0 .0).await;
    let _serving = local.serve().await;
    let inaccessible = local.fixture._dir.path().join("historical-token");
    std::fs::create_dir(&inaccessible).unwrap();
    let session = local.open().await;
    let config = RemoteAgentClientConfig {
        token_ref: format!("file:{}", inaccessible.display()),
        ..local.remote.clone()
    };
    let backend = session
        .owner_backend(config.clone())
        .for_connection(config)
        .unwrap();
    assert_eq!(
        backend.handshake().await.unwrap().agent_name,
        "Fixture upstream"
    );
    assert!(backend.config().token_ref.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measured 70-stream terminal title gate, run in isolation"]
async fn title_tracker_bench() {
    use crate::agentd::attention_service::bench_hub;

    let upstream = Upstream::start(Duration::from_millis(100)).await;
    let local = Local::new(upstream.0 .0).await;
    let serving = local.serve().await;
    let direct = direct(&local);
    let relayed = relayed(&local).await;
    let (_fixture, hub) = bench_hub().await;
    let mut samples = [[Vec::new(), Vec::new()], [Vec::new(), Vec::new()]];
    for round in 0..6 {
        for (route, backend) in [&direct, &relayed].into_iter().enumerate() {
            for enabled in [round % 2 == 1, round % 2 == 0] {
                *upstream.0 .1.title_bench.lock().unwrap() = Some((hub.clone(), enabled));
                let channel = if route == 0 {
                    gitterm_core::remote::client::connect_channel(&local.remote.endpoint)
                        .await
                        .unwrap()
                } else {
                    local_owner::channel(serving.0, LOCAL_TOKEN.into(), None)
                        .await
                        .unwrap()
                };
                let connect = tokio_stream::pending::<pb::ClaudeChatClientMessage>();
                let request = if route == 0 {
                    let mut request = Request::new(connect);
                    direct.authorize(&mut request).unwrap();
                    request
                } else {
                    selected(connect, Some(&local.fixture.proofs[0]))
                };
                let chat = pb::git_term_agent_client::GitTermAgentClient::new(channel)
                    .claude_chat(request)
                    .await
                    .unwrap()
                    .into_inner();
                let sample = bench(backend, chat, upstream.0 .1.start).await;
                if round != 0 {
                    samples[route][usize::from(enabled)].push(sample);
                }
            }
        }
    }
    let mut passed = true;
    for (route, [off, on]) in ["direct", "relay"].into_iter().zip(samples) {
        let median = |samples: &[Bench], field: fn(&Bench) -> f64| {
            let mut values: Vec<_> = samples.iter().map(field).collect();
            values.sort_by(f64::total_cmp);
            values[values.len() / 2]
        };
        let off_rate = median(&off, |sample| sample.mb_per_second);
        let on_rate = median(&on, |sample| sample.mb_per_second);
        let off_p95 = median(&off, |sample| sample.terminal_p95);
        let on_p95 = median(&on, |sample| sample.terminal_p95);
        eprintln!(
            "title_tracker_bench {route} (5 pairs, median): {:.2}/{:.2} MiB/s off/on ({:.2}%), p95 {:.3}/{:.3} ms (added {:+.3} ms)",
            off_rate, on_rate, on_rate / off_rate * 100.0, off_p95, on_p95, on_p95 - off_p95,
        );
        passed &= on_rate >= 0.98 * off_rate && on_p95 - off_p95 <= 0.5;
    }
    assert!(
        passed,
        "title tracker missed the local throughput or latency bar"
    );
}

fn stage7<T>(mut request: Request<T>) -> Request<T> {
    request
        .metadata_mut()
        .insert(metadata::STAGE7_CAPABILITY, "v1".parse().unwrap());
    request
}

async fn proven(address: std::net::SocketAddr) -> Channel {
    local_owner::channel(address, LOCAL_TOKEN.into(), None)
        .await
        .unwrap()
}

fn worker_watch() -> pb::WatchWorkerSummariesRequest {
    pb::WatchWorkerSummariesRequest {
        workspace_uids: vec!["fixture-workspace".into()],
        from: None,
    }
}

async fn health(
    watch: &mut tonic::Streaming<pb::HostsWatchEvent>,
    state: pb::HostConnectionState,
) -> pb::HostConnectionHealth {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = watch.message().await.unwrap().unwrap();
            if let Some(row) = event.rows.into_iter().find(|row| row.state == state as i32) {
                return row;
            }
        }
    })
    .await
    .unwrap()
}

fn health_request(proof: Option<&str>) -> Request<pb::HostsWatchRequest> {
    let mut request = stage7(selected(pb::HostsWatchRequest::default(), proof));
    request.metadata_mut().remove(CONNECTION);
    request
}

#[tokio::test]
async fn incompatible_capability_update_agent() {
    let remote = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let mut find = pb::find_client::FindClient::new(channel);
    let result = find
        .query(stage7(selected(
            pb::FindQueryRequest::default(),
            Some(&local.fixture.proofs[0]),
        )))
        .await
        .unwrap_err();
    assert_eq!(result.code(), Code::FailedPrecondition);
    assert_eq!(result.message(), "Update agent");
    assert_eq!(result.details(), b"update_required");
    assert!(remote
        .0
         .1
        .paths
        .lock()
        .unwrap()
        .iter()
        .all(|path| path.ends_with("/Handshake")));
}

#[tokio::test]
async fn remote_find_supersedes() {
    use gitterm_core::remote::find::Keystrokes;
    use std::sync::atomic::Ordering::Relaxed;

    let remote = Upstream::start_kind(Duration::from_secs(5), true).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let proof = local.fixture.proofs[0].clone();
    let client = pb::find_client::FindClient::new(channel);
    let mut keystrokes = Keystrokes::default();
    let start = Instant::now();
    let mut query: Option<tokio::task::JoinHandle<_>> = None;
    let (render, mut rendered) = mpsc::unbounded_channel();
    for index in 0..10 {
        let at = start + Duration::from_millis(30 * index);
        tokio::time::sleep_until(at.into()).await;
        if let Some(previous) = query.take() {
            previous.abort();
            assert!(previous.await.unwrap_err().is_cancelled());
        }
        let delay = keystrokes.delay(at);
        let mut client = client.clone();
        let render = render.clone();
        let proof = proof.clone();
        query = Some(tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let response = client
                .query(stage7(selected(
                    pb::FindQueryRequest {
                        text: format!("query {index}"),
                        ..Default::default()
                    },
                    Some(&proof),
                )))
                .await
                .unwrap()
                .into_inner();
            render.send(response.entries[0].id.clone()).unwrap();
        }));
        if index == 0 {
            remote.0 .1.wait_for_calls("Query", 1).await;
        }
    }
    tokio::time::timeout(Duration::from_secs(2), query.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rendered.try_recv().unwrap(), "query 9");
    assert!(rendered.try_recv().is_err());
    let upstream = &remote.0 .1;
    assert!(upstream.calls("Query") >= 2);
    assert!(upstream.find_completed.load(Relaxed) <= 3);
    tokio::time::timeout(Duration::from_secs(2), async {
        while upstream.active.load(Relaxed) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the relay must drop superseded host responses");
    assert_eq!(upstream.find_completed.load(Relaxed), 1);
}

#[tokio::test]
async fn remote_rename_and_loss() {
    let remote = Upstream::start_kind(Duration::from_secs(1), true).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let mut hosts = pb::hosts_client::HostsClient::new(channel);
    let mut watch = hosts
        .watch(health_request(Some(&local.fixture.proofs[0])))
        .await
        .unwrap()
        .into_inner();
    let online = health(&mut watch, pb::HostConnectionState::Connected).await;
    assert_eq!(online.connection_id, "fixture");
    assert_eq!(online.agent_version, "fixture-version");
    assert!(online.capabilities.contains(&"repo_feed_v1".into()));
    let store = local.fixture.services.host.connections().unwrap();
    let mut row = store.row("fixture").unwrap().message("fixture");
    row.name = "Renamed fixture".into();
    store
        .upsert(
            "fixture",
            pb::ConnectionUpsertRequest {
                request_id: "rename".into(),
                row: Some(row),
                credential: None,
            },
        )
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), watch.message())
            .await
            .is_err()
    );
    remote.0 .1.shutdown.cancel();
    let offline = health(&mut watch, pb::HostConnectionState::Unavailable).await;
    assert_eq!(online.connection_id, offline.connection_id);
    assert_eq!(offline.capabilities, online.capabilities);
    assert_eq!(offline.last_error, "Remote agent is unavailable");
}

#[tokio::test]
async fn hosts_watch_recovers_a_host_that_was_down_when_opened() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let local = Local::new(address).await;
    let serving = local.serve().await;
    let mut hosts = pb::hosts_client::HostsClient::new(proven(serving.0).await);
    let mut watch = hosts
        .watch(health_request(Some(&local.fixture.proofs[0])))
        .await
        .unwrap()
        .into_inner();
    let down = health(&mut watch, pb::HostConnectionState::Unavailable).await;
    let listener = TcpListener::bind(address).await.unwrap();
    let _remote = Upstream::serve(listener, Duration::from_secs(1), false);
    let up = health(&mut watch, pb::HostConnectionState::Connected).await;
    assert_eq!(up.connection_id, down.connection_id);
    assert_eq!(up.agent_version, "fixture-version");
    assert!(up.last_error.is_empty());
}

#[tokio::test]
async fn legacy_terminal_traffic_probes_a_restarted_host() {
    let mut remote = Upstream::start(Duration::from_secs(1)).await;
    let address = remote.0 .0;
    let local = Local::new(address).await;
    let (serving, services) = local.serve_with_services().await;
    let channel = proven(serving.0).await;
    let proof = &local.fixture.proofs[0];
    let mut hosts = pb::hosts_client::HostsClient::new(channel.clone());
    let mut watch = hosts
        .watch(health_request(Some(proof)))
        .await
        .unwrap()
        .into_inner();
    let up = health(&mut watch, pb::HostConnectionState::Connected).await;
    remote.0 .1.shutdown.cancel();
    (&mut remote.1).await.unwrap();
    let down = health(&mut watch, pb::HostConnectionState::Unavailable).await;
    assert_eq!(down.connection_id, up.connection_id);
    drop(watch);
    wait_for_transport_release(&services.relay).await;

    let listener = TcpListener::bind(address).await.unwrap();
    let remote = Upstream::serve(listener, Duration::from_secs(1), false);
    let mut terminal = open_terminals(channel.clone(), proof, 1).await;
    assert!(terminal[0].1.message().await.unwrap().is_some());
    // Only legacy traffic can trigger this handshake. No stage 7 RPC or
    // Hosts.Watch retry gets to the replacement server before the attach.
    remote.0 .1.wait_for_calls("Handshake", 1).await;
    let mut watch = hosts
        .watch(health_request(Some(proof)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        health(&mut watch, pb::HostConnectionState::Connected)
            .await
            .connection_id,
        up.connection_id,
    );
}

async fn wait_for_transport_release(relay: &super::relay::Relay) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while relay.has_transport("fixture") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the final subscriber must release the stage 7 transport");
}

#[tokio::test]
async fn credential_reference_resave_preserves_open_stream() {
    let remote = Upstream::start_kind(Duration::from_millis(25), true).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let proof = local.fixture.proofs[0].as_str();
    let store = local.fixture.services.host.connections().unwrap();
    let token = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(token.path(), REMOTE_TOKEN).unwrap();
    let reference = format!("file:{}", token.path().display());
    let save = |request_id: &str| {
        store
            .upsert(
                "fixture",
                pb::ConnectionUpsertRequest {
                    request_id: request_id.into(),
                    row: Some(store.row("fixture").unwrap().message("fixture")),
                    credential: Some(pb::connection_upsert_request::Credential::TokenRef(
                        reference.clone(),
                    )),
                },
            )
            .unwrap();
    };
    save("install-reference");
    let original = store.target("fixture").unwrap();
    let mut terminals = open_terminals(channel, proof, 1).await;
    assert!(terminals[0].1.message().await.unwrap().is_some());

    save("resave-reference");
    assert!(!original.changed.is_cancelled());
    assert!(terminals[0].1.message().await.unwrap().is_some());
    assert_eq!(remote.0 .1.calls("AttachTerminal"), 1);
}

#[tokio::test]
async fn credential_rotation_reattaches() {
    use std::sync::atomic::Ordering::Relaxed;

    let remote = Upstream::start_kind(Duration::from_millis(25), true).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let device = local.fixture.proofs[0].as_str();
    let proof = Some(device);
    let mut hosts = pb::hosts_client::HostsClient::new(channel.clone());
    let mut watch = hosts
        .watch(health_request(proof))
        .await
        .unwrap()
        .into_inner();
    let online = health(&mut watch, pb::HostConnectionState::Connected).await;

    let mut terminals = open_terminals(channel.clone(), device, 1).await;
    assert!(terminals[0].1.message().await.unwrap().is_some());
    let mut agent = pb::git_term_agent_client::GitTermAgentClient::new(channel);
    let mut stream = agent
        .watch_worker_summaries(stage7(selected(worker_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    assert!(stream.message().await.unwrap().unwrap().snapshot);
    let store = local.fixture.services.host.connections().unwrap();
    let original = store.target("fixture").unwrap();
    store
        .upsert(
            "fixture",
            pb::ConnectionUpsertRequest {
                request_id: "resave".into(),
                row: Some(store.row("fixture").unwrap().message("fixture")),
                credential: Some(pb::connection_upsert_request::Credential::Token(
                    REMOTE_TOKEN.into(),
                )),
            },
        )
        .unwrap();
    assert!(!original.changed.is_cancelled());
    assert!(terminals[0].1.message().await.unwrap().is_some());
    remote.0 .1.rotate.store(true, Relaxed);
    let row = store.row("fixture").unwrap().message("fixture");
    store
        .upsert(
            "fixture",
            pb::ConnectionUpsertRequest {
                request_id: "rotate".into(),
                row: Some(row),
                credential: Some(pb::connection_upsert_request::Credential::Token(
                    ROTATED_TOKEN.into(),
                )),
            },
        )
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(3), stream.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(ended.code(), Code::Unavailable);
    let ended = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match terminals[0].1.message().await {
                Ok(Some(_)) => {}
                other => break other.unwrap_err(),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ended.code(), Code::Unavailable);
    assert!(original.changed.is_cancelled());
    let reattached = health(&mut watch, pb::HostConnectionState::Connected).await;
    assert_eq!(reattached.connection_id, online.connection_id);
    let mut stream = agent
        .watch_worker_summaries(stage7(selected(worker_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    assert!(stream.message().await.unwrap().unwrap().snapshot);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn older_host_poll_only_while_subscribed() {
    use std::sync::atomic::Ordering::Relaxed;

    let remote = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(remote.0 .0).await;
    let (serving, services) = local.serve_with_services().await;
    let channel = proven(serving.0).await;
    let proof = Some(local.fixture.proofs[0].as_str());
    let mut attention = pb::attention_client::AttentionClient::new(channel.clone());
    let mut agent = pb::git_term_agent_client::GitTermAgentClient::new(channel.clone());
    let mut repo = pb::repo_client::RepoClient::new(channel);
    let upstream = &remote.0 .1;
    upstream.old_attention.store(true, Relaxed);
    upstream.chat_busy.store(true, Relaxed);
    assert_eq!(upstream.calls("ListWorkerSummaries"), 0);
    assert_eq!(upstream.calls("ListClaudeChats"), 0);
    let mut workers = agent
        .watch_worker_summaries(stage7(selected(worker_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    let first = workers.message().await.unwrap().unwrap();
    assert!(first.snapshot);
    assert_eq!(first.rows.len(), 1);
    // The row remains unchanged. Until the gate opens, only a viewer using
    // the existing worker feed can get its initial sample.
    let gate = upstream.worker_reads.write().await;
    let mut attention = attention
        .watch(stage7(selected(attention_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    let initial = tokio::time::timeout(Duration::from_secs(5), attention.message())
        .await
        .expect("attention must start from the worker sample already in the feed")
        .unwrap()
        .unwrap();
    assert!(matches!(
        initial.event,
        Some(pb::attention_watch_event::Event::Snapshot(snapshot))
            if snapshot.closed_session_uids.is_empty() && snapshot.sessions.iter().any(|row| row.running)
    ));
    drop(gate);
    let mut repo = repo
        .watch_checkout(stage7(selected(
            pb::RepoWatchCheckoutRequest {
                workspace_uid: "fixture-workspace".into(),
                checkout: "/fixture".into(),
                focused: true,
                ..Default::default()
            },
            proof,
        )))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(
        repo.message().await.unwrap().unwrap().update,
        Some(pb::repo_checkout_event::Update::Snapshot(_))
    ));
    drop(repo);
    drop(workers);
    let worker_polls = upstream.calls("ListWorkerSummaries");
    let chat_polls = upstream.calls("ListClaudeChats");
    upstream
        .wait_for_calls("ListWorkerSummaries", worker_polls + 1)
        .await;
    // Let the viewer's five-second notification grace pass through actual
    // polls before making an input edge.
    upstream
        .wait_for_calls("ListClaudeChats", chat_polls + 3)
        .await;
    upstream.needs_input.store(true, Relaxed);
    input_notice(&mut attention).await;
    upstream.chats_closed.store(true, Relaxed);
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let event = attention.message().await.unwrap().unwrap().event;
            if matches!(event, Some(pb::attention_watch_event::Event::ClosedSessionUid(uid))
                if uid == "fixture-session")
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        upstream.calls("Watch"),
        0,
        "Attention without closes must use the adapter"
    );
    drop(attention);
    wait_for_transport_release(&services.relay).await;
}

fn attention_watch() -> pb::AttentionWatchRequest {
    pb::AttentionWatchRequest {
        viewer_id: "fixture-viewer".into(),
        notify: true,
        from: None,
    }
}

async fn input_notice(stream: &mut tonic::Streaming<pb::AttentionWatchEvent>) {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let event = stream.message().await.unwrap().unwrap();
            if let Some(pb::attention_watch_event::Event::Notice(notice)) = event.event {
                assert_eq!(
                    notice.label,
                    gitterm_core::attention_notifications::INPUT_REQUIRED
                );
                break;
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn attention_upgrade_switches_sources_and_preserves_busy_state() {
    use pb::attention_watch_event::Event;
    use std::sync::atomic::Ordering::Relaxed;

    let remote = Upstream::start(Duration::from_secs(1)).await;
    let upstream = &remote.0 .1;
    upstream.old_attention.store(true, Relaxed);
    upstream.chat_busy.store(true, Relaxed);
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let proof = Some(local.fixture.proofs[0].as_str());
    let mut attention = pb::attention_client::AttentionClient::new(channel.clone());
    let mut legacy = attention
        .watch(stage7(selected(attention_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    let initial = legacy.message().await.unwrap().unwrap();
    assert!(matches!(initial.event, Some(Event::Snapshot(snapshot))
        if snapshot.closed_session_uids.is_empty() && snapshot.sessions[0].running));
    assert_eq!(upstream.calls("Watch"), 0);

    upstream.attention_closes.store(true, Relaxed);
    // A second health subscriber requests a verified handshake on the same
    // link, as a reconnect does after the upgraded agent starts.
    let mut hosts = pb::hosts_client::HostsClient::new(channel);
    let mut health_watch = hosts
        .watch(health_request(proof))
        .await
        .unwrap()
        .into_inner();
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let frame = health_watch.message().await.unwrap().unwrap();
            if frame.rows.iter().any(|row| {
                row.capabilities
                    .iter()
                    .any(|cap| cap == "attention_close_v1")
            }) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(3), legacy.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(ended.code(), Code::Unavailable);

    let mut request = attention_watch();
    request.from = initial.cursor;
    let mut native = attention
        .watch(stage7(selected(request, proof)))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(native.message().await.unwrap().unwrap().event,
        Some(Event::Snapshot(snapshot)) if snapshot.sessions[0].running && snapshot.closed_session_uids.is_empty()));
    assert_eq!(upstream.calls("Watch"), 1);
    let calls = upstream.calls("ListClaudeChats");
    assert!(
        tokio::time::timeout(Duration::from_millis(3200), native.message())
            .await
            .is_err()
    );
    assert_eq!(
        upstream.calls("ListClaudeChats"),
        calls,
        "the legacy adapter must stop before native delivery"
    );
}

#[tokio::test]
async fn older_catalog_and_checkout_streams_keep_their_slot_on_transient_failure() {
    let remote = Upstream::start(Duration::from_millis(25)).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let proof = Some(local.fixture.proofs[0].as_str());
    let mut hosts = pb::hosts_client::HostsClient::new(channel.clone());
    let mut watch = hosts
        .watch(health_request(proof))
        .await
        .unwrap()
        .into_inner();
    health(&mut watch, pb::HostConnectionState::Connected).await;
    let upstream = &remote.0 .1;
    *upstream.catalog_error.lock().unwrap() = Some(Code::Internal);
    *upstream.status_error.lock().unwrap() = Some(Code::ResourceExhausted);
    let mut catalog = pb::workspace_catalog_client::WorkspaceCatalogClient::new(channel.clone())
        .watch(stage7(selected(
            pb::CatalogSnapshotRequest::default(),
            proof,
        )))
        .await
        .unwrap()
        .into_inner();
    let mut repo = pb::repo_client::RepoClient::new(channel)
        .watch_checkout(stage7(selected(
            pb::RepoWatchCheckoutRequest {
                workspace_uid: "fixture-workspace".into(),
                checkout: "/fixture".into(),
                focused: true,
                ..Default::default()
            },
            proof,
        )))
        .await
        .unwrap()
        .into_inner();
    upstream.wait_for_calls("ListWorkspaces", 1).await;
    upstream.wait_for_calls("GitStatus", 1).await;
    // Leave the failed calls time to report their status before allowing recovery.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), watch.message())
            .await
            .is_err()
    );
    *upstream.catalog_error.lock().unwrap() = None;
    *upstream.status_error.lock().unwrap() = None;
    let (catalog, checkout) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(catalog.message(), repo.message())
    })
    .await
    .unwrap();
    assert!(matches!(
        catalog.unwrap().unwrap().event,
        Some(pb::catalog_watch_event::Event::Snapshot(_))
    ));
    assert!(matches!(
        checkout.unwrap().unwrap().update,
        Some(pb::repo_checkout_event::Update::Snapshot(_))
    ));
}

#[tokio::test]
async fn later_worker_rpc_failure_preserves_the_feed_until_it_recovers() {
    use std::sync::atomic::Ordering::Relaxed;

    let remote = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let proof = Some(local.fixture.proofs[0].as_str());
    let mut hosts = pb::hosts_client::HostsClient::new(channel.clone());
    let mut watch = hosts
        .watch(health_request(proof))
        .await
        .unwrap()
        .into_inner();
    health(&mut watch, pb::HostConnectionState::Connected).await;
    let mut agent = pb::git_term_agent_client::GitTermAgentClient::new(channel);
    let mut workers = agent
        .watch_worker_summaries(stage7(selected(worker_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    assert!(workers.message().await.unwrap().unwrap().snapshot);
    let upstream = &remote.0 .1;
    *upstream.worker_error.lock().unwrap() = Some(Code::Unavailable);
    health(&mut watch, pb::HostConnectionState::Unavailable).await;
    upstream.worker_changed.store(true, Relaxed);
    *upstream.worker_error.lock().unwrap() = None;
    let delta = tokio::time::timeout(Duration::from_secs(12), workers.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!delta.snapshot);
    assert_eq!(
        delta.rows[0].row.as_ref().unwrap().title,
        "Updated fixture worker"
    );

    *upstream.worker_error.lock().unwrap() = Some(Code::PermissionDenied);
    let denied = tokio::time::timeout(Duration::from_secs(12), workers.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
}

#[tokio::test]
async fn later_chat_rpc_failure_preserves_attention_until_it_recovers() {
    use std::sync::atomic::Ordering::Relaxed;

    let remote = Upstream::start(Duration::from_secs(1)).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let proof = Some(local.fixture.proofs[0].as_str());
    let mut hosts = pb::hosts_client::HostsClient::new(channel.clone());
    let mut watch = hosts
        .watch(health_request(proof))
        .await
        .unwrap()
        .into_inner();
    health(&mut watch, pb::HostConnectionState::Connected).await;
    let mut attention = pb::attention_client::AttentionClient::new(channel)
        .watch(stage7(selected(attention_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(
        attention.message().await.unwrap().unwrap().event,
        Some(pb::attention_watch_event::Event::Snapshot(snapshot)) if snapshot.closed_session_uids.is_empty()
    ));
    let upstream = &remote.0 .1;
    *upstream.chat_error.lock().unwrap() = Some(Code::Unavailable);
    health(&mut watch, pb::HostConnectionState::Unavailable).await;
    upstream.needs_input.store(true, Relaxed);
    *upstream.chat_error.lock().unwrap() = None;
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let event = attention.message().await.unwrap().unwrap();
            match event.event {
                Some(pb::attention_watch_event::Event::Session(session)) => {
                    assert_eq!(session.session_uid, "fixture-session");
                    assert_eq!(session.pending, 1);
                    break;
                }
                Some(pb::attention_watch_event::Event::ClosedSessionUid(_)) => {
                    panic!("failed poll closed a live chat")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the same attention stream must publish the recovered session");

    *upstream.chat_error.lock().unwrap() = Some(Code::Unauthenticated);
    let denied = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            match attention.message().await {
                Err(status) => break status,
                Ok(Some(_)) => {}
                Ok(None) => panic!("attention ended without reporting the permission error"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(denied.code(), Code::Unauthenticated);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relayed_stream_count_within_cap() {
    let remote = Upstream::start_kind(Duration::from_secs(1), true).await;
    let local = Local::new(remote.0 .0).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let device = local.fixture.proofs[0].as_str();
    let proof = Some(device);
    let terminals = open_terminals(channel.clone(), device, 70).await;
    let mut streams: Vec<Box<dyn std::any::Any>> = Vec::new();
    let mut agent = pb::git_term_agent_client::GitTermAgentClient::new(channel.clone());
    let mut attention = pb::attention_client::AttentionClient::new(channel.clone());
    let mut catalog = pb::workspace_catalog_client::WorkspaceCatalogClient::new(channel.clone());
    let mut repo = pb::repo_client::RepoClient::new(channel.clone());
    let mut find = pb::find_client::FindClient::new(channel.clone());
    let mut marks = pb::review_marks_client::ReviewMarksClient::new(channel.clone());
    for _ in 0..8 {
        for _ in 0..2 {
            streams.push(Box::new(
                catalog
                    .watch(stage7(selected(
                        pb::CatalogSnapshotRequest::default(),
                        proof,
                    )))
                    .await
                    .unwrap()
                    .into_inner(),
            ));
        }
        streams.push(Box::new(
            attention
                .watch(stage7(selected(
                    pb::AttentionWatchRequest::default(),
                    proof,
                )))
                .await
                .unwrap()
                .into_inner(),
        ));
        streams.push(Box::new(
            agent
                .watch_worker_summaries(stage7(selected(worker_watch(), proof)))
                .await
                .unwrap()
                .into_inner(),
        ));
        streams.push(Box::new(
            repo.watch_branches(stage7(selected(
                pb::RepoWatchBranchesRequest::default(),
                proof,
            )))
            .await
            .unwrap()
            .into_inner(),
        ));
        streams.push(Box::new(
            find.watch(stage7(selected(pb::FindWatchRequest::default(), proof)))
                .await
                .unwrap()
                .into_inner(),
        ));
        streams.push(Box::new(
            find.watch_overview(stage7(selected(
                pb::FindWatchOverviewRequest::default(),
                proof,
            )))
            .await
            .unwrap()
            .into_inner(),
        ));
        streams.push(Box::new(
            marks
                .watch(selected(pb::ReviewMarksRequest::default(), proof))
                .await
                .unwrap()
                .into_inner(),
        ));
    }
    for _ in 0..8 {
        streams.push(Box::new(
            repo.watch_checkout(stage7(selected(
                pb::RepoWatchCheckoutRequest::default(),
                proof,
            )))
            .await
            .unwrap()
            .into_inner(),
        ));
    }
    assert_eq!(terminals.len() + streams.len(), 142);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_summary_watch_two_agents_and_access_table() {
    use crate::agentd::{
        server::serve_bound,
        workspace_catalog::{initialize, Activation},
    };
    use gitterm_core::tasks::{
        ExecutorTarget, GitBase, NewTaskRecord, RepositoryIdentity, StoppingBoundary, TaskRecord,
        TaskStore, WorkspaceIdentity, WorkspaceLocationIdentity,
    };
    use pb::{git_term_agent_client::GitTermAgentClient, hosts_client::HostsClient};

    let fixture = fixture_with(b"{}", true).await;
    let root = fixture.services.host.root().to_owned();
    let temp = root.parent().unwrap();
    let source = temp.join("desktop");
    let task_source = temp.join("task-desktop");
    let home = temp.join("home");
    let catalog_root = temp.join("worker-catalog");
    for dir in [&task_source, &home, &catalog_root] {
        std::fs::create_dir(dir).unwrap();
    }
    let fixture_repo = temp.join("repo-fixture");
    let other_repo = temp.join("repo-other");
    let mut tasks = TaskStore::load(TaskStore::path_for_config_root(&task_source)).unwrap();
    for (id, title, name, path) in [
        ("fixture-task", "Scoped worker", "Fixture", &fixture_repo),
        ("other-task", "Other worker", "Other", &other_repo),
    ] {
        std::fs::create_dir(path).unwrap();
        tasks
            .insert(TaskRecord::new_draft(
                NewTaskRecord {
                    task_id: id.into(),
                    title: title.into(),
                    objective: "Fixture objective".into(),
                    workspace: WorkspaceIdentity {
                        name: name.into(),
                        location: WorkspaceLocationIdentity::Local {
                            directory: path.clone(),
                        },
                    },
                    repository: RepositoryIdentity {
                        common_dir: path.join(".git"),
                        remote_url: None,
                    },
                    issue: None,
                    base: GitBase {
                        reference: "main".into(),
                        commit: "abcdef".into(),
                    },
                    branch: format!("task/{id}"),
                    executor: ExecutorTarget::Local,
                    harness: None,
                    stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
                },
                "2026-01-01T00:00:00Z",
            ))
            .unwrap();
    }
    drop(tasks);
    let workspace = |name, uid, dir: &std::path::Path| {
        serde_json::json!({
            "name": name, "abbrev": name, "color": "Blue", "dir": dir,
            "workspace_uid": uid, "tabs": [],
        })
    };
    let document = serde_json::json!({
        "active_workspace": 0,
        "workspaces": [
            workspace("Fixture", "fixture-workspace", &fixture_repo),
            workspace("Other", "other-workspace", &other_repo),
        ],
    });
    initialize(
        &catalog_root,
        Activation {
            source: source.clone(),
            source_identity: None,
            backup: None,
            source_file: None,
            replaces: None,
        },
        document.as_object().unwrap().clone(),
    )
    .unwrap();
    let catalog = CatalogService::start(
        ImportPaths {
            source: source.clone(),
            agent: catalog_root,
            legacy_live_record: temp.join("gpui/live-activation.json"),
            backups: temp.join("backups"),
        },
        Arc::new("fixture-own-catalog".into()),
        Arc::new(REMOTE_TOKEN.into()),
        None,
    )
    .await
    .unwrap();
    let service = GitTermAgentService::new("Worker host".into())
        .with_workspace_config_root(source)
        .with_local_host(&root, "fixture-upstream-owner".into())
        .unwrap()
        .with_stage4_fixture(fixture.services.clone(), Some(catalog))
        .with_find_fixture(&task_source, &root, home);
    let owner = service.task_host().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = tokio::spawn(serve_bound(
        service.clone(),
        Arc::new(REMOTE_TOKEN.into()),
        Arc::new("fixture-upstream-owner".into()),
        listener,
    ));
    let local = Local::new(addr).await;
    let serving = local.serve().await;
    let channel = proven(serving.0).await;
    let shared = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(channel) = Channel::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect()
                .await
            {
                break channel;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let bound = local_owner_server::bind(&root).await.unwrap();
    let host_address = bound.local_addr().unwrap();
    let identity = fixture.services.identity.clone().unwrap();
    let host_listener = tokio::spawn(local_owner_server::serve(
        service,
        identity,
        Arc::new("fixture-upstream-owner".into()),
        bound,
    ));
    let owner_channel = local_owner::channel(host_address, "fixture-upstream-owner".into(), None)
        .await
        .unwrap();
    let proof = Some(local.fixture.proofs[0].as_str());
    let mut client = GitTermAgentClient::new(channel.clone());
    let mut watch = client
        .watch_worker_summaries(stage7(selected(worker_watch(), proof)))
        .await
        .unwrap()
        .into_inner();
    let first = watch.message().await.unwrap().unwrap();
    assert!(first.snapshot);
    assert_eq!(first.rows.len(), 1);
    assert_eq!(first.rows[0].row.as_ref().unwrap().title, "Scoped worker");

    let phones = crate::agentd::phones::PhoneRegistry::load(&root).unwrap();
    let pairing = phones
        .create_pairing("Fixture phone", crate::agentd::phones::PhoneScope::Act)
        .unwrap();
    let phone = phones.redeem(&pairing.code).unwrap();
    for (channel, proof, token, result) in [
        (
            owner_channel.clone(),
            Some(fixture.proofs[0].as_str()),
            "",
            Code::Ok,
        ),
        (owner_channel, None, "", Code::PermissionDenied),
        (shared.clone(), None, REMOTE_TOKEN, Code::Ok),
        (
            shared.clone(),
            None,
            phone.token.as_str(),
            Code::Unauthenticated,
        ),
    ] {
        let mut direct = GitTermAgentClient::new(channel);
        let mut request = stage7(selected(worker_watch(), proof));
        request.metadata_mut().remove(CONNECTION);
        if !token.is_empty() {
            request
                .metadata_mut()
                .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        }
        let response = direct.watch_worker_summaries(request).await;
        if result == Code::Ok {
            assert!(
                response
                    .unwrap()
                    .into_inner()
                    .message()
                    .await
                    .unwrap()
                    .unwrap()
                    .snapshot
            );
        } else {
            assert_eq!(response.unwrap_err().code(), result);
        }
    }
    let mut denied = worker_watch();
    denied.workspace_uids = vec!["unknown-workspace".into()];
    assert_eq!(
        client
            .watch_worker_summaries(stage7(selected(denied, proof)))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let mut local_hosts = HostsClient::new(channel);
    assert_eq!(
        local_hosts
            .watch(health_request(None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        local_hosts
            .watch(stage7(selected(pb::HostsWatchRequest::default(), proof)))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    for token in [REMOTE_TOKEN, phone.token.as_str()] {
        let mut request = stage7(Request::new(pb::HostsWatchRequest::default()));
        request
            .metadata_mut()
            .insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        assert_eq!(
            HostsClient::new(shared.clone())
                .watch(request)
                .await
                .unwrap_err()
                .code(),
            Code::Unimplemented
        );
    }

    let archive = |id: &str| pb::HostActionRequest {
        action: Some(pb::host_action_request::Action::ArchiveTask(
            pb::ArchiveTaskAction { task_id: id.into() },
        )),
    };
    owner.action(archive("other-task")).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), watch.message())
            .await
            .is_err()
    );
    owner.action(archive("fixture-task")).await.unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), watch.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!change.snapshot);
    assert_eq!(change.rows.len(), 1);
    assert_eq!(change.rows[0].workspace_uid, "fixture-workspace");
    assert_eq!(change.rows[0].row.as_ref().unwrap().state, "archived");
    let mut stale = worker_watch();
    stale.from = Some(pb::Stage7Cursor {
        agent_epoch: "restarted".into(),
        seq: 1,
        ..Default::default()
    });
    let reset = client
        .watch_worker_summaries(stage7(selected(stale, proof)))
        .await
        .unwrap()
        .into_inner()
        .message()
        .await
        .unwrap()
        .unwrap();
    assert!(reset.snapshot && reset.reset);
    owner.shutdown().await.unwrap();
    upstream.abort();
    host_listener.abort();
}
