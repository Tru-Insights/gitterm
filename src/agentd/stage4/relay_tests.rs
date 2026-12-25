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
use tokio::sync::mpsc;
use tokio_stream::{Stream, StreamExt};
use tonic::body::{boxed, BoxBody};
use tonic::codegen::{http, Body, BoxFuture, Bytes, Context, Pin, Poll, Service};
use tonic::server::NamedService;
use tonic::transport::{Channel, Server};
use tonic::{Code, Request, Status};

use super::relay::{AGENT_SERVICE, CATALOG_SERVICE, STREAM_LIMIT};
use super::rpc_tests::{fixture_with, Fixture};
use crate::agentd::local_owner_server;
use crate::agentd::protocol::v6 as pb;
use crate::agentd::server::GitTermAgentService;
use crate::agentd::workspace_catalog::{import::ImportPaths, rpc::CatalogService};

const LOCAL_TOKEN: &str = "synthetic-relay-owner";
const REMOTE_TOKEN: &str = "synthetic-relay-upstream";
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
        let root = fixture.services.host.root().parent().unwrap();
        let relay_catalog = root.join("relay-catalog");
        std::fs::create_dir(&relay_catalog).unwrap();
        let catalog = CatalogService::start(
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
        .unwrap();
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
            .with_stage4_fixture(services, Some(self.catalog.clone()));
        let task = tokio::spawn(async move {
            local_owner_server::serve(service, identity, Arc::new(LOCAL_TOKEN.into()), bound)
                .await
                .unwrap()
        });
        Running(address, task)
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
}

impl Upstream {
    async fn start(quiet: Duration) -> Running<(std::net::SocketAddr, Arc<Self>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Self {
            quiet,
            seen: Default::default(),
            start: Instant::now(),
            persistent_pty: Default::default(),
            active: Default::default(),
            title_bench: Default::default(),
        });
        let fixture = state.clone();
        let task = tokio::spawn(async move {
            Server::builder()
                .initial_connection_window_size(metadata::RELAY_CONNECTION_WINDOW)
                .initial_stream_window_size(metadata::RELAY_STREAM_WINDOW)
                .max_concurrent_streams(Some(1024))
                .add_service(WireAgent(fixture.clone()))
                .add_service(WireCatalog(fixture))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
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
            if request
                .headers()
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                != Some(concat!("Bearer ", "synthetic-relay-upstream"))
            {
                return Ok(
                    Status::unauthenticated("fixture requires the shared bearer").into_http(),
                );
            }
            self.seen.lock().unwrap().push(request.headers().clone());
            let response = match request.uri().path().rsplit('/').next().unwrap() {
                "Handshake" => {
                    let message = pb::HandshakeResponse {
                        agent_name: "Fixture upstream".into(),
                        protocol_version: 1,
                        ..Default::default()
                    };
                    response(tokio_stream::once(wire(&message)))
                }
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
    drop(bound);
    let bearer_server = tokio::spawn(async move {
        crate::agentd::server::serve_address(
            GitTermAgentService::new("Shared fixture".into()),
            Arc::new(REMOTE_TOKEN.into()),
            Arc::new(LOCAL_TOKEN.into()),
            public,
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
        .insert("fake-client-header", "discard".parse().unwrap());
    client.handshake(request).await.unwrap();
    let seen = upstream.0 .1.seen.lock().unwrap();
    let headers = &seen[0];
    assert_eq!(headers.get_all(AUTHORIZATION).iter().count(), 1);
    assert_eq!(headers[AUTHORIZATION], "Bearer synthetic-relay-upstream");
    assert_eq!(
        headers[metadata::WORKSPACE_UID_SELECTOR],
        "fixture-workspace"
    );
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
