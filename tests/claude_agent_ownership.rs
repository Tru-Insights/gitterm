#![cfg(unix)]

use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent},
    remote::protocol::v6::{
        claude_chat_client_message::Message, git_term_agent_client::GitTermAgentClient,
        ClaudeChatAttach, ClaudeChatClientMessage, ClaudeChatOpened, ClaudeChatServerMessage,
        HandshakeRequest,
    },
};
use serde_json::json;
use std::{
    fs, net::TcpListener, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};
use tokio::{process::Command, sync::mpsc};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::{transport::Channel, Request, Streaming};

const WORKSPACE: &str = "10000000-0000-4000-8000-000000000001";
const SESSION: &str = "10000000-0000-4000-8000-000000000002";

fn authenticate<T>(body: T, token: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

async fn open(
    client: &mut GitTermAgentClient<Channel>,
    token: &str,
    cwd: &Path,
) -> (
    ClaudeChatOpened,
    mpsc::UnboundedSender<ClaudeChatClientMessage>,
    Streaming<ClaudeChatServerMessage>,
) {
    let (send, receive) = mpsc::unbounded_channel();
    send.send(ClaudeChatClientMessage {
        message: Some(Message::Attach(ClaudeChatAttach {
            chat_id: String::new(),
            after_seq: None,
            start_json: json!({
                "workspace_uid": WORKSPACE,
                "session_uid": SESSION,
                "workspace": "Fixture",
                "cwd": cwd,
                "permission_mode": "default",
                "chrome": false,
                "persist": true,
                "gitterm_tools": true,
            })
            .to_string(),
        })),
    })
    .unwrap();
    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        client.claude_chat(authenticate(UnboundedReceiverStream::new(receive), token)),
    )
    .await
    .unwrap()
    .unwrap()
    .into_inner();
    let opened = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .opened
        .unwrap();
    (opened, send, stream)
}

fn verify_launcher(trace: &str, agent_pid: u32) -> Result<(), String> {
    let launches: Vec<_> = trace.lines().collect();
    if launches.len() != 1 {
        return Err(format!(
            "expected one provider launch, observed {launches:?}"
        ));
    }
    let (pid, parent) = launches[0]
        .split_once(' ')
        .ok_or_else(|| "missing provider PID and parent PID".to_owned())?;
    if pid.parse::<u32>().is_err() || parent.parse() != Ok(agent_pid) {
        return Err(format!(
            "agent {agent_pid} did not launch the provider: {}",
            launches[0]
        ));
    }
    Ok(())
}

#[tokio::test]
async fn durable_open_launches_once_under_serve_and_rejects_the_test_parent() {
    let root = tempfile::tempdir().unwrap();
    let checkout = root.path().join("checkout");
    let desktop = root.path().join("desktop");
    let store = root.path().join("agent");
    fs::create_dir(&checkout).unwrap();
    fs::create_dir(&desktop).unwrap();
    fs::create_dir(&store).unwrap();
    fs::write(
        desktop.join("workspaces.json"),
        json!({"active_workspace":0,"workspaces":[{
            "name": "Fixture", "abbrev": "FX", "color": "blue", "tabs": [],
            "dir": checkout, "workspace_uid": WORKSPACE, "run_chats_in_agent": true,
            "guidelines_off": true,
        }]})
        .to_string(),
    )
    .unwrap();
    let provider = root.path().join("claude");
    fs::write(
        &provider,
        "#!/bin/sh\nprintf '%s %s\\n' \"$$\" \"$PPID\" >> \"$CLAUDE_FIXTURE_TRACE\"\nwhile IFS= read -r line; do :; done\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    let token_file = store.join("token");
    fs::write(&token_file, &token).unwrap();
    fs::set_permissions(token_file, fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let trace = root.path().join("agent-launch.log");
    let mut agent = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
        .args([
            "serve",
            "--addr",
            &address.to_string(),
            "--phone-addr",
            "off",
        ])
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", root.path())
        .env("TMPDIR", root.path())
        .env("GITTERM_V6_CONFIG_DIR", desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &store)
        .env("CLAUDE_CONFIG_DIR", root.path().join("provider"))
        .env("CLAUDE_FIXTURE_TRACE", &trace)
        .current_dir(root.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let agent_pid = agent.id().unwrap();
    let channel = Channel::from_shared(format!("http://{address}"))
        .unwrap()
        .connect_lazy();
    let mut client = GitTermAgentClient::new(channel);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if client
                .handshake(authenticate(HandshakeRequest::default(), &token))
                .await
                .is_ok()
            {
                break;
            }
            assert!(agent.try_wait().unwrap().is_none(), "fixture agent exited");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture agent did not become ready");

    let (first, first_commands, first_stream) = open(&mut client, &token, &checkout).await;
    let reservation: serde_json::Value =
        serde_json::from_slice(&fs::read(store.join("chats.json")).unwrap()).unwrap();
    assert_eq!(reservation[0]["chat_id"], first.chat_id);
    assert_eq!(reservation[0]["start"]["session_uid"], SESSION);
    assert_eq!(reservation[0]["confirmed"], false);
    drop((first_commands, first_stream));

    let (retry, commands, mut stream) = open(&mut client, &token, &checkout).await;
    assert_eq!(retry.chat_id, first.chat_id);
    assert!(retry.attached);
    let launches = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(launches) = fs::read_to_string(&trace) {
                if !launches.is_empty() {
                    break launches;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fake provider did not launch");
    verify_launcher(&launches, agent_pid).unwrap();

    // The same executable invoked directly must fail the ancestry check.
    let direct = root.path().join("direct-launch.log");
    assert!(Command::new(&provider)
        .env_clear()
        .env("CLAUDE_FIXTURE_TRACE", &direct)
        .stdin(Stdio::null())
        .status()
        .await
        .unwrap()
        .success());
    let direct = fs::read_to_string(direct).unwrap();
    assert!(verify_launcher(&direct, agent_pid).is_err());
    verify_launcher(&direct, std::process::id()).unwrap();

    commands
        .send(ClaudeChatClientMessage {
            message: Some(Message::CommandJson(
                serde_json::to_string(&HarnessCommand::CloseTab).unwrap(),
            )),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(message) = stream.message().await.unwrap() {
            if matches!(
                serde_json::from_str(&message.event_json),
                Ok(HarnessEvent::ProcessExited { .. })
            ) {
                return;
            }
        }
        panic!("stream closed before the agent reported the provider exit");
    })
    .await
    .expect("the agent did not reap the fake provider");
    assert!(store.join("closed-chats.json").is_file());
    verify_launcher(&fs::read_to_string(&trace).unwrap(), agent_pid).unwrap();
    agent.kill().await.unwrap();
}
