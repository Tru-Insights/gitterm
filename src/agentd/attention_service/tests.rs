use futures_util::StreamExt;
use gitterm_core::{
    chat::types::{HarnessEvent, RuntimeRequestKind, TurnStatus},
    remote::{launch::AgentSessionLaunch, local_owner, metadata},
    tasks::*,
};
use serde_json::json;
use tonic::{transport::Channel, Code};

use super::*;
use crate::agentd::{
    local_owner_server,
    protocol::v6::{attention_client::AttentionClient, git_term_agent_client::GitTermAgentClient},
    sessions::SessionManager,
    stage4::rpc_tests::{fixture_with_document, request as device_request, Fixture},
};

const WS: &str = "fixture-workspace";
const SESSION: &str = "fixture-session";
const VIEWER: &str = "fixture-viewer";
const OWNER: &str = "fixture-owner";
const SHARED: &str = "fixture-shared";

struct Desktop {
    fixture: Fixture,
    service: GitTermAgentService,
    hub: Arc<AttentionHub>,
    start: Instant,
}

impl Desktop {
    async fn new() -> Self {
        let fixture = fixture_with_document(b"{}", true, |base| {
            let dir = base.join("desktop");
            json!({
                "active_workspace": 0,
                "workspaces": [
                    {
                        "name": "Fixture", "abbrev": "F", "dir": dir, "color": "blue",
                        "workspace_uid": WS,
                        "tabs": [{"dir": dir, "session_uid": SESSION, "tab_kind": "agent", "task_id": "fixture-task"}],
                    },
                    {
                        "name": "Foreign", "abbrev": "X", "dir": dir, "color": "blue",
                        "workspace_uid": "fixture-mirror",
                        "location": {"kind":"remote_agent", "remote_id":"fixture", "workspace_id":"elsewhere", "root":"/fixture"},
                        "tabs": [],
                    },
                ],
            })
        }).await;
        fixture.services.activate(None, true).await.unwrap();
        let root = fixture.services.host.root();
        let service = GitTermAgentService::new("Fixture".into())
            .with_workspace_config_root(root.parent().unwrap().join("desktop"))
            .with_local_host(root, OWNER.into())
            .unwrap()
            .with_stage4_fixture(fixture.services.clone(), None)
            .with_attention_fixture(fixture.services.catalog.clone());
        let hub = service.attention_service(true).unwrap().hub;
        Self {
            fixture,
            service,
            hub,
            start: Instant::now(),
        }
    }

    fn at(&self, sec: u64) -> Time {
        Time {
            monotonic: self.start + Duration::from_secs(sec),
            millis: 1000 * (sec + 1),
        }
    }

    fn row(&self, session: &str, label: Option<&str>, sec: u64) {
        let now = self.at(sec);
        let reason = label.map(|label| match label {
            INPUT_REQUIRED => AttentionReason::HumanInputRequired,
            WORKER_BLOCKED => AttentionReason::DelegationBlocked(DelegationKind::Implement),
            other => panic!("unknown label {other}"),
        });
        self.set_row(
            session,
            reason.map(|reason| Projection {
                workspace: WS.into(),
                reason: Some(reason),
                title: "Fixture chat".into(),
                since: now.millis,
                ..Default::default()
            }),
            now,
        );
    }

    fn set_row(&self, session: &str, row: Option<Projection>, now: Time) {
        let mut state = self.hub.state.lock().unwrap();
        if self
            .hub
            .set_row(&mut state, TargetId::Session(session.into()), row, now)
        {
            self.hub.observe(&mut state, now);
        }
    }

    fn watch(
        &self,
        viewer: &str,
        notify: bool,
        from: Option<pb::AttentionCursor>,
        sec: u64,
    ) -> Watch {
        self.hub
            .watch(
                key(viewer),
                pb::AttentionWatchRequest {
                    viewer_id: viewer.into(),
                    notify,
                    from,
                },
                self.at(sec),
            )
            .unwrap()
    }

    async fn tls(&self) -> (Channel, Running) {
        let bound = local_owner_server::bind(self.fixture.services.host.root())
            .await
            .unwrap();
        let address = bound.local_addr().unwrap();
        let service = self.service.clone();
        let identity = self.fixture.services.identity.clone().unwrap();
        let server = tokio::spawn(async move {
            local_owner_server::serve(service, identity, Arc::new(OWNER.into()), bound)
                .await
                .unwrap();
        });
        let channel = local_owner::channel(address, OWNER.into(), None)
            .await
            .unwrap();
        (channel, Running(server))
    }

    async fn shared(&self) -> (String, Channel, Running) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = self.service.clone();
        let server = tokio::spawn(async move {
            crate::agentd::server::serve_bound(
                service,
                Arc::new(SHARED.into()),
                Arc::new(OWNER.into()),
                listener,
            )
            .await
            .unwrap();
        });
        let endpoint = format!("http://{address}");
        let channel = tonic::transport::Endpoint::from_shared(endpoint.clone())
            .unwrap()
            .connect_lazy();
        (endpoint, channel, Running(server))
    }

    fn request<T>(&self, value: T, device: bool) -> Request<T> {
        let mut request = device_request(
            value,
            false,
            device.then(|| self.fixture.proofs[0].as_str()),
        );
        request
            .metadata_mut()
            .insert(metadata::STAGE7_CAPABILITY, "v1".parse().unwrap());
        request.metadata_mut().insert(
            gitterm_core::stage4::STORES_HEADER,
            gitterm_core::stage4::stores_header_value(gitterm_core::stage4::CLIENT_STORES)
                .parse()
                .unwrap(),
        );
        request
    }

    fn chat_event(&self, event: HarnessEvent) {
        self.hub.chat_event(WS, SESSION, "Fixture chat", &event);
    }

    fn task_store(&self) -> TaskStore {
        TaskStore::load(
            self.fixture
                .services
                .host
                .root()
                .join("attention-tasks.json"),
        )
        .unwrap()
    }
}

struct Running(tokio::task::JoinHandle<()>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn key(id: &str) -> ViewerKey {
    ViewerKey {
        principal: Principal::Shared,
        id: id.into(),
    }
}

fn notices(stream: &mut Watch) -> Vec<pb::AttentionNotice> {
    std::iter::from_fn(|| stream.events.try_recv().ok())
        .filter_map(|row| match row.event {
            Some(Event::Notice(notice)) => Some(notice),
            _ => None,
        })
        .collect()
}

fn snapshot(frame: &pb::AttentionWatchEvent) -> &pb::AttentionSnapshot {
    match frame.event.as_ref().unwrap() {
        Event::Snapshot(snapshot) => snapshot,
        _ => panic!("expected Attention snapshot"),
    }
}

#[tokio::test]
async fn attention_timing_parity() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, true, None, 0);
    app.row("restored", Some(INPUT_REQUIRED), 4);
    assert!(notices(&mut viewer).is_empty());
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    assert_eq!(
        notices(&mut viewer)
            .iter()
            .map(|n| n.label.as_str())
            .collect::<Vec<_>>(),
        [INPUT_REQUIRED]
    );
    app.row(SESSION, Some(INPUT_REQUIRED), 100);
    assert!(notices(&mut viewer).is_empty());
    app.row(SESSION, None, 101);
    app.row(SESSION, Some(INPUT_REQUIRED), 102);
    assert_eq!(notices(&mut viewer).len(), 1);
    app.row(SESSION, None, 103);
    app.row(SESSION, Some(INPUT_REQUIRED), 161);
    assert!(notices(&mut viewer).is_empty());
    app.row(SESSION, None, 161);
    app.row(SESSION, Some(INPUT_REQUIRED), 162);
    assert_eq!(notices(&mut viewer).len(), 1);

    let terminal = |working, reason| Projection {
        workspace: WS.into(),
        title: "Fixture terminal".into(),
        running: working,
        reason,
        requires_work: true,
        ..Default::default()
    };
    let input = Some(AttentionReason::HumanInputRequired);
    app.set_row("terminal", Some(terminal(false, input)), app.at(170));
    assert!(notices(&mut viewer).is_empty());
    app.set_row("terminal", Some(terminal(true, None)), app.at(171));
    app.set_row("terminal", Some(terminal(false, input)), app.at(172));
    assert_eq!(notices(&mut viewer).len(), 1);
    app.set_row("terminal", Some(terminal(false, None)), app.at(250));
    app.set_row("terminal", Some(terminal(false, input)), app.at(251));
    assert!(notices(&mut viewer).is_empty());
    app.row(SESSION, Some(WORKER_BLOCKED), 253);
    assert_eq!(notices(&mut viewer)[0].label, WORKER_BLOCKED);
}

#[tokio::test]
async fn front_is_per_viewer() {
    let app = Desktop::new().await;
    let mut front = app.watch("front", true, None, 0);
    let mut back = app.watch("back", true, None, 0);
    app.hub
        .set_front(
            key("front"),
            "front".into(),
            Front {
                workspace: Some(WS.into()),
                session: Some(SESSION.into()),
                task: None,
            },
        )
        .unwrap();
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    assert!(notices(&mut front).is_empty());
    assert_eq!(notices(&mut back).len(), 1);
    app.hub
        .set_front(key("front"), "clear-front".into(), Front::default())
        .unwrap();
    app.row("other", Some(INPUT_REQUIRED), 6);
    assert_eq!(notices(&mut front).len(), 1);
    assert_eq!(notices(&mut back).len(), 1);
}

#[tokio::test]
async fn replay_only_with_cursor() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, true, None, 0);
    let cursor = viewer.initial[0].cursor.clone();
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    let id = notices(&mut viewer)[0].notice_id.clone();
    drop(viewer);
    let foreign = app.watch("foreign", true, cursor.clone(), 6);
    assert!(snapshot(&foreign.initial[0]).reset);
    assert_eq!(foreign.initial.len(), 1);
    let resumed = app.watch(VIEWER, true, cursor.clone(), 7);
    assert!(!snapshot(&resumed.initial[0]).reset);
    assert!(
        resumed.initial[1].cursor.as_ref().unwrap().seq
            > resumed.initial[0].cursor.as_ref().unwrap().seq
    );
    assert!(matches!(&resumed.initial[1].event, Some(Event::Notice(n)) if n.notice_id == id));
    drop(resumed);
    app.row(SESSION, None, 8);
    let resumed = app.watch(VIEWER, true, cursor, 9);
    assert_eq!(resumed.initial.len(), 1);
    drop(resumed);
    app.row(SESSION, Some(INPUT_REQUIRED), 70);
    let mut cold = app.watch(VIEWER, true, None, 71);
    assert_eq!(cold.initial.len(), 1);
    assert!(!snapshot(&cold.initial[0]).reset);
    app.row("during-grace", Some(INPUT_REQUIRED), 75);
    app.row("after-grace", Some(INPUT_REQUIRED), 76);
    assert_eq!(notices(&mut cold).len(), 1);
}

#[tokio::test]
async fn attention_replay_expiry() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, true, None, 0);
    let cursor = viewer.initial[0].cursor.clone();
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    assert_eq!(notices(&mut viewer).len(), 1);
    // Hold a stream open past notice expiry, independently of viewer expiry.
    let resumed = app.watch(VIEWER, true, cursor.clone(), 605);
    assert!(!snapshot(&resumed.initial[0]).reset);
    assert_eq!(resumed.initial.len(), 1);
    drop(resumed);
    // Lease drop uses the real clock; this test's 605-second clock is synthetic.
    app.hub
        .state
        .lock()
        .unwrap()
        .viewers
        .get_mut(&key(VIEWER))
        .unwrap()
        .disconnected = Some(app.at(605).monotonic);
    let stale = app.watch(VIEWER, true, cursor, 1205);
    assert!(snapshot(&stale.initial[0]).reset);
    assert_eq!(stale.initial.len(), 1);
}

#[tokio::test]
async fn mute_is_per_client() {
    let app = Desktop::new().await;
    let mut muted = app.watch("muted", true, None, 0);
    let mut enabled = app.watch("enabled", true, None, 0);
    let mut request = app.request(
        pb::AttentionSetNotifyRequest {
            viewer_id: "muted".into(),
            request_id: "mute".into(),
            enabled: false,
        },
        false,
    );
    request.extensions_mut().clear();
    app.service
        .attention_service(true)
        .unwrap()
        .set_notify(request)
        .await
        .unwrap();
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    assert!(notices(&mut muted).is_empty());
    assert_eq!(notices(&mut enabled).len(), 1);
}

#[tokio::test]
async fn parked_return_bypasses_notifier() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, true, None, 0);
    let mut muted = app.watch("muted", false, None, 0);
    app.hub
        .parked_return_at(WS, gitterm_core::park::WakeReason::NeedsYou, app.at(1));
    app.hub
        .parked_return_at(WS, gitterm_core::park::WakeReason::Finished, app.at(2));
    assert_eq!(notices(&mut viewer)[0].body, "Back from parked: finished");
    assert!(notices(&mut muted).is_empty());
}

#[tokio::test]
async fn task_input_does_not_duplicate_a_catalog_tab_notice() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, true, None, 0);
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    let now = app.at(5);
    {
        let mut state = app.hub.state.lock().unwrap();
        let changed = app.hub.set_row(
            &mut state,
            TargetId::Task("fixture-task".into()),
            Some(Projection {
                workspace: WS.into(),
                reason: Some(AttentionReason::HumanInputRequired),
                ..Default::default()
            }),
            now,
        );
        assert!(changed);
        app.hub.observe(&mut state, now);
    }
    let notices = notices(&mut viewer);
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].target.as_ref().unwrap().target,
        Some(Target::SessionUid(SESSION.into()))
    );
}

const TASK: &str = "fixture-task";
const STAMP: &str = "2026-01-01T00:00:00Z";

fn task_fixture(app: &Desktop, id: &str) -> TaskRecord {
    let root = app.fixture.services.host.root();
    TaskRecord::new_draft(
        NewTaskRecord {
            task_id: id.into(),
            title: "Fixture task".into(),
            objective: "Verify task focus".into(),
            workspace: WorkspaceIdentity {
                name: "Fixture".into(),
                location: WorkspaceLocationIdentity::Local {
                    directory: root.parent().unwrap().join("desktop"),
                },
            },
            repository: RepositoryIdentity {
                common_dir: root.join("repository"),
                remote_url: None,
            },
            base: GitBase {
                reference: "fixture-base".into(),
                commit: "abcdef".into(),
            },
            branch: "fixture-branch".into(),
            executor: ExecutorTarget::Local,
            issue: None,
            harness: None,
            stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
        },
        STAMP,
    )
}

#[tokio::test]
async fn front_task_ack_once_per_change() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    let mut task = task_fixture(&app, TASK);
    task.attention.unread = true;
    task.attention.reason = Some(TaskAttentionReason::CompletedUnread);
    store.insert(task).unwrap();
    app.hub.task_commits(&store, [], [], true);
    let focus = Front {
        workspace: Some(WS.into()),
        task: Some(TASK.into()),
        session: None,
    };
    let rev = store.revision();
    let without_viewer = app
        .hub
        .set_front(key(VIEWER), "focus".into(), focus.clone());
    assert_eq!(
        without_viewer.err().unwrap().code(),
        Code::FailedPrecondition
    );
    assert_eq!(store.revision(), rev);

    let _viewer = app.watch(VIEWER, false, None, 0);
    let mut ids = Vec::new();
    let mut ack = |task: &str| {
        ids.push(task.to_owned());
        store
            .acknowledge_attention(task, "2026-01-01T00:00:01Z")
            .unwrap();
        Ok(())
    };
    let pending = app
        .hub
        .set_front(key(VIEWER), "focus".into(), focus.clone())
        .unwrap()
        .unwrap();
    assert_eq!(
        app.hub.state.lock().unwrap().viewers[&key(VIEWER)].front,
        focus
    );
    let failed = app
        .hub
        .acknowledge_front(pending, |_| Err(Status::unavailable("fixture")));
    assert_eq!(failed.unwrap_err().code(), Code::Unavailable);
    for (request, front) in [
        ("focus", focus.clone()),
        ("focus", focus.clone()),
        ("same-focus", focus.clone()),
        ("clear", Front::default()),
        ("focus", focus.clone()),
        ("return", focus),
    ] {
        if let Some(pending) = app
            .hub
            .set_front(key(VIEWER), request.into(), front)
            .unwrap()
        {
            app.hub.acknowledge_front(pending, &mut ack).unwrap();
        }
    }
    assert_eq!(ids, [TASK, TASK]);
    assert!(!store.get(TASK).unwrap().attention.unread);
    assert_eq!(store.get(TASK).unwrap().attention.reason, None);
}

fn bearer<T>(mut request: Request<T>, token: &str) -> Request<T> {
    request.metadata_mut().insert(
        metadata::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    request
}

#[tokio::test]
async fn attention_authorization_table() {
    let app = Desktop::new().await;
    app.row(SESSION, Some(INPUT_REQUIRED), 0);
    app.set_row(
        "foreign",
        Some(Projection {
            workspace: "fixture-mirror".into(),
            ..Default::default()
        }),
        app.at(0),
    );
    let (local, _owner) = app.tls().await;
    let (_, remote, _shared) = app.shared().await;
    let phones =
        crate::agentd::phones::PhoneRegistry::load(app.fixture.services.host.root()).unwrap();
    let code = phones
        .create_pairing("Fixture phone", crate::agentd::phones::PhoneScope::Act)
        .unwrap();
    let phone = phones.redeem(&code.code).unwrap();
    for (name, channel, device, token, expected) in [
        ("owner", local.clone(), true, OWNER, Code::Ok),
        ("shared", remote.clone(), false, SHARED, Code::Ok),
        ("unverified", local, false, OWNER, Code::PermissionDenied),
        (
            "phone",
            remote.clone(),
            false,
            phone.token.as_str(),
            Code::Unauthenticated,
        ),
        (
            "owner-token-on-shared",
            remote,
            false,
            OWNER,
            Code::Unauthenticated,
        ),
    ] {
        let mut client = AttentionClient::new(channel.clone());
        if expected == Code::Ok {
            let handshake = GitTermAgentClient::new(channel)
                .handshake(bearer(
                    app.request(pb::HandshakeRequest::default(), device),
                    token,
                ))
                .await
                .unwrap()
                .into_inner();
            assert!(handshake.capabilities.iter().any(|cap| cap == CAPABILITY));
        }
        let watch = client
            .watch(bearer(
                app.request(
                    pb::AttentionWatchRequest {
                        viewer_id: name.into(),
                        notify: true,
                        from: None,
                    },
                    device,
                ),
                token,
            ))
            .await;
        let mut stream = match watch {
            Ok(stream) => {
                assert_eq!(expected, Code::Ok, "{name} Watch");
                let mut stream = stream.into_inner();
                let first = stream.message().await.unwrap().unwrap();
                assert_eq!(snapshot(&first).sessions.len(), 1);
                Some(stream)
            }
            Err(error) => {
                assert_eq!(error.code(), expected, "{name} Watch");
                None
            }
        };
        let set_front = client
            .set_front(bearer(
                app.request(
                    pb::AttentionSetFrontRequest {
                        request_id: format!("{name}-front"),
                        viewer_id: name.into(),
                        workspace_uid: Some(WS.into()),
                        session_uid: Some(SESSION.into()),
                        task_id: None,
                    },
                    device,
                ),
                token,
            ))
            .await;
        let notify = client
            .set_notify(bearer(
                app.request(
                    pb::AttentionSetNotifyRequest {
                        request_id: format!("{name}-notify"),
                        viewer_id: name.into(),
                        enabled: false,
                    },
                    device,
                ),
                token,
            ))
            .await;
        let visit = client
            .visit(bearer(
                app.request(
                    pb::AttentionVisitRequest {
                        request_id: format!("{name}-visit"),
                        session_uid: SESSION.into(),
                    },
                    device,
                ),
                token,
            ))
            .await;
        let ack = client
            .ack(bearer(
                app.request(
                    pb::AttentionAckRequest {
                        request_id: format!("{name}-ack"),
                        viewer_id: name.into(),
                        notice_ids: Vec::new(),
                    },
                    device,
                ),
                token,
            ))
            .await;
        for (rpc, result) in [
            ("SetFront", set_front),
            ("SetNotify", notify),
            ("Visit", visit),
            ("Ack", ack),
        ] {
            assert_eq!(
                result.map_or_else(|e| e.code(), |_| Code::Ok),
                expected,
                "{name} {rpc}"
            );
        }
        if expected == Code::Ok {
            assert_eq!(
                client
                    .visit(bearer(
                        app.request(
                            pb::AttentionVisitRequest {
                                request_id: format!("{name}-foreign"),
                                session_uid: "foreign".into(),
                            },
                            device
                        ),
                        token
                    ))
                    .await
                    .unwrap_err()
                    .code(),
                Code::PermissionDenied
            );
            assert_eq!(
                client
                    .set_front(bearer(
                        app.request(
                            pb::AttentionSetFrontRequest {
                                request_id: format!("{name}-unscoped"),
                                viewer_id: name.into(),
                                session_uid: Some("foreign".into()),
                                ..Default::default()
                            },
                            device
                        ),
                        token
                    ))
                    .await
                    .unwrap_err()
                    .code(),
                Code::PermissionDenied
            );
        }
        drop(stream.take());
    }
}

#[tokio::test]
async fn relayed_viewer_reconnect_no_duplicate() {
    let app = Desktop::new().await;
    let (endpoint, _, _remote) = app.shared().await;
    let (channel, _owner) = app.tls().await;
    let connection = app
        .fixture
        .services
        .host
        .connections()
        .unwrap()
        .upsert(
            "fixture",
            pb::ConnectionUpsertRequest {
                request_id: "attention-relay".into(),
                row: Some(pb::ConnectionRow {
                    name: "Fixture remote".into(),
                    endpoint,
                    ..Default::default()
                }),
                credential: Some(pb::connection_upsert_request::Credential::Token(
                    SHARED.into(),
                )),
            },
        )
        .unwrap()
        .row
        .unwrap()
        .id;
    let relay = |mut request: Request<_>| {
        request
            .metadata_mut()
            .insert(metadata::CONNECTION, connection.parse().unwrap());
        request
    };
    let mut client = AttentionClient::new(channel);
    let open = |from| {
        relay(app.request(
            pb::AttentionWatchRequest {
                viewer_id: VIEWER.into(),
                notify: true,
                from,
            },
            true,
        ))
    };
    let mut first = client.watch(open(None)).await.unwrap().into_inner();
    let cursor = first.message().await.unwrap().unwrap().cursor;
    // Advance only the notifier start time. The relay and stream lifetimes
    // still run on the real clock.
    app.hub
        .state
        .lock()
        .unwrap()
        .viewers
        .get_mut(&key(VIEWER))
        .unwrap()
        .notifier = NeedsYouNotifier::new(Instant::now() - Duration::from_secs(6));
    let put = |id| {
        app.set_row(
            id,
            Some(Projection {
                workspace: WS.into(),
                title: "Fixture chat".into(),
                reason: Some(AttentionReason::HumanInputRequired),
                ..Default::default()
            }),
            Time::now(),
        )
    };
    put(SESSION);
    let _delta = first.message().await.unwrap().unwrap();
    let event = first.message().await.unwrap().unwrap();
    let Some(Event::Notice(notice)) = event.event else {
        panic!("expected live notice");
    };
    let mut ack = app.request(
        pb::AttentionAckRequest {
            viewer_id: VIEWER.into(),
            request_id: "presented".into(),
            notice_ids: vec![notice.notice_id.clone()],
        },
        true,
    );
    ack.metadata_mut()
        .insert(metadata::CONNECTION, connection.parse().unwrap());
    client.ack(ack).await.unwrap();
    drop(first);
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.hub.state.lock().unwrap().viewers[&key(VIEWER)]
            .connection
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    put("while-disconnected");
    let mut resumed = client.watch(open(cursor)).await.unwrap().into_inner();
    let reset = resumed.message().await.unwrap().unwrap();
    assert!(!snapshot(&reset).reset);
    let replay = resumed.message().await.unwrap().unwrap();
    let Some(Event::Notice(missed)) = replay.event else {
        panic!("expected replayed notice");
    };
    assert_ne!(missed.notice_id, notice.notice_id);
    assert_eq!(
        missed.target.unwrap().target,
        Some(Target::SessionUid("while-disconnected".into()))
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), resumed.message())
            .await
            .is_err()
    );
}

pub(in crate::agentd) async fn bench_hub() -> (impl Drop, Arc<AttentionHub>) {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, true, None, 0);
    let hub = app.hub.clone();
    let drain = tokio::spawn(async move { while viewer.events.recv().await.is_some() {} });
    (BenchFixture { _app: app, drain }, hub)
}

struct BenchFixture {
    _app: Desktop,
    drain: tokio::task::JoinHandle<()>,
}

impl Drop for BenchFixture {
    fn drop(&mut self) {
        self.drain.abort();
    }
}

#[tokio::test]
async fn title_tracker_uses_processor() {
    let app = Desktop::new().await;
    let hub = app.hub.clone();
    let mut stream = app.watch(VIEWER, true, None, 0);
    crate::agentd::sessions::test_attention_parsers(hub, |source| {
        let mut deltas = Vec::new();
        while let Ok(event) = stream.events.try_recv() {
            if let Some(Event::Session(row)) = event.event {
                assert_eq!(row.session_uid, source);
                deltas.push((row.running, row.reason));
            }
        }
        let input = pb::SessionAttentionReason::HumanInputRequired as i32;
        assert_eq!(deltas, [(true, 0), (false, input), (false, 0)]);
    });
}

fn input_request(id: &str) -> HarnessEvent {
    HarnessEvent::RuntimeRequest {
        request_id: id.into(),
        tool_use_id: id.into(),
        kind: RuntimeRequestKind::Question {
            questions: json!([]),
        },
    }
}

fn completed_turn() -> HarnessEvent {
    HarnessEvent::TurnCompleted {
        status: TurnStatus::Completed,
        usage: json!(null),
        cost_usd: None,
        rate_limit: None,
    }
}

fn request_watch(id: &str, notify: bool) -> pb::AttentionWatchRequest {
    pb::AttentionWatchRequest {
        viewer_id: id.into(),
        notify,
        from: None,
    }
}

fn reason(app: &Desktop) -> pb::SessionAttentionReason {
    app.hub.test_session(SESSION).unwrap().reason()
}

fn delegation_fixture(app: &Desktop, store: &mut TaskStore, kind: DelegationKind) -> String {
    let child = match kind {
        DelegationKind::Consult => DelegationChild::CodexConsult {
            thread_id: None,
            model: None,
        },
        DelegationKind::Implement => DelegationChild::TaskSession {
            task_id: TASK.into(),
            task_session_id: None,
            conversation: None,
            preset_name: None,
            model: None,
            role: None,
        },
        DelegationKind::Review => unreachable!(),
    };
    let delegation = Delegation::new_requested(
        NewDelegation {
            kind,
            parent: DelegationParent {
                session_uid: SESSION.into(),
                chat_session_id: None,
                workspace: "Fixture".into(),
                cwd: app.fixture.services.host.root().to_path_buf(),
            },
            child,
            brief: "Fixture request".into(),
            target: None,
            previous: None,
            options: DelegationRunOptions::default(),
        },
        STAMP,
    );
    let id = delegation.delegation_id.clone();
    store.insert_delegation(delegation).unwrap();
    id
}

fn delegation_result() -> DelegationResult {
    DelegationResult {
        handoff: Some(TaskHandoff {
            summary: "Fixture result".into(),
            decisions: vec![],
            next_steps: vec![],
            blockers: vec![],
            updated_by_session_id: None,
            updated_at: STAMP.into(),
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn one_connected_front_suppresses_host_unread_and_delegation_reasons() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    let ready = delegation_fixture(&app, &mut store, DelegationKind::Consult);
    let failed = delegation_fixture(&app, &mut store, DelegationKind::Consult);
    app.hub.task_commits(&store, [], [], true);
    let front = app.watch("front", false, None, 0);
    let _back = app.watch("back", false, None, 0);
    let service = app.service.attention_service(true).unwrap();
    service
        .set_front(app.request(
            pb::AttentionSetFrontRequest {
                request_id: "front".into(),
                viewer_id: "front".into(),
                session_uid: Some(SESSION.into()),
                ..Default::default()
            },
            false,
        ))
        .await
        .unwrap();

    app.chat_event(completed_turn());
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);
    store
        .complete_delegation(&ready, delegation_result(), STAMP)
        .unwrap();
    app.hub.task_commits(&store, [], [0], false);
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);

    drop(front);
    app.chat_event(completed_turn());
    assert_eq!(reason(&app), pb::SessionAttentionReason::CompletedUnread);
    store
        .set_delegation_status(
            &failed,
            DelegationStatus::Failed {
                message: "fixture".into(),
            },
            STAMP,
        )
        .unwrap();
    app.hub.task_commits(&store, [], [1], false);
    assert_eq!(reason(&app), pb::SessionAttentionReason::DelegationFailed);
}

#[tokio::test]
async fn front_consumes_the_worker_blocked_marker_but_only_its_own_notice() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    store.insert(task_fixture(&app, TASK)).unwrap();
    let blocked = delegation_fixture(&app, &mut store, DelegationKind::Implement);
    app.hub.task_commits(&store, [], [], true);
    let mut front = app.watch("front", true, None, 0);
    let mut back = app.watch("back", true, None, 0);
    app.hub
        .set_front(
            key("front"),
            "front".into(),
            Front {
                workspace: Some(WS.into()),
                session: Some(SESSION.into()),
                task: None,
            },
        )
        .unwrap();
    for viewer in app.hub.state.lock().unwrap().viewers.values_mut() {
        viewer.notifier = NeedsYouNotifier::new(Instant::now() - Duration::from_secs(5));
    }

    store
        .block_delegation(&blocked, delegation_result(), STAMP)
        .unwrap();
    app.hub.task_commits(&store, [], [0], false);
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);
    assert!(notices(&mut front).is_empty());
    let notices = notices(&mut back);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].label, WORKER_BLOCKED);
}

#[tokio::test]
async fn chat_reducer_tracks_requests_turns_visit_and_close() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, false, None, 0);
    app.chat_event(HarnessEvent::TextDelta("fixture".into()));
    assert!(app.hub.test_session(SESSION).is_none());
    app.chat_event(HarnessEvent::TurnStarted {
        session_id: None,
        model: None,
    });
    app.chat_event(input_request("first"));
    app.chat_event(input_request("second"));
    app.chat_event(input_request("second"));
    let row = app.hub.test_session(SESSION).unwrap();
    assert!(row.running);
    assert_eq!(row.pending, 2);
    assert_eq!(row.reason(), pb::SessionAttentionReason::HumanInputRequired);

    let service = app.service.attention_service(true).unwrap();
    let visit = |id: &str| {
        app.request(
            pb::AttentionVisitRequest {
                request_id: id.into(),
                session_uid: SESSION.into(),
            },
            false,
        )
    };
    service.visit(visit("input")).await.unwrap();
    assert_eq!(reason(&app), pb::SessionAttentionReason::HumanInputRequired);
    app.chat_event(HarnessEvent::RuntimeRequestResolved {
        request_id: "first".into(),
    });
    assert_eq!(app.hub.test_session(SESSION).unwrap().pending, 1);
    app.chat_event(HarnessEvent::RuntimeRequestResolved {
        request_id: "second".into(),
    });
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);

    app.chat_event(input_request("third"));
    app.chat_event(completed_turn());
    let row = app.hub.test_session(SESSION).unwrap();
    assert!(!row.running);
    assert_eq!(row.pending, 0);
    assert_eq!(row.reason(), pb::SessionAttentionReason::CompletedUnread);
    service.visit(visit("unread")).await.unwrap();
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);
    app.chat_event(HarnessEvent::Error("fixture failure".into()));
    service.visit(visit("failed")).await.unwrap();
    assert_eq!(reason(&app), pb::SessionAttentionReason::AgentFailed);
    app.chat_event(HarnessEvent::ConversationReset { trigger: None });
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);

    app.hub.close_chat(SESSION);
    app.hub.close_chat(SESSION);
    assert!(app.hub.test_session(SESSION).is_none());
    let removals: Vec<_> = std::iter::from_fn(|| viewer.events.try_recv().ok())
        .filter_map(|frame| match frame.event {
            Some(Event::RemovedSessionUid(uid)) => Some(uid),
            _ => None,
        })
        .collect();
    assert_eq!(removals, [SESSION]);
}

#[tokio::test]
async fn delegation_results_seed_a_catalog_parent_and_visit_clears_them() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    store.insert(task_fixture(&app, TASK)).unwrap();
    let completed = delegation_fixture(&app, &mut store, DelegationKind::Consult);
    let failed = delegation_fixture(&app, &mut store, DelegationKind::Consult);
    let blocked = delegation_fixture(&app, &mut store, DelegationKind::Implement);
    app.hub.task_commits(&store, [], [], true);
    assert!(app.hub.test_session(SESSION).is_none());
    let mut viewer = app.watch(VIEWER, true, None, 0);
    let service = app.service.attention_service(true).unwrap();

    store
        .complete_delegation(&completed, delegation_result(), STAMP)
        .unwrap();
    store
        .set_delegation_status(
            &failed,
            DelegationStatus::Failed {
                message: "fixture".into(),
            },
            STAMP,
        )
        .unwrap();
    store
        .block_delegation(&blocked, delegation_result(), STAMP)
        .unwrap();
    for (index, expected, kind) in [
        (
            0,
            pb::SessionAttentionReason::DelegationReady,
            pb::AttentionDelegationKind::Consult,
        ),
        (
            1,
            pb::SessionAttentionReason::DelegationFailed,
            pb::AttentionDelegationKind::Consult,
        ),
        (
            2,
            pb::SessionAttentionReason::DelegationBlocked,
            pb::AttentionDelegationKind::Implement,
        ),
    ] {
        app.hub.task_commits(&store, [], [index], false);
        let row = app.hub.test_session(SESSION).unwrap();
        assert_eq!(row.workspace_uid, WS);
        assert_eq!(row.reason(), expected);
        assert_eq!(row.delegation_kind(), kind);
        service
            .visit(app.request(
                pb::AttentionVisitRequest {
                    request_id: format!("visit-{index}"),
                    session_uid: SESSION.into(),
                },
                false,
            ))
            .await
            .unwrap();
        assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);
    }
    while viewer.events.try_recv().is_ok() {}
    app.hub.task_commits(&store, [], [0, 1, 2], false);
    assert!(viewer.events.try_recv().is_err());

    store.archive(TASK, STAMP).unwrap();
    app.hub.task_commits(&store, [0], [], false);
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);
    store
        .complete_delegation(&blocked, delegation_result(), STAMP)
        .unwrap();
    app.hub.task_commits(&store, [], [2], false);
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);
    assert!(viewer.events.try_recv().is_err());
}

#[tokio::test]
async fn worker_row_changes_and_terminal_close_reduce_once() {
    let app = Desktop::new().await;
    app.hub.test_bind_worker(SESSION, WS);
    let mut viewer = app.watch(VIEWER, false, None, 0);
    let live = pb::TaskWorkerRow {
        task_session_id: SESSION.into(),
        live: true,
        ..Default::default()
    };
    let waiting = pb::TaskWorkerRow {
        needs_input: true,
        ..live.clone()
    };
    let live = [live];
    let waiting = [waiting];
    app.hub.update_worker_rows(&[], &live);
    assert!(app.hub.test_session(SESSION).unwrap().running);
    app.hub.update_worker_rows(&live, &waiting);
    let delta = viewer.events.try_recv().unwrap();
    assert!(matches!(delta.event, Some(Event::Session(row)) if row.running));
    let delta = viewer.events.try_recv().unwrap();
    assert!(matches!(delta.event, Some(Event::Session(row))
        if row.reason() == pb::SessionAttentionReason::HumanInputRequired));
    app.hub.update_worker_rows(&waiting, &waiting);
    assert!(viewer.events.try_recv().is_err());
    app.hub.update_worker_rows(&waiting, &[]);
    assert!(matches!(viewer.events.try_recv().unwrap().event,
        Some(Event::RemovedSessionUid(uid)) if uid == SESSION));

    app.hub
        .terminal_title(SESSION, None, "", Some("✳ Fixture".into()));
    assert_eq!(reason(&app), pb::SessionAttentionReason::HumanInputRequired);
    app.hub.terminal_closed(SESSION, true);
    assert!(app.hub.test_session(SESSION).is_none());
    app.hub.update_worker_rows(&[], &live);
    assert_eq!(reason(&app), pb::SessionAttentionReason::Unspecified);
}

#[tokio::test]
async fn enabling_notify_observes_the_current_request_immediately() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, false, None, 0);
    app.chat_event(input_request("fixture-input"));
    assert!(notices(&mut viewer).is_empty());
    app.hub
        .state
        .lock()
        .unwrap()
        .viewers
        .get_mut(&key(VIEWER))
        .unwrap()
        .notifier = NeedsYouNotifier::new(Instant::now() - Duration::from_secs(5));

    let service = app.service.attention_service(true).unwrap();
    for _ in 0..2 {
        service
            .set_notify(app.request(
                pb::AttentionSetNotifyRequest {
                    viewer_id: VIEWER.into(),
                    request_id: "enable".into(),
                    enabled: true,
                },
                false,
            ))
            .await
            .unwrap();
    }
    let notices = notices(&mut viewer);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].label, INPUT_REQUIRED);
}

#[tokio::test]
async fn resuming_with_notify_enabled_observes_after_the_snapshot() {
    let app = Desktop::new().await;
    let viewer = app.watch(VIEWER, false, None, 0);
    let cursor = viewer.initial[0].cursor.clone();
    drop(viewer);
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    let mut resumed = app.watch(VIEWER, true, cursor, 6);
    assert_eq!(resumed.initial.len(), 1);
    assert!(!snapshot(&resumed.initial[0]).reset);
    let frame = resumed.events.try_recv().unwrap();
    assert_eq!(
        frame.cursor.unwrap().seq,
        resumed.initial[0].cursor.as_ref().unwrap().seq + 1
    );
    assert!(matches!(frame.event, Some(Event::Notice(notice)) if notice.label == INPUT_REQUIRED));
}

#[tokio::test]
async fn replacement_aborts_old_watch_and_keeps_its_notifier() {
    let app = Desktop::new().await;
    let (_, channel, _server) = app.shared().await;
    let mut client = AttentionClient::new(channel);
    let request = || bearer(app.request(request_watch(VIEWER, true), false), SHARED);
    let mut original = client.watch(request()).await.unwrap().into_inner();
    original.message().await.unwrap().unwrap();
    app.hub
        .state
        .lock()
        .unwrap()
        .viewers
        .get_mut(&key(VIEWER))
        .unwrap()
        .notifier = NeedsYouNotifier::new(Instant::now() - Duration::from_secs(5));
    let mut replacement = client.watch(request()).await.unwrap().into_inner();
    replacement.message().await.unwrap().unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(2), original.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(ended.code(), Code::Aborted);
    assert_eq!(ended.message(), "viewer replaced");

    app.chat_event(input_request("fixture-launch-input"));
    let launch_frame = replacement.message().await.unwrap().unwrap();
    assert!(matches!(launch_frame.event, Some(Event::Session(_))));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), replacement.message())
            .await
            .is_err()
    );
    app.hub
        .state
        .lock()
        .unwrap()
        .viewers
        .get_mut(&key(VIEWER))
        .unwrap()
        .quiet_until = Instant::now();
    app.chat_event(HarnessEvent::RuntimeRequestResolved {
        request_id: "fixture-launch-input".into(),
    });
    app.chat_event(input_request("fixture-input"));
    let notice = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(Event::Notice(notice)) = replacement.message().await.unwrap().unwrap().event
            {
                break notice;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(notice.label, INPUT_REQUIRED);
}

#[tokio::test]
async fn scope_reset_keeps_notices_raised_after_reset_and_preserves_notifier_timing() {
    let app = Desktop::new().await;
    let old = app.hub.catalog().unwrap();
    let mut new = (*old).clone();
    new.catalog_id = "replacement-catalog".into();
    let viewer = app.watch(VIEWER, true, None, 0);
    let cursor = viewer.initial[0].cursor.clone();
    app.row(SESSION, Some(INPUT_REQUIRED), 5);

    app.hub.reset_scope(Some(&old), Some(&new), app.at(6));
    let mut old_end = viewer.ended;
    assert!(matches!(old_end.try_recv(), Ok(WatchEnd::ScopeChanged)));
    app.row("scope-gap", Some(INPUT_REQUIRED), 7);
    let mut resumed = app.watch(VIEWER, true, cursor, 8);
    let resumed_rows = snapshot(&resumed.initial[0]);
    assert!(resumed_rows.reset);
    assert!(resumed_rows
        .sessions
        .iter()
        .any(|row| row.session_uid == SESSION && row.age_ms == 3_000));
    assert_eq!(resumed.initial.len(), 2);
    assert!(
        matches!(resumed.initial[1].event, Some(Event::Notice(ref notice))
        if notice.replayed &&
            matches!(notice.target.as_ref().and_then(|target| target.target.as_ref()), Some(Target::SessionUid(uid)) if uid == "scope-gap"))
    );
    app.row("fresh", Some(INPUT_REQUIRED), 8);
    assert_eq!(notices(&mut resumed).len(), 1);
    app.row(SESSION, None, 9);
    app.row(SESSION, Some(INPUT_REQUIRED), 13);
    assert!(
        notices(&mut resumed).is_empty(),
        "the prior repeat interval survives too"
    );
}

#[tokio::test]
async fn chat_attention_row_is_removed_when_its_tab_leaves_catalog() {
    let app = Desktop::new().await;
    app.chat_event(input_request("fixture-removal"));
    let mut viewer = app.watch(VIEWER, false, None, 0);
    assert_eq!(snapshot(&viewer.initial[0]).sessions.len(), 1);
    let old = app.hub.catalog().unwrap();
    let mut new = (*old).clone();
    new.document.get_mut("workspaces").unwrap()[0]["tabs"] = json!([]);
    app.hub
        .reconcile_catalog_chats(&old, &new, &HashSet::from([WS]), app.at(1));
    assert!(
        matches!(viewer.events.try_recv().unwrap().event, Some(Event::RemovedSessionUid(uid)) if uid == SESSION)
    );
    assert!(app.hub.test_session(SESSION).is_none());
    app.chat_event(input_request("fixture-late-event"));
    assert!(app.hub.test_session(SESSION).is_none());
    app.hub
        .reconcile_catalog_chats(&new, &old, &HashSet::from([WS]), app.at(2));
    assert!(app.hub.test_session(SESSION).is_some());
    assert!(matches!(
        viewer.events.try_recv().unwrap().event,
        Some(Event::Session(row)) if row.pending == 2
    ));
    app.hub.close_chat(SESSION);
    assert!(!app.hub.state.lock().unwrap().chats.contains_key(SESSION));
}

#[tokio::test]
async fn unmapped_task_keeps_session_front_and_refused_focus_clears_it() {
    let app = Desktop::new().await;
    let _viewer = app.watch(VIEWER, true, None, 0);
    let focus = Front {
        workspace: Some(WS.into()),
        session: Some(SESSION.into()),
        task: Some("missing-task".into()),
    };
    assert!(app
        .hub
        .set_front(key(VIEWER), "focus".into(), focus.clone())
        .unwrap()
        .is_none());
    {
        let state = app.hub.state.lock().unwrap();
        let front = &state.viewers[&key(VIEWER)].front;
        assert_eq!(front.session, focus.session);
        assert_eq!(front.task, None);
    }
    let refused = app.hub.set_front(
        key(VIEWER),
        "refused".into(),
        Front {
            workspace: Some("outside-catalog".into()),
            ..focus
        },
    );
    assert_eq!(refused.err().unwrap().code(), Code::PermissionDenied);
    assert_eq!(
        app.hub.state.lock().unwrap().viewers[&key(VIEWER)].front,
        Front::default()
    );
}

#[tokio::test]
async fn mapped_worker_terminal_without_a_row_suppresses_its_front_task_notice() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    let mut task = task_fixture(&app, TASK);
    const WORKER: &str = "fixture-worker-terminal";
    task.sessions.push(TaskSessionRecord {
        task_session_id: WORKER.into(),
        label: "Fixture terminal".into(),
        harness: None,
        conversation: None,
        objective_delivery: Default::default(),
        worker: None,
        extra: Default::default(),
        launch_identity: None,
        created_at: STAMP.into(),
        updated_at: STAMP.into(),
    });
    store.insert(task).unwrap();
    app.hub.task_commits(&store, [], [], true);
    assert!(app.hub.test_session(WORKER).is_none());

    let mut front = app.watch("front", true, None, 0);
    let mut back = app.watch("back", true, None, 0);
    let focus = Front {
        workspace: Some(WS.into()),
        session: Some(WORKER.into()),
        task: Some(TASK.into()),
    };
    let wrong_task = app.hub.set_front(
        key("front"),
        "wrong-task".into(),
        Front {
            task: Some("other-task".into()),
            ..focus.clone()
        },
    );
    assert_eq!(wrong_task.err().unwrap().code(), Code::PermissionDenied);
    assert!(app
        .hub
        .set_front(key("front"), "focus-worker".into(), focus)
        .unwrap()
        .is_some());
    app.hub
        .visit(
            key("front").principal,
            pb::AttentionVisitRequest {
                request_id: "visit-worker".into(),
                session_uid: WORKER.into(),
            },
            app.at(6),
        )
        .unwrap();
    let now = app.at(6);
    {
        let mut state = app.hub.state.lock().unwrap();
        app.hub.set_row(
            &mut state,
            TargetId::Task(TASK.into()),
            Some(Projection {
                workspace: WS.into(),
                reason: Some(AttentionReason::HumanInputRequired),
                ..Default::default()
            }),
            now,
        );
        app.hub.observe(&mut state, now);
    }
    assert!(notices(&mut front).is_empty());
    assert_eq!(notices(&mut back).len(), 1);
}

#[tokio::test]
async fn a_tab_moved_in_two_catalog_revisions_keeps_pending_input() {
    let app = Desktop::new().await;
    app.chat_event(input_request("move-pending"));
    let mut viewer = app.watch(VIEWER, false, None, 0);
    let old = app.hub.catalog().unwrap();
    let mut removed = (*old).clone();
    let tabs = std::mem::replace(
        &mut removed.document.get_mut("workspaces").unwrap()[0]["tabs"],
        json!([]),
    );
    const DESTINATION: &str = "fixture-attention-destination";
    // An already admitted destination is typical, as the two saves can be
    // seen separately even when both workspaces existed before the move.
    removed
        .document
        .get_mut("workspaces")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .push(json!({"workspace_uid": DESTINATION, "tabs":[]}));
    removed.index_workspace_rows();
    let mut moved = removed.clone();
    moved
        .document
        .get_mut("workspaces")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap()["tabs"] = tabs;
    app.hub
        .reconcile_catalog_chats(&old, &removed, &HashSet::from([WS]), app.at(1));
    assert!(
        matches!(viewer.events.try_recv().unwrap().event, Some(Event::RemovedSessionUid(uid)) if uid == SESSION)
    );
    app.hub
        .reconcile_catalog_chats(&removed, &moved, &HashSet::from([DESTINATION]), app.at(2));
    let row = app.hub.state.lock().unwrap().rows[&TargetId::Session(SESSION.into())].clone();
    assert_eq!(row.pending, 1);
    assert_eq!(row.reason, Some(AttentionReason::HumanInputRequired));
    assert_eq!(row.workspace, DESTINATION);
}

#[tokio::test]
async fn live_terminal_keeps_its_title_through_two_catalog_revisions() {
    const DESTINATION: &str = "fixture-terminal-destination";
    let app = Desktop::new().await;
    let mut old = (*app.hub.catalog().unwrap()).clone();
    old.document["workspaces"][0]["tabs"][0]["tab_kind"] = "terminal".into();
    let mut removed = old.clone();
    let tabs = std::mem::replace(&mut removed.document["workspaces"][0]["tabs"], json!([]));
    removed.document["workspaces"]
        .as_array_mut()
        .unwrap()
        .push(json!({"workspace_uid": DESTINATION, "tabs": []}));
    removed.index_workspace_rows();
    let mut moved = removed.clone();
    moved.document["workspaces"]
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap()["tabs"] = tabs;
    app.hub
        .terminal_title(SESSION, Some(WS), "Fixture", Some("◐ Working".into()));
    let mut viewer = app.watch(VIEWER, false, None, 0);

    app.hub
        .reconcile_catalog_chats(&old, &removed, &HashSet::from([WS]), app.at(1));
    assert!(matches!(viewer.events.try_recv().unwrap().event,
        Some(Event::RemovedSessionUid(uid)) if uid == SESSION));
    assert!(
        viewer.events.try_recv().is_err(),
        "a move does not close a terminal"
    );
    let title = "◑ Still working";
    app.hub
        .terminal_title(SESSION, Some(WS), "Fixture", Some(title.into()));
    assert!(app.hub.test_session(SESSION).is_none());

    app.hub
        .reconcile_catalog_chats(&removed, &moved, &HashSet::from([DESTINATION]), app.at(2));
    let (row, pending_move) = {
        let state = app.hub.state.lock().unwrap();
        (
            state.rows[&TargetId::Session(SESSION.into())].clone(),
            state.removed_catalog_chats.contains_key(SESSION),
        )
    };
    assert_eq!(row.workspace, DESTINATION);
    assert!(row.running);
    assert_eq!(row.title, "Still working");
    assert!(!pending_move);
}

#[tokio::test]
async fn a_delegation_completed_between_catalog_revisions_reaches_the_moved_parent() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    let id = delegation_fixture(&app, &mut store, DelegationKind::Consult);
    app.hub.task_commits(&store, [], [], true);
    let old = app.hub.catalog().unwrap();
    let mut removed = (*old).clone();
    let tabs = std::mem::replace(&mut removed.document["workspaces"][0]["tabs"], json!([]));
    app.hub
        .reconcile_catalog_chats(&old, &removed, &HashSet::from([WS]), app.at(1));
    store
        .complete_delegation(&id, delegation_result(), STAMP)
        .unwrap();
    app.hub.task_commits(&store, [], [0], false);
    assert!(app.hub.test_session(SESSION).is_none());

    const DESTINATION: &str = "fixture-attention-destination";
    let mut moved = removed.clone();
    moved
        .document
        .get_mut("workspaces")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .push(json!({"workspace_uid": DESTINATION, "tabs": tabs}));
    moved.index_workspace_rows();
    app.hub
        .reconcile_catalog_chats(&removed, &moved, &HashSet::from([DESTINATION]), app.at(2));
    let row = app.hub.test_session(SESSION).unwrap();
    assert_eq!(row.workspace_uid, DESTINATION);
    assert_eq!(row.reason(), pb::SessionAttentionReason::DelegationReady);
}

#[tokio::test]
async fn catalog_removal_releases_a_terminal_parents_delegation_marker() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    let id = delegation_fixture(&app, &mut store, DelegationKind::Consult);
    app.hub.task_commits(&store, [], [], true);
    store
        .complete_delegation(&id, delegation_result(), STAMP)
        .unwrap();
    app.hub.task_commits(&store, [], [0], false);
    assert_eq!(reason(&app), pb::SessionAttentionReason::DelegationReady);
    let mut old = (*app.hub.catalog().unwrap()).clone();
    old.document["workspaces"][0]["tabs"][0]["tab_kind"] = "terminal".into();
    let mut removed = old.clone();
    removed.document["workspaces"][0]["tabs"] = json!([]);
    app.hub
        .reconcile_catalog_chats(&old, &removed, &HashSet::from([WS]), app.at(1));
    assert!(app.hub.test_session(SESSION).is_none());
    let state = app.hub.state.lock().unwrap();
    assert!(!state.chats.contains_key(SESSION));
    assert!(!state.removed_catalog_chats.contains_key(SESSION));
}

#[tokio::test]
async fn explicit_chat_close_before_catalog_removal_never_becomes_a_pending_move() {
    let app = Desktop::new().await;
    app.chat_event(input_request("before-close"));
    app.hub.close_chat(SESSION);
    app.chat_event(input_request("late-event"));
    assert!(app.hub.test_session(SESSION).is_none());

    let old = app.hub.catalog().unwrap();
    let mut removed = (*old).clone();
    removed.document["workspaces"][0]["tabs"] = json!([]);
    app.hub
        .reconcile_catalog_chats(&old, &removed, &HashSet::from([WS]), app.at(1));
    let state = app.hub.state.lock().unwrap();
    assert!(!state.chats.contains_key(SESSION));
    assert!(!state.removed_catalog_chats.contains_key(SESSION));
    assert!(!state.closed_catalog_chats.contains(SESSION));
}

#[tokio::test]
async fn front_task_is_acknowledged_after_leaving_it() {
    let app = Desktop::new().await;
    let mut store = app.task_store();
    let mut task = task_fixture(&app, TASK);
    task.attention.unread = true;
    task.attention.reason = Some(TaskAttentionReason::CompletedUnread);
    store.insert(task).unwrap();
    app.hub.task_commits(&store, [], [], true);
    let _viewer = app.watch(VIEWER, false, None, 0);
    let pending = app
        .hub
        .set_front(
            key(VIEWER),
            "focus".into(),
            Front {
                workspace: Some(WS.into()),
                task: Some(TASK.into()),
                session: None,
            },
        )
        .unwrap()
        .unwrap();
    app.hub
        .set_front(key(VIEWER), "leave".into(), Front::default())
        .unwrap();
    app.hub
        .acknowledge_front(pending, |task| {
            store.acknowledge_attention(task, STAMP).unwrap();
            Ok(())
        })
        .unwrap();
    assert!(!store.get(TASK).unwrap().attention.unread);
}

#[tokio::test]
async fn task_projection_reseeds_after_catalog_snapshot_error() {
    use crate::agentd::workspace_catalog::CatalogError;
    let app = Desktop::new().await;
    let (writer, snapshots) = app.fixture.services.catalog.with_snapshot_fixture();
    let hub = Arc::new(AttentionHub::default());
    hub.install_catalog(writer);
    let catalog = hub.catalog().unwrap();
    let mut store = app.task_store();
    hub.task_commits(&store, [], [], true);
    assert!(!hub.needs_task_seed());

    let mut task = task_fixture(&app, TASK);
    task.attention.reason = Some(TaskAttentionReason::RequiresInput);
    store.insert(task).unwrap();
    assert!(snapshots.send_replace(Err(CatalogError::Offline)).is_ok());
    hub.task_commits(&store, [0], [], false);
    assert!(snapshots.send_replace(Ok(catalog)).is_err());
    assert!(hub.needs_task_seed());
    store.insert(task_fixture(&app, "other")).unwrap();
    hub.task_commits(&store, [1], [], false);
    let state = hub.state.lock().unwrap();
    assert_eq!(
        state.rows[&TargetId::Task(TASK.into())].reason,
        Some(AttentionReason::HumanInputRequired),
    );
}

#[tokio::test]
async fn session_only_set_front_does_not_wait_for_task_executor() {
    let app = Desktop::new().await;
    let root = app.fixture.services.host.root();
    let source = root.parent().unwrap().join("task-desktop");
    std::fs::create_dir(&source).unwrap();
    let service = app
        .service
        .clone()
        .with_find_fixture(&source, root, source.clone());
    let host = service.task_host().unwrap();
    let _viewer = app.watch(VIEWER, false, None, 0);
    let service = service.attention_service(true).unwrap();

    let held = host.hold_attention_executor().await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        service.set_front(app.request(
            pb::AttentionSetFrontRequest {
                request_id: "front".into(),
                viewer_id: VIEWER.into(),
                workspace_uid: Some(WS.into()),
                session_uid: Some(SESSION.into()),
                task_id: None,
            },
            false,
        )),
    )
    .await;
    drop(held);
    result
        .expect("session-only focus waited for the task executor")
        .unwrap();
    assert_eq!(
        app.hub.state.lock().unwrap().viewers[&key(VIEWER)]
            .front
            .session
            .as_deref(),
        Some(SESSION)
    );
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn watch_enforces_sixteen_viewers_and_allows_replacement_at_capacity() {
    let app = Desktop::new().await;
    let service = app.service.attention_service(true).unwrap();
    let mut streams = Vec::new();
    for index in 0..16 {
        streams.push(
            service
                .watch(app.request(request_watch(&format!("viewer-{index}"), false), false))
                .await
                .unwrap()
                .into_inner(),
        );
    }
    let error = service
        .watch(app.request(request_watch("overflow-viewer", false), false))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), Code::ResourceExhausted);
    let _replacement = service
        .watch(app.request(request_watch("viewer-0", false), false))
        .await
        .unwrap();
    let replaced = streams[0].next().await.unwrap().unwrap_err();
    assert_eq!(replaced.code(), Code::Aborted);
}

#[tokio::test]
async fn queue_overflow_detaches_viewer_and_clears_front() {
    let app = Desktop::new().await;
    let service = app.service.attention_service(true).unwrap();
    let mut stream = service
        .watch(app.request(request_watch(VIEWER, false), false))
        .await
        .unwrap()
        .into_inner();
    let cursor = stream.next().await.unwrap().unwrap().cursor;
    let front = |id: &str| {
        app.request(
            pb::AttentionSetFrontRequest {
                request_id: id.into(),
                viewer_id: VIEWER.into(),
                session_uid: Some(SESSION.into()),
                ..Default::default()
            },
            false,
        )
    };
    service.set_front(front("front")).await.unwrap();
    for _ in 0..QUEUE {
        app.chat_event(HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        });
        app.chat_event(completed_turn());
    }
    assert!(stream.next().await.is_none());
    assert_eq!(
        service
            .set_front(front("detached"))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    app.chat_event(completed_turn());
    assert_eq!(reason(&app), pb::SessionAttentionReason::CompletedUnread);
    let mut resumed = service
        .watch(app.request(
            pb::AttentionWatchRequest {
                from: cursor,
                ..request_watch(VIEWER, false)
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    let frame = resumed.next().await.unwrap().unwrap();
    assert_eq!(
        snapshot(&frame).sessions[0].reason(),
        pb::SessionAttentionReason::CompletedUnread
    );
}

#[tokio::test]
async fn revoked_device_loses_its_attention_stream() {
    use pb::desktop_identity_client::DesktopIdentityClient;
    let app = Desktop::new().await;
    let (channel, _server) = app.tls().await;
    let mut client = AttentionClient::new(channel.clone());
    let request = || bearer(app.request(request_watch(VIEWER, true), true), OWNER);
    let mut stream = client.watch(request()).await.unwrap().into_inner();
    stream.message().await.unwrap().unwrap();

    let target = app
        .fixture
        .services
        .identity
        .as_ref()
        .unwrap()
        .authenticate(Some(&app.fixture.proofs[0]))
        .unwrap();
    let mut revoke = bearer(
        app.request(
            pb::RevokeDeviceRequest {
                device_id: target.device_id,
            },
            true,
        ),
        OWNER,
    );
    revoke.metadata_mut().insert(
        metadata::DEVICE_METADATA,
        app.fixture.proofs[1].parse().unwrap(),
    );
    assert!(
        DesktopIdentityClient::new(channel)
            .revoke_device(revoke)
            .await
            .unwrap()
            .into_inner()
            .revoked
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(2), stream.message())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        client.watch(request()).await.unwrap_err().code(),
        Code::Unauthenticated
    );
}

fn terminal_launch(app: &Desktop) -> AgentSessionLaunch {
    AgentSessionLaunch {
        kind: "shell".into(),
        cwd: app.fixture.services.host.root().to_str().unwrap().into(),
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '\\033]2;✳ Fixture title\\007'; read line".into(),
        ],
        env: vec![],
        cols: 80,
        rows: 24,
        adopt_codex_session_id: None,
        local_browser: false,
        ensure_workspace_docs: false,
        preparation: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn permanently_closed_terminal_releases_retained_attention_before_exit() {
    let app = Desktop::new().await;
    let manager = SessionManager::default();
    manager.install_attention(app.hub.clone());
    let mut viewer = app.watch(VIEWER, false, None, 0);
    let terminal = manager
        .start_managed_terminal(
            WS.into(),
            terminal_launch(&app),
            SESSION,
            true,
            None,
            None,
            |_, _| Ok(None),
        )
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(3), viewer.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame.event, Some(Event::Session(row)) if row.session_uid == SESSION));

    let mut old = (*app.hub.catalog().unwrap()).clone();
    old.document["workspaces"][0]["tabs"][0]["tab_kind"] = "terminal".into();
    let mut removed = old.clone();
    removed.document["workspaces"][0]["tabs"] = json!([]);
    app.hub
        .reconcile_catalog_chats(&old, &removed, &HashSet::from([WS]), app.at(1));
    {
        let state = app.hub.state.lock().unwrap();
        assert!(state.terminals.contains_key(SESSION));
        assert!(state.removed_catalog_chats.contains_key(SESSION));
    }
    // The current-thread PTY reader cannot deliver an exit until this test yields.
    assert!(manager.stop_session(&terminal.session_id).unwrap());
    let state = app.hub.state.lock().unwrap();
    assert!(!state.terminals.contains_key(SESSION));
    assert!(!state.removed_catalog_chats.contains_key(SESSION));
    assert!(!state.chats.contains_key(SESSION));
}

#[tokio::test]
async fn spawned_terminal_titles_use_saved_session_and_worker_ids() {
    use crate::agentd::worker_terminals::WorkerLaunch;
    let app = Desktop::new().await;
    let manager = SessionManager::default();
    manager.install_attention(app.hub.clone());
    let mut viewer = app.watch(VIEWER, false, None, 0);

    let launch = terminal_launch(&app);
    let terminal = manager
        .start_managed_terminal(
            WS.into(),
            launch.clone(),
            SESSION,
            true,
            None,
            None,
            |_, _| Ok(None),
        )
        .unwrap();
    assert_ne!(terminal.session_id, SESSION);

    let worker_uid = "fixture-worker";
    app.hub.test_bind_worker(worker_uid, WS);
    let (exit_tx, mut exits) = mpsc::unbounded_channel();
    let worker = manager
        .start_inner(
            WS.into(),
            launch.cwd.clone(),
            launch.kind,
            launch.command,
            launch.env,
            launch.cols,
            launch.rows,
            Some(WorkerLaunch {
                expected_checkout: std::path::Path::new(&launch.cwd).canonicalize().unwrap(),
                session_id: worker_uid.into(),
                exit_tx,
                receipt_dir: None,
                progress: None,
            }),
        )
        .unwrap();
    assert_ne!(worker.session_id, worker_uid);

    let mut observed = HashSet::new();
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(3), viewer.events.recv())
            .await
            .unwrap()
            .unwrap();
        let Some(Event::Session(row)) = frame.event else {
            panic!("expected terminal title")
        };
        assert_eq!(row.workspace_uid, WS);
        assert_eq!(row.reason(), pb::SessionAttentionReason::HumanInputRequired);
        observed.insert(row.session_uid);
    }
    assert_eq!(
        observed,
        HashSet::from([SESSION.to_owned(), worker_uid.to_owned()])
    );

    manager.write_input(&terminal.session_id, b"\n").unwrap();
    manager.write_input(&worker.session_id, b"\n").unwrap();
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(3), viewer.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(frame.event, Some(Event::RemovedSessionUid(uid)) if observed.remove(&uid))
        );
    }
    assert!(observed.is_empty());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), exits.recv())
            .await
            .unwrap()
            .unwrap()
            .code,
        Some(0)
    );
}

#[tokio::test]
async fn finishing_a_parked_terminal_emits_notice_after_catalog_wake() {
    use gitterm_core::{
        remote::catalog::Mutation as CatalogMutation, workspace_config::ParkedInfo,
    };
    let app = Desktop::new().await;
    let catalog = &app.fixture.services.catalog;
    let manager = SessionManager::default();
    manager.install_workspace_catalog(catalog.clone());
    manager.install_attention(app.hub.clone());
    let mut viewer = app.watch(VIEWER, true, None, 0);
    let mut muted = app.watch("muted", false, None, 0);
    let mut launch = terminal_launch(&app);
    launch.command[2] = "read line".into();
    let terminal = manager
        .start_managed_terminal(WS.into(), launch, SESSION, true, None, None, |_, _| {
            Ok(None)
        })
        .unwrap();

    let snapshot = catalog.snapshot().unwrap();
    catalog
        .mutate(
            Some(snapshot.catalog_id.clone()),
            OWNER.into(),
            "park".into(),
            snapshot.revision,
            CatalogMutation::ParkWorkspace {
                workspace_uid: WS.into(),
                parked: ParkedInfo {
                    note: "Fixture park".into(),
                    parked_at: STAMP.into(),
                },
                keep_running: true,
            },
        )
        .await
        .unwrap();
    manager.write_input(&terminal.session_id, b"\n").unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(3), viewer.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(frame.event, Some(Event::Notice(notice))
        if notice.body == "Back from parked: finished"
        && notice.target.as_ref().unwrap().target == Some(Target::WorkspaceUid(WS.into()))));
    let awake = catalog.snapshot().unwrap();
    let row = awake.workspace_row(WS).unwrap();
    assert!(row["parked"].is_null());
    assert_eq!(row["park_wake_reason"], "finished");
    assert!(muted.events.try_recv().is_err());
}

#[tokio::test]
async fn catalog_owned_attention_uses_renamed_workspace_for_completion() {
    let app = Desktop::new().await;
    let mut viewer = app.watch(VIEWER, true, None, 0);
    let old = app.hub.catalog().unwrap();
    app.hub
        .state
        .lock()
        .unwrap()
        .viewers
        .get_mut(&key(VIEWER))
        .unwrap()
        .notifier = NeedsYouNotifier::new(Instant::now() - Duration::from_secs(5));
    app.hub.admit_acp_chat(SESSION, WS, "Previous workspace");
    app.chat_event(input_request("rename-pending"));
    assert_eq!(notices(&mut viewer).len(), 1);

    let mut renamed = (*old).clone();
    renamed.document["workspaces"][0]["name"] = json!("Renamed workspace");
    app.hub
        .reconcile_catalog_chats(&old, &renamed, &HashSet::from([WS]), app.at(1));
    let row = app.hub.state.lock().unwrap().rows[&TargetId::Session(SESSION.into())].clone();
    assert_eq!(row.title, "Renamed workspace");
    assert_eq!(row.pending, 1);
    assert!(notices(&mut viewer).is_empty());

    app.chat_event(completed_turn());
    assert!(matches!(
        viewer.events.try_recv().unwrap().event,
        Some(Event::Session(row)) if row.reason() == pb::SessionAttentionReason::CompletedUnread
    ));
    let row = app.hub.state.lock().unwrap().rows[&TargetId::Session(SESSION.into())].clone();
    assert_eq!(row.title, "Renamed workspace");
    assert!(notices(&mut viewer).is_empty());
    app.chat_event(completed_turn());
    assert!(viewer.events.try_recv().is_err());
}
