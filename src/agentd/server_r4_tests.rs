use super::super::protocol::v6::{git_term_agent_client::GitTermAgentClient, *};
use super::tests::{catalog_capable, workspace_test_service};
use super::*;
use gitterm_core::chat::runtime::{CommandCorrelation, Session as CoreSession};
use gitterm_core::harness::claude::{Launch, LaunchFlags, SnapshotFuture, SnapshotRecorder};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_stream::wrappers::{TcpListenerStream, UnboundedReceiverStream};

// Tonic's interceptor API requires its unboxed Status as the error type.
#[allow(clippy::result_large_err)]
fn authorize_fixture(r: Request<()>) -> Result<Request<()>, Status> {
    if is_authorized_metadata(r.metadata(), "remote-token")
        || is_authorized_metadata(r.metadata(), "own-token")
    {
        Ok(r)
    } else {
        Err(Status::unauthenticated("bad token"))
    }
}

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
struct FakeClaude(CoreSession);
impl super::super::claude_chats::ChatProcess for FakeClaude {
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
fn write_workspaces(root: &Path, dir: &Path, repo: &Path, enabled: bool, duplicate: bool) {
    let mut workspaces = vec![
        json!({"workspace_uid":"10000000-0000-4000-8000-000000000001","name":"work","abbrev":"W","dir":dir,"color":"blue","repos":[repo],"tabs":[],"run_chats_in_agent":enabled}),
    ];
    if duplicate {
        let mut duplicate = workspaces[0].clone();
        duplicate["workspace_uid"] = "10000000-0000-4000-8000-000000000002".into();
        workspaces.push(duplicate);
    }
    std::fs::write(
        root.join("workspaces.json"),
        serde_json::to_vec(&json!({"active_workspace":0,"workspaces":workspaces})).unwrap(),
    )
    .unwrap();
}
fn start(cwd: &Path) -> RemoteClaudeChatStart {
    serde_json::from_value(json!({"cwd":cwd,"workspace":"work","session_uid":uuid::Uuid::new_v4().to_string(),"gitterm_tools":true,"persist":true,"permission_mode":"default","chrome":false,"allowed_tools":["mcp__gitterm_tasks__task_get"]})).unwrap()
}
fn req<T>(message: T, token: &str) -> Request<T> {
    let mut r = catalog_capable(message);
    r.metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    r
}
async fn message(stream: &mut tonic::Streaming<TaskHostEvent>) -> task_host_event::Message {
    tokio::time::timeout(std::time::Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .message
        .unwrap()
}
async fn proxy(host: &super::super::local_host::LocalHost, uid: &str) -> hyper::StatusCode {
    hyper::Client::new()
        .request(
            hyper::Request::builder()
                .method("POST")
                .uri(format!("{}/tasks/mcp?caller={uid}", host.proxy.endpoint))
                .header("authorization", format!("Bearer {}", host.proxy.token))
                .header("content-type", "application/json")
                .body(hyper::Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}
#[cfg(unix)]
#[tokio::test]
#[allow(clippy::result_large_err)] // Tonic interceptors require Status by value.
async fn remote_tools_loopback_real_agent_fake_claude_and_app_link() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let config = fixture.path().join("desktop");
    let agent = fixture.path().join("agent");
    let cwd = fixture.path().join("work");
    let repo = fixture.path().join("repo");
    let outside = fixture.path().join("outside");
    for p in [&config, &agent, &cwd, &repo, &outside] {
        std::fs::create_dir(p).unwrap();
    }
    write_workspaces(&config, &cwd, &repo, false, false);
    let program = fixture.path().join("fake-claude");
    std::fs::write(&program, r##"#!/usr/bin/python3
import sys,json,uuid
session=str(uuid.uuid4())
for line in sys.stdin:
    frame=json.loads(line)
    if frame.get('type')=='control_request':
        print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':frame['request_id'],'response':{}}}),flush=True)
        if frame.get('request',{}).get('subtype')=='initialize':
            print(json.dumps({'type':'system','subtype':'init','session_id':session,'tools':[],'mcp_servers':[],'model':'fake','permissionMode':'default'}),flush=True)
"##).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spawned = Arc::new(AtomicUsize::new(0));
    let count = spawned.clone();
    let configs = Arc::new(std::sync::Mutex::new(Vec::<ClaudeSessionConfig>::new()));
    let captured = configs.clone();
    let temporary = fixture.path().to_path_buf();
    let chats = ClaudeChatRegistry::with_parts(
        ChatLimits::default(),
        Arc::new(move |config| {
            count.fetch_add(1, Ordering::SeqCst);
            captured.lock().unwrap().push(config.clone());
            let program = program.clone();
            let temporary = temporary.clone();
            let (session, events) = CoreSession::spawn_runtime(move |_| {
                Ok(Launch {
                    flags: LaunchFlags::Standard,
                    config,
                    program,
                    environment: vec![
                        ("PATH".into(), "/usr/bin:/bin".into()),
                        ("HOME".into(), temporary.clone().into_os_string()),
                    ],
                    temporary_dir: temporary,
                    snapshots: Box::new(NoSnapshots),
                })
            });
            (Box::new(FakeClaude(session)), events)
        }),
        Arc::new(std::time::SystemTime::now),
    );
    let service = GitTermAgentService {
        agent_name: "fixture".into(),
        sessions: Arc::new(SessionManager::default()),
        claude_chats: chats.clone(),
        phone: None,
        phone_host: None,
        local: None,
        workspace_config_root: Some(config.clone()),
        #[cfg(target_os = "macos")]
        catalog: None,
        #[cfg(target_os = "macos")]
        repo_feeds: Arc::new(crate::agentd::repo_feed::checkout::Feeds::new()),
        #[cfg(target_os = "macos")]
        stage4_floor: None,
        #[cfg(target_os = "macos")]
        stage4: None,
        task_status: Arc::default(),
        preview_session: None,
        desktop: None,
        desktop_listener: Arc::default(),
        summary_reads: Arc::default(),
    }
    .with_local_host(&agent, "own-token".into())
    .unwrap();
    let service = workspace_test_service(service, &config).await;
    #[cfg(target_os = "macos")]
    let fixture_service = service.clone();
    let host = service.local.as_ref().unwrap().0.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(GitTermAgentServer::with_interceptor(
                service,
                authorize_fixture,
            ))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = GitTermAgentClient::new(channel);
    assert_eq!(
        client
            .list_workspaces(req(ListWorkspacesRequest {}, "bad-token"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let reached = calls.clone();
    let backend = hyper::Server::bind(&"127.0.0.1:0".parse().unwrap());
    let app_addr = backend.local_addr();
    let app = tokio::spawn(backend.serve(hyper::service::make_service_fn(move |_| {
        let reached = reached.clone();
        async move {
            Ok::<_, std::convert::Infallible>(hyper::service::service_fn(move |_request| {
                reached.fetch_add(1, Ordering::SeqCst);
                async {
                    Ok::<_, std::convert::Infallible>(hyper::Response::new(hyper::Body::from("{}")))
                }
            }))
        }
    })));
    let hello = TaskHostRequest {
        message: Some(task_host_request::Message::Hello(TaskHostHello {
            task_mcp_url: format!("http://{app_addr}/mcp"),
            task_mcp_token: "tasks".into(),
            browser_mcp_url: format!("http://{app_addr}/mcp"),
            browser_mcp_token: "browser".into(),
            ..Default::default()
        })),
    };
    let (denied_tx, denied_rx) = tokio::sync::mpsc::unbounded_channel();
    denied_tx.send(hello.clone()).unwrap();
    assert_eq!(
        client
            .task_host_link(req(UnboundedReceiverStream::new(denied_rx), "remote-token"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let (link_tx, link_rx) = tokio::sync::mpsc::unbounded_channel();
    link_tx.send(hello).unwrap();
    let mut link = client
        .task_host_link(req(UnboundedReceiverStream::new(link_rx), "own-token"))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(
        message(&mut link).await,
        task_host_event::Message::ReplayDone(_)
    ));
    // The link is Ready before the new remote caller arrives; Ack is still required.
    link_tx
        .send(TaskHostRequest {
            message: Some(task_host_request::Message::Ready(TaskHostReady {})),
        })
        .unwrap();
    for sequenced in [false, true] {
        let request = start(&repo);
        let uid = request.session_uid.clone();
        let json = serde_json::to_string(&request).unwrap();
        let first = if sequenced {
            claude_chat_client_message::Message::Attach(ClaudeChatAttach {
                chat_id: String::new(),
                start_json: json,
                after_seq: None,
                runtime_generation: None,
            })
        } else {
            claude_chat_client_message::Message::StartJson(json)
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(ClaudeChatClientMessage {
            message: Some(first),
        })
        .unwrap();
        let mut stream = client
            .claude_chat(req(UnboundedReceiverStream::new(rx), "remote-token"))
            .await
            .unwrap()
            .into_inner();
        let registered = loop {
            if let task_host_event::Message::ChatRegistered(r) = message(&mut link).await {
                if r.session_uid == uid {
                    break r;
                }
            }
        };
        assert_eq!(registered.session_uid, uid);
        assert_eq!(registered.workspace, "work");
        assert_eq!(
            registered.cwd,
            repo.canonicalize().unwrap().to_string_lossy()
        );
        assert_eq!(
            proxy(&host, &uid).await,
            hyper::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(calls.load(Ordering::SeqCst), if sequenced { 1 } else { 0 });
        assert_eq!(
            spawned.load(Ordering::SeqCst),
            if sequenced { 1 } else { 0 }
        );
        link_tx
            .send(TaskHostRequest {
                message: Some(task_host_request::Message::Ack(TaskHostAck {
                    session_uid: uid.clone(),
                })),
            })
            .unwrap();
        let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if proxy(&host, &uid).await == hyper::StatusCode::OK {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ready.is_ok());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if stream.message().await.unwrap().is_none() {
                    panic!("chat ended");
                }
                if chats
                    .list()
                    .iter()
                    .any(|c| c.session_uid == uid && c.claude_session_id.is_some())
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(configs
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .args()
            .join(" ")
            .contains("--allowedTools=mcp__gitterm_tasks__task_get"));
        drop(tx);
        drop(stream);
        assert!(
            chats.get(&registered.agent_chat_id).is_some(),
            "detaching never stops the process"
        );
    }
    let mut persist_only = start(&cwd);
    persist_only.gitterm_tools = false;
    let mut requests = vec![persist_only, start(&outside)];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, cwd.join("escape")).unwrap();
        requests.push(start(&cwd.join("escape")));
    }
    for request in requests {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(ClaudeChatClientMessage {
            message: Some(claude_chat_client_message::Message::StartJson(
                serde_json::to_string(&request).unwrap(),
            )),
        })
        .unwrap();
        assert_eq!(
            client
                .claude_chat(req(UnboundedReceiverStream::new(rx), "remote-token"))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
    }
    write_workspaces(&config, &cwd, &repo, true, true);
    #[cfg(target_os = "macos")]
    super::tests::apply_fixture_workspace_rows(&fixture_service, &config).await;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tx.send(ClaudeChatClientMessage {
        message: Some(claude_chat_client_message::Message::StartJson(
            serde_json::to_string(&start(&cwd)).unwrap(),
        )),
    })
    .unwrap();
    assert_eq!(
        client
            .claude_chat(req(UnboundedReceiverStream::new(rx), "remote-token"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    // Denying new ambiguous requests leaves admitted callers attached.
    let uid = chats.list()[0].session_uid.clone();
    assert_eq!(proxy(&host, &uid).await, hyper::StatusCode::OK);
    link_tx
        .send(TaskHostRequest {
            message: Some(task_host_request::Message::Reject(TaskHostReject {
                session_uid: uid.clone(),
                reason: "test".into(),
            })),
        })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if proxy(&host, &uid).await == hyper::StatusCode::SERVICE_UNAVAILABLE {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    drop(link_tx);
    drop(link);
    server.abort();
    app.abort();
    for chat in chats.list() {
        chats
            .get(&chat.chat_id)
            .unwrap()
            .send(HarnessCommand::Shutdown)
            .unwrap();
    }
}

#[tokio::test]
async fn containment_accepts_any_resolved_root() {
    let fixture = tempfile::tempdir().unwrap();
    let config = fixture.path().join("desktop");
    let dir = fixture.path().join("work");
    let repo = fixture.path().join("repo");
    let missing = fixture.path().join("missing");
    for root in [&config, &dir, &repo] {
        std::fs::create_dir(root).unwrap();
    }
    for (workspace, repository, cwd) in [(&dir, &missing, &dir), (&missing, &repo, &repo)] {
        write_workspaces(&config, workspace, repository, true, false);
        let service =
            workspace_test_service(GitTermAgentService::new("fixture".into()), &config).await;
        service.admit_remote_start(&mut start(cwd)).unwrap();
    }
}
