use std::{
    convert::Infallible,
    future::{Ready, ready},
    net::Shutdown,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll},
};

use gitterm_core::{remote::lifecycle::update_refusal, stage4};
use tokio::{net::TcpListener, sync::oneshot};
use tokio_stream::{Stream, StreamExt as _};
use tonic::{
    Response,
    body::BoxBody,
    codegen::{BoxFuture, Service, http},
    server::{Grpc, NamedService, UnaryService},
    transport::Server,
};

use super::*;

#[path = "outage_tests.rs"]
mod outage;

const TOKEN: &str = "lifecycle-fixture-token";

#[derive(Clone)]
struct Handshake {
    calls: Arc<AtomicUsize>,
    version: &'static str,
    lifecycle: bool,
    preview_agent: bool,
}

impl NamedService for Handshake {
    const NAME: &'static str = pb::git_term_agent_server::SERVICE_NAME;
}

impl Service<http::Request<BoxBody>> for Handshake {
    type Response = http::Response<BoxBody>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
        assert!(request.uri().path().ends_with("/Handshake"));
        let fixture = self.clone();
        Box::pin(async move {
            let mut grpc = Grpc::new(tonic::codec::ProstCodec::default());
            Ok(grpc.unary(fixture, request).await)
        })
    }
}

impl UnaryService<pb::HandshakeRequest> for Handshake {
    type Response = pb::HandshakeResponse;
    type Future = Ready<Result<Response<Self::Response>, Status>>;

    fn call(&mut self, request: Request<pb::HandshakeRequest>) -> Self::Future {
        assert_eq!(
            request
                .metadata()
                .get(stage4::STORES_HEADER)
                .unwrap()
                .to_str()
                .unwrap(),
            stage4::stores_header_value(stage4::CLIENT_STORES)
        );
        self.calls.fetch_add(1, Ordering::Relaxed);
        let mut capabilities = Vec::new();
        if self.lifecycle {
            capabilities.extend(["lifecycle_v1".into(), "agent_update_v1".into()]);
        }
        if self.preview_agent {
            capabilities.push(gitterm_core::remote::preview_chat::PREVIEW_AGENT_CAPABILITY.into());
        }
        ready(Ok(Response::new(pb::HandshakeResponse {
            agent_version: self.version.into(),
            protocol_version: PROTOCOL_VERSION,
            capabilities,
            ..Default::default()
        })))
    }
}

#[derive(Clone)]
struct Lifecycle {
    requests: mpsc::UnboundedSender<pb::RequestAgentUpdateRequest>,
    watches: Arc<AtomicUsize>,
    refusal: Option<pb::AgentUpdateError>,
    last_update: Option<pb::AgentUpdateReceipt>,
}

#[tonic::async_trait]
impl pb::lifecycle_server::Lifecycle for Lifecycle {
    type WatchStream = Pin<Box<dyn Stream<Item = Result<pb::AgentHealth, Status>> + Send>>;

    async fn watch(
        &self,
        request: Request<pb::WatchHealthRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        assert!(request.metadata().contains_key(stage4::STORES_HEADER));
        self.watches.fetch_add(1, Ordering::Relaxed);
        let ready = pb::AgentHealth {
            agent_version: "6.0.0+1.fixture".into(),
            state: pb::LifecycleState::Ready.into(),
            last_error: self
                .last_update
                .as_ref()
                .and_then(|last| last.last_error.clone()),
            last_update: self.last_update.clone(),
            ..Default::default()
        };
        Ok(Response::new(Box::pin(
            tokio_stream::once(Ok(ready)).chain(tokio_stream::pending()),
        )))
    }

    async fn request_update(
        &self,
        request: Request<pb::RequestAgentUpdateRequest>,
    ) -> Result<Response<pb::AgentUpdateReceipt>, Status> {
        assert!(request.metadata().contains_key(stage4::STORES_HEADER));
        self.requests.send(request.into_inner()).unwrap();
        if let Some(failure) = &self.refusal {
            Err(update_refusal(failure))
        } else {
            Ok(Response::new(pb::AgentUpdateReceipt::default()))
        }
    }

    async fn cancel_update(
        &self,
        _: Request<pb::CancelAgentUpdateRequest>,
    ) -> Result<Response<pb::AgentUpdateReceipt>, Status> {
        panic!("the fixture was not asked to cancel")
    }
}

pub(crate) struct Fixture {
    socket: oneshot::Receiver<std::net::TcpStream>,
    task: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start(root: &Path, handshake: Handshake, lifecycle: Option<Lifecycle>) -> Self {
        Self::start_with_credential(root, handshake, lifecycle, TOKEN).await
    }

    async fn start_with_credential(
        root: &Path,
        handshake: Handshake,
        lifecycle: Option<Lifecycle>,
        credential: &str,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        fs::write(
            root.join(local_owner::ADDRESS_FILE),
            listener.local_addr().unwrap().to_string(),
        )
        .unwrap();
        fs::write(root.join("token"), credential).unwrap();
        let (send, socket) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let duplicate = tcp.into_std().unwrap();
            let tcp = tokio::net::TcpStream::from_std(duplicate.try_clone().unwrap()).unwrap();
            send.send(duplicate).unwrap();
            let identity = local_owner::ServerIdentity::generate().unwrap();
            let Ok(session) = local_owner::accept(tcp, &identity, TOKEN).await else {
                return;
            };
            let Ok(tls) = session.admit("fixture").await else {
                return;
            };
            let incoming =
                tokio_stream::once(Ok::<_, std::io::Error>(tls)).chain(tokio_stream::pending());
            Server::builder()
                .add_service(handshake)
                .add_optional_service(lifecycle.map(pb::lifecycle_server::LifecycleServer::new))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        Self { socket, task }
    }

    pub(crate) async fn stop(self) {
        if let Err(error) = self.socket.await.unwrap().shutdown(Shutdown::Both) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotConnected);
        }
        self.task.abort();
        let _ = self.task.await;
    }
}

pub(crate) async fn agent_without_folder_facts(root: &Path) -> Fixture {
    Fixture::start(
        root,
        Handshake {
            calls: Default::default(),
            version: "6.0.0+1",
            lifecycle: false,
            preview_agent: true,
        },
        None,
    )
    .await
}

async fn row(rx: &mut watch::Receiver<Row>, check: impl Fn(&Row) -> bool) {
    if !tokio::time::timeout(Duration::from_secs(5), rx.wait_for(check))
        .await
        .is_ok_and(|result| result.is_ok())
    {
        panic!("health did not reach the expected row: {:?}", *rx.borrow());
    }
}

#[tokio::test]
async fn preview_health_and_content_share_the_fixture_agent() {
    const AMBIENT: &str = "GITTERM_TEST_PREVIEW_AMBIENT_AGENT";
    let Some(ambient_root) = std::env::var_os(AMBIENT).map(PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        let ambient = root.path().join("ambient-agent");
        let desktop = root.path().join("desktop");
        fs::create_dir(&ambient).unwrap();
        fs::create_dir(&desktop).unwrap();
        let test = "local_agent::lifecycle::connection::tests::preview_health_and_content_share_the_fixture_agent";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(AMBIENT, &ambient)
            .env("GITTERM_V6_AGENT_CONFIG_DIR", &ambient)
            .env("GITTERM_V6_CONFIG_DIR", &desktop)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let fixture_handshake = Handshake {
        calls: Arc::default(),
        version: "6.0.0+2.fixture",
        lifecycle: false,
        preview_agent: true,
    };
    let ambient_handshake = Handshake {
        calls: Arc::default(),
        version: "6.0.0+1.ambient",
        lifecycle: false,
        preview_agent: true,
    };
    let fixture = Fixture::start(root.path(), fixture_handshake.clone(), None).await;
    let ambient = Fixture::start(&ambient_root, ambient_handshake.clone(), None).await;
    let transport = Arc::new(OwnerTransport::fixture(root.path().to_owned()));
    let (_mode, modes) = watch::channel(Mode::Preview);
    let (_commands, requests) = mpsc::channel(1);
    let (publish, mut rows) = watch::channel(Row::new("fixture"));
    let worker = tokio::spawn(run(
        Arc::default(),
        transport.clone(),
        modes,
        requests,
        publish,
    ));

    row(&mut rows, |row| {
        row.detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("Agent version "))
    })
    .await;

    let version = transport.for_preview().await.unwrap().hello.agent_version;
    worker.abort();
    let _ = worker.await;
    fixture.task.abort();
    ambient.task.abort();
    assert_eq!(version, fixture_handshake.version);
    assert_eq!(fixture_handshake.calls.load(Ordering::Relaxed), 1);
    assert_eq!(ambient_handshake.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn idle_lifecycle_does_no_work_and_handshakes_once_with_a_replacement() {
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let handshake = Handshake {
        calls: calls.clone(),
        version: "6.0.0+1.fixture",
        lifecycle: false,
        preview_agent: true,
    };
    let fixture = Fixture::start(root.path(), handshake.clone(), None).await;
    let (_mode, modes) = watch::channel(Mode::Preview);
    let (_commands, requests) = mpsc::channel(1);
    let (publish, mut rows) = watch::channel(Row::new("fixture"));
    let worker = tokio::spawn(monitor(
        Environment {
            root: root.path().to_owned(),
            installation: None,
            app: None,
            build: None,
        },
        Arc::default(),
        Arc::default(),
        modes,
        requests,
        publish,
    ));
    row(&mut rows, |row| {
        row.detail.as_deref() == Some("Agent version 6.0.0+1.fixture")
    })
    .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    tokio::time::resume();

    let next = Fixture::start(
        root.path(),
        Handshake {
            version: "6.0.0+2.fixture",
            ..handshake
        },
        None,
    )
    .await;
    fixture.stop().await;
    row(&mut rows, |row| {
        row.detail.as_deref() == Some("Agent version 6.0.0+2.fixture")
    })
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    worker.abort();
    let _ = worker.await;
    next.stop().await;
}

#[tokio::test]
async fn gpui_requests_update_when_newer_and_remembers_a_typed_refusal() {
    let home = tempfile::tempdir().unwrap();
    let installation = Installation::new(home.path().to_owned());
    let root = installation.root();
    let app = home.path().join("Fixture App.app");
    let bin = app.join("Contents/MacOS/gitterm-v6-agent");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(&bin, b"fixture candidate").unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.json"),
        serde_json::to_vec(&serde_json::json!({"package_path": &app})).unwrap(),
    )
    .unwrap();
    let sha256 = fingerprint(fs::File::open(&bin).unwrap()).unwrap();
    let source = "6.0.0+1.fixture";
    let build = "6.0.0+2.fixture";
    let calls = Arc::new(AtomicUsize::new(0));
    let handshake = Handshake {
        calls: calls.clone(),
        version: source,
        lifecycle: true,
        preview_agent: true,
    };
    let (sent, mut received) = mpsc::unbounded_channel();
    let watches = Arc::new(AtomicUsize::new(0));
    let lifecycle = Lifecycle {
        requests: sent,
        watches: watches.clone(),
        refusal: None,
        last_update: None,
    };
    let first = Fixture::start(&root, handshake.clone(), Some(lifecycle.clone())).await;
    let (_mode, modes) = watch::channel(Mode::Live);
    let (_commands, requests) = mpsc::channel(1);
    let (publish, mut rows) = watch::channel(Row::new("fixture"));
    let worker = tokio::spawn(monitor(
        Environment {
            root: root.clone(),
            installation: Some(installation),
            app: Some(app.canonicalize().unwrap()),
            build: Some(build),
        },
        Arc::default(),
        Arc::default(),
        modes,
        requests,
        publish,
    ));
    let request_id = automatic_id(source, build, &sha256);
    let request = tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.policy(), pb::AgentUpdatePolicy::WhenIdle);
    assert_eq!(request.request_id, request_id);
    assert!(!request.retry_failed_package);
    assert_eq!(watches.load(Ordering::Relaxed), 1);

    let second = Fixture::start(
        &root,
        handshake.clone(),
        Some(Lifecycle {
            refusal: Some(pb::AgentUpdateError {
                code: PACKAGE_FAILED_BEFORE.into(),
                sha256,
                detail: "fixture refused candidate".into(),
            }),
            ..lifecycle.clone()
        }),
    )
    .await;
    first.stop().await;
    let request = tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.request_id, request_id);
    row(&mut rows, |row| {
        row.message
            .starts_with("Update to 6.0.0+2.fixture failed earlier")
    })
    .await;
    let third = Fixture::start(&root, handshake, Some(lifecycle)).await;
    second.stop().await;
    row(&mut rows, |row| row.message.contains("isn't installed")).await;
    row(&mut rows, |row| {
        row.message
            .starts_with("Update to 6.0.0+2.fixture failed earlier")
    })
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert!(received.try_recv().is_err());
    worker.abort();
    let _ = worker.await;
    third.stop().await;
}

#[tokio::test]
async fn update_click_after_cancel_or_failure_sends_a_new_request() {
    let home = tempfile::tempdir().unwrap();
    let installation = Installation::new(home.path().to_owned());
    let root = installation.root();
    let app = home.path().join("Fixture App.app");
    let bin = app.join("Contents/MacOS/gitterm-v6-agent");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(&bin, b"fixture candidate").unwrap();
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.json"),
        serde_json::to_vec(&serde_json::json!({"package_path": &app})).unwrap(),
    )
    .unwrap();
    let sha256 = fingerprint(fs::File::open(&bin).unwrap()).unwrap();
    let handshake = Handshake {
        calls: Arc::default(),
        version: "6.0.0+1.fixture",
        lifecycle: true,
        preview_agent: true,
    };
    let (sent, mut received) = mpsc::unbounded_channel();
    let finished = |state: &str, sha256: &str, error: Option<&str>| Lifecycle {
        requests: sent.clone(),
        watches: Arc::default(),
        refusal: None,
        last_update: Some(pb::AgentUpdateReceipt {
            state: state.into(),
            sha256: sha256.into(),
            last_error: error.map(|code| pb::AgentUpdateError {
                code: code.into(),
                detail: "fixture failure".into(),
                sha256: sha256.into(),
            }),
            ..Default::default()
        }),
    };
    let first = Fixture::start(
        &root,
        handshake.clone(),
        Some(finished("cancelled", &sha256, None)),
    )
    .await;
    let (_mode, modes) = watch::channel(Mode::Live);
    let (commands, requests) = mpsc::channel(1);
    let (publish, mut rows) = watch::channel(Row::new("fixture"));
    let worker = tokio::spawn(monitor(
        Environment {
            root: root.clone(),
            installation: Some(installation),
            app: Some(app.canonicalize().unwrap()),
            build: Some("6.0.0+2.fixture"),
        },
        Arc::default(),
        Arc::default(),
        modes,
        requests,
        publish,
    ));
    let automatic = automatic_id("6.0.0+1.fixture", "6.0.0+2.fixture", &sha256);
    let mut sent_ids = Vec::new();
    for _ in 0..2 {
        let old = sent_ids.last().cloned();
        row(&mut rows, |row| {
            click(row).is_some_and(|id| Some(id) != old)
        })
        .await;
        let id = click(&rows.borrow()).unwrap();
        commands
            .send(Command::UpdateWhenIdle(id.clone()))
            .await
            .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(5), received.recv())
            .await
            .unwrap()
            .unwrap();
        // The first request is the click: a cancelled package is never requested automatically.
        assert_eq!(request.request_id, id);
        assert_ne!(id, automatic);
        sent_ids.push(id);
    }

    let second = Fixture::start(
        &root,
        handshake,
        Some(finished("failed", &sha256, Some("drain_timeout"))),
    )
    .await;
    first.stop().await;
    row(&mut rows, |row| {
        click(row).is_some() && row.detail.as_deref() == Some("fixture failure")
    })
    .await;
    let request = tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.request_id, automatic);
    worker.abort();
    let _ = worker.await;
    second.stop().await;
}

fn click(row: &Row) -> Option<String> {
    row.actions.iter().find_map(|action| match action {
        Action::Run("Update agent", Command::UpdateWhenIdle(id)) => Some(id.clone()),
        _ => None,
    })
}

#[tokio::test]
async fn confirmed_update_on_an_agent_without_checked_updates_sends_plain_now() {
    let root = tempfile::tempdir().unwrap();
    let (requests, mut received) = mpsc::unbounded_channel();
    let fixture = Fixture::start(
        root.path(),
        Handshake {
            calls: Arc::default(),
            version: "6.0.0+1.fixture",
            lifecycle: true,
            preview_agent: true,
        },
        Some(Lifecycle {
            requests,
            watches: Arc::default(),
            refusal: None,
            last_update: None,
        }),
    )
    .await;
    let socket = OwnerTransport::fixture(root.path().to_owned())
        .for_preview()
        .await
        .unwrap();
    let mut connection = Connection::open(socket).await.unwrap();
    let offer = row::UpdateOffer {
        activity: Some(pb::AgentActivity {
            terminals: 2,
            ..Default::default()
        }),
        checks_activity: false,
    };
    assert!(offer.question().contains("will close 2 terminals"));
    connection
        .request(Command::ConfirmUpdateNow("fixture-update".into(), offer))
        .await
        .unwrap();
    let request = received.try_recv().unwrap();
    assert_eq!(request.policy(), pb::AgentUpdatePolicy::Now);
    assert_eq!(request.expected_activity, None);
    fixture.stop().await;
}

fn preview_child(name: &str) -> bool {
    const CHILD: &str = "GITTERM_STAGE9_PREVIEW_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let module = module_path!().split_once("::").unwrap().1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{name}"), "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    true
}

async fn assert_preview_read_only(launcher: crate::preview_launch::Launcher) {
    use gitterm_core::remote::protocol::v6::{
        PreviewClaude, PreviewTasks, preview_agent_request::Kind,
    };
    let root = tempfile::tempdir().unwrap();
    let sampling = tokio::spawn(async {
        let mut interval = tokio::time::interval(Duration::from_millis(1));
        for _ in 0..50 {
            interval.tick().await;
            let mut pids = [0i32; 32];
            let bytes = unsafe {
                libc::proc_listchildpids(
                    std::process::id() as i32,
                    pids.as_mut_ptr().cast(),
                    std::mem::size_of_val(&pids) as i32,
                )
            };
            assert_eq!(bytes, 0, "unexpected Preview child: {pids:?}");
        }
    });
    let before = root.path().read_dir().unwrap().count();
    for kind in [
        Kind::Tasks(PreviewTasks {}),
        Kind::Claude(PreviewClaude::default()),
    ] {
        assert!(
            launcher
                .supervise(root.path(), kind)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            launcher.subscribe().borrow().message(),
            "Preview agent stopped"
        );
    }
    sampling.await.unwrap();
    assert_eq!(root.path().read_dir().unwrap().count(), before);
    let row = Environment {
        root: root.path().to_owned(),
        installation: None,
        app: None,
        build: None,
    }
    .preview_down();
    assert_eq!(row.message, crate::preview_launch::NEEDS_AGENT);
    assert_eq!(
        row.actions.iter().map(Action::label).collect::<Vec<_>>(),
        ["Show agent log"]
    );
}

#[tokio::test]
async fn preview_without_agent_spawns_nothing() {
    if preview_child("preview_without_agent_spawns_nothing") {
        return;
    }
    assert_preview_read_only(crate::preview_launch::Launcher::new(
        Arc::default(),
        Some(tokio::runtime::Handle::current()),
    ))
    .await;
}

#[tokio::test]
async fn preview_with_pre_stage8_agent_spawns_nothing() {
    if preview_child("preview_with_pre_stage8_agent_spawns_nothing") {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::default();
    let old = Fixture::start(
        root.path(),
        Handshake {
            calls: Arc::clone(&calls),
            version: "6.0.0+1.fixture",
            lifecycle: false,
            preview_agent: false,
        },
        None,
    )
    .await;
    let owner = Arc::new(OwnerTransport::fixture(root.path().to_owned()));
    assert_preview_read_only(crate::preview_launch::Launcher::new(
        owner,
        Some(tokio::runtime::Handle::current()),
    ))
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    old.stop().await;
}
