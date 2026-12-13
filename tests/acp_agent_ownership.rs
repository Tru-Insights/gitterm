#![cfg(unix)]

use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent, RuntimeDecision, TurnStatus},
    harness::transcript::TranscriptEntry,
    remote::protocol::v6::{
        claude_chat_client_message::Message, git_term_agent_client::GitTermAgentClient,
        ClaudeChatAttach, ClaudeChatClientMessage, ClaudeChatServerMessage, HandshakeRequest,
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

async fn open(
    channel: Channel,
    token: &str,
    start_json: String,
) -> (
    mpsc::UnboundedSender<ClaudeChatClientMessage>,
    Streaming<ClaudeChatServerMessage>,
) {
    let (commands, receive) = mpsc::unbounded_channel();
    commands
        .send(ClaudeChatClientMessage {
            message: Some(Message::Attach(ClaudeChatAttach {
                chat_id: String::new(),
                after_seq: Some(0),
                start_json,
            })),
        })
        .unwrap();
    // Use the wire path so this regression test builds against the pre-cutover agent.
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
    .expect("open timed out")
    .expect("open ACP through the agent");
    (commands, response.into_inner())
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

async fn run(agent: &str, program: &str, resume: Option<&str>) {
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

    let mut host = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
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
        .unwrap();
    let host_pid = host.id().unwrap();
    let channel = Channel::from_shared(format!("http://{address}"))
        .unwrap()
        .connect_lazy();
    let mut client = GitTermAgentClient::new(channel.clone());
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if client
                .handshake(authenticate(HandshakeRequest::default(), &token))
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

    let start = json!({
        "workspace_uid": WORKSPACE, "session_uid": SESSION, "cwd": checkout,
        "resume": resume, "config": {"backend":"acp", "agent":agent, "model":""},
    });
    let (commands, mut first) = open(channel.clone(), &token, start.to_string()).await;
    let id = next(&mut first).await.opened.unwrap().chat_id;
    if resume.is_some() {
        wait_for_event(&mut first, |event| {
            matches!(event,
            HarnessEvent::HistoryReplayed { entries } if matches!(entries.as_slice(), [
            TranscriptEntry::UserPrompt(prompt),
            TranscriptEntry::Harness(HarnessEvent::TextDelta(reply)),
            TranscriptEntry::Harness(HarnessEvent::TurnCompleted { .. }),
        ] if prompt == "saved prompt" && reply == "saved reply"))
        })
        .await;
    }
    wait_for_event(&mut first, |event| {
        matches!(event, HarnessEvent::Ready {
        session_id: Some(session), ..
    } if session == PROVIDER_ID)
    })
    .await;
    drop(first);
    drop(commands);

    let mut retry = start;
    retry["resume"] = serde_json::Value::Null;
    let (commands, mut stream) = open(channel, &token, retry.to_string()).await;
    let opened = next(&mut stream).await.opened.unwrap();
    assert_eq!(opened.chat_id, id);
    let send = |command| {
        commands
            .send(ClaudeChatClientMessage {
                message: Some(Message::CommandJson(
                    serde_json::to_string(&command).unwrap(),
                )),
            })
            .unwrap();
    };
    send(HarnessCommand::SendUserMessage("reply ok".into()));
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
    assert_agent_launcher(&checkout.join("launches"), host_pid).unwrap();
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
        assert_agent_launcher(&root.path().join("launches"), host_pid).unwrap_err(),
        "provider was outside the agent"
    );
    host.kill().await.unwrap();
}

#[tokio::test]
async fn antigravity_starts_once_under_the_agent() {
    run("antigravity", "agy", None).await;
}

#[tokio::test]
async fn opencode_loads_once_under_the_agent() {
    run("opencode", "opencode", Some(PROVIDER_ID)).await;
}
