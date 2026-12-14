#![cfg(unix)]

use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent},
    remote::{
        preview_chat::{PreviewStartup, PreviewTools},
        protocol::v6::{
            claude_chat_client_message::Message, git_term_agent_client::GitTermAgentClient,
            ClaudeChatAttach, ClaudeChatClientMessage, ListWorkspacesRequest,
        },
    },
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::Request;

const CALLER: &str = "gpui-123-1";

struct PreviewFixture {
    root: tempfile::TempDir,
    cwd: std::path::PathBuf,
    preview: std::path::PathBuf,
    provider: std::path::PathBuf,
}

impl PreviewFixture {
    fn new(signed_in: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("checkout");
        let preview = root.path().join("preview");
        let provider = preview.join("providers/claude");
        for dir in [
            &cwd,
            &provider,
            &root.path().join("home"),
            &root.path().join("bin"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        for dir in [&preview, &preview.join("providers"), &provider] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&cwd)
            .status()
            .unwrap()
            .success());
        if !signed_in {
            fs::write(provider.join("sign-out"), "").unwrap();
        }
        let fake = root.path().join("bin/claude");
        fs::write(
            &fake,
            r#"#!/bin/sh
trace="$CLAUDE_CONFIG_DIR/trace"
printf '%s %s %s\n' "$$" "$PPID" "$1" >> "$trace"
case "$1" in
   --help)
        printf '%s\n' --restricted --strict-mcp-config --safe-mode '--permission-mode <mode> (choices: "default")'
        ;;
   auth)
        signed_in=true
        if test -f "$CLAUDE_CONFIG_DIR/sign-out"; then signed_in=false; fi
        printf '{"loggedIn":%s,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"pro","configDirectory":"%s","planTier":"","storedClaudeAiLogin":true,"projectsDirectory":"","loginExpiresAt":"","analyticsDisabled":true,"consoleProfileSignInOffered":false,"email":"","orgId":"","orgName":""}\n' "$signed_in" "$CLAUDE_CONFIG_DIR"
        ;;
   *)
        while IFS= read -r line; do :; done
        printf 'provider reaped\n' >> "$trace"
        ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(fake, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            cwd: cwd.canonicalize().unwrap(),
            preview,
            provider,
        }
    }

    fn serve(&self) -> tokio::process::Child {
        let root = self.root.path();
        Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
            .arg("serve")
            .arg("--preview-claude")
            .arg(&self.preview)
            .arg(&self.cwd)
            .arg(CALLER)
            .env_clear()
            .env("HOME", root.join("home"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .env("TMPDIR", root)
            .env("GITTERM_V6_CONFIG_DIR", root.join("must-not-create"))
            .env(
                "GITTERM_V6_AGENT_CONFIG_DIR",
                root.join("also-must-not-create"),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    fn assert_isolated(&self) {
        assert!(!self.root.path().join("must-not-create").exists());
        assert!(!self.root.path().join("also-must-not-create").exists());
    }
}

fn authenticate<T>(msg: T, token: &str) -> Request<T> {
    let mut request = Request::new(msg);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

fn read_trace(dir: &Path, agent_pid: u32, names: &[&str]) {
    let trace = fs::read_to_string(dir.join("trace")).unwrap();
    let mut events = trace.lines();
    for name in names {
        let line = events.next().expect("missing fake provider invocation");
        let columns: Vec<_> = line.split_whitespace().collect();
        assert_eq!(columns.len(), 3, "{trace}");
        assert_eq!(columns[1].parse::<u32>().unwrap(), agent_pid, "{trace}");
        assert_eq!(columns[2], *name, "{trace}");
    }
    assert!(events.next().is_none(), "{trace}");
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn preview_agent_owns_probes_launch_and_parent_shutdown() {
    exercise(PreviewFixture::new(true), true).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn preview_agent_starts_claude_in_its_in_memory_workspace() {
    exercise(PreviewFixture::new(true), true).await;
}

#[tokio::test]
async fn preview_agent_signed_out_launches_zero_chats() {
    exercise(PreviewFixture::new(false), false).await;
}

#[tokio::test]
async fn preview_agent_accepts_a_symlinked_root() {
    let mut fixture = PreviewFixture::new(true);
    let alias = fixture.root.path().join("linked-preview");
    std::os::unix::fs::symlink(&fixture.preview, &alias).unwrap();
    fixture.preview = alias;
    exercise(fixture, true).await;
}

#[tokio::test]
async fn preview_agent_accepts_a_case_variant_on_case_insensitive_volumes() {
    let mut fixture = PreviewFixture::new(true);
    let alias = fixture.preview.with_file_name("PREVIEW");
    if !alias.try_exists().unwrap() {
        return;
    }
    fixture.preview = alias;
    exercise(fixture, true).await;
}

async fn exercise(fixture: PreviewFixture, signed_in: bool) {
    let mut agent = fixture.serve();
    let agent_pid = agent.id().unwrap();
    let stdout = agent.stdout.take().unwrap();
    let mut pipe = agent.stdin.take().unwrap();
    let mut boot = serde_json::to_vec(&PreviewTools::default()).unwrap();
    boot.push(b'\n');
    pipe.write_all(&boot).await.unwrap();
    let greeting = tokio::time::timeout(
        Duration::from_secs(10),
        BufReader::new(stdout).lines().next_line(),
    )
    .await
    .unwrap()
    .unwrap()
    .expect("Preview agent didn't announce readiness");
    let endpoint = match serde_json::from_str::<PreviewStartup>(&greeting).unwrap() {
        PreviewStartup::Ready(endpoint) => endpoint,
        PreviewStartup::Failed { error } => panic!("Preview agent startup failed: {error}"),
    };
    assert!(endpoint.addr.ip().is_loopback());
    assert!(endpoint
        .token_file
        .starts_with(fixture.preview.canonicalize().unwrap()));
    let workspace_document = endpoint
        .token_file
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("desktop")
        .join(gitterm_core::workspace_document::LEGACY_WORKSPACES_FILE);
    assert!(!workspace_document.exists());
    let token = fs::read_to_string(endpoint.token_file).unwrap();
    let mut client = GitTermAgentClient::connect(format!("http://{}", endpoint.addr))
        .await
        .unwrap();
    let error = client
        .list_workspaces(authenticate(ListWorkspacesRequest {}, &token))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    let (commands, receive) = mpsc::unbounded_channel();
    commands
        .send(ClaudeChatClientMessage {
            message: Some(Message::Attach(ClaudeChatAttach {
                chat_id: String::new(),
                after_seq: None,
                runtime_generation: None,
                start_json: serde_json::json!({
                    "workspace_uid": endpoint.workspace_uid,
                    "session_uid": CALLER,
                    "workspace": "Preview",
                    "cwd": fixture.cwd,
                    "permission_mode": "default",
                    "persist": true,
                    "chrome": false,
                })
                .to_string(),
            })),
        })
        .unwrap();
    let mut stream = client
        .claude_chat(authenticate(UnboundedReceiverStream::new(receive), &token))
        .await
        .unwrap()
        .into_inner();
    assert!(
        tokio::time::timeout(Duration::from_secs(10), stream.message())
            .await
            .expect("Preview chat opening timed out")
            .expect("Preview workspace did not admit its chat")
            .expect("Preview chat stream closed")
            .opened
            .is_some()
    );
    assert!(!fixture.provider.join("trace").exists());
    commands
        .send(ClaudeChatClientMessage {
            message: Some(Message::CommandJson(
                serde_json::to_string(&HarnessCommand::SendUserMessage(
                    "fixture first prompt".into(),
                ))
                .unwrap(),
            )),
        })
        .unwrap();
    if signed_in {
        tokio::time::timeout(Duration::from_secs(10), async {
            while fs::read_to_string(fixture.provider.join("trace"))
                .unwrap_or_default()
                .lines()
                .count()
                < 3
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Preview provider did not launch");
        read_trace(
            &fixture.provider,
            agent_pid,
            &["--help", "auth", "--output-format"],
        );
    } else {
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(message) = stream.message().await.unwrap() {
                if let Ok(HarnessEvent::Error(error)) = serde_json::from_str(&message.event_json) {
                    assert!(error.contains("signed out"), "{error}");
                    return;
                }
            }
            panic!("signed-out Preview gave no recovery error");
        })
        .await
        .unwrap();
        read_trace(&fixture.provider, agent_pid, &["--help", "auth"]);
    }
    drop((commands, stream, client, pipe));
    let status = tokio::time::timeout(Duration::from_secs(10), agent.wait())
        .await
        .expect("Preview agent did not exit when its parent detached")
        .unwrap();
    assert!(status.success());
    if signed_in {
        assert!(fs::read_to_string(fixture.provider.join("trace"))
            .unwrap()
            .ends_with("provider reaped\n"));
    }
    assert!(!workspace_document.exists());
    fixture.assert_isolated();
}
