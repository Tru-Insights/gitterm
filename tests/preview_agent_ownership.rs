#![cfg(target_os = "macos")]

use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent},
    remote::{
        client::local_owner_headers,
        local_owner,
        protocol::v6::{
            claude_chat_client_message::Message, git_term_agent_client::GitTermAgentClient,
            preview_agent_request::Kind, preview_client::PreviewClient, ClaudeChatAttach,
            ClaudeChatClientMessage, PreviewAgentRequest, PreviewClaude, PreviewTasks,
        },
        stage4_client::LocalAgent,
    },
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, sync::mpsc};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::Request;

const BINARY: &str = env!("CARGO_BIN_EXE_gitterm-v6-agent");

fn run(program: &str, args: &[&str], root: &Path) {
    let output = std::process::Command::new(program)
        .args(args)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn isolated_files(root: &Path, skip: &[&str]) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>, skip: &[&str]) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if skip.iter().any(|name| entry.file_name() == *name) {
                continue;
            }
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if kind.is_dir() {
                files.insert(relative, vec![]);
                walk(root, &path, files, &[]);
            } else if kind.is_file() {
                files.insert(relative, fs::read(path).unwrap());
            } else if kind.is_symlink() {
                files.insert(
                    relative,
                    fs::read_link(path)
                        .unwrap()
                        .as_os_str()
                        .as_encoded_bytes()
                        .to_vec(),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files, skip);
    files
}

fn bundle(root: &Path) -> PathBuf {
    let bundle = root.join("Fixture.app");
    let macos = bundle.join("Contents/MacOS");
    fs::create_dir_all(&macos).unwrap();
    fs::copy("/usr/bin/true", macos.join("fixture-app")).unwrap();
    fs::copy(BINARY, macos.join("gitterm-v6-agent")).unwrap();
    fs::write(
        bundle.join("Contents/Info.plist"),
        r#"<?xml version="1.0"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.cree8.gitterm.gpui</string>
<key>CFBundleExecutable</key><string>fixture-app</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
    )
    .unwrap();
    run(
        "/usr/bin/codesign",
        &["--force", "--deep", "--sign", "-", bundle.to_str().unwrap()],
        root,
    );
    bundle
}

fn provider(home: &Path) {
    // The supported auth/help schema is the same as the existing Preview
    // gate. The stream peer performs one local turn, including both hooks.
    let peer = home.join(".local/bin/claude");
    fs::create_dir_all(peer.parent().unwrap()).unwrap();
    let prefix = r#"#!/usr/bin/python3
import json, os, sys
if sys.argv[1:] == ['--help']:
    print('--restricted\n--strict-mcp-config\n--safe-mode\n--permission-mode <mode> "default"')
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status', '--json']:
    print(json.dumps({
        'loggedIn': True, 'authMethod': 'claude.ai', 'apiProvider': 'firstParty',
        'subscriptionType': 'pro', 'configDirectory': os.environ['CLAUDE_CONFIG_DIR'],
        'planTier': '', 'storedClaudeAiLogin': True, 'projectsDirectory': '',
        'loginExpiresAt': '', 'analyticsDisabled': False, 'consoleProfileSignInOffered': False,
        'email': '', 'orgId': '', 'orgName': ''
    }))
    sys.exit(0)
"#;
    fs::write(
        &peer,
        format!(
            "{prefix}\n{}",
            include_str!("../gpui/crates/shell/src/chat/background_fake.py")
        ),
    )
    .unwrap();
    fs::set_permissions(peer, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn preview_claude_turn_keeps_the_desktop_and_agent_stores_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let desktop = root.join("desktop");
    let agent = root.join("agent");
    let home = root.join("home");
    let preview = root.join("preview");
    let tasks = root.join("tasks-preview");
    let checkout = root.join("checkout");
    for dir in [&desktop, &agent, &home, &preview, &tasks, &checkout] {
        fs::create_dir(dir).unwrap();
    }
    provider(&home);
    run("/usr/bin/git", &["init", "--quiet"], &checkout);
    let package = bundle(&root);
    let bind = || TcpListener::bind("127.0.0.1:0").unwrap();
    let [rpc, task_mcp, browser_mcp] = [bind(), bind(), bind()];
    let address = rpc.local_addr().unwrap();
    fs::write(
        agent.join("config.json"),
        json!({
            "task_mcp_bind_addr": task_mcp.local_addr().unwrap().to_string(),
            "browser_mcp_bind_addr": browser_mcp.local_addr().unwrap().to_string(),
        })
        .to_string(),
    )
    .unwrap();
    // Admission still proves the per-root token. An unsupported fixture
    // installation receipt avoids contacting the account's Keychain.
    fs::write(
        agent.join("installation.json"),
        r#"{"version":4294967295,"installation_id":"fixture","created_unix_secs":0}"#,
    )
    .unwrap();
    let token = agent.join("token");
    fs::write(&token, "isolated-preview-owner").unwrap();
    fs::set_permissions(token, fs::Permissions::from_mode(0o600)).unwrap();
    drop((rpc, task_mcp, browser_mcp));
    let mut process = Command::new(BINARY)
        .args(["serve", "--addr", &address.to_string()])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", &root)
        .env("GITTERM_V6_CONFIG_DIR", &desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &agent)
        .env("CLAUDE_CONFIG_DIR", desktop.join("unsafe-provider"))
        .current_dir(&root)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let channel = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(config) = LocalAgent::read(&agent) {
                if let Ok((channel, _)) = local_owner::channel_with_connection(&config, None).await
                {
                    break channel;
                }
            }
            assert!(
                process.try_wait().unwrap().is_none(),
                "fixture agent exited"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture owner listener did not start");
    let mut supervisor = PreviewClient::new(channel);
    let request = |root: &Path, kind| {
        let mut request = Request::new(PreviewAgentRequest {
            root: root.to_str().unwrap().into(),
            package: package.to_str().unwrap().into(),
            kind: Some(kind),
        });
        local_owner_headers(&mut request);
        request
    };
    let mut task_lease = supervisor
        .preview_agent(request(&tasks, Kind::Tasks(PreviewTasks {})))
        .await
        .unwrap()
        .into_inner();
    let task_endpoint = task_lease.message().await.unwrap().unwrap();
    assert!(Path::new(&task_endpoint.token_file).starts_with(&tasks));

    let before_desktop = isolated_files(&desktop, &[]);
    // This is the one agent-root write assigned to the supervisor by §3.6.
    let before_agent = isolated_files(&agent, &["preview"]);
    let mut lease = supervisor
        .preview_agent(request(
            &preview,
            Kind::Claude(PreviewClaude {
                search_path: vec![],
                cwd: checkout.to_str().unwrap().into(),
                uid: "gpui-100-1".into(),
                tools: b"{}".to_vec(),
            }),
        ))
        .await
        .unwrap()
        .into_inner();
    let endpoint = lease.message().await.unwrap().unwrap();
    let mut client = GitTermAgentClient::connect(format!("http://{}", endpoint.address))
        .await
        .unwrap();
    let token = fs::read_to_string(&endpoint.token_file).unwrap();
    let (send, receive) = mpsc::unbounded_channel();
    send.send(ClaudeChatClientMessage {
        message: Some(Message::Attach(ClaudeChatAttach {
            start_json: json!({
                "workspace_uid": endpoint.workspace_uid, "session_uid": "gpui-100-1",
                "workspace": "Preview", "cwd": checkout, "permission_mode": "default",
                "chrome": false, "persist": true, "gitterm_tools": false,
            })
            .to_string(),
            ..Default::default()
        })),
    })
    .unwrap();
    let mut attach = Request::new(UnboundedReceiverStream::new(receive));
    attach.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", token.trim()).parse().unwrap(),
    );
    let mut chat = client.claude_chat(attach).await.unwrap().into_inner();
    assert!(chat.message().await.unwrap().unwrap().opened.is_some());
    send.send(ClaudeChatClientMessage {
        message: Some(Message::CommandJson(
            serde_json::to_string(&HarnessCommand::SendUserMessage(
                "fixture Preview turn".into(),
            ))
            .unwrap(),
        )),
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(message) = chat.message().await.unwrap() {
            match serde_json::from_str(&message.event_json) {
                Ok(HarnessEvent::TurnCompleted { .. }) => return,
                Ok(HarnessEvent::Error(error)) => panic!("Preview turn: {error}"),
                _ => {}
            }
        }
        panic!("Preview chat ended before completing its turn");
    })
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(checkout.join("file.txt")).unwrap(),
        "turn 1\n"
    );
    assert!(preview
        .join("providers/claude/projects/placeholder/placeholder-turn-chat.jsonl")
        .is_file());
    drop((lease, chat, send, client));
    assert_eq!(isolated_files(&desktop, &[]), before_desktop);
    assert_eq!(isolated_files(&agent, &["preview"]), before_agent);
    assert!(!desktop.join("turn-snapshots").exists());
    assert!(!agent.join("turn-snapshots").exists());
    let pid = process.id().unwrap() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    tokio::time::timeout(Duration::from_secs(20), process.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(task_lease.message().await.is_err() || !Path::new(&task_endpoint.token_file).exists());
}
