use futures_util::{SinkExt, StreamExt};
use gitterm_mobile::*;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::{broadcast, mpsc};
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
