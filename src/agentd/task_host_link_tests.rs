//! Real loopback gRPC + shared desktop link, with an isolated stream-json process.
use super::*;
use gitterm_core::chat::runtime::{CommandCorrelation, Session};
use gitterm_core::harness::claude::{Launch, SnapshotFuture, SnapshotRecorder};
use gitterm_core::remote::{
    client::{ClaudeChatFrame, ClaudeChatOpen, RemoteAgentBackend, RemoteAgentClientConfig},
    task_host_link::{self, Command, Deliver, Event, Hello},
};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::{wrappers::TcpListenerStream, StreamExt};

struct NoSnapshots;
impl SnapshotRecorder for NoSnapshots {
    fn observe(&mut self, _: &HarnessEvent) {}
    fn invalidate_end(&mut self) {}
    fn discard_turn(&mut self) {}
    fn bind<'a>(&'a mut self, _: &'a str) -> SnapshotFuture<'a> {
        Box::pin(async {})
    }
    fn begin(&mut self) -> SnapshotFuture<'_> {
        Box::pin(async {})
    }
    fn capture_end(&mut self) -> SnapshotFuture<'_> {
        Box::pin(async {})
    }
    fn finish(&mut self) -> SnapshotFuture<'_> {
        Box::pin(async {})
    }
    fn close(&mut self) -> SnapshotFuture<'_> {
        Box::pin(async {})
    }
}
struct Process(Session);
impl super::super::claude_chats::ChatProcess for Process {
    fn send(&self, command: HarnessCommand) -> Result<(), String> {
        self.0.send(command)
    }
    fn send_answer(
        &self,
        command: HarnessCommand,
        correlation: CommandCorrelation,
    ) -> Result<(), String> {
        self.0.send_correlated(command, correlation)
    }
}
async fn next(link: &mut task_host_link::Connection) -> Event {
    tokio::time::timeout(Duration::from_secs(10), link.events.recv())
        .await
        .unwrap()
        .expect("link closed")
}
async fn reconnect(backend: &RemoteAgentBackend, hello: &Hello) -> task_host_link::Connection {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match task_host_link::connect(backend, hello.clone()).await {
                Ok(link) => break link,
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("replacement link did not open")
}
async fn replay(link: &mut task_host_link::Connection, uid: &str) {
    let mut registered = false;
    loop {
        match next(link).await {
            Event::Registered { session_uid, .. } => {
                assert_eq!(session_uid, uid);
                registered = true;
                link.commands.send(Command::Ack { session_uid }).unwrap();
            }
            Event::ReplayDone { .. } => break,
            Event::State { .. } => {}
            event => panic!("unexpected replay event: {event:?}"),
        }
    }
    assert!(registered, "registration precedes ReplayDone");
}
async fn delivered(link: &mut task_host_link::Connection, id: &str) {
    loop {
        if let Event::DeliveryResult {
            id: observed,
            status,
            detail,
        } = next(link).await
        {
            assert_eq!(observed, id);
            if status == "held" {
                continue;
            }
            assert_eq!(status, "delivered", "{detail}");
            break;
        }
    }
}
async fn submissions(path: &Path, count: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .count()
                == count
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}
async fn proxy(endpoint: &str, token: &str, uid: &str, route: &str) -> hyper::StatusCode {
    hyper::Client::new()
        .request(
            hyper::Request::builder()
                .uri(format!("{endpoint}/{route}/mcp?caller={uid}"))
                .method("POST")
                .header("Authorization", format!("Bearer {token}"))
                .header("Mcp-Session-Id", "existing-fixture-session")
                .body(hyper::Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"test"}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_link_replay_delivery_reconnect_and_app_restart() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let agent_root = root.path().join("agent");
    std::fs::create_dir(&agent_root).unwrap();
    let program = root.path().join("claude");
    std::fs::write(&program, r#"#!/usr/bin/python3
import json,sys,os,signal
signal.alarm(30)
for line in sys.stdin:
    frame=json.loads(line)
    if frame.get('type')=='control_request':
        print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':frame['request_id'],'response':{'current_permission_mode':'default','models':[],'commands':[]}}}),flush=True)
        if frame['request']['subtype']=='initialize':
            print(json.dumps({'type':'system','subtype':'init','session_id':'fixture-claude','model':'fixture'}),flush=True)
    elif frame.get('type')=='user':
        with open('submissions.jsonl','a') as out:
            out.write(json.dumps(frame)+'\n');out.flush();os.fsync(out.fileno())
        print(json.dumps({'type':'result','subtype':'success','is_error':False,'usage':{}}),flush=True)
"#).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spawner = Arc::new(move |config: ClaudeSessionConfig| {
        let program = program.clone();
        let (session, events) = Session::spawn_runtime(move |_| {
            let temporary_dir = config.cwd.clone();
            Ok(Launch {
                flags: Default::default(),
                config,
                program,
                environment: vec![("PATH".into(), "/usr/bin:/bin".into())],
                temporary_dir,
                snapshots: Box::new(NoSnapshots),
            })
        });
        (
            Box::new(Process(session)) as Box<dyn super::super::claude_chats::ChatProcess>,
            events,
        )
    });
    let registry = ClaudeChatRegistry::with_parts(
        ChatLimits::default(),
        spawner,
        Arc::new(std::time::SystemTime::now),
    );
    let mut service = GitTermAgentService::new("loopback".into());
    service.claude_chats = registry;
    let service = service
        .with_local_host(&agent_root, "fixture-own-token".into())
        .unwrap();
    let host = service.local.as_ref().unwrap().0.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(GitTermAgentServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    // No HOME, global config or real executable lookup participates in the fixture.
    let token = agent_root.join("token");
    std::fs::write(&token, "fixture-own-token").unwrap();
    // A remote-facing agent also listens on loopback at the same port.
    // Exercise the exact address resolver used by SystemLink and server::serve.
    let remote_bind = format!("100.64.0.1:{}", address.port()).parse().unwrap();
    let local_address = task_host_link::local_address(remote_bind);
    assert_eq!(local_address, address);
    let backend = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "fixture".into(),
            name: "loopback".into(),
            endpoint: format!("http://{local_address}"),
            token_ref: format!("file:{}", token.display()),
        },
        gitterm_core::remote::token::resolve_token_ref,
        "fixture",
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mcp_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let mcp = tokio::spawn(async move {
        hyper::Server::from_tcp(listener)
            .unwrap()
            .serve(hyper::service::make_service_fn(|_| async {
                Ok::<_, std::convert::Infallible>(hyper::service::service_fn(
                    |request: hyper::Request<hyper::Body>| async move {
                        assert_eq!(
                            request.headers()["authorization"],
                            "Bearer fixture-backend-token"
                        );
                        assert_eq!(
                            request.headers()["mcp-session-id"],
                            "existing-fixture-session"
                        );
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(hyper::Body::from(
                            "{}",
                        )))
                    },
                ))
            }))
            .await
            .unwrap();
    });
    let hello = Hello {
        task_mcp_url: mcp_url.clone(),
        task_mcp_token: "fixture-backend-token".into(),
        browser_mcp_url: mcp_url,
        browser_mcp_token: "fixture-backend-token".into(),
        app_pid: 42,
        app_version: "fixture".into(),
    };
    let uid = uuid::Uuid::new_v4().to_string();
    let (chat_commands, chat_input) = mpsc::unbounded_channel();
    let mut chat = backend.claude_chat_attach(ClaudeChatOpen::Start { start_json: serde_json::json!({
        "cwd": root.path(), "workspace":"fixture", "session_uid":uid, "gitterm_tools":true, "persist":true,
        "allowed_tools":["mcp__gitterm_tasks__task_get"], "permission_mode":"default", "chrome":false,
    }).to_string() }, chat_input).await.unwrap();
    let chat_id = match chat.next().await.unwrap().unwrap() {
        ClaudeChatFrame::Opened(opened) => opened.chat_id,
        _ => panic!("no opened"),
    };
    let mut link = task_host_link::connect(&backend, hello.clone())
        .await
        .unwrap();
    replay(&mut link, &uid).await;
    for route in ["tasks", "browser"] {
        assert_eq!(
            proxy(&host.proxy.endpoint, &host.proxy.token, &uid, route).await,
            hyper::StatusCode::SERVICE_UNAVAILABLE
        );
    }
    link.commands.send(Command::Ready).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while proxy(&host.proxy.endpoint, &host.proxy.token, &uid, "tasks").await
            != hyper::StatusCode::OK
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let log = root.path().join("submissions.jsonl");
    let first = Deliver {
        id: uuid::Uuid::new_v4().to_string(),
        session_uid: uid.clone(),
        prompt: "first result".into(),
    };
    link.commands.send(Command::Deliver(first.clone())).unwrap();
    delivered(&mut link, &first.id).await;
    submissions(&log, 1).await;
    let lost_ack = Deliver {
        id: uuid::Uuid::new_v4().to_string(),
        session_uid: uid.clone(),
        prompt: "lost acknowledgement".into(),
    };
    link.commands
        .send(Command::Deliver(lost_ack.clone()))
        .unwrap();
    submissions(&log, 2).await;
    drop(link.events);
    drop(link.commands);
    link.completed.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while proxy(&host.proxy.endpoint, &host.proxy.token, &uid, "browser").await
            != hyper::StatusCode::SERVICE_UNAVAILABLE
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // A new app link retries the unknown outcome with exactly its original ID.
    let mut link = reconnect(&backend, &hello).await;
    replay(&mut link, &uid).await;
    link.commands.send(Command::Ready).unwrap();
    link.commands
        .send(Command::Deliver(lost_ack.clone()))
        .unwrap();
    delivered(&mut link, &lost_ack.id).await;
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    // Reserve before send, then lose the app (and its reducer RequestIds) after
    // submission but before it consumes the receipt. The agent stays alive.
    use gitterm_core::{
        task_host::{DeliveryChat, DeliveryCompletion, DeliveryEffect, DeliveryReceipt, TaskHost},
        tasks::{AgentDeliveryRecipient, Delegation, DelegationResult, TaskHandoff, TaskStore},
    };
    let app_root = root.path().join("app");
    std::fs::create_dir(&app_root).unwrap();
    let services =
        gitterm_core::preview::service::ServiceContext::production(&app_root, "loopback").unwrap();
    let task_path = app_root.join("tasks.json");
    let mut store = TaskStore::load(&task_path).unwrap();
    let caller = gitterm_core::delegations::CallerTab {
        session_uid: uid.clone(),
        chat_session_id: None,
        workspace: "fixture".into(),
        cwd: root.path().into(),
        remote: false,
        home: root.path().into(),
        repos: vec![],
    };
    let request = serde_json::from_value(serde_json::json!({"brief":"restart result"})).unwrap();
    let new = gitterm_core::delegations::consult_delegation(&request, &caller, None, None).unwrap();
    let delegation = Delegation::new_requested(new, "t0");
    let delegation_id = delegation.delegation_id.clone();
    store.insert_delegation(delegation).unwrap();
    store
        .complete_delegation(
            &delegation_id,
            DelegationResult {
                handoff: Some(TaskHandoff {
                    summary: "one restart-safe result".into(),
                    decisions: vec![],
                    next_steps: vec![],
                    blockers: vec![],
                    updated_by_session_id: None,
                    updated_at: "t1".into(),
                }),
                ..Default::default()
            },
            "t1",
        )
        .unwrap();
    let (sender, _commands) = gitterm_core::task_commands::runtime::command_channel();
    let mut app = TaskHost::new(
        Some(store),
        services.clone(),
        sender,
        services.state_root(),
        services.state_root(),
    );
    let chats = vec![DeliveryChat {
        tab_id: 7,
        session_uid: uid.clone(),
        chat_session_id: None,
        remote: false,
        streaming: false,
    }];
    let submission = app
        .flush_delivery(&chats, 7, true)
        .into_iter()
        .find_map(|effect| {
            if let DeliveryEffect::Submit(submission) = effect {
                Some(submission)
            } else {
                None
            }
        })
        .unwrap();
    let reserved = app
        .reserve_agent_delivery(
            &submission,
            AgentDeliveryRecipient {
                session_uid: uid.clone(),
                agent_chat_id: chat_id.clone(),
                claude_session_id: None,
                workspace: "fixture".into(),
                cwd: root.path().into(),
            },
        )
        .unwrap();
    let wire = Deliver {
        id: reserved.id.clone(),
        session_uid: uid.clone(),
        prompt: reserved.prompt.clone(),
    };
    link.commands.send(Command::Deliver(wire.clone())).unwrap();
    submissions(&log, 3).await;
    drop(app);
    drop(link.events);
    drop(link.commands);
    link.completed.await.unwrap();
    let (sender, _commands) = gitterm_core::task_commands::runtime::command_channel();
    let mut app = TaskHost::new(
        Some(TaskStore::load(&task_path).unwrap()),
        services.clone(),
        sender,
        services.state_root(),
        services.state_root(),
    );
    assert_eq!(
        app.pending_agent_deliveries(),
        std::slice::from_ref(&reserved)
    );
    assert!(
        app.flush_delivery(&chats, 7, true)
            .into_iter()
            .all(|e| !matches!(e, DeliveryEffect::Submit(_))),
        "recovered rows exclude ordinary delivery before replay"
    );
    let mut link = reconnect(&backend, &hello).await;
    replay(&mut link, &uid).await;
    link.commands.send(Command::Ready).unwrap();
    link.commands.send(Command::Deliver(wire)).unwrap();
    delivered(&mut link, &reserved.id).await;
    assert_eq!(
        app.complete_agent_delivery(&reserved.id, DeliveryCompletion::Accepted),
        DeliveryReceipt::Saved
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 3);
    drop(app);
    let store = TaskStore::load(&task_path).unwrap();
    assert!(store.pending_agent_deliveries().is_empty());
    assert!(store.delegation(&delegation_id).unwrap().is_delivered());
    chat_commands
        .send(serde_json::to_string(&HarnessCommand::Shutdown).unwrap())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = chat.next().await {
            if let ClaudeChatFrame::Event { json, .. } = frame.unwrap() {
                if matches!(
                    serde_json::from_str::<HarnessEvent>(&json).unwrap(),
                    HarnessEvent::ProcessExited { .. }
                ) {
                    break;
                }
            }
        }
    })
    .await
    .expect("fake Claude did not stop");
    drop(chat_commands);
    drop(chat);
    drop(link.events);
    drop(link.commands);
    link.completed.await.unwrap();
    server.abort();
    mcp.abort();
}

#[tokio::test]
async fn wildcard_agent_bind_accepts_its_own_local_link() {
    for bind in ["0.0.0.0:0", "[::]:0"] {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join("agent");
        let desktop = root.path().join("desktop");
        let wildcard: SocketAddr = bind.parse().unwrap();
        let reserved =
            std::net::TcpListener::bind(task_host_link::local_address(wildcard)).unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        let config = AgentServerConfig {
            bind_addr: SocketAddr::new(wildcard.ip(), port),
            auth_token: "fixture-remote-token".into(),
            store_dir: agent.clone(),
            agent_name: "wildcard-fixture".into(),
            claude_chat_limits: Default::default(),
            phone: None,
        };
        let server = tokio::spawn(async move {
            serve_at(config, desktop).await.unwrap();
        });
        let backend = RemoteAgentBackend::new(
            RemoteAgentClientConfig {
                remote_id: "fixture".into(),
                name: "fixture".into(),
                endpoint: format!(
                    "http://{}",
                    task_host_link::local_address(SocketAddr::new(wildcard.ip(), port))
                ),
                token_ref: format!("file:{}", agent.join("token").display()),
            },
            gitterm_core::remote::token::resolve_token_ref,
            "fixture",
        );
        let hello = Hello {
            task_mcp_url: String::new(),
            task_mcp_token: String::new(),
            browser_mcp_url: String::new(),
            browser_mcp_token: String::new(),
            app_pid: 42,
            app_version: "fixture".into(),
        };
        let mut link = reconnect(&backend, &hello).await;
        assert!(matches!(next(&mut link).await, Event::TaskMcp { .. }));
        assert_eq!(
            next(&mut link).await,
            Event::ReplayDone {
                task_host_error: String::new()
            }
        );
        link.commands.send(Command::Ready).unwrap();
        link.commands
            .send(Command::Deliver(Deliver {
                id: "invalid".into(),
                session_uid: "invalid".into(),
                prompt: String::new(),
            }))
            .unwrap();
        let Event::Disconnected { reason } = next(&mut link).await else {
            panic!("expected terminal stream cause");
        };
        assert!(
            reason.contains("InvalidArgument") || reason.contains("invalid argument"),
            "{reason}"
        );
        assert!(
            reason.contains("Deliver requires a UUID id, a valid session_uid and a prompt"),
            "{reason}"
        );
        assert!(
            link.events.recv().await.is_none(),
            "one terminal event only"
        );
        drop(link.events);
        drop(link.commands);
        link.completed.await.unwrap();
        server.abort();
        let _ = server.await;
    }
}
