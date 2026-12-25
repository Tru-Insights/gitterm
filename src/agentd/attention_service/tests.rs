use gitterm_core::remote::{local_owner, metadata};
use serde_json::json;
use tonic::{transport::Channel, Code};

use super::*;
use crate::agentd::{
    local_owner_server,
    protocol::v6::{attention_client::AttentionClient, git_term_agent_client::GitTermAgentClient},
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
                        "tabs": [{"dir": dir, "session_uid": SESSION, "task_id": "fixture-task"}],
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
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let service = self.service.clone();
        let server = tokio::spawn(async move {
            crate::agentd::server::serve_address(
                service,
                Arc::new(SHARED.into()),
                Arc::new(OWNER.into()),
                address,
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
            |_| unreachable!(),
        )
        .unwrap();
    app.row(SESSION, Some(INPUT_REQUIRED), 5);
    assert!(notices(&mut front).is_empty());
    assert_eq!(notices(&mut back).len(), 1);
    app.hub
        .set_front(
            key("front"),
            "clear-front".into(),
            Front::default(),
            |_| unreachable!(),
        )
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

#[tokio::test]
async fn front_task_ack_once_per_change() {
    use gitterm_core::tasks::*;
    let app = Desktop::new().await;
    let root = app.fixture.services.host.root();
    let mut store = TaskStore::load(root.join("attention-task-fixture.json")).unwrap();
    let task_id = "fixture-task";
    let mut task = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: task_id.into(),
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
        "2026-01-01T00:00:00Z",
    );
    task.attention.unread = true;
    task.attention.reason = Some(TaskAttentionReason::CompletedUnread);
    store.insert(task).unwrap();
    app.hub.task_commits(&store, [0], [], true);
    let focus = Front {
        workspace: Some(WS.into()),
        task: Some(task_id.into()),
        session: None,
    };
    let rev = store.revision();
    let without_viewer = app.hub.set_front(
        key(VIEWER),
        "focus".into(),
        focus.clone(),
        |_| unreachable!(),
    );
    assert_eq!(without_viewer.unwrap_err().code(), Code::FailedPrecondition);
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
    for request in ["focus", "focus", "same-focus"] {
        app.hub
            .set_front(key(VIEWER), request.into(), focus.clone(), &mut ack)
            .unwrap();
    }
    app.hub
        .set_front(key(VIEWER), "clear".into(), Front::default(), &mut ack)
        .unwrap();
    app.hub
        .set_front(key(VIEWER), "focus".into(), focus.clone(), &mut ack)
        .unwrap();
    app.hub
        .set_front(key(VIEWER), "return".into(), focus, ack)
        .unwrap();
    assert_eq!(ids, [task_id, task_id]);
    assert!(!store.get(task_id).unwrap().attention.unread);
    assert_eq!(store.get(task_id).unwrap().attention.reason, None);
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
                                task_id: Some("unknown-task".into()),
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
