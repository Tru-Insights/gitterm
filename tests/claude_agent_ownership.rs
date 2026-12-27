#![cfg(unix)]

use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent},
    chat_facts::{self, ChatFacts, CheckoutTouch},
    chats::ChatBackend,
    remote::protocol::v6::{
        claude_chat_client_message::Message, git_term_agent_client::GitTermAgentClient,
        ClaudeChatAttach, ClaudeChatClientMessage, ClaudeChatOpened, ClaudeChatServerMessage,
        HandshakeRequest,
    },
    turn_snapshots::{self, SnapshotRoots},
};
use serde_json::json;
use std::{
    fs, net::TcpListener, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};
use tokio::{process::Command, sync::mpsc};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::{transport::Channel, Request, Streaming};

#[cfg(not(target_os = "macos"))]
const WORKSPACE: &str = "10000000-0000-4000-8000-000000000001";
const SESSION: &str = "10000000-0000-4000-8000-000000000002";

fn authenticate<T>(body: T, token: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    gitterm_core::remote::client::local_owner_headers(&mut request);
    request.metadata_mut().insert(
        gitterm_core::remote::catalog::REQUEST_CAPABILITY,
        gitterm_core::remote::catalog::CAPABILITY.parse().unwrap(),
    );
    request
}

async fn open(
    client: &mut GitTermAgentClient<Channel>,
    token: &str,
    workspace: &str,
    cwd: &Path,
) -> (
    ClaudeChatOpened,
    mpsc::UnboundedSender<ClaudeChatClientMessage>,
    Streaming<ClaudeChatServerMessage>,
) {
    attach(
        client,
        token,
        ClaudeChatAttach {
            start_json: json!({
                "workspace_uid": workspace,
                "session_uid": SESSION,
                "workspace": "Fixture",
                "cwd": cwd,
                "permission_mode": "default",
                "chrome": false,
                "persist": true,
                "gitterm_tools": true,
            })
            .to_string(),
            ..Default::default()
        },
    )
    .await
}

async fn attach(
    client: &mut GitTermAgentClient<Channel>,
    token: &str,
    attach: ClaudeChatAttach,
) -> (
    ClaudeChatOpened,
    mpsc::UnboundedSender<ClaudeChatClientMessage>,
    Streaming<ClaudeChatServerMessage>,
) {
    let (send, receive) = mpsc::unbounded_channel();
    send.send(ClaudeChatClientMessage {
        message: Some(Message::Attach(attach)),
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

#[cfg(target_os = "macos")]
fn activate_empty_catalog(root: &Path, desktop: &Path, store: &Path) {
    use gitterm::agentd::workspace_catalog::import::{activate, ImportPaths};

    // The source does not exist yet, so the test cannot drain any desktop
    // process from the system inventory.
    assert!(!desktop.exists());
    activate(
        &ImportPaths {
            source: desktop.to_owned(),
            agent: store.to_owned(),
            legacy_live_record: root.join("live-activation.json"),
            backups: root.join("backups"),
        },
        &Default::default(),
        |_, _, _, _| std::ops::ControlFlow::Continue(()),
    )
    .unwrap();
}

#[cfg(target_os = "macos")]
async fn create_fixture_workspace(
    channel: Channel,
    store: &Path,
    checkout: &Path,
    granted: &Path,
) -> String {
    use gitterm_core::remote::{
        catalog::{Mutation, OWNER_TOKEN_FILE},
        protocol::v6::{
            workspace_catalog_client::WorkspaceCatalogClient, CatalogMutationRequest,
            CatalogSnapshotRequest,
        },
    };

    let owner = fs::read_to_string(store.join(OWNER_TOKEN_FILE)).unwrap();
    let mut catalog = WorkspaceCatalogClient::new(channel);
    let snapshot = catalog
        .snapshot(authenticate(
            CatalogSnapshotRequest::default(),
            owner.trim(),
        ))
        .await
        .unwrap()
        .into_inner();
    let request = |revision, operation| {
        authenticate(
            CatalogMutationRequest {
                catalog_id: snapshot.catalog_id.clone(),
                revision,
                intent_id: uuid::Uuid::new_v4().to_string(),
                operation_json: serde_json::to_vec(&operation).unwrap(),
            },
            owner.trim(),
        )
    };
    let created = catalog
        .mutate(request(
            snapshot.revision,
            Mutation::OpenFolder {
                directory: checkout.to_str().unwrap().to_owned(),
                name: Some("Fixture".into()),
                initial_tab: None,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    catalog
        .mutate(request(
            created.revision,
            Mutation::PatchWorkspace {
                workspace_uid: created.workspace_uid.clone(),
                fields: json!({"repos": [granted], "guidelines_off": true})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        ))
        .await
        .unwrap();
    created.workspace_uid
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

async fn wait_for_event(
    stream: &mut Streaming<ClaudeChatServerMessage>,
    matches: impl Fn(HarnessEvent) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(message) = stream.message().await.unwrap() {
            if serde_json::from_str(&message.event_json).is_ok_and(&matches) {
                return;
            }
        }
        panic!("stream closed before the expected provider event");
    })
    .await
    .expect("agent did not relay the expected event");
}

fn init_repo(dir: &Path) {
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    fs::create_dir(dir).unwrap();
    git(&["init", "-q"]);
    fs::write(dir.join("file.txt"), "before").unwrap();
    git(&["add", "file.txt"]);
    git(&["commit", "-qm", "snapshot fixture"]);
}

#[tokio::test]
async fn durable_open_launches_once_under_serve_and_rejects_the_test_parent() {
    let root = tempfile::tempdir().unwrap();
    let sandbox = root.path().canonicalize().unwrap();
    let checkout = sandbox.join("checkout");
    let desktop = sandbox.join("desktop");
    let store = sandbox.join("agent");
    let granted = sandbox.join("granted");
    let unrelated = sandbox.join("unrelated");
    for repo in [&checkout, &granted, &unrelated] {
        init_repo(repo);
    }
    fs::create_dir(&store).unwrap();
    #[cfg(target_os = "macos")]
    activate_empty_catalog(&sandbox, &desktop, &store);
    fs::create_dir(&desktop).unwrap();
    #[cfg(not(target_os = "macos"))]
    fs::write(
        desktop.join("workspaces.json"),
        json!({"active_workspace":0,"workspaces":[{
            "name": "Fixture", "abbrev": "FX", "color": "blue", "tabs": [],
            "dir": checkout, "workspace_uid": WORKSPACE, "run_chats_in_agent": true,
            "guidelines_off": true, "repos": [granted],
        }]})
        .to_string(),
    )
    .unwrap();
    let provider = root.path().join("claude");
    let peer = root.path().join("provider_fixture.py");
    fs::write(
        &peer,
        include_str!("../gpui/crates/shell/src/chat/background_fake.py"),
    )
    .unwrap();
    fs::write(
        &provider,
        "#!/bin/sh\nprintf '%s %s\\n' \"$$\" \"$PPID\" >> \"$CLAUDE_FIXTURE_TRACE\"\nexec /usr/bin/python3 \"$CLAUDE_FIXTURE_PEER\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let facts_dir = chat_facts::facts_dir(&desktop);
    fs::create_dir(&facts_dir).unwrap();
    let provider_id = "placeholder-turn-chat";
    let facts_path = chat_facts::facts_path(&facts_dir, ChatBackend::Claude, provider_id).unwrap();
    let facts = ChatFacts {
        checkouts: [&granted, &unrelated]
            .into_iter()
            .map(|repo| {
                let canonical = repo.canonicalize().unwrap();
                CheckoutTouch {
                    extra: Default::default(),
                    repo: canonical.clone(),
                    dir: canonical,
                    branch: None,
                    edits: 1,
                    last: "2000-01-01T00:00:00Z".into(),
                }
            })
            .collect(),
        ..Default::default()
    };
    fs::write(facts_path, serde_json::to_vec(&facts).unwrap()).unwrap();
    let roots = SnapshotRoots::new(desktop.join("turn-snapshots"), root.path().into()).unwrap();
    let other_id = "another-saved-conversation";
    let original = turn_snapshots::snapshot(&roots, &checkout)
        .await
        .unwrap()
        .unwrap();
    turn_snapshots::save(&roots, &checkout, other_id, 1, "start", &original)
        .await
        .unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    let token_file = store.join("token");
    fs::write(&token_file, &token).unwrap();
    fs::set_permissions(token_file, fs::Permissions::from_mode(0o600)).unwrap();
    let loopback = || TcpListener::bind("127.0.0.1:0").unwrap();
    let listener = loopback();
    let task_mcp = loopback();
    let browser_mcp = loopback();
    let address = listener.local_addr().unwrap();
    fs::write(
        store.join("config.json"),
        json!({
            "task_mcp_bind_addr": task_mcp.local_addr().unwrap().to_string(),
            "browser_mcp_bind_addr": browser_mcp.local_addr().unwrap().to_string(),
        })
        .to_string(),
    )
    .unwrap();
    drop((listener, task_mcp, browser_mcp));
    let trace = root.path().join("agent-launch.log");
    let mut agent = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
        .args(["serve", "--addr", &address.to_string()])
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", format!("{}:/usr/bin:/bin", root.path().display()))
        .env("TMPDIR", root.path())
        .env("GITTERM_V6_CONFIG_DIR", &desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &store)
        .env("CLAUDE_CONFIG_DIR", root.path().join("provider"))
        .env("CLAUDE_FIXTURE_TRACE", &trace)
        .env("CLAUDE_FIXTURE_PEER", &peer)
        .current_dir(root.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let agent_pid = agent.id().unwrap();
    let channel = Channel::from_shared(format!("http://{address}"))
        .unwrap()
        .connect_lazy();
    let mut client = GitTermAgentClient::new(channel.clone());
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

    #[cfg(target_os = "macos")]
    let workspace = create_fixture_workspace(channel, &store, &checkout, &granted).await;
    #[cfg(not(target_os = "macos"))]
    let workspace = WORKSPACE.to_owned();
    let (first, first_commands, first_stream) =
        open(&mut client, &token, &workspace, &checkout).await;
    let reservation: serde_json::Value =
        serde_json::from_slice(&fs::read(store.join("chats.json")).unwrap()).unwrap();
    assert_eq!(reservation[0]["chat_id"], first.chat_id);
    assert_eq!(reservation[0]["start"]["session_uid"], SESSION);
    assert_eq!(reservation[0]["confirmed"], false);
    drop((first_commands, first_stream));

    let (retry, commands, mut stream) = open(&mut client, &token, &workspace, &checkout).await;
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
        .env("CLAUDE_FIXTURE_PEER", &peer)
        .current_dir(root.path())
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
                serde_json::to_string(&HarnessCommand::SendUserMessage("snapshot turn".into()))
                    .unwrap(),
            )),
        })
        .unwrap();
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::TurnCompleted { .. })
    })
    .await;
    let turns = turn_snapshots::turns(&roots, &checkout, provider_id)
        .await
        .unwrap();
    assert_eq!(turns.len(), 1, "one turn must be captured by the agent");
    assert_eq!(
        turn_snapshots::turns(&roots, &granted, provider_id)
            .await
            .unwrap()
            .len(),
        1,
        "an explicitly granted checkout touched by the chat is captured",
    );
    assert!(turn_snapshots::turns(&roots, &unrelated, provider_id)
        .await
        .unwrap()
        .is_empty());
    drop((commands, stream));

    // A second desktop uses its own connection and the shared host token.
    let second_channel = Channel::from_shared(format!("http://{address}"))
        .unwrap()
        .connect_lazy();
    let (attached, commands, mut stream) = attach(
        &mut GitTermAgentClient::new(second_channel),
        &token,
        ClaudeChatAttach {
            chat_id: retry.chat_id.clone(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(attached.chat_id, retry.chat_id);
    commands
        .send(ClaudeChatClientMessage {
            message: Some(Message::CommandJson(
                serde_json::to_string(&HarnessCommand::CloseTab).unwrap(),
            )),
        })
        .unwrap();
    drop(commands);
    wait_for_event(&mut stream, |event| {
        matches!(event, HarnessEvent::ProcessExited { .. })
    })
    .await;
    assert!(store.join("closed-chats.json").is_file());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut remaining = false;
            for repo in [&checkout, &granted] {
                remaining |= !turn_snapshots::turns(&roots, repo, provider_id)
                    .await
                    .unwrap()
                    .is_empty();
            }
            if !remaining {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closing must clean only this chat's captured turns");
    assert_eq!(
        turn_snapshots::turns(&roots, &checkout, other_id)
            .await
            .unwrap()
            .len(),
        1,
        "closing this chat keeps an unrelated chat's snapshots in the same checkout",
    );
    verify_launcher(&fs::read_to_string(&trace).unwrap(), agent_pid).unwrap();
    agent.kill().await.unwrap();
}
