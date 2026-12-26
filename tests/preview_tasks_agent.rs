#![cfg(unix)]

use gitterm_core::remote::protocol::v6::{
    git_term_agent_client::GitTermAgentClient, TaskControlRequest, WatchTasksRequest,
};
use gitterm_core::task_mcp::{CreateTaskRequest, TaskControlOperation};
use std::{fs, net::SocketAddr, os::unix::fs::DirBuilderExt as _, process::Stdio, time::Duration};
use tokio::{io::AsyncBufReadExt as _, process::Command};

async fn start(create_fixture: bool) -> (tempfile::TempDir, tokio::process::Child, SocketAddr) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    fs::create_dir(root.join("home")).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(root.join("preview"))
        .unwrap();
    if create_fixture {
        let checkout = root.join("preview/checkout");
        let repo = checkout.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(
            checkout.join(gitterm_core::preview::service::FIXTURE_MARKER),
            "",
        )
        .unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
                "--allow-empty",
            ],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .env_clear()
                .env("HOME", root.join("home"))
                .env("PATH", "/usr/bin:/bin")
                .current_dir(&repo)
                .status()
                .unwrap()
                .success());
        }
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
        .arg("serve")
        .arg("--preview-tasks")
        .arg(root.join("preview"))
        .env_clear()
        .env("HOME", root.join("home"))
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", &root)
        .env("GITTERM_V6_CONFIG_DIR", root.join("protected-desktop"))
        .env("GITTERM_V6_AGENT_CONFIG_DIR", root.join("protected-agent"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let address = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::io::BufReader::new(stdout).lines().next_line(),
    )
    .await
    .expect("Preview agent startup timed out")
    .unwrap()
    .expect("Preview agent closed before sending its listening address")
    .parse::<SocketAddr>()
    .unwrap();
    assert!(address.ip().is_loopback());
    assert!(!(8797..=8799).contains(&address.port()));
    (fixture, child, address)
}

#[tokio::test]
async fn preview_runs_isolated_agent() {
    let (fixture, mut child, address) = start(true).await;
    let root = fixture.path().canonicalize().unwrap();
    let agent = root.join("preview/agent");
    let token = fs::read_to_string(agent.join("token")).unwrap();
    let mut client = GitTermAgentClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let request = authenticate(
        WatchTasksRequest {
            pr_deltas: true,
            ..Default::default()
        },
        &token,
    );
    let mut stream = client.watch_tasks(request).await.unwrap().into_inner();
    let snapshot = stream.message().await.unwrap().unwrap();
    assert_eq!(
        std::path::Path::new(&snapshot.store_path),
        agent.join("tasks.json")
    );
    assert!(agent.join("mcp-tokens.json").is_file());
    let create = |repository_path| {
        let operation = TaskControlOperation::Create(CreateTaskRequest {
            title: "Preview task".into(),
            objective: "Keep this task in Preview".into(),
            repository_path,
            workspace_name: None,
            issue_key: None,
            base_reference: Some("HEAD".into()),
            stopping_boundary: None,
        });
        authenticate(
            TaskControlRequest {
                caller: None,
                operation_json: serde_json::to_string(&operation).unwrap(),
            },
            &token,
        )
    };
    assert!(client
        .task_control(create(root.clone()))
        .await
        .unwrap_err()
        .message()
        .contains("not available in preview"));
    client
        .task_control(create(root.join("preview/checkout/repo")))
        .await
        .unwrap();
    let store = gitterm_core::tasks::TaskStore::load_read_only(agent.join("tasks.json")).unwrap();
    assert_eq!(store.tasks().len(), 1);
    assert_eq!(store.tasks()[0].title, "Preview task");
    assert!(store.tasks()[0]
        .worktree
        .path
        .as_ref()
        .unwrap()
        .starts_with(root.join("preview/checkout/worktrees")));
    assert!(!root.join("protected-desktop").exists());
    assert!(!root.join("protected-agent").exists());
    assert!(fs::read_dir(root.join("home")).unwrap().next().is_none());
    drop(stream);
    drop(client);
    drop(child.stdin.take());
    assert!(child.wait().await.unwrap().success());
}

#[tokio::test]
async fn preview_agent_exits_with_preview() {
    let (_fixture, mut child, address) = start(false).await;
    drop(child.stdin.take());
    let exit = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("Preview agent must exit after its parent closes the pipe")
        .unwrap();
    assert!(exit.success());
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
}

fn authenticate<T>(message: T, token: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", token.trim()).parse().unwrap(),
    );
    request
}
