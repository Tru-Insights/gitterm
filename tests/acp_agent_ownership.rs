#![cfg(unix)]

use futures_util::{SinkExt, StreamExt};
use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent, RuntimeDecision, TurnStatus},
    harness::transcript::TranscriptEntry,
    remote::phone::phones::{Paired, PhoneRegistry, PhoneScope},
    remote::protocol::v6::{
        claude_chat_client_message::Message, git_term_agent_client::GitTermAgentClient,
        task_host_event, task_host_request, ClaudeChatAttach, ClaudeChatClientMessage,
        ClaudeChatServerMessage, HandshakeRequest, TaskHostEvent, TaskHostHello, TaskHostRequest,
    },
};
use serde_json::{json, Value};
use std::{
    fs, net::TcpListener, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};
use tokio::{process::Command, sync::mpsc};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_tungstenite::{tungstenite::Message as WsMessage, MaybeTlsStream, WebSocketStream};
use tonic::{client::Grpc, codec::ProstCodec, transport::Channel, Request, Streaming};

#[path = "acp_agent_ownership/steering.rs"]
mod steering;

const WORKSPACE: &str = "10000000-0000-4000-8000-000000000001";
const SESSION: &str = "10000000-0000-4000-8000-000000000002";
const PROVIDER_ID: &str = "fixture-acp-session";
// Bounds waits for things that must happen, so a busy machine only makes
// these tests slower.
const TIMEOUT: Duration = Duration::from_secs(30);

fn authenticate<T>(body: T, token: &str) -> Request<T> {
    let mut request = Request::new(body);
    gitterm_core::remote::client::local_owner_headers(&mut request);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

// Mirrors the gRPC API's error type.
#[allow(clippy::result_large_err)]
async fn connect(
    channel: Channel,
    token: &str,
    chat_id: String,
    after_seq: u64,
    generation: Option<String>,
    start_json: String,
) -> Result<
    (
        mpsc::UnboundedSender<ClaudeChatClientMessage>,
        Streaming<ClaudeChatServerMessage>,
    ),
    tonic::Status,
> {
    let (commands, receive) = mpsc::unbounded_channel();
    commands
        .send(ClaudeChatClientMessage {
            message: Some(Message::Attach(ClaudeChatAttach {
                chat_id,
                after_seq: Some(after_seq),
                runtime_generation: generation,
                start_json,
            })),
        })
        .unwrap();
    let mut grpc = Grpc::new(channel);
    grpc.ready().await.unwrap();
    let response = tokio::time::timeout(
        TIMEOUT,
        grpc.streaming(
            authenticate(UnboundedReceiverStream::new(receive), token),
            "/gitterm.agent.v6.GitTermAgent/AcpChat".parse().unwrap(),
            ProstCodec::default(),
        ),
    )
    .await
    .expect("open timed out")?;
    Ok((commands, response.into_inner()))
}

async fn open(
    channel: Channel,
    token: &str,
    start_json: String,
) -> (
    mpsc::UnboundedSender<ClaudeChatClientMessage>,
    Streaming<ClaudeChatServerMessage>,
) {
    connect(channel, token, String::new(), 0, None, start_json)
        .await
        .expect("open ACP through the agent")
}

async fn next(stream: &mut Streaming<ClaudeChatServerMessage>) -> ClaudeChatServerMessage {
    tokio::time::timeout(TIMEOUT, stream.message())
        .await
        .expect("ACP event timed out")
        .unwrap()
        .expect("ACP stream ended")
}

async fn wait_for_event(
    stream: &mut Streaming<ClaudeChatServerMessage>,
    matches: impl Fn(HarnessEvent) -> bool,
) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let event = next(stream).await;
            if serde_json::from_str(&event.event_json).is_ok_and(&matches) {
                return;
            }
        }
    })
    .await
    .expect("expected ACP event was absent");
}

fn assert_agent_launcher(trace: &Path, agent_pid: u32) -> Result<(), String> {
    let launches = fs::read_to_string(trace).map_err(|e| e.to_string())?;
    let [launch] = launches.lines().collect::<Vec<_>>()[..] else {
        return Err("expected exactly one provider launch".into());
    };
    let (pid, parent) = launch.split_once(' ').ok_or("missing parent PID")?;
    if pid.parse::<u32>().is_err() || parent.parse() != Ok(agent_pid) {
        return Err("provider was outside the agent".into());
    }
    Ok(())
}

struct Fixture {
    root: tempfile::TempDir,
    checkout: std::path::PathBuf,
    desktop: std::path::PathBuf,
    store: std::path::PathBuf,
    provider: std::path::PathBuf,
    token: String,
    address: std::net::SocketAddr,
    phone: Paired,
    phone_address: std::net::SocketAddr,
}

impl Fixture {
    fn new(program: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("checkout");
        let desktop = root.path().join("desktop");
        let store = root.path().join("agent");
        for dir in [&checkout, &desktop, &store] {
            fs::create_dir(dir).unwrap();
        }
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&checkout)
            .status()
            .unwrap()
            .success());
        fs::write(
            desktop.join("workspaces.json"),
            json!({"active_workspace": 0, "workspaces": [{
                "name": "Fixture", "abbrev": "FX", "color": "blue", "tabs": [],
                "dir": checkout, "workspace_uid": WORKSPACE, "guidelines_off": true
            }]})
            .to_string(),
        )
        .unwrap();
        let provider = root.path().join(program);
        fs::write(&provider, include_str!("fixtures/acp/hosted_provider.py")).unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
        let token = uuid::Uuid::new_v4().to_string();
        let token_file = store.join("token");
        fs::write(&token_file, &token).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        let loopback = || TcpListener::bind("127.0.0.1:0").unwrap();
        let listener = loopback();
        let task_mcp = loopback();
        let browser_mcp = loopback();
        let phone_listener = loopback();
        let address = listener.local_addr().unwrap();
        let phone_address = phone_listener.local_addr().unwrap();
        fs::write(
            store.join("config.json"),
            json!({
                "task_mcp_bind_addr": task_mcp.local_addr().unwrap().to_string(),
                "browser_mcp_bind_addr": browser_mcp.local_addr().unwrap().to_string(),
                "phone_addr": phone_address.to_string(),
            })
            .to_string(),
        )
        .unwrap();
        let phones = PhoneRegistry::load(&desktop).unwrap();
        let code = phones
            .create_pairing("Fixture", PhoneScope::Act)
            .unwrap()
            .code;
        let phone = phones.redeem(&code).unwrap();

        let fixture = Self {
            root,
            checkout,
            desktop,
            store,
            provider,
            token,
            address,
            phone,
            phone_address,
        };
        #[cfg(target_os = "macos")]
        {
            use gitterm::agentd::workspace_catalog::import::{activate, ImportPaths};
            activate(
                &ImportPaths {
                    source: fixture.desktop.canonicalize().unwrap(),
                    agent: fixture.store.canonicalize().unwrap(),
                    // The import refuses aliased paths, and macOS temp dirs sit
                    // behind the /var -> /private/var symlink.
                    legacy_live_record: fixture
                        .root
                        .path()
                        .canonicalize()
                        .unwrap()
                        .join("fixture-live-record.json"),
                    backups: fixture
                        .root
                        .path()
                        .canonicalize()
                        .unwrap()
                        .join("fixture-backups"),
                },
                &Default::default(),
                |_, _, _, _| std::ops::ControlFlow::Continue(()),
            )
            .unwrap();
        }
        drop((listener, task_mcp, browser_mcp, phone_listener));
        fixture
    }

    fn launch(&self) -> tokio::process::Child {
        // The first start of a newly built binary can be slow on macOS. Pay
        // for it here, outside the readiness limit.
        static FIRST_START: std::sync::Once = std::sync::Once::new();
        FIRST_START.call_once(|| {
            let help = std::process::Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
                .arg("--help")
                .output()
                .unwrap();
            assert!(help.status.success(), "{help:?}");
        });
        Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
            .args(["serve", "--addr", &self.address.to_string()])
            .env_clear()
            .env("HOME", self.root.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.path().display()),
            )
            .env("TMPDIR", self.root.path())
            .env("GITTERM_V6_CONFIG_DIR", &self.desktop)
            .env("GITTERM_V6_AGENT_CONFIG_DIR", &self.store)
            .current_dir(self.root.path())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    fn start(&self, agent: &str, uid: &str, resume: Option<&str>) -> serde_json::Value {
        json!({
            "workspace_uid": WORKSPACE, "session_uid": uid, "cwd": self.checkout,
            "resume": resume, "config": {"backend":"acp", "agent":agent, "model":""},
        })
    }

    fn records(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.store.join("acp-chats.json")).unwrap()).unwrap()
    }
}

async fn run(agent: &str, program: &str, restart: bool) {
    let fixture = Fixture::new(program);
    let Fixture {
        root,
        checkout,
        store,
        provider,
        token,
        address,
        ..
    } = &fixture;
    let address = *address;
    let launch_host = || fixture.launch();
    // The agent normally opens its MCP listeners, so no desktop Ack is needed
    // to start ACP. Keep ownership unavailable for the deferred-launch case.
    let legacy_task_lock = (!restart).then(|| {
        gitterm_core::state_lock::StateLock::acquire_named(
            &fixture.desktop,
            gitterm_core::state_lock::TASK_LOCK_FILE,
        )
        .unwrap()
    });
    let mut host = launch_host();
    let first_pid = host.id().unwrap();
    let mut channel = wait_for_host(&mut host, address, token).await;

    let start = fixture.start(agent, SESSION, None);
    if !restart {
        let (link_tx, mut link) = task_link(channel.clone(), token).await;
        let (commands, mut lazy) = open(channel.clone(), token, start.to_string()).await;
        assert!(next(&mut lazy).await.opened.is_some());
        commands
            .send(ClaudeChatClientMessage {
                message: Some(Message::CommandJson(
                    serde_json::to_string(&HarnessCommand::Shutdown).unwrap(),
                )),
            })
            .unwrap();
        wait_for_event(&mut lazy, |event| {
            matches!(event, HarnessEvent::ProcessExited { .. })
        })
        .await;
        let records: serde_json::Value =
            serde_json::from_slice(&fs::read(store.join("acp-chats.json")).unwrap()).unwrap();
        assert_eq!(records[0]["acp"]["unreaped"], false);
        assert!(!checkout.join("launches").exists());
        wait_for_state(&mut link, |event| {
            matches!(event, task_host_event::Message::ChatUnregistered(_))
        })
        .await;
        drop(link_tx);
        assert!(tokio::time::timeout(TIMEOUT, link.message())
            .await
            .unwrap()
            .unwrap()
            .is_none());
        drop(legacy_task_lock);
        let mut client = GitTermAgentClient::new(channel.clone());
        tokio::time::timeout(TIMEOUT, async {
            loop {
                let hello = client
                    .handshake(authenticate(HandshakeRequest::default(), token))
                    .await
                    .unwrap()
                    .into_inner();
                if hello.owns_tasks {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("agent did not take task ownership after the legacy writer released the lock");
    }

    if restart {
        fs::write(checkout.join("spawn-descendant"), "").unwrap();
    }
    let (commands, mut first) = open(channel.clone(), token, start.to_string()).await;
    let opened_before = next(&mut first).await.opened.unwrap();
    let id = opened_before.chat_id.clone();
    wait_for_event(&mut first, |event| {
        matches!(event, HarnessEvent::Ready {
        session_id: Some(session), ..
    } if session == PROVIDER_ID)
    })
    .await;
    drop(first);
    drop(commands);

    let launches = checkout.join("launches");
    assert_agent_launcher(&launches, first_pid).unwrap();
    let (commands, mut stream) = if restart {
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(store.join("acp-chats.json")).unwrap()).unwrap();
        let child_pid = saved[0]["acp"]["child"]["pid"].as_u64().unwrap() as u32;
        assert!(saved[0]["acp"]["child"]["birth"].is_string());
        let descendant: u32 = fs::read_to_string(checkout.join("descendant"))
            .unwrap()
            .parse()
            .unwrap();
        let identity = gitterm_core::worker_process::capture_recoverable_child(descendant).unwrap();
        assert_eq!(unsafe { libc::getpgid(child_pid as i32) }, child_pid as i32);
        assert_eq!(
            unsafe { libc::getpgid(descendant as i32) },
            child_pid as i32
        );
        fs::remove_file(checkout.join("spawn-descendant")).unwrap();
        fs::write(checkout.join("keep-provider-after-eof"), "").unwrap();
        host.kill().await.unwrap();
        // The provider deliberately outlives the fixture agent.
        assert!(gitterm_core::worker_process::capture_recoverable_child(child_pid).is_ok());
        host = launch_host();
        channel = wait_for_host(&mut host, address, token).await;
        assert!(gitterm_core::worker_process::capture_recoverable_child(child_pid).is_err());
        tokio::time::timeout(TIMEOUT, async {
            while gitterm_core::worker_process::capture_recoverable_child(descendant)
                .as_ref()
                .ok()
                == Some(&identity)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ACP recovery must reap the process group");
        connect(
            channel.clone(),
            token,
            id.clone(),
            1,
            opened_before.runtime_generation.clone(),
            String::new(),
        )
        .await
        .unwrap()
    } else {
        open(channel.clone(), token, start.to_string()).await
    };
    let opened = next(&mut stream).await.opened.unwrap();
    assert_eq!(opened.chat_id, id);
    if restart {
        assert_ne!(opened.runtime_generation, opened_before.runtime_generation);
        wait_for_event(&mut stream, |event| {
            matches!(event,
            HarnessEvent::HistoryReplayed { entries } if matches!(entries.as_slice(), [
                TranscriptEntry::UserPrompt(prompt),
                TranscriptEntry::Harness(HarnessEvent::TextDelta(reply)),
                TranscriptEntry::Harness(HarnessEvent::TurnCompleted { .. }),
            ] if prompt == "saved prompt" && reply == "saved reply"))
        })
        .await;
        fs::remove_file(checkout.join("keep-provider-after-eof")).unwrap();
    }
    let send = |command| {
        commands
            .send(ClaudeChatClientMessage {
                message: Some(Message::CommandJson(
                    serde_json::to_string(&command).unwrap(),
                )),
            })
            .unwrap();
    };
    let (_link_commands, mut link) = task_link(channel.clone(), token).await;
    let pause = checkout.join("pause-prompt");
    fs::write(&pause, "").unwrap();
    send(HarnessCommand::SendUserMessage("reply ok".into()));
    tokio::time::timeout(TIMEOUT, async {
        while !checkout.join("prompt-entered").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // A detached pane must not need a chat stream to receive activity.
    drop(stream);
    drop(commands);
    fs::remove_file(pause).unwrap();
    wait_for_state(&mut link, |event| {
        matches!(
            event, task_host_event::Message::ChatState(state)
                if state.session_uid == SESSION && state.acp_awaiting_input == Some(true)
        )
    })
    .await;
    let (commands, mut stream) = connect(channel, token, id.clone(), 0, None, String::new())
        .await
        .unwrap();
    let send = |command| {
        commands
            .send(ClaudeChatClientMessage {
                message: Some(Message::CommandJson(
                    serde_json::to_string(&command).unwrap(),
                )),
            })
            .unwrap();
    };
    let request_id = loop {
        let message = next(&mut stream).await;
        if let Ok(HarnessEvent::RuntimeRequest { request_id, .. }) =
            serde_json::from_str(&message.event_json)
        {
            break request_id;
        }
    };
    send(HarnessCommand::Answer {
        request_id,
        decision: RuntimeDecision::Allow {
            updated_input: None,
            remember: None,
        },
    });
    wait_for_event(&mut stream, |event| {
        matches!(
            event,
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            }
        )
    })
    .await;
    wait_for_state(&mut link, |event| {
        matches!(
            event, task_host_event::Message::ChatState(state)
                if state.session_uid == SESSION && state.acp_awaiting_input == Some(false)
        )
    })
    .await;
    send(HarnessCommand::SendUserMessage(
        "interrupt this turn".into(),
    ));
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::RuntimeRequest { .. })
    })
    .await;
    send(HarnessCommand::Interrupt);
    wait_for_event(&mut stream, |event| {
        matches!(
            event,
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                ..
            }
        )
    })
    .await;
    let roots = gitterm_core::turn_snapshots::SnapshotRoots::new(
        fixture.desktop.join("turn-snapshots"),
        root.path().into(),
    )
    .unwrap();
    use gitterm_core::turn_snapshots;
    let before_close = turn_snapshots::turns(&roots, checkout, PROVIDER_ID)
        .await
        .unwrap();
    assert!(
        !before_close.is_empty(),
        "ACP turns must have snapshots to clean"
    );
    let snapshot = before_close
        .iter()
        .find_map(|turn| turn.start.as_deref().or(turn.end.as_deref()))
        .unwrap();
    turn_snapshots::save(&roots, checkout, "other-saved-acp", 1, "start", snapshot)
        .await
        .unwrap();
    send(HarnessCommand::CloseTab);
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    tokio::time::timeout(TIMEOUT, async {
        while !turn_snapshots::turns(&roots, checkout, PROVIDER_ID)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closing an ACP chat must clean its snapshots");
    assert_eq!(
        turn_snapshots::turns(&roots, checkout, "other-saved-acp")
            .await
            .unwrap()
            .len(),
        1,
    );
    let trace = fs::read_to_string(&launches).unwrap();
    assert_eq!(trace.lines().count(), if restart { 2 } else { 1 });
    assert_eq!(
        trace
            .lines()
            .last()
            .unwrap()
            .split_once(' ')
            .unwrap()
            .1
            .parse::<u32>()
            .unwrap(),
        host.id().unwrap()
    );
    let registry: serde_json::Value =
        serde_json::from_slice(&fs::read(store.join("acp-chats.json")).unwrap()).unwrap();
    assert_eq!(registry[0]["chat_id"], id);
    assert_eq!(registry[0]["start"]["resume"], PROVIDER_ID);
    assert_eq!(registry[0]["acp"]["closed"], true);
    assert_eq!(registry[0]["acp"]["unreaped"], false);

    assert!(Command::new(provider)
        .current_dir(root.path())
        .stdin(Stdio::null())
        .status()
        .await
        .unwrap()
        .success());
    assert_eq!(
        assert_agent_launcher(&root.path().join("launches"), first_pid).unwrap_err(),
        "provider was outside the agent"
    );
    host.kill().await.unwrap();
}

async fn task_link(
    channel: Channel,
    token: &str,
) -> (
    mpsc::UnboundedSender<TaskHostRequest>,
    Streaming<TaskHostEvent>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(TaskHostRequest {
        // An agent-only client: the agent owns the task and browser services.
        message: Some(task_host_request::Message::Hello(TaskHostHello::default())),
    })
    .unwrap();
    let mut client = GitTermAgentClient::new(channel);
    let mut stream = client
        .task_host_link(authenticate(UnboundedReceiverStream::new(rx), token))
        .await
        .unwrap()
        .into_inner();
    wait_for_state(&mut stream, |event| {
        matches!(event, task_host_event::Message::ReplayDone(_))
    })
    .await;
    (tx, stream)
}

async fn wait_for_state(
    stream: &mut Streaming<TaskHostEvent>,
    matches: impl Fn(task_host_event::Message) -> bool,
) {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if stream
                .message()
                .await
                .unwrap()
                .unwrap()
                .message
                .is_some_and(&matches)
            {
                break;
            }
        }
    })
    .await
    .expect("expected task host state was absent");
}

async fn wait_for_host(
    host: &mut tokio::process::Child,
    address: std::net::SocketAddr,
    token: &str,
) -> Channel {
    let channel = Channel::from_shared(format!("http://{address}"))
        .unwrap()
        .connect_lazy();
    let mut client = GitTermAgentClient::new(channel.clone());
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if client
                .handshake(authenticate(HandshakeRequest::default(), token))
                .await
                .is_ok()
            {
                break;
            }
            assert!(host.try_wait().unwrap().is_none(), "fixture agent exited");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture agent did not become ready");
    channel
}

#[tokio::test]
async fn antigravity_starts_once_under_the_agent() {
    run("antigravity", "agy", false).await;
}

type PhoneSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn phone_send(socket: &mut PhoneSocket, frame: Value) {
    socket
        .send(WsMessage::Text(frame.to_string()))
        .await
        .unwrap();
}

async fn phone_frame(socket: &mut PhoneSocket, matches: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        while let Some(frame) = socket.next().await {
            if let WsMessage::Text(text) = frame.unwrap() {
                let value = serde_json::from_str(&text).unwrap();
                if matches(&value) {
                    return value;
                }
            }
        }
        panic!("phone socket closed before the expected frame");
    })
    .await
    .expect("phone frame timed out")
}

async fn phone_chat_list(fixture: &Fixture) -> Value {
    let address = fixture.phone_address;
    let client = hyper::Client::new();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let request = hyper::Request::get(format!("http://{address}/api/chats"))
                .header("authorization", format!("Bearer {}", fixture.phone.token))
                .body(hyper::Body::empty())
                .unwrap();
            match client.request(request).await {
                Ok(response) => {
                    assert_eq!(response.status(), 200);
                    break serde_json::from_slice::<Value>(
                        &hyper::body::to_bytes(response.into_body()).await.unwrap(),
                    )
                    .unwrap();
                }
                Err(error) if error.is_connect() => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("list phone chats: {error}"),
            }
        }
    })
    .await
    .expect("the fixture phone listener did not answer")
}

#[tokio::test]
async fn phone_lists_and_drives_a_detached_agent_acp_chat() {
    phone_drives_acp("antigravity", "agy").await;
}

#[tokio::test]
async fn phone_lists_and_drives_a_detached_codex_chat() {
    phone_drives_acp("codex", "codex-acp").await;
}

async fn phone_drives_acp(agent: &str, program: &str) {
    let fixture = Fixture::new(program);
    let mut host = fixture.launch();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    // Legacy phone import briefly holds the desktop lifetime lock before serving.
    phone_chat_list(&fixture).await;
    let start = fixture.start(agent, SESSION, Some(PROVIDER_ID));
    let (desktop_commands, mut desktop) = open(channel, &fixture.token, start.to_string()).await;
    let chat_id = next(&mut desktop).await.opened.unwrap().chat_id;
    wait_for_event(&mut desktop, |event| {
        matches!(event, HarnessEvent::Ready { .. })
    })
    .await;
    drop(desktop);
    drop(desktop_commands);

    let address = fixture.phone_address;
    let listing = phone_chat_list(&fixture).await;
    let rows = listing["running"].as_array().unwrap();
    assert!(
        rows.iter().any(|row| {
            row["chat_id"] == chat_id
                && row["backend"] == "acp"
                && row["claude_session_id"].is_null()
        }),
        "{listing}"
    );

    let (mut phone, _) = tokio_tungstenite::connect_async(format!("ws://{address}/api/ws"))
        .await
        .unwrap();
    phone_send(
        &mut phone,
        json!({"type": "hello", "token": fixture.phone.token, "chat_id": chat_id}),
    )
    .await;
    phone_frame(&mut phone, |frame| frame["type"] == "opened").await;
    let history = phone_frame(&mut phone, |frame| frame["type"] == "history").await;
    assert!(
        history["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| { event["type"] == "user_prompt" && event["text"] == "saved prompt" }),
        "{history}"
    );

    phone_send(
        &mut phone,
        json!({"type":"send", "id":uuid::Uuid::new_v4().to_string(), "text":"reply ok"}),
    )
    .await;
    let request = phone_frame(&mut phone, |frame| {
        matches!(
            phone_event(frame),
            Some(HarnessEvent::RuntimeRequest { .. })
        )
    })
    .await;
    let Some(HarnessEvent::RuntimeRequest { request_id, .. }) = phone_event(&request) else {
        unreachable!();
    };
    let decision = RuntimeDecision::Allow {
        updated_input: None,
        remember: None,
    };
    phone_send(
        &mut phone,
        json!({"type":"answer", "request_id":request_id, "decision":decision}),
    )
    .await;
    phone_frame(&mut phone, |frame| {
        matches!(
            phone_event(frame),
            Some(HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                ..
            })
        )
    })
    .await;

    phone_send(
        &mut phone,
        json!({"type":"send", "id":uuid::Uuid::new_v4().to_string(), "text":"interrupt this turn"}),
    )
    .await;
    phone_frame(&mut phone, |frame| {
        matches!(
            phone_event(frame),
            Some(HarnessEvent::RuntimeRequest { .. })
        )
    })
    .await;
    phone_send(&mut phone, json!({"type":"interrupt"})).await;
    phone_frame(&mut phone, |frame| {
        matches!(
            phone_event(frame),
            Some(HarnessEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                ..
            })
        )
    })
    .await;
    assert_agent_launcher(&fixture.checkout.join("launches"), host.id().unwrap()).unwrap();
    host.kill().await.unwrap();
}

fn phone_event(frame: &Value) -> Option<HarnessEvent> {
    serde_json::from_value(frame["event"]["event"].clone()).ok()
}

#[tokio::test]
async fn opencode_recovers_from_agent_kill_and_reopens_the_same_session() {
    run("opencode", "opencode", true).await;
}

async fn expect_saved_history(stream: &mut Streaming<ClaudeChatServerMessage>) {
    wait_for_event(stream, |event| {
        matches!(event,
            HarnessEvent::HistoryReplayed { entries } if matches!(entries.as_slice(), [
                TranscriptEntry::UserPrompt(prompt),
                TranscriptEntry::Harness(HarnessEvent::TextDelta(reply)),
                TranscriptEntry::Harness(HarnessEvent::TurnCompleted { .. }),
            ] if prompt == "saved prompt" && reply == "saved reply")
        )
    })
    .await;
}

#[tokio::test]
async fn adopts_a_legacy_session_when_iced_is_gone() {
    use gitterm_core::state_lock::{StateLock, TASK_LOCK_FILE};
    let fixture = Fixture::new("agy");
    // The running agent may hold the task lock. Only the Iced lifetime lock
    // and actual Iced processes can fence a legacy ACP user session.
    let _tasks = StateLock::acquire_named(&fixture.desktop, TASK_LOCK_FILE).unwrap();
    let mut host = fixture.launch();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    // Legacy phone import briefly holds the desktop lifetime lock before serving.
    phone_chat_list(&fixture).await;
    let start = fixture.start("antigravity", SESSION, Some(PROVIDER_ID));
    let (commands, mut stream) = open(channel, &fixture.token, start.to_string()).await;
    assert_eq!(
        next(&mut stream).await.opened.unwrap().chat_id,
        format!("acp-{SESSION}")
    );
    expect_saved_history(&mut stream).await;
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::Ready { .. })
    })
    .await;
    let row = &fixture.records()[0];
    assert_eq!(row["start"]["resume"], PROVIDER_ID);
    assert_eq!(row["confirmed"], true);
    assert_agent_launcher(&fixture.checkout.join("launches"), host.id().unwrap()).unwrap();
    send_command(&commands, HarnessCommand::Shutdown);
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    host.kill().await.unwrap();
}

#[tokio::test]
async fn busy_iced_gets_agent_history_with_no_write_commands_or_registration() {
    use gitterm_core::state_lock::StateLock;
    let fixture = Fixture::new("opencode");
    let iced = StateLock::acquire(&fixture.desktop).unwrap();
    let mut host = fixture.launch();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    let start = fixture.start("opencode", SESSION, Some(PROVIDER_ID));
    let (commands, mut stream) = open(channel.clone(), &fixture.token, start.to_string()).await;
    let opened = next(&mut stream).await.opened.unwrap();
    assert!(opened.chat_id.is_empty());
    assert_eq!(
        opened.read_only_reason.as_deref(),
        Some("Close the old GitTerm (Iced) to continue this chat here")
    );
    send_command(
        &commands,
        HarnessCommand::SendUserMessage("must not reach provider".into()),
    );
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ReadOnly { reason }
        if reason == "Close the old GitTerm (Iced) to continue this chat here")
    })
    .await;
    expect_saved_history(&mut stream).await;
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ProcessExited { code: Some(0) })
    })
    .await;
    assert!(!fixture.store.join("acp-chats.json").exists());
    assert_agent_launcher(&fixture.checkout.join("launches"), host.id().unwrap()).unwrap();
    assert_eq!(
        fs::read_to_string(fixture.checkout.join("methods")).unwrap(),
        "initialize\nsession/load\n"
    );
    drop(iced);
    // Legacy phone import briefly holds the desktop lifetime lock before serving.
    phone_chat_list(&fixture).await;
    let (commands, mut resumed) = open(channel, &fixture.token, start.to_string()).await;
    assert_eq!(
        next(&mut resumed).await.opened.unwrap().chat_id,
        format!("acp-{SESSION}")
    );
    wait_for_event(&mut resumed, |event| {
        matches!(event, HarnessEvent::Ready { .. })
    })
    .await;
    send_command(&commands, HarnessCommand::Shutdown);
    wait_for_event(&mut resumed, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    host.kill().await.unwrap();
}

#[tokio::test]
async fn a_new_uid_waits_for_the_closed_provider_before_reopening() {
    use gitterm_core::{remote::protocol::v6::StopAcpChatRequest, state_lock::StateLock};
    let fixture = Fixture::new("opencode");
    let _iced = StateLock::acquire(&fixture.desktop).unwrap();
    let hold = fixture.checkout.join("keep-provider-after-eof");
    fs::write(&hold, "").unwrap();
    let mut host = fixture.launch();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    let (_commands, mut original) = open(
        channel.clone(),
        &fixture.token,
        fixture.start("opencode", SESSION, None).to_string(),
    )
    .await;
    wait_for_event(&mut original, |event| {
        matches!(event, HarnessEvent::Ready { .. })
    })
    .await;
    GitTermAgentClient::new(channel.clone())
        .stop_acp_chat(authenticate(
            StopAcpChatRequest {
                session_uid: SESSION.into(),
                close_tab: true,
            },
            &fixture.token,
        ))
        .await
        .unwrap();
    let row = &fixture.records()[0]["acp"];
    assert_eq!(row["closed"], true);
    assert_eq!(row["unreaped"], true);

    let fresh = uuid::Uuid::new_v4().to_string();
    let reopened = fixture.start("opencode", &fresh, Some(PROVIDER_ID));
    let pending = open(channel.clone(), &fixture.token, reopened.to_string());
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut pending)
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(fixture.checkout.join("launches"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    fs::remove_file(hold).unwrap();
    let (commands, mut stream) = pending.await;
    assert_eq!(
        next(&mut stream).await.opened.unwrap().chat_id,
        format!("acp-{fresh}")
    );
    expect_saved_history(&mut stream).await;
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::Ready { .. })
    })
    .await;
    let old = connect(
        channel,
        &fixture.token,
        String::new(),
        0,
        None,
        fixture
            .start("opencode", SESSION, Some(PROVIDER_ID))
            .to_string(),
    )
    .await
    .expect_err("the replaced session UID must stay closed");
    assert_eq!(old.code(), tonic::Code::NotFound);
    send_command(&commands, HarnessCommand::Shutdown);
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    host.kill().await.unwrap();
}

fn send_command(
    commands: &mpsc::UnboundedSender<ClaudeChatClientMessage>,
    command: HarnessCommand,
) {
    commands
        .send(ClaudeChatClientMessage {
            message: Some(Message::CommandJson(
                serde_json::to_string(&command).unwrap(),
            )),
        })
        .unwrap();
}

#[tokio::test]
async fn an_observed_exit_before_ready_can_retry_a_fresh_session() {
    let fixture = Fixture::new("opencode");
    let exit = fixture.checkout.join("exit-before-ready");
    fs::write(&exit, "").unwrap();
    let mut host = fixture.launch();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    let start = fixture.start("opencode", SESSION, None).to_string();
    let (_commands, mut original) = open(channel.clone(), &fixture.token, start.clone()).await;
    wait_for_event(&mut original, |event| {
        assert!(!matches!(event, HarnessEvent::Ready { .. }));
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    let record = &fixture.records()[0];
    assert_eq!(record["confirmed"], false);
    assert!(record["start"]["resume"].is_null());
    assert_eq!(record["acp"]["unresolved"], false);

    fs::remove_file(exit).unwrap();
    let (commands, mut retried) = open(channel, &fixture.token, start).await;
    wait_for_event(&mut retried, |event| {
        matches!(event, HarnessEvent::Ready { .. })
    })
    .await;
    assert_eq!(
        fs::read_to_string(fixture.checkout.join("methods")).unwrap(),
        "initialize\nsession/new\ninitialize\nsession/new\n"
    );
    send_command(&commands, HarnessCommand::Shutdown);
    wait_for_event(&mut retried, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    host.kill().await.unwrap();
}

#[tokio::test]
async fn a_crash_after_spawn_but_before_identity_confirmation_cannot_start_a_new_session() {
    let fixture = Fixture::new("opencode");
    fs::write(fixture.checkout.join("pause-new-session"), "").unwrap();
    let mut host = fixture.launch();
    let original_pid = host.id().unwrap();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    let start = fixture.start("opencode", SESSION, None);
    let (_commands, mut stream) = open(channel, &fixture.token, start.to_string()).await;
    assert!(next(&mut stream).await.opened.is_some());
    tokio::time::timeout(TIMEOUT, async {
        while !fixture.checkout.join("new-session-entered").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.records()[0]["confirmed"], false);
    assert!(fixture.records()[0]["acp"]["child"]["pid"].is_u64());
    host.kill().await.unwrap();
    host = fixture.launch();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    let error = connect(
        channel,
        &fixture.token,
        String::new(),
        0,
        None,
        start.to_string(),
    )
    .await
    .expect_err("an unconfirmed session must require resolution");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        "This chat did not finish starting. Close it and start a new one"
    );
    assert_eq!(fixture.records()[0]["acp"]["unresolved"], true);
    assert_agent_launcher(&fixture.checkout.join("launches"), original_pid).unwrap();
    host.kill().await.unwrap();
}

#[cfg(target_os = "macos")]
const LIFETIME_LOCK_FIXTURE: &str = "GITTERM_TEST_ACP_LOCK_ROOT";

#[cfg(target_os = "macos")]
#[test]
fn gpui_lifetime_lock_fixture() {
    let Some(root) = std::env::var_os(LIFETIME_LOCK_FIXTURE) else {
        return;
    };
    let root = Path::new(&root);
    let _lease = gitterm_core::state_lock::StateLock::acquire(root).unwrap();
    fs::write(root.join("gpui-locked"), "").unwrap();
    std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn gpui_lifetime_lock_does_not_fence_legacy_acp_adoption() {
    let fixture = Fixture::new("agy");
    let gpui = fixture.root.path().join("gitterm-gpui");
    fs::hard_link(std::env::current_exe().unwrap(), &gpui).unwrap();
    let mut desktop = Command::new(gpui)
        .args(["--exact", "gpui_lifetime_lock_fixture"])
        .env_clear()
        .env(LIFETIME_LOCK_FIXTURE, &fixture.desktop)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(TIMEOUT, async {
        while !fixture.desktop.join("gpui-locked").exists() {
            assert!(desktop.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(gitterm_core::state_lock::StateLock::try_acquire(
        &fixture.desktop,
        gitterm_core::state_lock::LOCK_FILE,
    )
    .unwrap()
    .is_none());
    let mut host = fixture.launch();
    let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
    let start = fixture.start("antigravity", SESSION, Some(PROVIDER_ID));
    let (commands, mut stream) = open(channel, &fixture.token, start.to_string()).await;
    assert_eq!(
        next(&mut stream).await.opened.unwrap().chat_id,
        format!("acp-{SESSION}")
    );
    expect_saved_history(&mut stream).await;
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::Ready { .. })
    })
    .await;
    send_command(&commands, HarnessCommand::Shutdown);
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    host.kill().await.unwrap();
    drop(desktop.stdin.take());
    assert!(desktop.wait().await.unwrap().success());
}
