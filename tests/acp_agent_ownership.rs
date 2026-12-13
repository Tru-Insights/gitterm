#![cfg(unix)]

use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent, RuntimeDecision, TurnStatus},
    harness::transcript::TranscriptEntry,
    remote::protocol::v6::{
        claude_chat_client_message::Message, git_term_agent_client::GitTermAgentClient,
        task_host_event, task_host_request, ClaudeChatAttach, ClaudeChatClientMessage,
        ClaudeChatServerMessage, HandshakeRequest, TaskHostEvent, TaskHostHello, TaskHostRequest,
    },
};
use serde_json::json;
use std::{
    fs, net::TcpListener, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};
use tokio::{process::Command, sync::mpsc};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::{client::Grpc, codec::ProstCodec, transport::Channel, Request, Streaming};

const WORKSPACE: &str = "10000000-0000-4000-8000-000000000001";
const SESSION: &str = "10000000-0000-4000-8000-000000000002";
const PROVIDER_ID: &str = "fixture-acp-session";
const TIMEOUT: Duration = Duration::from_secs(10);

fn authenticate<T>(body: T, token: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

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

async fn run(agent: &str, program: &str, restart: bool) {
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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);

    let launch_host = || {
        Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
            .args([
                "serve",
                "--addr",
                &address.to_string(),
                "--phone-addr",
                "off",
            ])
            .env_clear()
            .env("HOME", root.path())
            .env("PATH", format!("{}:/usr/bin:/bin", root.path().display()))
            .env("TMPDIR", root.path())
            .env("GITTERM_V6_CONFIG_DIR", &desktop)
            .env("GITTERM_V6_AGENT_CONFIG_DIR", &store)
            .current_dir(root.path())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut host = launch_host();
    let first_pid = host.id().unwrap();
    let mut channel = wait_for_host(&mut host, address, &token).await;

    let start = json!({
        "workspace_uid": WORKSPACE, "session_uid": SESSION, "cwd": checkout,
        "resume": null, "config": {"backend":"acp", "agent":agent, "model":""},
    });
    if !restart {
        let mut legacy = start.clone();
        legacy["resume"] = json!(PROVIDER_ID);
        let refusal = connect(
            channel.clone(),
            &token,
            String::new(),
            0,
            None,
            legacy.to_string(),
        )
        .await
        .err()
        .expect("unfenced saved session must be refused");
        assert_eq!(refusal.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            refusal.message(),
            "This chat may be open in an older GitTerm; quit it, then reopen"
        );
        assert!(!checkout.join("launches").exists());

        let (link_tx, mut link) = task_link(channel.clone(), &token).await;
        let (commands, mut lazy) = open(channel.clone(), &token, start.to_string()).await;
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
    }

    let (commands, mut first) = open(channel.clone(), &token, start.to_string()).await;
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
        fs::write(checkout.join("keep-provider-after-eof"), "").unwrap();
        host.kill().await.unwrap();
        // The provider deliberately outlives the fixture agent.
        assert!(gitterm_core::worker_process::capture_recoverable_child(child_pid).is_ok());
        host = launch_host();
        channel = wait_for_host(&mut host, address, &token).await;
        assert!(gitterm_core::worker_process::capture_recoverable_child(child_pid).is_err());
        connect(
            channel.clone(),
            &token,
            id.clone(),
            1,
            opened_before.runtime_generation.clone(),
            String::new(),
        )
        .await
        .unwrap()
    } else {
        open(channel.clone(), &token, start.to_string()).await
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
    let (_link_commands, mut link) = task_link(channel.clone(), &token).await;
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
    let (commands, mut stream) = connect(channel, &token, id.clone(), 0, None, String::new())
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
    send(HarnessCommand::CloseTab);
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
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

    assert!(Command::new(&provider)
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
        message: Some(task_host_request::Message::Hello(TaskHostHello {
            task_mcp_url: "http://127.0.0.1:1/mcp".into(),
            task_mcp_token: "fixture".into(),
            browser_mcp_url: "http://127.0.0.1:2/mcp".into(),
            browser_mcp_token: "fixture".into(),
            ..Default::default()
        })),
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

#[tokio::test]
async fn opencode_recovers_from_agent_kill_and_reopens_the_same_session() {
    run("opencode", "opencode", true).await;
}
