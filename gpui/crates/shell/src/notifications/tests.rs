use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gitterm_core::remote::client::{RemoteAgentBackend, RemoteAgentClientConfig};
use gpui::{AppContext, Entity, TestAppContext};
use presenter::Center;
use tokio::sync::oneshot;

use super::*;

#[derive(Clone, Default)]
struct FakeCenter(Rc<RefCell<Calls>>);

#[derive(Default)]
struct Calls {
    authorization: Vec<bool>,
    deny: bool,
    notices: Vec<String>,
}

fn reply<T>(value: T) -> oneshot::Receiver<T> {
    let (tx, rx) = oneshot::channel();
    _ = tx.send(value);
    rx
}

impl Center for FakeCenter {
    fn authorization(&self, request: bool) -> oneshot::Receiver<Authorization> {
        self.0.borrow_mut().authorization.push(request);
        reply(if self.0.borrow().deny {
            Authorization::Denied
        } else if request {
            Authorization::Authorized
        } else {
            Authorization::Undetermined
        })
    }

    fn post(&self, notice: &pb::AttentionNotice) -> oneshot::Receiver<bool> {
        self.0.borrow_mut().notices.push(notice.notice_id.clone());
        reply(true)
    }
}

fn notice(id: &str) -> pb::AttentionNotice {
    pb::AttentionNotice {
        notice_id: id.into(),
        title: "Fixture chat".into(),
        body: "Input or approval needed".into(),
        ..Default::default()
    }
}

#[test]
fn notification_presenter_never_requests_at_notice() {
    let fake = FakeCenter::default();
    let mut launched_enabled = Presenter::new(Some(Box::new(fake.clone())));
    assert!(launched_enabled.present(&notice("before-launch")).is_none());
    assert!(fake.0.borrow().authorization.is_empty());
    let mut settings = launched_enabled.set_enabled(true).unwrap();
    assert!(launched_enabled.present(&notice("pending")).is_none());
    launched_enabled.status = settings.try_recv().unwrap();
    assert!(
        launched_enabled
            .present(&notice("granted"))
            .unwrap()
            .try_recv()
            .unwrap()
    );
    assert_eq!(fake.0.borrow().authorization, [true]);
    assert_eq!(fake.0.borrow().notices, ["granted"]);

    let fake = FakeCenter::default();
    let mut launched_muted = Presenter::new(Some(Box::new(fake.clone())));
    launched_muted
        .set_enabled(false)
        .unwrap()
        .try_recv()
        .unwrap();
    assert!(launched_muted.present(&notice("muted")).is_none());
    launched_muted
        .set_enabled(true)
        .unwrap()
        .try_recv()
        .unwrap();
    assert_eq!(fake.0.borrow().authorization, [false, true]);
}

#[test]
fn denied_center_drops_notices_after_authorization() {
    let fake = FakeCenter::default();
    fake.0.borrow_mut().deny = true;
    let mut presenter = Presenter::new(Some(Box::new(fake.clone())));
    presenter.status = presenter.set_enabled(true).unwrap().try_recv().unwrap();
    assert_eq!(presenter.status, Authorization::Denied);
    assert!(presenter.present(&notice("denied")).is_none());
    assert!(fake.0.borrow().notices.is_empty());
}

fn fixture(
    cx: &mut TestAppContext,
    enabled: bool,
) -> (tempfile::TempDir, Entity<WorkspaceOwner>, FakeCenter) {
    let root = tempfile::tempdir().unwrap();
    let fake = FakeCenter::default();
    let center = fake.clone();
    let owner = cx.new(|cx| WorkspaceOwner::new(Default::default(), None, cx));
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    owner.update(cx, |owner, cx| {
        let mut state = Notifications::new(Instant::now());
        state.presenter = Presenter::new(Some(Box::new(center)));
        for key in [None, Some("mini-fixture".to_owned())] {
            let backend = RemoteAgentBackend::local_owner(
                RemoteAgentClientConfig {
                    remote_id: key.clone().unwrap_or_default(),
                    name: "Fixture".into(),
                    endpoint: String::new(),
                    token_ref: String::new(),
                },
                root.path().join("offline-agent"),
                "fixture",
            );
            let (watch, _) = attention::Host::new(
                backend,
                "fixture-device",
                key.as_deref().unwrap_or("local-fixture"),
            )
            .watch(executor.handle(), enabled);
            state.hosts.insert(
                key,
                Host {
                    watch,
                    _updates: cx.spawn(async |_, _| std::future::pending().await),
                    rows: Rows::default(),
                    tabs: HashMap::new(),
                    pulsing: HashSet::new(),
                    unavailable: None,
                    ready: false,
                    active: false,
                    front: attention::Front::default(),
                    version: None,
                    posting: HashSet::new(),
                    handled: HashSet::new(),
                    discarded: HashSet::new(),
                    presentation_order: VecDeque::new(),
                },
            );
        }
        owner.notifications = Some(state);
        owner.set_notifications_enabled(enabled, cx);
    });
    cx.run_until_parked();
    (root, owner, fake)
}

#[gpui::test]
fn laptop_notified_for_hidden_mini_workspace(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, _, mini, fake) = shell_fixture(cx);
    shell.read_with(cx, |shell, cx| {
        assert_ne!(
            shell.active_workspace(cx),
            Some(shell.workspaces[1].workspace.id)
        );
    });
    mini.emit(Event::Notice(notice("mini-input")));
    settle(cx, || fake.0.borrow().notices.len() == 1);
    mini.emit(Event::Notice(notice("mini-input")));
    settle(cx, || {
        mini.0
            .lock()
            .unwrap()
            .acknowledgements
            .iter()
            .filter(|id| id.as_str() == "mini-input")
            .count()
            == 2
    });
    assert_eq!(fake.0.borrow().notices, ["mini-input"]);
    assert_eq!(mini.0.lock().unwrap().attempts, 1);
}

#[gpui::test]
fn mute_is_per_client(cx: &mut TestAppContext) {
    let (_root, owner, fake) = fixture(cx, true);
    owner.update(cx, |owner, cx| {
        owner.set_notifications_enabled(false, cx);
        for key in [None, Some("mini-fixture".into())] {
            owner.attention_update(&key, Update::Event(Event::Notice(notice("from-host"))), cx);
        }
    });
    assert!(fake.0.borrow().notices.is_empty());
}

#[gpui::test]
fn hidden_chat_no_attention_ingest(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, _, mini, _) = shell_fixture(cx);
    let hidden = shell.update_in(cx, |shell, window, cx| {
        let workspace = &shell.workspaces[1];
        let id = workspace.active_session.unwrap();
        let shutdown = shell.owner.read(cx).chat_shutdown.clone();
        let chat = cx.new(|cx| {
            crate::chat::ChatPane::history(
                shutdown,
                crate::chat::SavedChat {
                    uid: MINI_SESSION.into(),
                    cwd: "/fixture/work".into(),
                    provider: "/fixture/provider".into(),
                    session_id: Some("fixture-mini-history".into()),
                    records: Vec::new(),
                },
                window,
                cx,
            )
        });
        chat.update(cx, |chat, cx| {
            chat.fixture_hosted_acp(workspace.workspace.id, id, cx)
        });
        workspace.panes[&crate::session_pane_id(id)].update(cx, |pane, _| {
            pane.content = crate::pane::PaneContent::PreviewChat(chat.clone());
        });
        shell.sync_notification_panes(cx);
        chat
    });
    hidden.update(cx, |chat, cx| {
        let source = chat.runtime_source();
        chat.receive_runtime_event(
            &source,
            gitterm_core::chat::runtime::RuntimeEvent::Harness(
                gitterm_core::chat::types::HarnessEvent::RuntimeRequest {
                    request_id: "hidden-ui-event".into(),
                    tool_use_id: "fixture-use".into(),
                    kind: gitterm_core::chat::types::RuntimeRequestKind::Permission {
                        tool_name: "fixture".into(),
                        input: serde_json::json!({}),
                        suggestions: Vec::new(),
                        decision_reason: None,
                    },
                },
            ),
            cx,
        );
    });
    shell.read_with(cx, |shell, cx| {
        let tab = shell.workspaces[1].active_session.unwrap();
        assert!(!shell.attention_snapshot(cx).sessions.contains_key(&tab));
    });
    let changed = Rc::new(RefCell::new(Vec::new()));
    let observed = changed.clone();
    let _events = shell.update(cx, |shell, cx| {
        let owner = shell.owner.clone();
        cx.subscribe(&owner, move |_, _, event: &HostAttentionChanged, _| {
            observed.borrow_mut().push((
                event.host.clone(),
                event.changed.clone(),
                event.removed.clone(),
            ));
        })
    });
    assert!(!hidden.read_with(cx, |chat, cx| chat.is_working(cx)));
    mini.emit(watched_row(MINI_SESSION));
    settle(cx, || !changed.borrow().is_empty());
    shell.read_with(cx, |shell, cx| {
        let owner = shell.owner.read(cx);
        let state = owner.notifications.as_ref().unwrap();
        let workspace = &shell.workspaces[1];
        let id = workspace.active_session.unwrap();
        assert_ne!(shell.active_workspace(cx), Some(workspace.workspace.id));
        assert!(
            state.fixture_panes.is_empty(),
            "no hidden pane is a source of Attention"
        );
        let facts = &shell.attention_snapshot(cx).sessions[&id];
        assert_eq!(facts.pending, 1);
        assert!(facts.running);
        let waiting = shell.session_waiting_age(workspace, id, cx, facts);
        assert!(waiting >= Duration::from_secs(42) && waiting < Duration::from_secs(48));
    });
    assert!(hidden.read_with(cx, |chat, cx| chat.is_working(cx)));
    mini.emit(Event::RemovedSessionUid(MINI_SESSION.into()));
    settle(cx, || changed.borrow().len() == 2);
    assert!(!hidden.read_with(cx, |chat, cx| chat.is_working(cx)));
    assert_eq!(
        changed.borrow().as_slice(),
        &[
            (Some(MINI.into()), vec![MINI_SESSION.into()], vec![]),
            (Some(MINI.into()), vec![], vec![MINI_SESSION.into()]),
        ]
    );
}

use gitterm_core::remote::protocol::v6::attention_server::{Attention as Rpc, AttentionServer};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tonic::{Request, Response, Status};

pub(crate) const MINI: &str = "fixture-mini";
const LOCAL_SESSION: &str = "fixture-local-chat";
const MINI_SESSION: &str = "fixture-mini-chat";
const MINI_WORKER: &str = "fixture-mini-worker";

#[derive(Clone, Default)]
pub(crate) struct Wire(Arc<Mutex<WireState>>);

#[derive(Default)]
struct WireState {
    watchers: Vec<mpsc::Sender<Result<pb::AttentionWatchEvent, Status>>>,
    fronts: Vec<pb::AttentionSetFrontRequest>,
    visits: Vec<String>,
    acknowledgements: Vec<String>,
    attempts: usize,
    unavailable: bool,
    refuse_front: bool,
    refuse_controls: bool,
    ack_attempts: usize,
    hold_front: Option<Arc<tokio::sync::Notify>>,
    omit_snapshot: bool,
}

impl Wire {
    pub(crate) fn emit(&self, event: Event) {
        let state = self.0.lock().unwrap();
        let stream = state.watchers.last().expect("open Attention Watch");
        stream.try_send(Ok(frame(event))).unwrap();
    }

    fn latest_front(&self) -> Option<attention::Front> {
        self.0
            .lock()
            .unwrap()
            .fronts
            .last()
            .map(|front| attention::Front {
                workspace_uid: front.workspace_uid.clone(),
                session_uid: front.session_uid.clone(),
                task_id: front.task_id.clone(),
            })
    }

    fn bind(&self, runtime: &tokio::runtime::Runtime) -> RemoteAgentBackend {
        let (listen, address) = runtime.block_on(async {
            let listen = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listen.local_addr().unwrap();
            (listen, address)
        });
        let service = self.clone();
        runtime.spawn(async move {
            tonic::transport::Server::builder()
                .add_service(AttentionServer::new(service))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listen))
                .await
                .unwrap();
        });
        RemoteAgentBackend::new(
            RemoteAgentClientConfig {
                remote_id: "fixture".into(),
                name: "Fixture".into(),
                endpoint: format!("http://{address}"),
                token_ref: "fixture".into(),
            },
            |_| Ok("fixture-token".into()),
            "fixture",
        )
    }
}

fn frame(event: Event) -> pb::AttentionWatchEvent {
    pb::AttentionWatchEvent {
        cursor: Some(pb::AttentionCursor {
            agent_epoch: "fixture-epoch".into(),
            history: "fixture-viewer".into(),
            seq: 1,
        }),
        event: Some(event),
    }
}

#[tonic::async_trait]
impl Rpc for Wire {
    type WatchStream =
        tokio_stream::wrappers::ReceiverStream<Result<pb::AttentionWatchEvent, Status>>;

    async fn watch(
        &self,
        _: Request<pb::AttentionWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let mut state = self.0.lock().unwrap();
        state.attempts += 1;
        if state.unavailable {
            return Err(Status::unimplemented("fixture capability absent"));
        }
        let (send, receive) = mpsc::channel(16);
        if !state.omit_snapshot {
            send.try_send(Ok(frame(Event::Snapshot(pb::AttentionSnapshot::default()))))
                .unwrap();
        }
        state.watchers.push(send);
        Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
            receive,
        )))
    }

    async fn set_front(
        &self,
        request: Request<pb::AttentionSetFrontRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        let gate = {
            let mut state = self.0.lock().unwrap();
            state.fronts.push(request.into_inner());
            if std::mem::take(&mut state.refuse_front) {
                return Err(Status::permission_denied("fixture catalog lag"));
            }
            state.hold_front.take()
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        Ok(Response::new(pb::AttentionReceipt {}))
    }

    async fn set_notify(
        &self,
        _: Request<pb::AttentionSetNotifyRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        if self.0.lock().unwrap().refuse_controls {
            return Err(Status::unimplemented("fixture control failure"));
        }
        Ok(Response::new(pb::AttentionReceipt {}))
    }

    async fn visit(
        &self,
        request: Request<pb::AttentionVisitRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        self.0
            .lock()
            .unwrap()
            .visits
            .push(request.into_inner().session_uid);
        Ok(Response::new(pb::AttentionReceipt {}))
    }

    async fn ack(
        &self,
        request: Request<pb::AttentionAckRequest>,
    ) -> Result<Response<pb::AttentionReceipt>, Status> {
        let mut state = self.0.lock().unwrap();
        state.ack_attempts += 1;
        if state.refuse_controls {
            return Err(Status::aborted("viewer replaced"));
        }
        state
            .acknowledgements
            .extend(request.into_inner().notice_ids);
        Ok(Response::new(pb::AttentionReceipt {}))
    }
}

#[derive(Clone)]
pub(super) struct FixtureHosts {
    pub(super) runtime: Arc<tokio::runtime::Runtime>,
    backends: HashMap<HostId, RemoteAgentBackend>,
}
impl gpui::Global for FixtureHosts {}

impl FixtureHosts {
    pub(super) fn backend(&self, key: &HostId) -> Option<attention::Host> {
        Some(attention::Host::new(
            self.backends.get(key)?.clone(),
            "fixture-laptop",
            key.as_deref().unwrap_or("fixture-local"),
        ))
    }
}

fn install_backends(cx: &mut App, local: &Wire, mini: Option<&Wire>) {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut backends = HashMap::from([(None, local.bind(&runtime))]);
    if let Some(mini) = mini {
        backends.insert(Some(MINI.into()), mini.bind(&runtime));
    }
    cx.set_global(FixtureHosts { runtime, backends });
}

fn shell_fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    Entity<Shell>,
    &mut gpui::VisualTestContext,
    Wire,
    Wire,
    FakeCenter,
) {
    let local = Wire::default();
    let mini = Wire::default();
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][0]["workspace_uid"] = "fixture-local-workspace".into();
        file["workspaces"][0]["tabs"][0]["session_uid"] = LOCAL_SESSION.into();
        file["workspaces"][1] = serde_json::json!({
            "name": "Fixture Mini", "abbrev": "M", "dir": "/fixture/work", "color": "green",
            "location": {"kind":"remote_agent", "remote_id":MINI,
                "workspace_id":"fixture-mini-workspace", "root":"/fixture/work"},
            "tabs": [{"dir":"/fixture/work", "session_uid":MINI_SESSION},
                     {"dir":"/fixture/work", "session_uid":"separate-terminal-uid",
                      "task_id":"fixture-durable-task", "task_session_id":MINI_WORKER}],
            "active_tab": 0, "active": true
        });
    });
    std::fs::write(
        root.path().join("iced/remote-agents.json"),
        serde_json::to_vec(&serde_json::json!({
            "remote_agents": [{"id": MINI, "name": "Fixture Mini", "endpoint": "http://127.0.0.1:1",
                "auth": {"type":"token","token_ref":"fixture"}}]
        }))
        .unwrap(),
    )
    .unwrap();
    let fake = FakeCenter::default();
    cx.update(|_, cx| install_backends(cx, &local, Some(&mini)));
    shell.update(cx, |shell, cx| {
        assert_eq!(shell.reload_remotes(cx)[0].id, MINI);
        shell.owner.update(cx, |owner, cx| {
            let mut state = Notifications::new(Instant::now());
            state.presenter = Presenter::new(Some(Box::new(fake.clone())));
            owner.notifications = Some(state);
            owner.set_notifications_enabled(true, cx);
        });
        shell.sync_notification_panes(cx);
    });
    settle(cx, || {
        local
            .latest_front()
            .is_some_and(|front| front.session_uid.as_deref() == Some(LOCAL_SESSION))
            && mini
                .latest_front()
                .is_some_and(|front| front == attention::Front::default())
    });
    (root, shell, cx, local, mini, fake)
}

pub(crate) fn install_mirror_watch(
    shell: &Entity<Shell>,
    host: &str,
    cx: &mut gpui::VisualTestContext,
) -> Wire {
    let local = Wire::default();
    let wire = Wire::default();
    cx.update(|_, cx| {
        install_backends(cx, &local, None);
        let hosts = cx.global_mut::<FixtureHosts>();
        hosts
            .backends
            .insert(Some(host.into()), wire.bind(&hosts.runtime));
    });
    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, _| {
            owner
                .notifications
                .get_or_insert_with(|| Notifications::new(Instant::now()));
        });
        shell.sync_notification_panes(cx);
    });
    wire.wait_for_front(cx);
    wire
}

pub(crate) fn install_budget_watches(cx: &mut TestAppContext) -> (Wire, Wire) {
    let local = Wire::default();
    let mini = Wire::default();
    cx.update(|cx| install_backends(cx, &local, Some(&mini)));
    (local, mini)
}

impl Wire {
    pub(crate) fn wait_for_front(&self, cx: &mut gpui::VisualTestContext) {
        settle(cx, || self.latest_front().is_some());
    }

    pub(crate) fn fail_watch(&self, error: Status) {
        let state = self.0.lock().unwrap();
        state.watchers.last().unwrap().try_send(Err(error)).unwrap();
    }

    pub(crate) fn watch_closed(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .watchers
            .last()
            .is_some_and(|watch| watch.is_closed())
    }

    pub(crate) fn assert_one_watch(&self) {
        assert_eq!(self.0.lock().unwrap().attempts, 1);
    }

    pub(crate) fn front_count(&self) -> usize {
        self.0.lock().unwrap().fronts.len()
    }
}

pub(crate) fn settle(cx: &mut gpui::VisualTestContext, ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if ready() {
            return;
        }
        assert!(
            Instant::now() < until,
            "Attention fixture did not reach the expected state"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn watched_row(uid: &str) -> Event {
    Event::Session(pb::SessionAttention {
        session_uid: uid.into(),
        pending: 1,
        running: true,
        reason: pb::SessionAttentionReason::HumanInputRequired.into(),
        since: u64::MAX / 2,
        age_ms: 42_000,
        ..Default::default()
    })
}

#[gpui::test]
fn sync_attention_front_and_watch_follow_open_workspaces(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx, local, mini, fake) = shell_fixture(cx);
    let remote_workspace = shell.read_with(cx, |shell, _| shell.workspaces[1].workspace.id);
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(remote_workspace, window, cx);
        shell.sync_notification_panes(cx);
    });
    settle(cx, || {
        mini.latest_front()
            .is_some_and(|front| front.session_uid.as_deref() == Some(MINI_SESSION))
            && local
                .latest_front()
                .is_some_and(|front| front == attention::Front::default())
    });

    let mut replay = notice("front-replay");
    replay.replayed = true;
    replay.target = Some(pb::AttentionTarget {
        target: Some(pb::attention_target::Target::SessionUid(
            MINI_SESSION.into(),
        )),
    });
    mini.emit(Event::Notice(replay));
    settle(cx, || {
        mini.0
            .lock()
            .unwrap()
            .acknowledgements
            .contains(&"front-replay".into())
    });
    assert!(fake.0.borrow().notices.is_empty());

    std::fs::write(
        root.path().join("iced/remote-agents.json"),
        br#"{"remote_agents":[]}"#,
    )
    .unwrap();
    shell.update(cx, |shell, cx| {
        assert!(shell.reload_remotes(cx).is_empty());
        shell.sync_notification_panes(cx);
        assert!(
            shell
                .owner
                .read(cx)
                .notifications
                .as_ref()
                .unwrap()
                .hosts
                .contains_key(&Some(MINI.into()))
        );
    });
    assert_eq!(mini.0.lock().unwrap().attempts, 1);
    shell.update(cx, |shell, cx| {
        shell
            .workspaces
            .retain(|workspace| workspace.workspace.id != remote_workspace);
        shell.sync_notification_panes(cx);
    });
    settle(cx, || mini.0.lock().unwrap().watchers[0].is_closed());
    assert!(!local.0.lock().unwrap().watchers[0].is_closed());
}

#[gpui::test]
fn attention_delta_redraws_strip_bar_and_spine_only(cx: &mut TestAppContext) {
    use crate::typing_redraw_tests as renders;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, _, mini, _) = shell_fixture(cx);
    let workspace = shell.read_with(cx, |shell, _| shell.workspaces[1].workspace.id);
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(workspace, window, cx);
        shell.sync_notification_panes(cx);
    });
    settle(cx, || {
        mini.latest_front()
            .is_some_and(|front| front.session_uid.as_deref() == Some(MINI_SESSION))
    });
    crate::workspace_navigation::settle_slide(cx, 1);
    crate::h2_tests::draw(cx);

    let updates = Rc::new(Cell::new(0));
    let seen = updates.clone();
    let _observer = shell.update(cx, |shell, cx| {
        cx.subscribe(
            &shell.owner.clone(),
            move |_, _, event: &AttentionChanged, _| {
                assert!(event.strip && event.bar && event.spine);
                seen.set(seen.get() + 1);
            },
        )
    });
    let shell_notifications = Rc::new(Cell::new(0));
    let notifications = shell_notifications.clone();
    let _shell_observer = cx.update(|_, cx| {
        cx.observe(&shell, move |_, _| {
            notifications.set(notifications.get() + 1)
        })
    });
    renders::STRIPS.set(0);
    renders::BARS.set(0);
    renders::SPINES.set(0);
    renders::TASK_INPUTS.set(0);
    mini.emit(watched_row(MINI_SESSION));
    settle(cx, || updates.get() == 1);
    crate::h2_tests::draw(cx);
    shell.read_with(cx, |shell, cx| {
        let strip = shell.strip_input(cx);
        assert_eq!(strip.sessions[0].pending_requests, 1);
        assert_eq!(strip.sessions[0].attention, Some(AttentionKind::NeedsYou));
        let bar = shell.bar_input(cx);
        assert!(bar.workspaces.iter().any(|chip| {
            chip.id == workspace
                && chip
                    .attention
                    .as_ref()
                    .is_some_and(|attention| attention.kind == AttentionKind::NeedsYou)
        }));
        assert!(
            shell
                .spine_input(cx)
                .attention
                .iter()
                .any(|row| row.workspace == workspace)
        );
    });
    assert_eq!(
        (
            renders::STRIPS.get(),
            renders::BARS.get(),
            renders::SPINES.get()
        ),
        (1, 1, 1)
    );
    assert_eq!(renders::TASK_INPUTS.get(), 0);
    assert_eq!(shell_notifications.get(), 0);

    // The worker's terminal has a different catalog UID from the task-session ID.
    drop(_observer);
    mini.emit(watched_row(MINI_WORKER));
    let changed = Rc::new(Cell::new(false));
    let received = changed.clone();
    let _changed = shell.update(cx, |shell, cx| {
        cx.subscribe(
            &shell.owner.clone(),
            move |_, _, event: &HostAttentionChanged, _| {
                if event.changed.iter().any(|uid| uid == MINI_WORKER) {
                    received.set(true);
                }
            },
        )
    });
    settle(cx, || changed.get());
    shell.read_with(cx, |shell, cx| {
        let worker = shell.workspaces[1].sessions[1].id;
        assert_eq!(
            shell.attention_snapshot(cx).sessions[&worker].kind,
            Some(AttentionKind::NeedsYou)
        );
    });
}

#[gpui::test]
fn durable_task_and_worker_markers_merge_with_the_attention_feed(cx: &mut TestAppContext) {
    use gitterm_core::tasks::*;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, _, mini, _) = shell_fixture(cx);
    let mut task =
        crate::tasks::fixture_task("fixture-durable-task", "Fixture task", "fixture/task");
    task.attention = TaskAttention::raised(
        TaskAttentionReason::RemoteUnavailable,
        &TaskAttention::default(),
        "2026-01-01T00:00:00Z",
    );
    let mut worker = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Consult,
            parent: DelegationParent {
                session_uid: MINI_SESSION.into(),
                chat_session_id: None,
                workspace: "Fixture Mini".into(),
                cwd: "/fixture/work".into(),
            },
            child: DelegationChild::CodexConsult {
                thread_id: None,
                model: None,
            },
            brief: "Fixture".into(),
            target: None,
            previous: None,
            options: DelegationRunOptions::default(),
        },
        "2026-01-01T00:00:00Z",
    );
    worker.status = DelegationStatus::Failed {
        message: "Fixture worker failed".into(),
    };
    let mut terminal_parent = worker.clone();
    terminal_parent.parent.session_uid = "separate-terminal-uid".into();
    shell.update(cx, |shell, _| {
        let workspace = shell.workspaces[1].workspace.id;
        shell.work_sidebars.remove(&workspace);
        shell.roster_facts = Some(Arc::new(crate::data::RosterFacts {
            tasks: vec![task],
            workers: vec![worker, terminal_parent],
            ..Default::default()
        }));
    });
    shell.read_with(cx, |shell, cx| {
        let snapshot = shell.attention_snapshot(cx);
        let state = &shell.workspaces[1];
        assert_eq!(
            snapshot.sessions[&state.sessions[0].id].kind,
            Some(AttentionKind::Failed)
        );
        assert_eq!(
            snapshot.sessions[&state.sessions[1].id].kind,
            Some(AttentionKind::NeedsYou)
        );
        assert!(snapshot.task_sessions.contains("fixture-durable-task"));
    });
    shell.update(cx, |shell, _| {
        Arc::get_mut(shell.roster_facts.as_mut().unwrap())
            .unwrap()
            .tasks
            .clear();
    });
    shell.read_with(cx, |shell, cx| {
        let worker = shell.workspaces[1].sessions[1].id;
        assert_eq!(
            shell.attention_snapshot(cx).sessions[&worker].kind,
            Some(AttentionKind::Failed)
        );
    });
    let count = Rc::new(Cell::new(0));
    let seen = count.clone();
    let _updates = shell.update(cx, |shell, cx| {
        cx.subscribe(
            &shell.owner.clone(),
            move |_, _, _: &HostAttentionChanged, _| {
                seen.set(seen.get() + 1);
            },
        )
    });
    mini.emit(watched_row(MINI_SESSION));
    settle(cx, || count.get() == 1);
    shell.read_with(cx, |shell, cx| {
        let snapshot = shell.attention_snapshot(cx);
        let id = shell.workspaces[1].sessions[0].id;
        assert_eq!(snapshot.sessions[&id].kind, Some(AttentionKind::NeedsYou));
    });
}

#[gpui::test]
fn control_refusals_retry_without_restarting_attention(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, local, mini, _) = shell_fixture(cx);
    let workspace = shell.read_with(cx, |shell, _| shell.workspaces[1].workspace.id);
    mini.0.lock().unwrap().refuse_front = true;
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(workspace, window, cx);
        shell.sync_notification_panes(cx);
    });
    settle(cx, || mini.0.lock().unwrap().fronts.len() == 2);
    assert!(mini.0.lock().unwrap().visits.is_empty());
    mini.emit(watched_row(MINI_SESSION));
    settle(cx, || mini.0.lock().unwrap().visits == [MINI_SESSION]);

    mini.0.lock().unwrap().refuse_controls = true;
    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, cx| {
            owner.set_notifications_enabled(false, cx);
            owner.notifications.as_ref().unwrap().hosts[&Some(MINI.into())]
                .watch
                .ack("fixture-ack".into());
        })
    });
    mini.emit(Event::RemovedSessionUid(MINI_SESSION.into()));
    settle(cx, || mini.0.lock().unwrap().ack_attempts > 0);
    mini.0.lock().unwrap().refuse_controls = false;
    mini.emit(watched_row(MINI_SESSION));
    settle(cx, || {
        mini.0.lock().unwrap().acknowledgements == ["fixture-ack"]
    });
    assert_eq!(mini.0.lock().unwrap().attempts, 1);
    assert_eq!(local.0.lock().unwrap().attempts, 1);
}

#[gpui::test]
fn slow_front_keeps_draining_the_watch(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, _, mini, fake) = shell_fixture(cx);
    let workspace = shell.read_with(cx, |shell, _| shell.workspaces[1].workspace.id);
    let gate = Arc::new(tokio::sync::Notify::new());
    mini.0.lock().unwrap().hold_front = Some(gate.clone());
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(workspace, window, cx)
    });
    settle(cx, || mini.0.lock().unwrap().fronts.len() == 2);
    mini.emit(Event::Notice(notice("while-setting-front")));
    settle(cx, || !fake.0.borrow().notices.is_empty());
    assert!(mini.0.lock().unwrap().visits.is_empty());
    // Retry after the control deadline without replacing the live watch.
    // The notice supplied the stream event the unapplied front can retry on.
    settle(cx, || mini.0.lock().unwrap().visits == [MINI_SESSION]);
    gate.notify_one();
    assert_eq!(mini.0.lock().unwrap().watchers.len(), 1);
    assert_eq!(mini.0.lock().unwrap().attempts, 1);
}

#[gpui::test]
fn clean_attention_reconnects_after_each_snapshot_and_backs_off_without_one(
    cx: &mut TestAppContext,
) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, local, _, _) = shell_fixture(cx);
    let statuses = Rc::new(RefCell::new(Vec::new()));
    let observed = statuses.clone();
    let _subscription = shell.update(cx, |shell, cx| {
        let workspace = shell.workspaces[0].workspace.id;
        cx.subscribe(
            &shell.owner.clone(),
            move |_, owner, event: &AttentionChanged, cx| {
                if event.strip {
                    observed
                        .borrow_mut()
                        .push(owner.read(cx).attention_status(workspace));
                }
            },
        )
    });
    for attempt in 2..=4 {
        let fronts = local.front_count();
        local.0.lock().unwrap().watchers.clear();
        settle(cx, || local.front_count() > fronts);
        assert!(statuses.borrow().is_empty());
        assert_eq!(local.0.lock().unwrap().attempts, attempt);
    }
    {
        let mut wire = local.0.lock().unwrap();
        wire.omit_snapshot = true;
        wire.watchers.clear();
    }
    settle(cx, || local.0.lock().unwrap().attempts == 5);
    local.0.lock().unwrap().watchers.clear();
    settle(cx, || !statuses.borrow().is_empty());
    assert_eq!(*statuses.borrow(), [Some("Agent unavailable")]);
    assert_eq!(local.0.lock().unwrap().attempts, 5);
}

#[gpui::test]
fn waiting_age_advances_with_the_cached_attention_projection(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, _, mini, _) = shell_fixture(cx);
    let seen = Rc::new(Cell::new(false));
    let changed = seen.clone();
    let _subscription = shell.update(cx, |shell, cx| {
        cx.subscribe(
            &shell.owner.clone(),
            move |_, _, _: &HostAttentionChanged, _| changed.set(true),
        )
    });
    mini.emit(watched_row(MINI_SESSION));
    settle(cx, || seen.get());
    let (snapshot, before) = shell.read_with(cx, |shell, cx| {
        let snapshot = shell.chrome.attention(shell, cx);
        let before = shell.spine_input_with_attention(cx, &snapshot).attention[0].waiting;
        (snapshot, before)
    });
    std::thread::sleep(Duration::from_millis(20));
    shell.update(cx, |shell, cx| shell.chrome.invalidate_pulse(cx));
    shell.read_with(cx, |shell, cx| {
        let after = shell.chrome.attention(shell, cx);
        assert!(Rc::ptr_eq(&snapshot, &after));
        let waiting = shell.spine_input_with_attention(cx, &after).attention[0].waiting;
        assert!(waiting >= before + Duration::from_millis(20));
    });
}

#[gpui::test]
fn host_health_updates_mirrors_and_resumes_attention_after_upgrade(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx, _, mini, _) = shell_fixture(cx);
    let error = |status| {
        let state = mini.0.lock().unwrap();
        state
            .watchers
            .last()
            .unwrap()
            .try_send(Err(status))
            .unwrap();
    };
    let statuses = Rc::new(RefCell::new(Vec::new()));
    let received = statuses.clone();
    let _subscription = shell.update(cx, |shell, cx| {
        let mini_workspace = shell.workspaces[1].workspace.id;
        cx.subscribe(
            &shell.owner.clone(),
            move |_, owner, event: &AttentionChanged, cx| {
                if event.strip {
                    received
                        .borrow_mut()
                        .push(owner.read(cx).attention_status(mini_workspace));
                }
            },
        )
    });
    let workspace = shell.read_with(cx, |shell, _| shell.workspaces[1].workspace.id);
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(workspace, window, cx)
    });
    settle(cx, || mini.0.lock().unwrap().fronts.len() == 2);
    error(Status::aborted("scope changed"));
    settle(cx, || mini.0.lock().unwrap().watchers.len() == 2);
    assert!(statuses.borrow().is_empty());
    mini.0.lock().unwrap().unavailable = true;
    error(Status::unimplemented("raw fixture transport error"));
    settle(cx, || {
        statuses.borrow().as_slice() == [Some("Update agent")]
    });
    mini.0.lock().unwrap().unavailable = false;
    shell.update(cx, |shell, cx| {
        shell.apply_host_health(
            Some(pb::HostsWatchEvent {
                rows: vec![pb::HostConnectionHealth {
                    connection_id: MINI.into(),
                    state: pb::HostConnectionState::Connected.into(),
                    agent_version: "fixture-upgrade".into(),
                    capabilities: vec!["attention_close_v1".into()],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            cx,
        );
        assert!(matches!(shell.remote.connections.get(MINI),
            Some(crate::remote_shell::Connection::Connected { capabilities })
                if capabilities == &["attention_close_v1"]));
    });
    settle(cx, || statuses.borrow().len() == 2);
    assert_eq!(statuses.borrow().as_slice(), [Some("Update agent"), None]);
    assert_eq!(mini.0.lock().unwrap().watchers.len(), 3);
}

#[test]
#[ignore = "generates offscreen Metal renders in a caller-supplied directory"]
fn render_notification_settings_offscreen() {
    use gpui::{
        HeadlessAppContext, IntoElement, ParentElement, Render, Styled, Window, div, px, size,
    };
    use presenter::Authorization::*;

    let output =
        std::path::PathBuf::from(std::env::var_os("GITTERM_ATTENTION_RENDER_DIR").unwrap());
    std::fs::create_dir_all(&output).unwrap();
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

    for (file, status) in [
        ("notifications-allowed.png", Authorized),
        ("notifications-denied.png", Denied),
        ("notifications-unbundled.png", Unbundled),
    ] {
        let window = cx.update(|cx| {
            let owner = cx.new(|cx| {
                let mut owner = WorkspaceOwner::new(Default::default(), None, cx);
                let mut state = Notifications::new(Instant::now());
                state.enabled = true;
                state.presenter.status = status;
                owner.notifications = Some(state);
                owner
            });
            let prior = cx.windows();
            crate::settings::open_notifications(owner, cx);
            cx.windows()
                .into_iter()
                .find(|window| !prior.contains(window))
                .unwrap()
        });
        cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.capture_screenshot(window)
            .unwrap()
            .save(output.join(file))
            .unwrap();
    }

    let menu_item = crate::app_menus::menus().remove(0).items.remove(2);
    let gpui::MenuItem::Action {
        name,
        disabled: false,
        ..
    } = menu_item
    else {
        panic!("expected the enabled Notifications menu action");
    };
    struct MenuRow(gpui::SharedString);
    impl Render for MenuRow {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let palette = crate::theme::Palette::current(cx);
            div()
                .size_full()
                .px(px(16.))
                .flex()
                .items_center()
                .bg(gpui::rgb(palette.base))
                .text_color(gpui::rgb(palette.text))
                .child(self.0.clone())
        }
    }
    let window = cx
        .open_window(size(px(260.), px(36.)), |_, cx| cx.new(|_| MenuRow(name)))
        .unwrap();
    let window = window.into();
    cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
    cx.capture_screenshot(window)
        .unwrap()
        .save(output.join("notifications-menu-item.png"))
        .unwrap();
}
