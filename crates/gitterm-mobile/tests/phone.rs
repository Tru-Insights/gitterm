use futures_util::{SinkExt, StreamExt};
use gitterm_mobile::*;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use warp::Filter;

#[tokio::test]
async fn agent_host_cold_start_and_revocation_over_protocol_one() {
    use gitterm_core::{
        harness::claude::ClaudeSessionConfig,
        remote::phone::{
            agent_host::AgentPhoneHost,
            claude_chats::{ChatMetadata, ClaudeChatRegistry},
            phone_http::{routes, PhoneState},
            phones::{PhoneRegistry, PhoneScope},
        },
        workspace_config::WorkspaceConfig,
    };
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    for id in ["owned", "unrelated"] {
        std::fs::write(project.join(format!("{id}.jsonl")), format!("{}\n{}\n", json!({"type":"user", "cwd":root.path(), "message":{"role":"user","content":"Fixture prompt"}}), json!({"type":"assistant", "message":{"role":"assistant","content":[{"type":"text","text":"Workspace reply"}]}}))).unwrap();
    }
    let catalog: Arc<[WorkspaceConfig<String>]> = serde_json::from_value::<Vec<_>>(json!([
        {"workspace_uid":"workspace-example", "name":"Example", "abbrev":"E", "color":"blue", "dir":root.path(), "active":true, "tabs":[]},
        {"workspace_uid":"workspace-empty", "name":"Empty", "abbrev":"M", "color":"blue", "dir":root.path(), "tabs":[]}
    ]))
    .unwrap()
    .into();
    let registry = ClaudeChatRegistry::with_parts(
        Default::default(),
        Arc::new(|_| panic!("must remain lazy")),
        Arc::new(std::time::SystemTime::now),
    );
    registry
        .restore_lazy(
            "chat-owned".into(),
            ClaudeSessionConfig {
                cwd: root.path().into(),
                resume: Some("owned".into()),
                snapshot_facts_dir: None,
                model: None,
                permission_mode: "default".into(),
                effort: None,
                wire_log_dir: None,
                mcp_servers: vec![],
                chrome: false,
                guidelines_file: None,
                guidelines_content: None,
            },
            ChatMetadata {
                workspace: "Example".into(),
                session_uid: "uid".into(),
                persist: true,
            },
            false,
        )
        .unwrap();
    let phones = PhoneRegistry::load(root.path()).unwrap();
    let pairing = phones
        .create_pairing("Fixture phone", PhoneScope::Act)
        .unwrap();
    let recordings = root.path().join("task-recordings");
    std::fs::create_dir_all(&recordings).unwrap();
    std::fs::write(
        recordings.join("0123456789abcdef.mp4"),
        b"fixture recording",
    )
    .unwrap();
    #[allow(clippy::result_large_err)] // Catalog sources return tonic::Status.
    let read_catalog = move || Ok(Arc::clone(&catalog));
    let host = AgentPhoneHost::new(registry, recordings, root.path().into(), root.path().into())
        .with_catalog_workspaces(read_catalog, |chat| {
            (chat == "chat-owned").then(|| "workspace-example".into())
        });
    let state = PhoneState::new("Configured agent".into(), phones.clone(), Arc::new(host)).unwrap();
    let (shutdown, stop) = tokio::sync::oneshot::channel();
    let (address, server) = warp::serve(routes(state)).bind_with_graceful_shutdown(
        (std::net::Ipv4Addr::LOCALHOST, 0),
        async {
            let _ = stop.await;
        },
    );
    tokio::spawn(server);
    let address = format!("http://{address}");
    let paired = pair(address.clone(), pairing.code, "Fixture phone".into())
        .await
        .unwrap();
    assert_eq!(paired.agent_name, "Configured agent");
    let request = hyper::Request::builder()
        .uri(format!("{address}/api/recordings/0123456789abcdef"))
        .header("authorization", format!("Bearer {}", paired.token))
        .body(hyper::Body::empty())
        .unwrap();
    let recording = hyper::Client::new().request(request).await.unwrap();
    assert_eq!(recording.status(), 200);
    assert_eq!(
        hyper::body::to_bytes(recording.into_body())
            .await
            .unwrap()
            .as_ref(),
        b"fixture recording"
    );
    let client =
        Client::with_agent_name(address.clone(), paired.token.clone(), paired.agent_name).unwrap();
    let groups = client.list_workspaces().await.unwrap();
    assert_eq!(
        groups
            .iter()
            .map(|g| (&*g.id, &*g.name))
            .collect::<Vec<_>>(),
        [
            ("workspace-example", "Example"),
            ("workspace-empty", "Empty")
        ]
    );
    assert_eq!(groups[0].open.len(), 1);
    assert!(groups[1].open.is_empty());
    assert!(groups[1].recent.is_empty());
    let chats = client.list_chats().await.unwrap();
    assert_eq!(chats.len(), 1); // Recent and runtime rows describe one session.
    let (listener, mut updates) = listener();
    let handle = client
        .open_chat("chat-owned".into(), listener)
        .await
        .unwrap();
    until(&mut updates, |snapshot| {
        snapshot
            .rows
            .iter()
            .any(|row| row.markdown == "Workspace reply")
    })
    .await;
    let phone = phones.authenticate(&paired.token).expect("paired phone");
    phones.revoke(&phone.id).unwrap();
    let revoked = until(&mut updates, |snapshot| {
        snapshot.state == ChatState::Stopped
    })
    .await;
    assert!(!revoked.can_reply);
    let cold = Client::with_agent_name(address, paired.token, "Configured agent".into()).unwrap();
    assert!(matches!(
        cold.list_workspaces().await,
        Err(MobileError::Server { status: 401, .. })
    ));
    handle.close();
    let _ = shutdown.send(());
}

// A wire-only fixture for exercising client transitions independently of the
// host, using the server's canonical transcript projection.
struct Fixture {
    address: String,
    frames: broadcast::Sender<Value>,
    hellos: Arc<Mutex<Vec<Value>>>,
    actions: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}
async fn fixture() -> Fixture {
    let (frames, _) = broadcast::channel::<Value>(32);
    let hellos = Arc::new(Mutex::new(vec![]));
    let actions = Arc::new(AtomicUsize::new(0));
    let pair = warp::path!("api" / "pair").and(warp::post()).and(warp::body::json()).map(|body: Value| {
        assert_eq!(body["code"], "fixture-code"); assert_eq!(body["device_name"], "Test phone");
        warp::reply::json(&json!({"protocol":1,"agent":"fixture-agent","token":"fixture-act","phone":{"scope":"act"}}))
    });
    let chats = warp::path!("api" / "chats").and(warp::get()).and(warp::header::<String>("authorization")).map(|auth: String| warp::reply::json(&json!({"protocol":1,"phone":{"scope":if auth.ends_with("view") {"view"} else {"act"}},"running":[{"chat_id":"chat-1","title":"Fixture","repo":"fixture","state":"idle","claude_session_id":"session-1","last_activity_unix_secs":42}],"recent":[{"session_id":"old-session","title":"Old chat","repo":"fixture","mtime_unix_secs":10,"running_chat_id":null}]})));
    let history_route = warp::path!("api" / "history")
        .and(warp::get())
        .and(warp::query::<Value>())
        .map(|query: Value| {
            assert_eq!(query["session"], "old-session");
            warp::reply::json(&json!({"session_id":"old-session","events":history()}))
        });
    let action_frames = frames.clone();
    let count = actions.clone();
    let action = warp::path!("api" / "chats" / String / String).and(warp::post()).and(warp::body::json()).map(move |id: String, action: String, body: Value| {
        assert_eq!(id, "chat-1"); count.fetch_add(1, Ordering::SeqCst);
        if action == "answer" { assert!(matches!(body["decision"]["kind"].as_str(), Some("allow" | "answer_question")));
            if body["request_id"] == "question-1" { assert_eq!(body["decision"]["answers"],json!({"First?":"One","Second?":"Two"})); } action_frames.send(event(if body["request_id"] == "question-1" {2} else {3}, json!({"type":"runtime_request_resolved","data":{"request_id":body["request_id"]}}))).unwrap(); }
        warp::reply::json(&json!({"ok":true}))
    });
    let ws_frames = frames.clone();
    let ws_hellos = hellos.clone();
    let socket = warp::path!("api" / "ws").and(warp::ws()).map(move |ws: warp::ws::Ws| {
        let mut updates = ws_frames.subscribe(); let hellos = ws_hellos.clone();
        ws.on_upgrade(move |socket| async move {
            let (mut sink, mut source) = socket.split();
            let hello: Value = serde_json::from_str(source.next().await.unwrap().unwrap().to_str().unwrap()).unwrap();
            hellos.lock().unwrap().push(hello.clone());
            sink.send(warp::ws::Message::text(json!({"type":"opened","protocol":1,"chat_id":"chat-1","head_seq":0,"gap":false,"scope":if hello["token"] == "fixture-view" {"view"} else {"act"}}).to_string())).await.unwrap();
            if hello["after_seq"].is_null() {
                sink.send(warp::ws::Message::text(json!({"type":"history","events":history()}).to_string())).await.unwrap();
            } else {
                // Repeated standing events must not restart text or duplicate rows.
                let mut duplicate = event(1, json!({"type":"text_delta","data":" live"})); duplicate["redelivered"] = json!(true);
                sink.send(warp::ws::Message::text(duplicate.to_string())).await.unwrap();
                sink.send(warp::ws::Message::text(event(2, json!({"type":"text_delta","data":" resumed"})).to_string())).await.unwrap();
            }
            loop { tokio::select! {
                frame = updates.recv() => { let Ok(frame) = frame else { break }; if frame["type"] == "disconnect" { break; }
                    if sink.send(warp::ws::Message::text(frame.to_string())).await.is_err() { break; } },
                incoming = source.next() => { if incoming.is_none() { break; } }
            } }
        })
    });
    let routes = pair.or(chats).or(history_route).or(action).or(socket);
    let (shutdown, stop) = tokio::sync::oneshot::channel();
    let (address, server) = warp::serve(routes).bind_with_graceful_shutdown(
        (std::net::Ipv4Addr::LOCALHOST, 0),
        async {
            let _ = stop.await;
        },
    );
    tokio::spawn(server);
    Fixture {
        address: format!("http://{address}"),
        frames,
        hellos,
        actions,
        shutdown: Some(shutdown),
    }
}
fn history() -> Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/native-chat/history/page.json"
    ))
    .unwrap()
}
fn event(seq: u64, event: Value) -> Value {
    json!({"type":"event","seq":seq,"redelivered":false,"event":{"kind":"harness","event":event}})
}

#[tokio::test]
async fn only_negotiated_capabilities_enable_starts_and_a_retry_reuses_the_intent() {
    for support in ["chat_start_v1", "chat_settings_v1", ""] {
        let starts: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen = starts.clone();
        let catalogs = Arc::new(AtomicUsize::new(0));
        let list_requests = catalogs.clone();
        let list = warp::path!("api" / "chats").map(move || {
            list_requests.fetch_add(1, Ordering::Relaxed);
            warp::reply::json(&json!({
                "protocol":1, "phone":{"scope":"act"},"running":[],"recent":[],
                "capabilities": [support],
            }))
        });
        let options = warp::path!("api" / "workspaces" / "fixture" / "chat-options")
            .and(warp::get())
            .and(warp::header::<String>("x-gitterm-phone-capabilities"))
            .map(|capabilities: String| {
                assert_eq!(capabilities, "chat_start_v1");
                warp::reply::json(&json!({
                    "defaults":{"model":"sonnet","effort":null,"permission_mode":"default"},
                    "models":[],"efforts":{},"modes":[],"can_start":true,"reason":null
                }))
            });
        let start = warp::path!("api" / "workspaces" / "fixture" / "chats")
            .and(warp::post())
            .and(warp::header::<String>("x-gitterm-phone-capabilities"))
            .and(warp::body::json())
            .map(move |capabilities: String, body: Value| {
                assert_eq!(capabilities, "chat_start_v1");
                let mut seen = seen.lock().unwrap();
                seen.push(body.clone());
                if seen.len() == 1 {
                    return warp::reply::with_status(
                        warp::reply::json(&json!({"error":"start outcome is uncertain"})),
                        warp::http::StatusCode::SERVICE_UNAVAILABLE,
                    );
                }
                warp::reply::with_status(
                    warp::reply::json(&json!({
                        "chat_id": "fixture-chat", "session_uid":body["session_uid"],
                        "settings":{"model":"sonnet","effort":null,"permission_mode":"plan"}
                    })),
                    warp::http::StatusCode::OK,
                )
            });
        let (address, server) = warp::serve(list.or(start).or(options))
            .bind_ephemeral((std::net::Ipv4Addr::LOCALHOST, 0));
        let server = tokio::spawn(server);
        let client = Client::new(format!("http://{address}"), "fixture-token".into()).unwrap();
        assert!(client.list_workspaces().await.unwrap().is_empty());
        assert_eq!(
            client.capabilities().await.unwrap(),
            PhoneCapabilities {
                chat_start: support == "chat_start_v1",
                chat_settings: support == "chat_settings_v1",
                chat_continue: false,
            }
        );
        let intent = new_claude_start(ClaudeLaunchOverrides {
            model: Some("sonnet".into()),
            effort: Some("auto".into()),
            permission_mode: Some("plan".into()),
        });
        let result = client.start_claude("fixture".into(), intent.clone()).await;
        if support == "chat_start_v1" {
            assert!(
                client
                    .claude_start_options("fixture".into())
                    .await
                    .unwrap()
                    .can_start
            );
            let receipt = result.unwrap();
            assert_eq!(receipt.session_uid, intent.session_uid);
            assert_eq!(receipt.settings.permission_mode, "plan");
            {
                let seen = starts.lock().unwrap();
                assert_eq!(seen.len(), 2);
                assert_eq!(seen[0], seen[1]);
                assert_eq!(
                    seen[0]["launch_overrides"],
                    json!({"model":"sonnet","effort":"auto","permission_mode":"plan"})
                );
            }
            let fresh = new_claude_start(intent.launch_overrides);
            assert_ne!(
                client
                    .start_claude("fixture".into(), fresh)
                    .await
                    .unwrap()
                    .session_uid,
                receipt.session_uid
            );
        } else {
            assert!(matches!(result, Err(MobileError::ReadOnly)));
            assert!(matches!(
                client.claude_start_options("fixture".into()).await,
                Err(MobileError::ReadOnly)
            ));
            assert!(starts.lock().unwrap().is_empty());
        }
        assert_eq!(catalogs.load(Ordering::Relaxed), 1);
        server.abort();
    }
}

struct Listener(mpsc::UnboundedSender<ChatSnapshot>);
impl ChatListener for Listener {
    fn on_settings(&self, _: Option<gitterm_mobile::LiveClaudeSettings>) {}
    fn on_update(&self, snapshot: ChatSnapshot) {
        let _ = self.0.send(snapshot);
    }
}
fn listener() -> (Box<dyn ChatListener>, mpsc::UnboundedReceiver<ChatSnapshot>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Box::new(Listener(tx)), rx)
}
async fn until(
    rx: &mut mpsc::UnboundedReceiver<ChatSnapshot>,
    predicate: impl Fn(&ChatSnapshot) -> bool,
) -> ChatSnapshot {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let next = rx.recv().await.expect("listener closed");
            if predicate(&next) {
                return next;
            }
        }
    })
    .await
    .expect("snapshot timeout")
}
#[tokio::test]
async fn pair_list_history_live_prompt_and_answer() {
    let fx = fixture().await;
    let paired = pair(
        fx.address.clone(),
        format!("{}/pair#fixture-code", fx.address),
        "Test phone".into(),
    )
    .await
    .unwrap();
    assert_eq!(paired.agent_name, "fixture-agent");
    assert_eq!(paired.scope, Scope::Act);
    let client = Client::new(fx.address.clone(), paired.token).unwrap();
    let chats = client.list_chats().await.unwrap();
    assert_eq!(chats.len(), 2);
    assert_eq!(chats[0].last_activity_unix, 42);
    assert_eq!(chats[1].state, ChatState::Stopped);
    let (listener, mut rx) = listener();
    let handle = client.open_chat("chat-1".into(), listener).await.unwrap();
    let initial = until(&mut rx, |s| !s.rows.is_empty()).await;
    assert!(initial.can_reply);
    assert!(initial.rows.iter().any(|r| r.markdown == "Hello fixture"));
    assert!(initial.rows.iter().any(|r| r.kind == RowKind::Subagent));
    assert!(initial
        .rows
        .iter()
        .filter(|r| r.kind == RowKind::Subagent)
        .all(|r| r.side == RowSide::Agent && r.sender.is_none()));
    fx.frames
        .send(event(1, json!({"type":"text_delta","data":" live"})))
        .unwrap();
    until(&mut rx, |s| {
        s.rows.iter().any(|r| r.markdown.contains(" live"))
    })
    .await;
    fx.frames.send(event(2,json!({"type":"runtime_request","data":{"request_id":"permission-1","tool_use_id":"tool-1","kind":{"type":"permission","tool_name":"Read","input":{"file_path":"fixture.md"},"suggestions":[],"decision_reason":null}}}))).unwrap();
    let pending = until(&mut rx, |s| s.prompt.is_some()).await;
    assert_eq!(pending.state, ChatState::NeedsYou);
    assert!(matches!(
        pending.prompt.unwrap().kind,
        PromptKind::Permission { .. }
    ));
    handle
        .answer("permission-1".into(), Decision::Allow)
        .await
        .unwrap();
    until(&mut rx, |s| s.prompt.is_none()).await;
    handle.send("Next turn".into()).await.unwrap();
    handle.interrupt().await.unwrap();
    assert_eq!(fx.actions.load(Ordering::SeqCst), 3);
    handle.close();
    assert!(matches!(handle.interrupt().await, Err(MobileError::Closed)));
    assert!(matches!(
        handle.send("closed".into()).await,
        Err(MobileError::Closed)
    ));
}
#[tokio::test]
async fn view_scope_and_stopped_history_are_read_only() {
    let fx = fixture().await;
    let client = Client::new(fx.address.clone(), "fixture-view".into()).unwrap();
    let (listen, mut rx) = listener();
    let handle = client.open_chat("chat-1".into(), listen).await.unwrap();
    let snapshot = until(&mut rx, |s| !s.rows.is_empty()).await;
    assert!(!snapshot.can_reply);
    assert!(matches!(
        handle.send("refused".into()).await,
        Err(MobileError::ReadOnly)
    ));
    assert!(matches!(
        handle.interrupt().await,
        Err(MobileError::ReadOnly)
    ));
    assert_eq!(fx.actions.load(Ordering::SeqCst), 0);
    handle.close();
    let (listen, mut rx) = listener();
    let old = client
        .open_chat("old-session".into(), listen)
        .await
        .unwrap();
    let snapshot = until(&mut rx, |s| !s.rows.is_empty()).await;
    assert_eq!(snapshot.state, ChatState::Stopped);
    assert!(!snapshot.can_reply);
    old.close();
}
#[tokio::test]
async fn reconnect_uses_after_seq_and_does_not_duplicate_rows() {
    let fx = fixture().await;
    let client = Client::new(fx.address.clone(), "fixture-act".into()).unwrap();
    let (listen, mut rx) = listener();
    let handle = client.open_chat("chat-1".into(), listen).await.unwrap();
    until(&mut rx, |s| !s.rows.is_empty()).await;
    fx.frames
        .send(event(1, json!({"type":"text_delta","data":" live"})))
        .unwrap();
    let before = until(&mut rx, |s| {
        s.rows.iter().any(|r| r.markdown.contains(" live"))
    })
    .await;
    fx.frames.send(json!({"type":"disconnect"})).unwrap();
    let after = until(&mut rx, |s| {
        s.rows.iter().any(|r| r.markdown.contains(" resumed"))
    })
    .await;
    assert_eq!(before.rows.len(), after.rows.len());
    assert_eq!(
        after
            .rows
            .iter()
            .filter(|r| r.markdown.contains(" live"))
            .count(),
        1
    );
    assert!(!after.rows.iter().any(|r| r.markdown.contains(" live live")));
    assert_eq!(fx.hellos.lock().unwrap()[1]["after_seq"], 1);
    handle.close();
}

#[tokio::test]
async fn core_sequences_questions_before_posting_complete_answer() {
    let fx = fixture().await;
    let client = Client::new(fx.address.clone(), "fixture-act".into()).unwrap();
    let (listen, mut rx) = listener();
    let handle = client.open_chat("chat-1".into(), listen).await.unwrap();
    until(&mut rx, |s| !s.rows.is_empty()).await;
    fx.frames.send(event(1,json!({"type":"runtime_request","data":{"request_id":"question-1","tool_use_id":"ask-1","kind":{"type":"question","questions":[{"question":"First?","options":[{"label":"One"}]},{"question":"Second?","options":[{"label":"Two"}]}]}}}))).unwrap();
    let first = until(&mut rx, |s| s.prompt.is_some()).await;
    assert!(
        matches!(first.prompt.unwrap().kind, PromptKind::Question { question, .. } if question == "First?")
    );
    handle
        .answer("question-1".into(), Decision::Choose("One".into()))
        .await
        .unwrap();
    let second = until(&mut rx, |s| matches!(&s.prompt, Some(PromptView { kind: PromptKind::Question {question, ..}, .. }) if question == "Second?")).await;
    assert!(second.can_reply);
    assert_eq!(fx.actions.load(Ordering::SeqCst), 0);
    handle
        .answer("question-1".into(), Decision::Choose("Two".into()))
        .await
        .unwrap();
    until(&mut rx, |s| s.prompt.is_none()).await;
    assert_eq!(fx.actions.load(Ordering::SeqCst), 1);
    handle.close();
}

struct HistoryRequest {
    query: Value,
    response: oneshot::Sender<(warp::http::StatusCode, Value)>,
}

impl HistoryRequest {
    fn reply(self, status: u16, body: Value) {
        self.response
            .send((warp::http::StatusCode::from_u16(status).unwrap(), body))
            .unwrap();
    }
}

struct ScriptedPhone {
    client: Arc<Client>,
    sockets: mpsc::UnboundedReceiver<warp::ws::WebSocket>,
    history: mpsc::UnboundedReceiver<HistoryRequest>,
    server: tokio::task::JoinHandle<()>,
}

impl ScriptedPhone {
    fn new(ready: bool) -> Self {
        let chats = warp::path!("api" / "chats").map(move || {
            let capabilities = if ready { vec!["chat_ready_v1"] } else { vec![] };
            warp::reply::json(&json!({
                "protocol":1, "phone":{"scope":"act"}, "capabilities":capabilities,
                "running":[{"chat_id":"chat-1","title":"Fixture","repo":"fixture","state":"idle",
                    "claude_session_id":"session-1","last_activity_unix_secs":42}],
                "recent":[{"session_id":"session-2","title":"Stopped","repo":"fixture","mtime_unix_secs":10}]
            }))
        });
        let (requested, history) = mpsc::unbounded_channel();
        let history_route = warp::path!("api" / "history")
            .and(warp::get())
            .and(warp::query::<Value>())
            .and(warp::header::<String>("x-gitterm-phone-capabilities"))
            .and_then(move |query, offer: String| {
                assert_eq!(offer, "chat_pages_v1");
                let requested = requested.clone();
                async move {
                    let (response, pending) = oneshot::channel();
                    requested.send(HistoryRequest { query, response }).unwrap();
                    let (status, body) = pending.await.map_err(|_| warp::reject())?;
                    Ok::<_, warp::Rejection>(warp::reply::with_status(
                        warp::reply::json(&body),
                        status,
                    ))
                }
            });
        let (connected, sockets) = mpsc::unbounded_channel();
        let ws = warp::path!("api" / "ws")
            .and(warp::ws())
            .map(move |ws: warp::ws::Ws| {
                let connected = connected.clone();
                ws.on_upgrade(move |socket| async move {
                    let _ = connected.send(socket);
                })
            });
        let (addr, server) =
            warp::serve(chats.or(ws).or(history_route)).bind_ephemeral(([127, 0, 0, 1], 0));
        Self {
            client: Client::new(format!("http://{addr}"), "fixture-act".into()).unwrap(),
            sockets,
            history,
            server: tokio::spawn(server),
        }
    }

    /// Opens in the background: it returns once the chat is shown or has failed.
    fn open(
        &self,
        listener: Box<dyn ChatListener>,
    ) -> tokio::task::JoinHandle<Result<Arc<gitterm_mobile::ChatHandle>, MobileError>> {
        let client = self.client.clone();
        tokio::spawn(async move { client.open_chat("chat-1".into(), listener).await })
    }

    async fn history_request(&mut self, session: &str, before: Option<&str>) -> HistoryRequest {
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), self.history.recv())
            .await
            .expect("history request")
            .unwrap();
        assert_eq!(request.query["session"], session);
        assert_eq!(request.query["before"].as_str(), before);
        request
    }

    async fn accept(&mut self, ready: bool, head: u64, gap: bool) -> (warp::ws::WebSocket, Value) {
        self.accept_with_pages(ready, false, head, gap).await
    }

    async fn accept_with_pages(
        &mut self,
        ready: bool,
        pages: bool,
        head: u64,
        gap: bool,
    ) -> (warp::ws::WebSocket, Value) {
        let (mut socket, hello) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut socket = self.sockets.recv().await.unwrap();
            let hello = socket.next().await.unwrap().unwrap();
            let value: Value = serde_json::from_str(hello.to_str().unwrap()).unwrap();
            (socket, value)
        })
        .await
        .expect("phone attached");
        let mut opened = json!({
            "type":"opened","protocol":1,"chat_id":"chat-1","head_seq":head,"gap":gap,"scope":"act"
        });
        if ready {
            assert_eq!(
                hello["capabilities"],
                json!(["chat_ready_v1", "chat_pages_v1"])
            );
            opened["capabilities"] = json!(["chat_ready_v1"]);
        }
        if pages {
            opened["capabilities"] = json!(["chat_ready_v1", "chat_pages_v1"]);
            opened["claude_session_id"] = json!("session-1");
            opened["runtime"] = json!(1);
        }
        send_frame(&mut socket, opened).await;
        (socket, hello)
    }
}
impl Drop for ScriptedPhone {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn send_frame(socket: &mut warp::ws::WebSocket, frame: Value) {
    socket
        .send(warp::ws::Message::text(frame.to_string()))
        .await
        .unwrap();
}

async fn send_history(socket: &mut warp::ws::WebSocket) {
    send_frame(socket, json!({"type":"history", "events":history()})).await;
}

fn standing(mut frame: Value) -> Value {
    frame["redelivered"] = json!(true);
    frame
}

fn permission(seq: u64) -> Value {
    event(
        seq,
        json!({"type":"runtime_request","data":{
            "request_id":"permission-1","tool_use_id":"tool-1","kind":{
                "type":"permission","tool_name":"Read","input":{},"suggestions":[],"decision_reason":null
            }
        }}),
    )
}

fn question(seq: u64) -> Value {
    event(
        seq,
        json!({"type":"runtime_request","data":{
            "request_id":"question-1","tool_use_id":"ask-1","kind":{"type":"question","questions":[
                {"question":"First?","options":[{"label":"One"}]},
                {"question":"Second?","options":[{"label":"Two"}]}
            ]}
        }}),
    )
}

fn has_text(snapshot: &ChatSnapshot, text: &str) -> bool {
    snapshot.rows.iter().any(|row| {
        row.markdown.contains(text)
            || row
                .title
                .as_deref()
                .is_some_and(|title| title.contains(text))
    })
}

#[tokio::test]
async fn eighteen_mib_history_opens_on_an_old_agent() {
    let mut server = ScriptedPhone::new(false);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, hello) = server.accept(false, 9, false).await;
    assert!(hello["after_seq"].is_null());
    send_frame(
        &mut socket,
        json!({
            "type":"history", "events":history(), "padding":"x".repeat(18 * 1024 * 1024)
        }),
    )
    .await;
    let snapshot = until(&mut rx, |s| s.can_reply).await;
    assert!(has_text(&snapshot, "Hello fixture"));
    assert!(!snapshot.has_earlier);
    let handle = opening.await.unwrap().unwrap();
    handle.close();
}

#[tokio::test]
async fn a_frame_over_sixty_four_mib_reports_the_limit() {
    let mut server = ScriptedPhone::new(false);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept(false, 9, false).await;
    // The phone may reject the frame header before the peer writes its body.
    let _ = socket
        .send(warp::ws::Message::text("x".repeat(64 * 1024 * 1024 + 1)))
        .await;
    let error = opening.await.unwrap().err().expect("the chat did not open");
    assert!(error.to_string().contains("64 MiB"), "{error}");
    assert!(rx.try_recv().is_err(), "no empty chat is shown");
}

#[tokio::test]
async fn drops_before_history_attempt_three_fresh_opens_then_report_error() {
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    for _ in 0..3 {
        let (socket, hello) = server.accept(true, 9, false).await;
        assert!(hello["after_seq"].is_null());
        drop(socket);
    }
    let error = opening.await.unwrap().err().expect("the chat did not open");
    assert!(error.to_string().contains("three attempts"), "{error}");
    assert!(rx.try_recv().is_err(), "no empty chat is shown");
    assert!(server.sockets.try_recv().is_err());
}

#[tokio::test]
async fn negotiated_history_read_error_is_visible_without_opening_chat() {
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept(true, 9, false).await;
    send_frame(
        &mut socket,
        json!({"type":"error","message":"Could not load chat history"}),
    )
    .await;
    let error = opening.await.unwrap().err().expect("the chat did not open");
    assert!(
        error.to_string().contains("Could not load chat history"),
        "{error}"
    );
    assert!(rx.try_recv().is_err(), "no empty chat is shown");
}

#[tokio::test]
async fn drop_between_history_and_standing_permission_recovers_for_both_protocols() {
    for ready in [false, true] {
        let mut server = ScriptedPhone::new(ready);
        let (listen, mut rx) = listener();
        let opening = server.open(listen);
        let (mut socket, _) = server.accept(ready, 7, false).await;
        send_history(&mut socket).await;
        if ready {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
                    .await
                    .is_err()
            );
        } else {
            until(&mut rx, |s| s.can_reply).await;
        }
        drop(socket);

        let (mut socket, hello) = server.accept(ready, 7, false).await;
        if ready {
            assert!(hello["after_seq"].is_null());
            send_history(&mut socket).await;
        } else {
            assert_eq!(hello["after_seq"], 7);
        }
        send_frame(&mut socket, standing(permission(7))).await;
        send_frame(&mut socket, standing(permission(7))).await;
        if ready {
            send_frame(&mut socket, json!({"type":"ready"})).await;
        }
        send_frame(
            &mut socket,
            event(8, json!({"type":"text_delta","data":"after standing"})),
        )
        .await;
        let snapshot = until(&mut rx, |s| has_text(s, "after standing")).await;
        assert_eq!(snapshot.prompt.unwrap().request_id, "permission-1");
        let handle = opening.await.unwrap().unwrap();
        handle.close();
    }
}

#[tokio::test]
async fn a_gap_keeps_partial_question_answers_on_fresh_reconnect() {
    for ready in [true, false] {
        let mut server = ScriptedPhone::new(ready);
        let (listen, mut rx) = listener();
        let opening = server.open(listen);
        let (mut socket, _) = server.accept(ready, 1, false).await;
        send_history(&mut socket).await;
        send_frame(&mut socket, standing(question(1))).await;
        if ready {
            send_frame(&mut socket, json!({"type":"ready"})).await;
        }
        until(&mut rx, |s| s.prompt.is_some()).await;
        let handle = opening.await.unwrap().unwrap();
        handle
            .answer("question-1".into(), Decision::Choose("One".into()))
            .await
            .unwrap();
        let second = |s: &ChatSnapshot| {
            matches!(&s.prompt,
            Some(PromptView { kind: PromptKind::Question {question, ..}, .. }) if question == "Second?")
        };
        until(&mut rx, second).await;
        drop(socket);
        let reconnecting = until(&mut rx, |s| s.reconnecting).await;
        assert!(has_text(&reconnecting, "Hello fixture") && second(&reconnecting));
        let (mut socket, hello) = server.accept(ready, 6, true).await;
        assert_eq!(hello["after_seq"], 1);
        send_history(&mut socket).await;
        if !ready {
            until(&mut rx, |s| s.can_reply).await;
            drop(socket);
            let (resumed, hello) = server.accept(false, 6, false).await;
            assert_eq!(hello["after_seq"], 6);
            socket = resumed;
        }
        send_frame(&mut socket, standing(question(1))).await;
        if ready {
            send_frame(&mut socket, json!({"type":"ready"})).await;
        }
        until(&mut rx, |s| s.can_reply && !s.reconnecting && second(s)).await;
        handle.close();
    }
}

#[tokio::test]
async fn connection_check_only_reconnects_for_a_missing_matching_pong() {
    use std::time::Duration;
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept(true, 9, false).await;
    send_history(&mut socket).await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    until(&mut rx, |s| s.can_reply).await;
    let handle = opening.await.unwrap().unwrap();
    handle.check_connection();
    let ping = tokio::time::timeout(Duration::from_secs(1), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(ping.is_ping());
    socket.flush().await.unwrap(); // Tungstenite replies with the matching payload.
                                   // A marker ensures the client processes the matching pong before the next check.
    send_frame(
        &mut socket,
        event(10, json!({"type":"text_delta","data":"socket unchanged"})),
    )
    .await;
    let current = until(&mut rx, |s| {
        assert!(!s.reconnecting);
        has_text(s, "socket unchanged")
    })
    .await;
    assert!(current.can_reply);
    handle.check_connection();
    let next_ping = tokio::time::timeout(Duration::from_secs(1), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(next_ping.is_ping());
    assert_ne!(next_ping.as_bytes(), ping.as_bytes());
    // An explicit pong replaces tungstenite's queued automatic pong.
    socket
        .send(warp::ws::Message::pong(b"unrelated".to_vec()))
        .await
        .unwrap();
    let reconnecting = tokio::time::timeout(
        Duration::from_millis(3200),
        until(&mut rx, |s| s.reconnecting),
    )
    .await
    .expect("the missing pong timed out");
    assert!(!reconnecting.can_reply);
    assert!(has_text(&reconnecting, "Hello fixture"));
    assert!(has_text(&reconnecting, "socket unchanged"));

    let (mut reconnected, hello) = server.accept(true, 10, false).await;
    assert_eq!(hello["after_seq"], 10);
    send_frame(&mut reconnected, json!({"type":"ready"})).await;
    let quiet = until(&mut rx, |s| !s.reconnecting).await;
    assert!(quiet.can_reply && has_text(&quiet, "socket unchanged"));
    handle.close();
}

fn paged_fixture() -> (Vec<Value>, usize, usize) {
    use gitterm_core::chat::history::{history_payloads, parse_claude_transcript_timed};
    let prompt = |content: &str| json!({"type":"user","message":{"content":content}});
    let assistant = |content| json!({"type":"assistant","message":{"content":content}});
    let delivery = "GitTerm delivery (not typed by the user):\nIdle worker report";
    let result = |id: &str, output: &str, tool_use_result| {
        json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":id,"content":output}
        ]},"toolUseResult":tool_use_result})
    };
    let queued = |prompt: &str| {
        json!({"type":"attachment","attachment":{
            "type":"queued_command","commandMode":"prompt","prompt":prompt
        }})
    };
    let lines = [
        prompt("First turn"),
        assistant(json!([
            {"type":"tool_use","name":"Agent","id":"background","input":{"description":"Inspect files"}}
        ])),
        result("background", "dispatched", json!({"status":"async_launched"})),
        queued("Queued while the first turn works"),
        queued("GitTerm delivery (not typed by the user):\nWorker report\nGenerated delivery"),
        json!({"type":"assistant","message":{"stop_reason":"end_turn","content":[
            {"type":"text","text":"First answer"}
        ]}}),
        prompt(delivery),
        prompt("Second turn"),
        assistant(json!([{"type":"tool_use","name":"Read","id":"middle-read","input":{"file_path":"middle.txt"}}])),
        result("middle-read", "middle file output", Value::Null),
        assistant(json!([{"type":"text","text":"Second answer"}])),
        prompt("Newest turn"),
        prompt("<task-notification><tool-use-id>background</tool-use-id><status>completed</status><usage><subagent_tokens>17</subagent_tokens><tool_uses>2</tool_uses><duration_ms>3000</duration_ms></usage></task-notification>"),
        assistant(json!([
            {"type":"tool_use","name":"Read","id":"latest-read","input":{"file_path":"latest.txt"}}
        ])),
        result("latest-read", "new file output", Value::Null),
        assistant(json!([{"type":"text","text":"Newest answer"}])),
    ];
    let text = lines
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let events = history_payloads(parse_claude_transcript_timed(&text));
    let start = |text: &str| {
        events
            .iter()
            .position(|event| event["text"] == text)
            .unwrap()
    };
    let middle = start(delivery);
    let newest = start("Newest turn");
    (events, middle, newest)
}

fn page(start: usize, events: &[Value], before: Option<&str>) -> Value {
    json!({"type":"history","start":start,"events":events,"before":before})
}

#[tokio::test]
async fn paged_history_and_live_events_match_full_replay_with_stable_ids() {
    let (events, middle, newest) = paged_fixture();
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
    send_frame(&mut socket, page(newest, &events[newest..], Some("middle"))).await;
    send_frame(&mut socket, standing(permission(5))).await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    let initial = until(&mut rx, |s| s.has_earlier && s.prompt.is_some()).await;
    let speech_key = initial.reply_speech.unwrap().key;
    let handle = opening.await.unwrap().unwrap();
    let fragment_end = 1_006;
    let stream = |seq| {
        event(
            seq,
            json!({"type":"text_delta","data":if seq == fragment_end {
                "live while loading"
            } else {
                "x"
            }}),
        )
    };
    let send_stream = async |socket: &mut warp::ws::WebSocket| {
        for seq in 6..=fragment_end {
            send_frame(socket, stream(seq)).await;
        }
    };

    let loading = tokio::spawn({
        let handle = handle.clone();
        async move { handle.load_earlier().await }
    });
    let request = server.history_request("session-1", Some("middle")).await;
    let together = handle.load_earlier().await;
    assert!(together.is_err());
    assert!(server.history.try_recv().is_err());

    send_stream(&mut socket).await;
    until(&mut rx, |s| has_text(s, "live while loading")).await;
    let mut earlier = page(middle, &events[middle..newest], Some("first"));
    earlier["session_id"] = json!("session-1");
    request.reply(200, earlier);
    loading.await.unwrap().unwrap();
    let two = rx.try_recv().expect("page is shown before returning");
    assert!(two.has_earlier && has_text(&two, "Second turn"));
    assert!(has_text(&two, "Idle worker report"));
    assert!(has_text(&two, "live while loading"));
    assert_eq!(two.prompt.as_ref().unwrap().request_id, "permission-1");
    assert_eq!(two.reply_speech.as_ref().unwrap().key, speech_key);

    let continuation = event(
        fragment_end + 1,
        json!({"type":"text_delta","data":" and still going"}),
    );
    send_frame(&mut socket, continuation.clone()).await;
    let live = until(&mut rx, |s| has_text(s, "and still going")).await;

    let loading = tokio::spawn({
        let handle = handle.clone();
        async move { handle.load_earlier().await }
    });
    let request = server.history_request("session-1", Some("first")).await;
    let mut earlier = page(0, &events[..middle], None);
    earlier["session_id"] = json!("session-1");
    request.reply(200, earlier);
    loading.await.unwrap().unwrap();
    let all = rx.try_recv().unwrap();
    assert!(!all.has_earlier);
    assert_eq!(all.prompt.as_ref().unwrap().request_id, "permission-1");
    for row in &live.rows {
        assert!(
            all.rows
                .iter()
                .any(|loaded| loaded.id == row.id && loaded.markdown == row.markdown),
            "row identity changed: {row:?}"
        );
    }
    for fold in live.items.iter().filter_map(|item| match item {
        ChatItem::Fold { fold } => Some(fold),
        ChatItem::Row { .. } => None,
    }) {
        assert!(
            all.items.iter().any(|item| {
                matches!(item, ChatItem::Fold { fold: loaded } if loaded.id == fold.id)
            }),
            "fold identity changed: {fold:?}"
        );
    }

    let (listen, mut full_rx) = listener();
    let full_opening = server.open(listen);
    let (mut full_socket, _) = server.accept_with_pages(true, true, 5, false).await;
    send_frame(&mut full_socket, page(0, &events, None)).await;
    send_frame(&mut full_socket, standing(permission(5))).await;
    send_frame(&mut full_socket, json!({"type":"ready"})).await;
    send_stream(&mut full_socket).await;
    send_frame(&mut full_socket, continuation).await;
    let full = until(&mut full_rx, |s| has_text(s, "and still going")).await;
    assert_eq!(format!("{:?}", all.items), format!("{:?}", full.items));
    assert_eq!(format!("{:?}", all.rows), format!("{:?}", full.rows));
    assert_eq!(
        format!("{:?}", all.reply_speech),
        format!("{:?}", full.reply_speech)
    );
    assert_eq!(format!("{:?}", all.prompt), format!("{:?}", full.prompt));
    assert!(all.rows.iter().any(|row| row
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("new file output"))));
    assert!(
        all.rows.iter().any(|row| row
            .title
            .as_deref()
            .is_some_and(|t| t.contains("Inspect files") && t.contains("done"))),
        "{:?}",
        all.rows
    );

    drop(socket);
    until(&mut rx, |s| s.reconnecting).await;
    let (mut resumed, hello) = server
        .accept_with_pages(true, true, fragment_end + 1, false)
        .await;
    assert_eq!(hello["after_seq"], fragment_end + 1);
    send_frame(&mut resumed, standing(permission(5))).await;
    send_frame(&mut resumed, json!({"type":"ready"})).await;
    let resumed = until(&mut rx, |s| s.can_reply).await;
    assert_eq!(format!("{:?}", resumed.items), format!("{:?}", all.items));
    full_opening.await.unwrap().unwrap().close();
    handle.close();
}

#[tokio::test]
async fn an_old_agent_reply_is_refused_and_retry_preserves_partial_answers() {
    let (events, _, newest) = paged_fixture();
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
    send_frame(
        &mut socket,
        page(newest, &events[newest..], Some("earlier")),
    )
    .await;
    send_frame(&mut socket, standing(question(5))).await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    until(&mut rx, |s| s.prompt.is_some()).await;
    let handle = opening.await.unwrap().unwrap();
    handle
        .answer("question-1".into(), Decision::Choose("One".into()))
        .await
        .unwrap();
    let second = |s: &ChatSnapshot| {
        matches!(&s.prompt,
            Some(PromptView { kind: PromptKind::Question {question, ..}, .. }) if question == "Second?"
        )
    };
    let partial = until(&mut rx, second).await;
    let load = || {
        let handle = handle.clone();
        tokio::spawn(async move { handle.load_earlier().await })
    };
    let bad = load();
    let request = server.history_request("session-1", Some("earlier")).await;
    request.reply(200, json!({"session_id":"session-1","events":events}));
    assert!(matches!(
        bad.await.unwrap(),
        Err(MobileError::Protocol { .. })
    ));
    assert!(rx.try_recv().is_err());

    let good = load();
    let request = server.history_request("session-1", Some("earlier")).await;
    let mut earlier = page(0, &events[..newest], None);
    earlier["session_id"] = json!("session-1");
    request.reply(200, earlier);
    good.await.unwrap().unwrap();
    let prepended = rx.try_recv().unwrap();
    assert!(second(&prepended));
    assert_eq!(prepended.status, partial.status);
    assert_eq!(prepended.can_reply, partial.can_reply);
    handle.close();
}

#[tokio::test]
async fn conflict_keeps_running_chat_on_screen_until_fresh_history_is_ready() {
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
    send_frame(
        &mut socket,
        page(1, history().as_array().unwrap(), Some("earlier")),
    )
    .await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    until(&mut rx, |s| s.has_earlier && s.can_reply).await;
    let handle = opening.await.unwrap().unwrap();
    let loading = tokio::spawn({
        let handle = handle.clone();
        async move { handle.load_earlier().await }
    });
    let request = server.history_request("session-1", Some("earlier")).await;
    request.reply(409, json!({"error":"history_changed"}));
    let (mut fresh, hello) = server.accept_with_pages(true, true, 5, false).await;
    assert!(hello["after_seq"].is_null());
    let waiting = until(&mut rx, |s| s.reconnecting).await;
    assert!(has_text(&waiting, "Hello fixture"));
    assert!(!loading.is_finished());
    send_frame(
        &mut fresh,
        page(
            0,
            &[json!({"type":"user_prompt","text":"Replacement"})],
            None,
        ),
    )
    .await;
    send_frame(&mut fresh, json!({"type":"ready"})).await;
    assert!(matches!(
        loading.await.unwrap(),
        Err(MobileError::Server { status: 409, .. })
    ));
    let replaced = rx.try_recv().unwrap();
    assert!(has_text(&replaced, "Replacement"));
    assert!(!has_text(&replaced, "Hello fixture"));
    assert!(!replaced.has_earlier && replaced.can_reply);
    handle.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_history_refuses_replies_while_an_update_is_still_being_shown() {
    struct Slow(
        std::sync::mpsc::Sender<()>,
        std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    );
    impl ChatListener for Slow {
        fn on_settings(&self, _: Option<gitterm_mobile::LiveClaudeSettings>) {}
        fn on_update(&self, snapshot: ChatSnapshot) {
            if !snapshot.reconnecting && has_text(&snapshot, "slow update") {
                self.0.send(()).unwrap();
                let _ = self.1.lock().unwrap().recv();
            }
        }
    }
    let (showing, shown) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let mut server = ScriptedPhone::new(true);
    let opening = server.open(Box::new(Slow(showing, std::sync::Mutex::new(released))));
    let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
    let first = page(1, history().as_array().unwrap(), Some("earlier"));
    send_frame(&mut socket, first).await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    let handle = opening.await.unwrap().unwrap();
    send_frame(
        &mut socket,
        event(6, json!({"type":"text_delta","data":"slow update"})),
    )
    .await;
    tokio::task::spawn_blocking(move || shown.recv().unwrap())
        .await
        .unwrap();
    let loading = tokio::spawn({
        let handle = handle.clone();
        async move { handle.load_earlier().await }
    });
    let request = server.history_request("session-1", Some("earlier")).await;
    request.reply(409, json!({"error":"history_changed"}));
    let refused = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        // The fixture has no send route: a reply that is let through fails differently.
        while !matches!(handle.interrupt().await, Err(MobileError::ReadOnly)) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    drop(release);
    assert!(refused.is_ok(), "the replaced chat stayed writable");
    handle.close();
    let _ = loading.await.unwrap();
}

#[tokio::test]
async fn conflict_reports_the_first_failure_and_stops_after_three_fresh_opens() {
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
    send_frame(
        &mut socket,
        page(1, history().as_array().unwrap(), Some("earlier")),
    )
    .await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    let handle = opening.await.unwrap().unwrap();
    let initial = until(&mut rx, |s| s.can_reply).await;
    let loading = tokio::spawn({
        let handle = handle.clone();
        async move { handle.load_earlier().await }
    });
    server
        .history_request("session-1", Some("earlier"))
        .await
        .reply(409, json!({"error":"history_changed"}));
    let waiting = until(&mut rx, |s| s.reconnecting).await;
    assert!(!waiting.can_reply);
    assert_eq!(waiting.rows[0].id, initial.rows[0].id);
    let (fresh, hello) = server.accept_with_pages(true, true, 5, false).await;
    assert!(hello["after_seq"].is_null(), "{hello}");
    drop(fresh);
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), loading)
            .await
            .unwrap()
            .unwrap(),
        Err(MobileError::Connection { .. })
    ));
    for _ in 1..3 {
        let (fresh, hello) = server.accept_with_pages(true, true, 5, false).await;
        assert!(hello["after_seq"].is_null(), "{hello}");
        assert!(rx.try_recv().is_err());
        drop(fresh);
    }
    let failed = until(&mut rx, |s| !s.reconnecting).await;
    assert!(!failed.can_reply);
    assert!(has_text(&failed, "three attempts"));
    assert_eq!(failed.rows[0].id, initial.rows[0].id);
    handle.close();
}

#[tokio::test]
async fn invalid_fresh_history_fails_visibly_and_close_cancels_a_pending_reload() {
    for close in [false, true] {
        let mut server = ScriptedPhone::new(true);
        let (listen, mut rx) = listener();
        let opening = server.open(listen);
        let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
        send_frame(
            &mut socket,
            page(1, history().as_array().unwrap(), Some("earlier")),
        )
        .await;
        send_frame(&mut socket, json!({"type":"ready"})).await;
        let handle = opening.await.unwrap().unwrap();
        until(&mut rx, |s| s.can_reply).await;
        let loading = tokio::spawn({
            let handle = handle.clone();
            async move { handle.load_earlier().await }
        });
        server
            .history_request("session-1", Some("earlier"))
            .await
            .reply(409, json!({"error":"history_changed"}));
        let (mut fresh, hello) = server.accept_with_pages(true, true, 5, false).await;
        assert!(hello["after_seq"].is_null());
        assert!(!until(&mut rx, |s| s.reconnecting).await.can_reply);
        if close {
            handle.close();
        } else {
            send_frame(
                &mut fresh,
                json!({"type":"error","message":"Bad fresh history"}),
            )
            .await;
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), loading)
            .await
            .unwrap()
            .unwrap();
        if close {
            assert!(matches!(result, Err(MobileError::Closed)));
            assert!(rx.try_recv().is_err());
        } else {
            assert!(matches!(result, Err(MobileError::Protocol { .. })));
            let failed = until(&mut rx, |s| !s.reconnecting).await;
            assert!(has_text(&failed, "Bad fresh history") && has_text(&failed, "Hello fixture"));
            assert!(!failed.can_reply);
        }
    }
}

#[tokio::test]
async fn an_earlier_page_keeps_the_socket_failure_warning() {
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
    send_frame(
        &mut socket,
        page(1, history().as_array().unwrap(), Some("earlier")),
    )
    .await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    let handle = opening.await.unwrap().unwrap();
    send_frame(
        &mut socket,
        json!({"type":"error","message":"Fixture socket failure"}),
    )
    .await;
    let failure = until(&mut rx, |s| has_text(s, "Fixture socket failure")).await;
    let warning = failure.rows.last().unwrap();
    let loading = tokio::spawn({
        let handle = handle.clone();
        async move { handle.load_earlier().await }
    });
    server
        .history_request("session-1", Some("earlier"))
        .await
        .reply(
            200,
            json!({
                "session_id":"session-1","start":0,"before":null,"events":[
                    {"type":"user_prompt","text":"Older fixture"}
                ]
            }),
        );
    loading.await.unwrap().unwrap();
    let refreshed = rx.try_recv().unwrap();
    assert!(has_text(&refreshed, "Older fixture"));
    let retained = refreshed.rows.last().unwrap();
    assert_eq!(retained.id, warning.id);
    assert_eq!(retained.markdown, warning.markdown);
    assert!(!refreshed.can_reply);
    handle.close();
}

#[tokio::test]
async fn stopped_chat_pages_and_discards_a_late_reply_after_close() {
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let client = server.client.clone();
    let opening = tokio::spawn(async move { client.open_chat("session-2".into(), listen).await });
    let request = server.history_request("session-2", None).await;
    request.reply(
        200,
        json!({"session_id":"session-2","start":2,"before":"older","events":[
            {"type":"user_prompt","text":"Newest saved turn"}
        ]}),
    );
    let handle = opening.await.unwrap().unwrap();
    let open = rx.try_recv().unwrap();
    assert!(open.has_earlier && !open.can_reply && open.state == ChatState::Stopped);
    let load = || {
        let handle = handle.clone();
        tokio::spawn(async move { handle.load_earlier().await })
    };
    let loading = load();
    let request = server.history_request("session-2", Some("older")).await;
    request.reply(
        200,
        json!({"session_id":"session-2","start":1,"before":"first","events":[
            {"type":"user_prompt","text":"Older saved turn"}
        ]}),
    );
    loading.await.unwrap().unwrap();
    let older = rx.try_recv().unwrap();
    assert!(older.has_earlier && has_text(&older, "Older saved turn"));
    assert_eq!(older.rows.last().unwrap().id, open.rows[0].id);

    let loading = load();
    let request = server.history_request("session-2", Some("first")).await;
    request.reply(409, json!({"error":"history_changed"}));
    let request = server.history_request("session-2", None).await;
    handle.close();
    assert!(matches!(
        handle.load_earlier().await,
        Err(MobileError::Closed)
    ));
    request.reply(
        200,
        json!({"session_id":"session-2","start":0,"before":null,"events":[
            {"type":"user_prompt","text":"Late reply"}
        ]}),
    );
    assert!(matches!(loading.await.unwrap(), Err(MobileError::Closed)));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_gap_reloads_history_and_invalidates_an_inflight_page() {
    let mut server = ScriptedPhone::new(true);
    let (listen, mut rx) = listener();
    let opening = server.open(listen);
    let (mut socket, _) = server.accept_with_pages(true, true, 5, false).await;
    send_frame(
        &mut socket,
        page(1, history().as_array().unwrap(), Some("earlier")),
    )
    .await;
    send_frame(&mut socket, json!({"type":"ready"})).await;
    until(&mut rx, |s| s.has_earlier).await;
    let handle = opening.await.unwrap().unwrap();
    let loading = tokio::spawn({
        let handle = handle.clone();
        async move { handle.load_earlier().await }
    });
    let request = server.history_request("session-1", Some("earlier")).await;
    send_frame(&mut socket, json!({"type":"gap"})).await;
    let (mut fresh, hello) = server.accept_with_pages(true, true, 8, false).await;
    assert!(hello["after_seq"].is_null());
    send_frame(
        &mut fresh,
        page(
            1,
            &[json!({"type":"user_prompt","text":"After gap"})],
            Some("earlier"),
        ),
    )
    .await;
    send_frame(&mut fresh, json!({"type":"ready"})).await;
    until(&mut rx, |s| s.can_reply && has_text(s, "After gap")).await;

    // Same apparent cursor and adjacent offset, so generation must reject it.
    request.reply(
        200,
        json!({"session_id":"session-1","start":0,"before":null,"events":[
            {"type":"user_prompt","text":"Stale prefix"}
        ]}),
    );
    assert!(loading.await.unwrap().is_err());
    assert!(rx.try_recv().is_err());
    handle.close();
}
