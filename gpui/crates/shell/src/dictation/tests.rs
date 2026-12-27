use super::*;
use gitterm_core::remote::protocol::v6::{
    self as pb, DictationEncoding, DictationFailureCode, DictationPhase, DictationState,
    dictation_client_message::Event as Client, dictation_server_message::Event as Server,
};
use gpui::{TestAppContext, VisualTestContext};
use std::cell::Cell;
use std::{
    any::Any,
    num::NonZeroU32,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{Request, Response, Status, Streaming};

type Wire<T> = ReceiverStream<Result<T, Status>>;

#[derive(Default)]
struct Agent {
    logged: Mutex<Vec<&'static str>>,
    capture: Mutex<Option<mpsc::UnboundedSender<Server>>>,
    status: watch::Sender<pb::DictationStatus>,
    watches: AtomicUsize,
    status_events: AtomicUsize,
    cancel_before_progress: AtomicBool,
    accept: watch::Sender<bool>,
    disconnect: watch::Sender<bool>,
    paused: watch::Sender<bool>,
    finished: Mutex<Vec<(String, u64, u64)>>,
}

impl Agent {
    fn new() -> Arc<Self> {
        let agent = Arc::<Self>::default();
        agent.status(DictationState::Ready);
        agent.accept.send_replace(true);
        agent
    }

    fn status(&self, status: DictationState) {
        self.set_status(status, |_| {});
    }

    fn set_status(&self, status: DictationState, modify: impl FnOnce(&mut pb::DictationStatus)) {
        let revision = self.status.borrow().revision + 1;
        let mut event = pb::DictationStatus {
            state: status.into(),
            revision,
            limits: Some(limits()),
            ..Default::default()
        };
        modify(&mut event);
        self.status.send_replace(event);
    }

    fn saw(&self, kind: &str) -> bool {
        self.logged.lock().unwrap().contains(&kind)
    }

    fn send(&self, event: Server) {
        let _ = self.capture.lock().unwrap().as_ref().unwrap().send(event);
    }
}

fn limits() -> pb::DictationLimits {
    pb::DictationLimits {
        sample_rate: 16_000,
        channels: 1,
        encoding: DictationEncoding::F32Le.into(),
        max_frame_bytes: 32_000,
        max_duration_ms: gitterm_core::dictation::MAX_DURATION_MS,
    }
}

struct FakeRpc(Arc<Agent>);

#[tonic::async_trait]
impl pb::dictation_server::Dictation for FakeRpc {
    type WatchStatusStream = Wire<pb::DictationStatus>;
    type DictateStream = Wire<pb::DictationServerMessage>;

    async fn status(
        &self,
        _: Request<pb::DictationStatusRequest>,
    ) -> Result<Response<pb::DictationStatus>, Status> {
        Ok(Response::new(self.0.status.borrow().clone()))
    }

    async fn watch_status(
        &self,
        request: Request<pb::DictationStatusRequest>,
    ) -> Result<Response<Self::WatchStatusStream>, Status> {
        assert_eq!(request.metadata().get("gitterm-dictation").unwrap(), "v1");
        let (send, receive) = mpsc::channel(4);
        let mut states = self.0.status.subscribe();
        self.0.watches.fetch_add(1, Ordering::Relaxed);
        let agent = self.0.clone();
        tokio::spawn(async move {
            loop {
                let state = states.borrow_and_update().clone();
                agent.status_events.fetch_add(1, Ordering::Relaxed);
                if send.send(Ok(state)).await.is_err() {
                    break;
                }
                tokio::select! {
                    _ = states.changed() => (),
                    () = send.closed() => break,
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(receive)))
    }

    async fn install_model(
        &self,
        request: Request<pb::InstallModelRequest>,
    ) -> Result<Response<pb::DictationModel>, Status> {
        assert_eq!(request.metadata().get("gitterm-dictation").unwrap(), "v1");
        let request_id = request.into_inner().request_id;
        assert!(uuid::Uuid::parse_str(&request_id).is_ok());
        self.0.logged.lock().unwrap().push("install");
        if self.0.cancel_before_progress.load(Ordering::Relaxed) {
            return Err(Status::cancelled("Update stopped the download"));
        }
        let mut updates = self.0.status.subscribe();
        self.0.set_status(DictationState::Preparing, |status| {
            status.install = Some(pb::DictationInstallProgress {
                request_id,
                received: 48_000_000,
                total: 148_000_000,
                finishing: false,
            });
        });
        let _ = updates.wait_for(|status| status.install.is_none()).await;
        Err(Status::cancelled("Stopped in fixture"))
    }

    async fn cancel_install(
        &self,
        request: Request<pb::CancelInstallRequest>,
    ) -> Result<Response<pb::CancelInstallResponse>, Status> {
        assert_eq!(request.metadata().get("gitterm-dictation").unwrap(), "v1");
        assert_eq!(
            self.0.status.borrow().install.as_ref().unwrap().request_id,
            request.into_inner().request_id
        );
        self.0.logged.lock().unwrap().push("stop install");
        self.0.set_status(DictationState::ModelMissing, |status| {
            status.install_bytes = 148_000_000;
        });
        Ok(Response::new(pb::CancelInstallResponse {}))
    }

    async fn dictate(
        &self,
        request: Request<Streaming<pb::DictationClientMessage>>,
    ) -> Result<Response<Self::DictateStream>, Status> {
        assert_eq!(request.metadata().get("gitterm-dictation").unwrap(), "v1");
        let mut source = request.into_inner();
        let (send, receive) = mpsc::channel(8);
        let agent = self.0.clone();
        let mut admit = agent.accept.subscribe();
        let mut disconnect = agent.disconnect.subscribe();
        let mut paused = agent.paused.subscribe();
        let (control, mut events) = mpsc::unbounded_channel();
        *agent.capture.lock().unwrap() = Some(control);
        tokio::spawn(async move {
            let Some(Client::Start(start)) = source
                .message()
                .await
                .unwrap()
                .and_then(|message| message.event)
            else {
                return;
            };
            agent.logged.lock().unwrap().push("start");
            let emit = |event| send.send(Ok(pb::DictationServerMessage { event: Some(event) }));
            tokio::select! {
                _ = admit.wait_for(|admit| *admit) => (),
                message = source.message() => {
                    if matches!(message, Ok(Some(msg)) if matches!(msg.event, Some(Client::Cancel(_)))) {
                        agent.logged.lock().unwrap().push("cancel");
                    }
                    return;
                }
                () = send.closed() => return,
            }
            if emit(Server::Accepted(pb::DictationAccepted {
                capture_id: start.capture_id.clone(),
                limits: Some(limits()),
            }))
            .await
            .is_err()
            {
                return;
            }
            let mut received = 0;
            let mut checksum = 0u64;
            let mut seq = 0;
            let mut clock = None;
            loop {
                let deadline = if *paused.borrow() { None } else { clock };
                let reading = !*paused.borrow();
                tokio::select! {
                    () = send.closed() => break,
                    () = async { let _ = disconnect.wait_for(|lost| *lost).await; } => break,
                    changed = paused.changed() => {
                        if changed.is_err() { break; }
                        if clock.is_some() {
                            clock = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                        }
                    }
                    event = events.recv() => {
                        let Some(event) = event else { break };
                        if emit(event).await.is_err() { break; }
                    }
                    () = async {
                        if let Some(deadline) = deadline {
                            tokio::time::sleep_until(deadline).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        let _ = emit(Server::Failed(pb::DictationFailed { code: DictationFailureCode::Stalled.into(), message: String::new() })).await;
                        break;
                    }
                    message = source.message(), if reading => {
                        match message.ok().flatten().and_then(|message| message.event) {
                            Some(Client::Started(_)) => {
                                agent.logged.lock().unwrap().push("started");
                                clock = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                            }
                            Some(Client::Audio(frame)) => {
                                assert!(clock.is_some());
                                assert_eq!(frame.seq, seq);
                                seq += 1;
                                received += frame.data.len() as u64 / 4;
                                for byte in frame.data {
                                    checksum = checksum.wrapping_mul(31).wrapping_add(u64::from(byte));
                                }
                                agent.logged.lock().unwrap().push("audio");
                                clock = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                            }
                            Some(Client::Finish(finish)) => {
                                assert_eq!(finish.samples, received);
                                agent.finished.lock().unwrap().push((start.capture_id.clone(), received, checksum));
                                agent.logged.lock().unwrap().push("finish");
                                clock = None;
                            }
                            Some(Client::Cancel(_)) => {
                                agent.logged.lock().unwrap().push("cancel");
                                break;
                            }
                            _ => break,
                        }
                    }
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(receive)))
    }
}

#[derive(Default)]
struct Engine {
    rate: Option<NonZeroU32>,
    opened: Mutex<Option<(std::thread::ThreadId, capture::DeviceSink)>>,
    dropped: Mutex<Option<std::thread::ThreadId>>,
}

impl capture::Engine for Arc<Engine> {
    fn select(&self) -> Result<Box<dyn capture::Microphone>, String> {
        Ok(Box::new(self.clone()))
    }
}

struct FakeStream(Arc<Engine>);
impl Drop for FakeStream {
    fn drop(&mut self) {
        *self.0.dropped.lock().unwrap() = Some(std::thread::current().id());
    }
}

impl capture::Microphone for Arc<Engine> {
    fn name(&self) -> &str {
        "Fixture input"
    }
    fn rate(&self) -> NonZeroU32 {
        self.rate.unwrap_or(NonZeroU32::new(48_000).unwrap())
    }
    fn start(self: Box<Self>, sink: capture::DeviceSink) -> Result<Box<dyn Any>, String> {
        assert_eq!(
            std::thread::current().name(),
            Some("gpui-dictation-capture")
        );
        *self.opened.lock().unwrap() = Some((std::thread::current().id(), sink));
        Ok(Box::new(FakeStream(*self)))
    }
}

impl Engine {
    fn input(&self, count: usize, value: f32) {
        self.opened
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .1
            .samples(vec![value; count]);
    }
}

struct FakePermission {
    access: Access,
    answer: Rc<std::cell::RefCell<Option<oneshot::Sender<bool>>>>,
}
impl Permission for FakePermission {
    fn status(&self) -> Access {
        self.access
    }

    fn request(&self) -> oneshot::Receiver<bool> {
        let (send, reply) = oneshot::channel();
        *self.answer.borrow_mut() = Some(send);
        reply
    }
}

struct Fixture {
    agent: Arc<Agent>,
    engine: Arc<Engine>,
    link: watch::Sender<Link>,
    server: tokio::task::JoinHandle<()>,
    _runtime: tokio::runtime::Runtime,
}

impl Fixture {
    fn attach(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Self {
        let agent = Agent::new();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (channel, server) = Self::serve(&runtime, agent.clone());
        let engine = Arc::<Engine>::default();
        let (link, links) = watch::channel(Link::Connected(channel));
        shell.update(cx, |shell, cx| {
            shell.dictation.runtime = Some(runtime.handle().clone());
            shell.dictation.indicator.update(cx, |indicator, _| {
                indicator.runtime = Some(runtime.handle().clone());
            });
            shell.dictation.engine = Arc::new(engine.clone());
            shell.dictation.permission = Rc::new(FakePermission {
                access: Access::Authorized,
                answer: Rc::default(),
            });
            shell.dictation.watch(links, cx);
        });
        settle(cx, |cx| shell.read(cx).dictation.availability.0.is_some());
        Self {
            agent,
            engine,
            link,
            server,
            _runtime: runtime,
        }
    }

    fn serve(
        runtime: &tokio::runtime::Runtime,
        agent: Arc<Agent>,
    ) -> (Channel, tokio::task::JoinHandle<()>) {
        runtime.block_on(async {
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", socket.local_addr().unwrap());
            let service = pb::dictation_server::DictationServer::new(FakeRpc(agent));
            let server = tokio::spawn(async move {
                let _ = tonic::transport::Server::builder()
                    .initial_stream_window_size(65_535)
                    .add_service(service)
                    .serve_with_incoming(TcpListenerStream::new(socket))
                    .await;
            });
            (
                Channel::from_shared(endpoint).unwrap().connect_lazy(),
                server,
            )
        })
    }

    fn disconnect(&self, shell: &Entity<Shell>, cx: &mut VisualTestContext) {
        self.link
            .send_replace(Link::Unavailable(Notice::AgentStopped));
        self.agent.disconnect.send_replace(true);
        settle(cx, |cx| {
            shell.read(cx).dictation.availability.1 == Notice::AgentStopped
        });
    }

    fn restart(&mut self, shell: &Entity<Shell>, cx: &mut VisualTestContext) {
        self.disconnect(shell, cx);
        self.server.abort();
        self.agent = Agent::new();
        let (channel, server) = Self::serve(&self._runtime, self.agent.clone());
        self.server = server;
        self.link.send_replace(Link::Connected(channel));
        settle(cx, |cx| {
            shell.read(cx).dictation.availability.1 == Notice::Idle
        });
    }

    fn retained(shell: &Entity<Shell>, cx: &VisualTestContext) -> Arc<capture::Take> {
        cx.read(|cx| {
            shell
                .read(cx)
                .dictation
                .control
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .take()
                .clone()
        })
    }

    fn opening(&self, shell: &Entity<Shell>, cx: &mut VisualTestContext) -> uuid::Uuid {
        self.engine.opened.lock().unwrap().take();
        self.engine.dropped.lock().unwrap().take();
        toggle(shell, cx);
        settle(cx, |cx| {
            phase(shell, cx) == Some(Phase::Opening) && self.engine.opened.lock().unwrap().is_some()
        });
        cx.read(|cx| shell.read(cx).dictation.active.as_ref().unwrap().id)
    }

    fn record(&self, shell: &Entity<Shell>, cx: &mut VisualTestContext) -> uuid::Uuid {
        let id = self.opening(shell, cx);
        self.engine.input(14_400, 0.08);
        settle(cx, |cx| phase(shell, cx) == Some(Phase::Recording));
        id
    }

    fn finish(&self, shell: &Entity<Shell>, cx: &mut VisualTestContext) {
        let count = self.agent.finished.lock().unwrap().len();
        toggle(shell, cx);
        settle(cx, |cx| {
            phase(shell, cx) == Some(Phase::Transcribing)
                && self.agent.finished.lock().unwrap().len() > count
        });
    }

    fn result(&self, id: uuid::Uuid, text: &str) {
        self.agent.send(Server::Result(pb::DictationResult {
            capture_id: id.to_string(),
            text: text.into(),
        }));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub(crate) fn idle_probe(
    shell: &Entity<Shell>,
    cx: &mut VisualTestContext,
) -> impl FnOnce(&mut VisualTestContext) + use<> {
    let fixture = Fixture::attach(shell, cx);
    assert_eq!(fixture.agent.watches.load(Ordering::Relaxed), 1);
    let status_events = fixture.agent.status_events.load(Ordering::Relaxed);
    let indicator = cx.read(|cx| shell.read(cx).dictation.indicator.clone());
    let renders = cx.read(|cx| indicator.read(cx).renders);
    move |cx| {
        assert_eq!(
            cx.read(|cx| indicator.read(cx).renders),
            renders,
            "idle dictation renders"
        );
        assert_eq!(
            fixture.agent.status_events.load(Ordering::Relaxed),
            status_events,
            "idle status events"
        );
        assert!(
            fixture.agent.logged.lock().unwrap().is_empty(),
            "idle capture messages"
        );
        assert!(
            fixture.engine.opened.lock().unwrap().is_none(),
            "idle capture thread"
        );
    }
}
// Use retained chat panes without the sample shell's real PTY streams.
struct ChatSample;

impl ShellData for ChatSample {
    fn workspaces(&self, cx: &App) -> Vec<Workspace> {
        data::SampleData.workspaces(cx)
    }

    fn sessions(&self, workspace: WorkspaceId, cx: &App) -> Vec<Session> {
        let mut sessions = data::SampleData.sessions(workspace, cx);
        sessions[1].kind = data::SessionKind::Chat;
        sessions
    }

    fn status(&self, workspace: WorkspaceId, cx: &App) -> data::GitStatus {
        data::SampleData.status(workspace, cx)
    }

    fn files(&self, workspace: WorkspaceId, cx: &App) -> Vec<data::FileNode> {
        data::SampleData.files(workspace, cx)
    }
}

fn live_sample(
    cx: &mut TestAppContext,
) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
    cx.background_executor.allow_parking();
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    cx.update(|cx| {
        cx.set_global(safe_mode::SafeMode(true));
        gpui_component::init(cx);
        theme::apply_settings(&workspace_config::IcedSettings::default(), None, cx);
        install_app_menus(cx);
        let services = gitterm_core::preview::service::ServiceContext::production(
            &root.path().join("live"),
            "dictation-fixture",
        )
        .unwrap();
        chat::policy::install_live(services, cx).unwrap();
    });
    let (root_view, cx) = cx.add_window_view(|window, cx| {
        let shell = cx.new(|cx| {
            let mut shell = Shell::new(Rc::new(ChatSample), root.path(), window, cx).unwrap();
            shell.usage_home = Some(root.path().to_path_buf());
            shell
        });
        let shell = crate::dictation::mount(shell, cx);
        Root::new(shell, window, cx)
    });
    let shell = root_view.read_with(cx, |view, cx| {
        crate::dictation::shell_from_root(view.view(), cx)
    });
    cx.simulate_resize(size(px(1400.), px(800.)));
    cx.update(|window, cx| shell.focus_handle(cx).focus(window, cx));
    cx.run_until_parked();
    // Settle the dock and input widgets before taking raw render counts.
    for _ in 0..100 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    (root, shell, cx)
}

fn settle(cx: &mut VisualTestContext, ready: impl Fn(&App) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if cx.read(&ready) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "dictation fixture deadline"
        );
        std::thread::sleep(Duration::from_millis(3));
    }
}

fn toggle(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| shell.toggle_dictation(window, cx));
    cx.run_until_parked();
}

fn phase(shell: &Entity<Shell>, cx: &App) -> Option<Phase> {
    shell
        .read(cx)
        .dictation
        .active
        .as_ref()
        .map(|active| active.phase)
}

fn notice(shell: &Entity<Shell>, cx: &App) -> Notice {
    shell.read(cx).dictation.indicator.read(cx).notice.clone()
}

fn close(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        let pane = shell
            .dictation
            .active
            .as_ref()
            .unwrap()
            .origin
            .pane
            .upgrade()
            .unwrap();
        let target = sessions::fresh_target();
        pane.update(cx, |pane, _| pane.session = Some(target.clone()));
        shell.close_target(&target, window, cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
fn unavailable_agent_never_opens_microphone(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    for (state, reason) in [
        (DictationState::ModelMissing, Notice::ModelMissing),
        (DictationState::Active, Notice::Busy),
    ] {
        fixture.agent.status(state);
        settle(cx, |cx| notice(&shell, cx) == reason);
        toggle(&shell, cx);
    }
    for reason in [Notice::UpdateAgent, Notice::AgentStopped] {
        fixture.link.send_replace(Link::Unavailable(reason.clone()));
        settle(cx, |cx| notice(&shell, cx) == reason);
        toggle(&shell, cx);
    }
    assert!(!fixture.agent.saw("start"));
    assert!(fixture.engine.opened.lock().unwrap().is_none());
}

#[gpui::test]
fn connecting_phase_toggle_focus_close_and_timeout(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.agent.accept.send_replace(false);
    toggle(&shell, cx);
    settle(cx, |_| fixture.agent.saw("start"));
    assert!(fixture.engine.opened.lock().unwrap().is_none());
    assert_eq!(cx.read(|cx| phase(&shell, cx)), Some(Phase::AwaitingAccept));
    toggle(&shell, cx);
    settle(cx, |_| fixture.agent.saw("cancel"));
    toggle(&shell, cx);
    settle(cx, |cx| notice(&shell, cx) == Notice::AgentTimeout);
    assert!(fixture.engine.opened.lock().unwrap().is_none());
    fixture.agent.accept.send_replace(true);
    fixture.opening(&shell, cx);
    close(&shell, cx);
    settle(cx, |cx| {
        phase(&shell, cx).is_none() && fixture.engine.dropped.lock().unwrap().is_some()
    });
    assert!(!fixture.agent.saw("audio"));
}

#[gpui::test]
fn not_determined_requests_before_start(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    let answer = Rc::new(std::cell::RefCell::new(None));
    shell.update(cx, |shell, _| {
        shell.dictation.permission = Rc::new(FakePermission {
            access: Access::Undetermined,
            answer: answer.clone(),
        });
    });
    toggle(&shell, cx);
    assert_eq!(cx.read(|cx| notice(&shell, cx)), Notice::WaitingAccess);
    assert!(!fixture.agent.saw("start"));
    answer.borrow_mut().take().unwrap().send(false).unwrap();
    settle(cx, |cx| notice(&shell, cx) == Notice::Denied);
    toggle(&shell, cx);
    toggle(&shell, cx);
    let _ = answer.borrow_mut().take().unwrap().send(true);
    assert!(cx.read(|cx| phase(&shell, cx)).is_none());
    assert!(!fixture.agent.saw("start"));
    toggle(&shell, cx);
    answer.borrow_mut().take().unwrap().send(true).unwrap();
    settle(cx, |_| fixture.engine.opened.lock().unwrap().is_some());
}

#[gpui::test]
fn denied_status_never_opens_device(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    for access in [Access::Denied, Access::Restricted] {
        shell.update(cx, |shell, _| {
            shell.dictation.permission = Rc::new(FakePermission {
                access,
                answer: Rc::default(),
            })
        });
        toggle(&shell, cx);
        let notice = cx.read(|cx| notice(&shell, cx));
        assert_eq!(notice, Notice::Denied);
        assert!(notice.text().1.contains("Open settings"));
    }
    assert!(!fixture.agent.saw("start"));
    assert!(fixture.engine.opened.lock().unwrap().is_none());
}

fn zero_detection(cx: &mut TestAppContext, access: Access) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    shell.update(cx, |shell, _| {
        shell.dictation.permission = Rc::new(FakePermission {
            access,
            answer: Rc::default(),
        })
    });
    fixture.opening(&shell, cx);
    fixture.engine.input(48_500, 0.0);
    let quiet = Notice::NoSignal("Fixture input".into(), access == Access::Unknown);
    settle(cx, |cx| notice(&shell, cx) == quiet);
    toggle(&shell, cx);
    settle(cx, |_| fixture.agent.saw("cancel"));
    assert!(!fixture.agent.saw("finish"));
    assert_eq!(cx.read(|cx| notice(&shell, cx)), quiet);
}

#[gpui::test]
fn muted_or_virtual_device_zero_frames_show_device_text(cx: &mut TestAppContext) {
    zero_detection(cx, Access::Authorized);
}

#[gpui::test]
fn unreadable_status_falls_back_to_zero_detection(cx: &mut TestAppContext) {
    zero_detection(cx, Access::Unknown);
}

#[gpui::test]
fn capture_runs_off_ui_thread(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.record(&shell, cx);
    fixture.finish(&shell, cx);
    let opened = fixture.engine.opened.lock().unwrap().as_ref().unwrap().0;
    assert_ne!(opened, std::thread::current().id());
    assert_eq!(*fixture.engine.dropped.lock().unwrap(), Some(opened));
}

#[gpui::test]
fn closing_origin_during_recording_stops_capture(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.record(&shell, cx);
    close(&shell, cx);
    settle(cx, |_| {
        fixture.agent.saw("cancel") && fixture.engine.dropped.lock().unwrap().is_some()
    });
    assert!(!fixture.agent.saw("finish"));
}

#[gpui::test]
fn quit_during_capture_cancels_within_1s(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.record(&shell, cx);
    let control = cx.read(|cx| {
        shell
            .read(cx)
            .dictation
            .control
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone()
    });
    let started = std::time::Instant::now();
    control.drain();
    assert!(started.elapsed() <= Duration::from_secs(1));
    assert!(fixture.engine.dropped.lock().unwrap().is_some());
    settle(cx, |_| fixture.agent.saw("cancel"));
    assert!(!fixture.agent.saw("finish"));
}

#[gpui::test]
fn silent_recording_sends_cancel_not_finish(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.opening(&shell, cx);
    fixture.engine.input(14_400, 0.00001);
    settle(cx, |cx| phase(&shell, cx) == Some(Phase::Recording));
    toggle(&shell, cx);
    settle(cx, |cx| {
        notice(&shell, cx) == Notice::NothingHeard && fixture.agent.saw("cancel")
    });
    assert!(!fixture.agent.saw("finish"));
}

#[gpui::test]
fn paused_agent_does_not_interrupt_ten_seconds_of_recording(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    let id = fixture.record(&shell, cx);
    settle(cx, |_| fixture.agent.saw("audio"));
    fixture.agent.paused.send_replace(true);
    let take = Fixture::retained(&shell, cx);
    // The agent reads nothing for ten seconds, including Finish. Push a full
    // ten seconds of input, enough to exceed the HTTP/2 flow-control window.
    for second in 0..10 {
        fixture.engine.input(48_000, 0.1);
        settle(cx, |_| take.len() >= 4799 + (second + 1) * 16_000);
        std::thread::sleep(Duration::from_secs(1));
    }
    assert_eq!(cx.read(|cx| phase(&shell, cx)), Some(Phase::Recording));
    toggle(&shell, cx);
    settle(cx, |cx| phase(&shell, cx) == Some(Phase::Transcribing));
    std::thread::sleep(Duration::from_millis(400));
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| phase(&shell, cx)), Some(Phase::Transcribing));
    fixture.agent.paused.send_replace(false);
    settle(cx, |_| fixture.agent.finished.lock().unwrap().len() == 1);
    assert_eq!(fixture.agent.finished.lock().unwrap()[0].1, 164_800);
    fixture.result(id, "");
    settle(cx, |cx| phase(&shell, cx).is_none() && take.len() == 0);
}

#[gpui::test]
fn missing_result_automatically_resends_after_deadline(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    let original = fixture.record(&shell, cx);
    fixture.finish(&shell, cx);
    // The 300 ms take has a 20.15 s result deadline. Let the real RPC
    // clock run while the fake agent stays connected and sends no reply.
    std::thread::sleep(Duration::from_secs(8));
    settle(cx, |_| fixture.agent.finished.lock().unwrap().len() == 2);
    let (id, count, checksum) = fixture.agent.finished.lock().unwrap()[1].clone();
    let (_, original_count, original_checksum) = fixture.agent.finished.lock().unwrap()[0].clone();
    let id = uuid::Uuid::parse_str(&id).unwrap();
    assert_ne!(original, id);
    assert_eq!((count, checksum), (original_count, original_checksum));
    fixture.result(id, "");
    settle(cx, |cx| phase(&shell, cx).is_none());
}

#[gpui::test]
fn agent_restart_mid_recording_replays_the_whole_take(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let mut fixture = Fixture::attach(&shell, cx);
    let id = fixture.record(&shell, cx);
    settle(cx, |_| fixture.agent.saw("audio"));
    fixture.restart(&shell, cx);
    settle(cx, |_| fixture.agent.saw("audio"));
    assert_eq!(cx.read(|cx| phase(&shell, cx)), Some(Phase::Recording));
    assert!(fixture.engine.dropped.lock().unwrap().is_none());
    fixture.engine.input(24_000, 0.2);
    fixture.finish(&shell, cx);
    let (resent, count, _) = fixture.agent.finished.lock().unwrap()[0].clone();
    assert_ne!(resent, id.to_string());
    assert_eq!(count, 12_800);
    fixture.result(uuid::Uuid::parse_str(&resent).unwrap(), "");
    settle(cx, |cx| phase(&shell, cx).is_none());
}

#[gpui::test]
fn device_error_finishes_two_minutes_of_audio(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    let id = fixture.opening(&shell, cx);
    let take = Fixture::retained(&shell, cx);
    for second in 1..=120 {
        fixture.engine.input(48_000, 0.1);
        settle(cx, |_| take.len() >= 16_000 * second - 1);
    }
    fixture
        .engine
        .opened
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .1
        .failed();
    settle(cx, |_| fixture.agent.finished.lock().unwrap().len() == 1);
    assert_eq!(fixture.agent.finished.lock().unwrap()[0].1, 1_920_000);
    fixture.result(id, "");
    settle(cx, |cx| phase(&shell, cx).is_none() && take.len() == 0);
}

#[gpui::test]
fn indicator_text_per_connecting_step(cx: &mut TestAppContext) {
    assert_eq!(
        Notice::WaitingAccess.text().1,
        "Waiting for microphone access"
    );
    assert_eq!(
        Notice::AwaitingAccept.text(),
        ("Starting…".into(), "Connecting to the agent".into())
    );
    assert_eq!(
        Notice::OpeningMic(Some("Headset".into())).text(),
        ("Starting…".into(), "Opening Headset".into())
    );
    let _ = cx;
}

#[gpui::test]
fn stt_errors_shown_in_indicator(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.record(&shell, cx);
    fixture.finish(&shell, cx);
    fixture.agent.send(Server::Failed(pb::DictationFailed {
        code: DictationFailureCode::InferenceFailed.into(),
        message: "internal diagnostic".into(),
    }));
    settle(cx, |cx| {
        notice(&shell, cx) == Notice::Retry(Box::new(Notice::Recognition))
    });
}

fn click_retry(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let button = cx.debug_bounds("pstrip-mic-status").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::none());
}

fn assert_composer(view: &Entity<ChatView>, cx: &mut VisualTestContext, text: &str) {
    view.update_in(cx, |view, window, cx| view.focus_composer(window, cx));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_keystrokes("cmd-a cmd-c");
    assert_eq!(
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(text)
    );
}

fn capture_ended(agent: &Agent) {
    agent.send(Server::Failed(pb::DictationFailed {
        code: DictationFailureCode::Stalled.into(),
        message: String::new(),
    }));
}

#[gpui::test]
fn restart_transcribing_resend_failure_then_click_inserts_once_in_composer(
    cx: &mut TestAppContext,
) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let mut fixture = Fixture::attach(&shell, cx);
    let id = fixture.record(&shell, cx);
    let take = Fixture::retained(&shell, cx);
    let view = cx.read(|cx| {
        match &shell
            .read(cx)
            .dictation
            .active
            .as_ref()
            .unwrap()
            .origin
            .view
        {
            Destination::Chat(view) => view.upgrade().unwrap(),
            _ => panic!("chat"),
        }
    });
    fixture.finish(&shell, cx);
    let (_, original_samples, original_checksum) =
        fixture.agent.finished.lock().unwrap()[0].clone();
    fixture.restart(&shell, cx);
    settle(cx, |_| fixture.agent.finished.lock().unwrap().len() == 1);
    let (automatic, count, checksum) = fixture.agent.finished.lock().unwrap()[0].clone();
    assert_ne!(automatic, id.to_string());
    assert_eq!((count, checksum), (original_samples, original_checksum));
    capture_ended(&fixture.agent);
    settle(cx, |cx| phase(&shell, cx) == Some(Phase::Retry));
    assert_eq!(take.len(), original_samples as usize);

    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace(1, window, cx)
    });
    click_retry(cx);
    settle(cx, |_| fixture.agent.finished.lock().unwrap().len() == 2);
    let (manual, count, checksum) = fixture.agent.finished.lock().unwrap()[1].clone();
    assert_ne!(manual, automatic);
    assert_eq!((count, checksum), (original_samples, original_checksum));
    fixture.result(id, "Stale first result.");
    fixture.result(
        uuid::Uuid::parse_str(&automatic).unwrap(),
        "Stale automatic result.",
    );
    assert_eq!(cx.read(|cx| phase(&shell, cx)), Some(Phase::Transcribing));
    let manual = uuid::Uuid::parse_str(&manual).unwrap();
    fixture.result(manual, "Fixture speech.");
    settle(cx, |cx| phase(&shell, cx).is_none() && take.len() == 0);
    fixture.result(manual, "Duplicate result.");
    workspace_navigation::settle_slide(cx, 1);
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace(0, window, cx)
    });
    workspace_navigation::settle_slide(cx, 0);
    assert_composer(&view, cx, "Fixture speech.");
}

#[gpui::test]
fn closed_destination_releases_kept_take(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.record(&shell, cx);
    let take = Fixture::retained(&shell, cx);
    fixture.finish(&shell, cx);
    fixture.disconnect(&shell, cx);
    settle(cx, |cx| phase(&shell, cx) == Some(Phase::WaitingAgent));
    toggle(&shell, cx);
    assert!(take.len() > 0);
    close(&shell, cx);
    settle(cx, |cx| phase(&shell, cx).is_none() && take.len() == 0);
}

#[gpui::test]
fn app_quit_releases_kept_take(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let shutdown_root = tempfile::tempdir().unwrap();
    let roots = Arc::new(
        gitterm_core::preview::Preview::validate(
            &shutdown_root.path().join("preview"),
            gitterm_core::preview::ProtectedRoots::new(&shutdown_root.path().join("home"), [])
                .unwrap(),
        )
        .unwrap(),
    );
    let owner = lifetime::Lifetime::acquire(&roots).unwrap();
    cx.update(|cx| {
        cx.set_global(owner.barrier.clone());
        cx.set_global(lifetime::Shutdown::new(owner));
    });
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.record(&shell, cx);
    let take = Fixture::retained(&shell, cx);
    fixture.finish(&shell, cx);
    fixture.disconnect(&shell, cx);
    settle(cx, |cx| phase(&shell, cx) == Some(Phase::WaitingAgent));
    assert!(take.len() > 0);
    cx.cx.update(|cx| assert!(lifetime::shutdown(cx)));
    assert_eq!(take.len(), 0);
}

#[gpui::test]
fn preview_refuses_dictation(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h6_tests::sample(cx);
    toggle(&shell, cx);
    assert!(cx.read(|cx| phase(&shell, cx)).is_none());
    assert_eq!(
        cx.read(|cx| shell.read(cx).owner.read(cx).error.clone())
            .as_deref(),
        Some("Dictation is not available in preview")
    );
}

#[gpui::test]
fn pulse_and_progress_render_only_indicator(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    // Offset the pulse from the existing window and layout clocks.
    cx.executor().advance_clock(Duration::from_millis(37));
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-space");
    settle(cx, |_| fixture.engine.opened.lock().unwrap().is_some());
    fixture.engine.input(14_400, 0.08);
    settle(cx, |cx| phase(&shell, cx) == Some(Phase::Recording));
    cx.run_until_parked();
    let paints = |cx: &mut VisualTestContext| {
        cx.read(|cx| shell.read(cx).dictation.indicator.read(cx).renders)
    };
    for pulse in 1..=20 {
        cx.executor().advance_clock(Duration::from_millis(499));
        cx.run_until_parked();
        let before = paints(cx);
        let pane_before = idle_redraw_tests::PANE_RENDERS.with_borrow(Clone::clone);
        let shell_before = idle_redraw_tests::SHELL_RENDERS.get();
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(paints(cx) - before, 1, "indicator pulse {pulse}");
        assert_eq!(
            idle_redraw_tests::SHELL_RENDERS.get(),
            shell_before,
            "Shell at pulse {pulse}"
        );
        assert_eq!(
            idle_redraw_tests::PANE_RENDERS.with_borrow(Clone::clone),
            pane_before,
            "panes at pulse {pulse}"
        );
    }
    fixture.finish(&shell, cx);
    let before = paints(cx);
    let shell_before = idle_redraw_tests::SHELL_RENDERS.get();
    fixture.agent.send(Server::Progress(pb::DictationProgress {
        phase: DictationPhase::Transcribing.into(),
        received_ms: 300,
        percent: 30,
    }));
    settle(cx, |cx| notice(&shell, cx) == Notice::Transcribing(30));
    assert_eq!(paints(cx) - before, 1);
    assert_eq!(idle_redraw_tests::SHELL_RENDERS.get(), shell_before);
}

fn capture_fixture(
    engine: &Arc<Engine>,
) -> (capture::Capture, Arc<capture::Take>, capture::RecordingDone) {
    let take = Arc::<capture::Take>::default();
    let (send, _updates) = mpsc::unbounded_channel();
    let (capture, _first, done) = capture::Capture::start(
        Arc::new(engine.clone()),
        take.clone(),
        send,
        gitterm_core::dictation::MAX_DURATION_MS,
        false,
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while engine.opened.lock().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    (capture, take, done)
}

#[tokio::test]
async fn running_stats_use_pre_resample_samples() {
    let engine = Arc::<Engine>::default();
    let (capture, take, done) = capture_fixture(&engine);
    let mut samples = vec![0.0; 14_400];
    samples[1] = 0.02;
    engine
        .opened
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .1
        .samples(samples);
    capture.finish();
    assert_eq!(done.await.unwrap(), Ok(4800));
    for seq in 0..3 {
        assert!(
            take.frame(seq)
                .await
                .unwrap()
                .data
                .iter()
                .all(|byte| *byte == 0)
        );
    }
    assert!(take.frame(3).await.is_none());
}

#[tokio::test]
async fn final_interpolation_can_emit_a_full_frame_and_a_tail() {
    let engine = Arc::new(Engine {
        rate: NonZeroU32::new(1001),
        ..Engine::default()
    });
    let (capture, take, done) = capture_fixture(&engine);
    engine.input(301, 0.1);
    capture.finish();
    assert_eq!(done.await.unwrap(), Ok(4811));
    for seq in 0..3 {
        assert_eq!(take.frame(seq).await.unwrap().data.len(), 6400);
    }
    assert_eq!(take.frame(3).await.unwrap().data.len(), 44);
    assert!(take.frame(4).await.is_none());
}

#[tokio::test]
async fn auto_stop_at_600s() {
    let engine = Arc::<Engine>::default();
    let (_capture, take, done) = capture_fixture(&engine);
    for seq in 0..6000 {
        engine.input(4800, 0.1);
        let frame = take.frame(seq).await.unwrap();
        assert_eq!((frame.seq, frame.data.len()), (seq, 6400));
    }
    assert_eq!(done.await.unwrap(), Ok(9_600_000));
    assert!(take.frame(6000).await.is_none());
    assert!(engine.dropped.lock().unwrap().is_some());
}

#[gpui::test]
fn install_and_cancel_require_explicit_clicks(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture
        .agent
        .set_status(DictationState::ModelMissing, |status| {
            status.install_bytes = 148_000_000;
        });
    settle(cx, |cx| {
        matches!(notice(&shell, cx), Notice::InstallModel { .. })
    });
    cx.simulate_keystrokes("ctrl-space");
    assert!(!fixture.agent.saw("install"));
    assert!(fixture.engine.opened.lock().unwrap().is_none());

    let button = cx.debug_bounds("pstrip-mic").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    settle(cx, |cx| {
        matches!(notice(&shell, cx), Notice::Installing { percent: 32, .. })
    });
    assert!(fixture.agent.saw("install"));
    assert!(!fixture.agent.saw("stop install"));

    let paints = |cx: &mut VisualTestContext| {
        cx.read(|cx| shell.read(cx).dictation.indicator.read(cx).renders)
    };
    let before = paints(cx);
    let shell_before = idle_redraw_tests::SHELL_RENDERS.get();
    let pane_before = idle_redraw_tests::PANE_RENDERS.with_borrow(Clone::clone);
    fixture.agent.status.send_modify(|status| {
        status.revision += 1;
        status.install.as_mut().unwrap().received = 74_000_000;
    });
    settle(cx, |cx| {
        matches!(notice(&shell, cx), Notice::Installing { percent: 50, .. })
    });
    assert_eq!(paints(cx) - before, 1);
    assert_eq!(idle_redraw_tests::SHELL_RENDERS.get(), shell_before);
    assert_eq!(
        idle_redraw_tests::PANE_RENDERS.with_borrow(Clone::clone),
        pane_before
    );

    let button = cx.debug_bounds("pstrip-mic").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    settle(cx, |cx| {
        matches!(
            notice(&shell, cx),
            Notice::InstallModel { failed: false, .. }
        )
    });
    cx.run_until_parked();
    assert_eq!(
        cx.read(|cx| notice(&shell, cx)),
        Notice::InstallModel {
            bytes: 148_000_000,
            failed: false
        }
    );
    assert!(fixture.agent.saw("stop install"));

    // The watch can still show Install if a drain stops the request before progress arrives.
    fixture
        .agent
        .cancel_before_progress
        .store(true, Ordering::Relaxed);
    let button = cx.debug_bounds("pstrip-mic").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    settle(cx, |cx| {
        fixture.agent.logged.lock().unwrap().as_slice() == ["install", "stop install", "install"]
            && !shell.read(cx).dictation.indicator.read(cx).install_pending
    });
    assert_eq!(
        cx.read(|cx| notice(&shell, cx)),
        Notice::InstallModel {
            bytes: 148_000_000,
            failed: false
        }
    );
}

#[::core::prelude::v1::test]
#[ignore = "exports light and dark dictation examples with offscreen Metal"]
fn render_dictation_offscreen() {
    use gpui::{HeadlessAppContext, px, size};
    let output =
        std::path::PathBuf::from(std::env::var_os("GITTERM_STAGE9_DICTATION_RENDER_DIR").unwrap());
    let install = std::env::var_os("GITTERM_STAGE9_INSTALL_PICTURES").is_some();
    let install_notices = [
        (
            "install",
            Notice::InstallModel {
                bytes: 147_964_211,
                failed: false,
            },
        ),
        (
            "download",
            Notice::Installing {
                request_id: uuid::Uuid::nil().to_string(),
                percent: 48,
                bytes: 147_964_211,
                finishing: false,
            },
        ),
        (
            "check",
            Notice::Installing {
                request_id: uuid::Uuid::nil().to_string(),
                percent: 100,
                bytes: 147_964_211,
                finishing: false,
            },
        ),
        (
            "activate",
            Notice::Installing {
                request_id: uuid::Uuid::nil().to_string(),
                percent: 100,
                bytes: 147_964_211,
                finishing: true,
            },
        ),
        (
            "failed",
            Notice::InstallModel {
                bytes: 147_964_211,
                failed: true,
            },
        ),
    ];
    let dictation_notices = [
        ("idle", Notice::Idle),
        ("access", Notice::WaitingAccess),
        ("connecting", Notice::AwaitingAccept),
        ("opening", Notice::OpeningMic(Some("Fixture input".into()))),
        ("recording", Notice::Recording(false)),
        ("recording-pulse", Notice::Recording(true)),
        ("transcribing", Notice::Transcribing(40)),
        ("off", Notice::Off),
        ("agent-stopped", Notice::AgentStopped),
        ("agent-update", Notice::UpdateAgent),
        ("app-update", Notice::UpdateApp),
        ("authentication", Notice::Authentication),
        ("model-missing", Notice::ModelMissing),
        ("model-incompatible", Notice::ModelIncompatible),
        ("busy", Notice::Busy),
        ("preparing", Notice::Preparing),
        ("updating", Notice::Updating),
        ("denied", Notice::Denied),
        ("no-signal", Notice::NoSignal("Fixture input".into(), false)),
        (
            "no-signal-access-unknown",
            Notice::NoSignal("Fixture input".into(), true),
        ),
        ("agent-timeout", Notice::AgentTimeout),
        ("mic-timeout", Notice::MicTimeout),
        ("mic-unavailable", Notice::MicUnavailable),
        ("stalled", Notice::Stalled),
        ("interrupted", Notice::Interrupted),
        ("result-timeout", Notice::ResultTimeout),
        ("too-short", Notice::TooShort),
        ("nothing-heard", Notice::NothingHeard),
        ("recognition", Notice::Recognition),
        ("invalid-audio", Notice::InvalidAudio),
        ("time-limit", Notice::TooLong),
        ("terminal-write", Notice::TerminalWrite),
    ];
    let notices = if install {
        install_notices.as_slice()
    } else {
        dictation_notices.as_slice()
    };
    struct Panel(Vec<(Entity<Indicator>, String)>);
    impl Render for Panel {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let palette = Palette::current(cx);
            div()
                .size_full()
                .bg(rgb(palette.base))
                .text_color(rgb(palette.text))
                .px(px(16.))
                .children(self.0.iter().map(|(indicator, detail)| {
                    div()
                        .flex()
                        .items_center()
                        .h(px(27.))
                        .gap(px(10.))
                        .child(div().w(px(84.)).flex_none().child(indicator.clone()))
                        .child(div().text_size(px(12.)).child(detail.clone()))
                }))
        }
    }
    for (theme, dark) in [("light", false), ("dark", true)] {
        let mut cx = HeadlessAppContext::with_platform(
            Arc::new(gpui_apple::AppleTextSystem::new()),
            Arc::new(()),
            || {
                Ok(Some(Box::new(
                    gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
                )))
            },
        );
        cx.update(gpui_component::init);
        cx.update(|cx| crate::theme::apply(dark, None, cx));
        let window = cx
            .open_window(
                size(px(925.), px(if install { 145. } else { 880. })),
                |_, cx| {
                    cx.new(|cx| {
                        Panel(
                            notices
                                .iter()
                                .map(|(_, notice)| {
                                    (
                                        cx.new(|_| Indicator {
                                            notice: notice.clone(),
                                            install_channel: None,
                                            runtime: None,
                                            install_pending: false,
                                            visible: true,
                                            control: None,
                                            renders: 0,
                                        }),
                                        notice.text().1,
                                    )
                                })
                                .collect(),
                        )
                    })
                },
            )
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.capture_screenshot(window.into())
            .unwrap()
            .save(output.join(format!(
                "{theme}-{}.png",
                if install {
                    "install-model"
                } else {
                    "dictation"
                }
            )))
            .unwrap();
    }
}

#[gpui::test]
fn stt_enabled_follows_host_settings_live(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    let (enabled, changes) = watch::channel(true);
    shell.update(cx, |shell, cx| shell.dictation.watch_enabled(changes, cx));
    let id = fixture.record(&shell, cx);
    enabled.send_replace(false);
    fixture.agent.status(DictationState::Active);
    settle(cx, |cx| !shell.read(cx).dictation.enabled);
    assert_eq!(cx.read(|cx| phase(&shell, cx)), Some(Phase::Recording));
    fixture.finish(&shell, cx);
    fixture.result(id, "");
    settle(cx, |cx| phase(&shell, cx).is_none());
    toggle(&shell, cx);
    assert_eq!(cx.read(|cx| notice(&shell, cx)), Notice::Off);
    fixture.agent.status(DictationState::Ready);
    enabled.send_replace(true);
    settle(cx, |cx| notice(&shell, cx) == Notice::Idle);
    fixture.opening(&shell, cx);
}

#[gpui::test]
fn connecting_toggle_can_abort_while_opening(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.opening(&shell, cx);
    toggle(&shell, cx);
    settle(cx, |cx| {
        phase(&shell, cx).is_none()
            && fixture.agent.saw("cancel")
            && fixture.engine.dropped.lock().unwrap().is_some()
    });
    assert!(!fixture.agent.saw("started"));
}

#[gpui::test]
fn connecting_times_out_if_no_started(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = live_sample(cx);
    let fixture = Fixture::attach(&shell, cx);
    fixture.opening(&shell, cx);
    settle(cx, |cx| notice(&shell, cx) == Notice::MicTimeout);
    assert!(!fixture.agent.saw("started"));
}

#[gpui::test]
fn remote_pane_dictates_to_local_loopback(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h2_tests::fixture_with(cx, false, |document| {
        document["remote_agents"] = serde_json::json!([{
            "id": "dictation-remote", "name": "Other Mac", "endpoint": "http://127.0.0.1:1",
            "auth": {"type": "token", "token_ref": "fixture"}
        }]);
        document["workspaces"][0]["location"] = serde_json::json!({
            "kind": "remote_agent", "remote_id": "dictation-remote",
            "workspace_id": "dictation-remote-work", "root": "/remote",
        });
    });
    cx.update(|_, cx| {
        let services = gitterm_core::preview::service::ServiceContext::production(
            &root.path().join("live"),
            "dictation-remote-fixture",
        )
        .unwrap();
        chat::policy::install_live(services, cx).unwrap();
    });
    let view = shell.update_in(cx, |shell, window, cx| {
        let id = shell.active(cx).active_session.expect("saved remote pane");
        let pane = shell.active(cx).panes[&session_pane_id(id)].clone();
        let view = cx.new(|cx| ChatView::new(Vec::new(), window, cx));
        pane.update(cx, |pane, cx| {
            pane.replace_dictation_destination(pane::PaneContent::Chat(view.clone()), cx)
        });
        view
    });
    let fixture = Fixture::attach(&shell, cx);
    let edited = Rc::new(Cell::new(0));
    let counter = edited.clone();
    let _observer =
        cx.update(|_, cx| cx.observe(&view, move |_, _| counter.set(counter.get() + 1)));
    let id = fixture.record(&shell, cx);
    fixture.finish(&shell, cx);
    fixture.result(id, "Remote draft.");
    settle(cx, |cx| phase(&shell, cx).is_none());
    assert_eq!(edited.get(), 1);
    assert!(fixture.agent.saw("finish"));
}

fn terminal_fixture(
    shell: &Entity<Shell>,
    root: &Path,
    cx: &mut VisualTestContext,
) -> (Entity<gitterm_terminal::TerminalView>, Arc<AtomicUsize>) {
    let script = r#"import os, tty
tty.setraw(0)
os.write(1, b'\x1b[?2004hREADY')
while True:
    data = os.read(0, 4096)
    if not data:
        break
    os.write(1, b'\r\n' + data.hex().encode())
"#;
    let writes = Arc::new(AtomicUsize::new(0));
    let count = writes.clone();
    let terminal = cx.new(|cx| {
        let backend = gitterm_terminal::Backend::new(gitterm_terminal::BackendSettings {
            program: "/usr/bin/python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            working_directory: Some(root.to_path_buf()),
            ..Default::default()
        })
        .unwrap();
        gitterm_terminal::TerminalView::new(backend, Default::default(), cx).with_input_callback(
            move || {
                count.fetch_add(1, Ordering::SeqCst);
            },
        )
    });
    shell.update_in(cx, |shell, window, cx| {
        let id = shell.active(cx).sessions[1].id;
        shell.select_session_id(id, window, cx);
        let pane = shell.active(cx).panes[&session_pane_id(id)].clone();
        pane.update(cx, |pane, cx| {
            pane.replace_dictation_destination(pane::PaneContent::Terminal(terminal.clone()), cx)
        });
        terminal.read(cx).focus_handle().clone().focus(window, cx);
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ready = terminal.update(cx, |terminal, _| {
            terminal.backend_mut().sync();
            terminal
                .backend()
                .get_all_text()
                .is_some_and(|text| text.contains("READY"))
        });
        if ready {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    (terminal, writes)
}

#[gpui::test]
fn terminal_receives_iced_bytes_after_switch_and_respects_capture_layers(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = live_sample(cx);
    let mut fixture = Fixture::attach(&shell, cx);
    let (terminal, writes) = terminal_fixture(&shell, root.path(), cx);
    let id = fixture.record(&shell, cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace(1, window, cx)
    });
    fixture.finish(&shell, cx);
    fixture.restart(&shell, cx);
    settle(cx, |_| fixture.agent.finished.lock().unwrap().len() == 1);
    let resent = uuid::Uuid::parse_str(&fixture.agent.finished.lock().unwrap()[0].0).unwrap();
    assert_ne!(id, resent);
    fixture.result(id, "Stale terminal result.");
    fixture.result(resent, " café\r\n");
    settle(cx, |cx| phase(&shell, cx).is_none());
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let output = terminal.update(cx, |terminal, _| {
            terminal.backend_mut().sync();
            terminal.backend().get_all_text().unwrap()
        });
        if output.contains("20636166c3a90d0a") {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    workspace_navigation::settle_slide(cx, 1);
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace(0, window, cx)
    });
    let id = fixture.record(&shell, cx);
    fixture.finish(&shell, cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.open_task_switcher(window, cx);
        assert!(shell.pty_blocked(cx));
    });
    fixture.result(id, "Waiting for terminal.");
    settle(cx, |cx| {
        notice(&shell, cx) == Notice::Retry(Box::new(Notice::TerminalWrite))
    });
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    cx.simulate_keystrokes("escape");
    settle(cx, |cx| !shell.read(cx).pty_blocked(cx));
    click_retry(cx);
    settle(cx, |cx| phase(&shell, cx).is_none());
    assert_eq!(writes.load(Ordering::SeqCst), 2);
    settle(cx, |cx| {
        // The raw terminal fixture echoes the exact bytes it received.
        terminal
            .read(cx)
            .backend()
            .get_all_text()
            .is_some_and(|text| {
                text.matches("20636166c3a90d0a").count() == 1
                    && text
                        .matches("57616974696e6720666f72207465726d696e616c2e")
                        .count()
                        == 1
            })
    });
}

mod indicator_tests {
    include!("indicator_tests.rs");
}
