use super::*;
use crate::agentd::{
    device_identity::{DesktopIdentity, MemoryBinding},
    local_owner_server,
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, preview_client::PreviewClient, HandshakeRequest,
        PreviewClaude, PreviewTasks,
    },
};
use gitterm_core::remote::{
    client::local_owner_headers, local_owner, preview_chat::PREVIEW_AGENT_CAPABILITY,
    stage4_client::LocalAgent,
};
use preview_server::Preview as _;
use std::os::unix::fs::{symlink, PermissionsExt};
use tonic::transport::Channel;

const TOKEN: &str = "disposable-preview-owner";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    agent: PathBuf,
    desktop: PathBuf,
    supervisor: Supervisor,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let agent = root.join("agent");
        let desktop = root.join("desktop");
        let home = root.join("home");
        for dir in [&agent, &desktop, &home] {
            fs::create_dir(dir).unwrap();
        }
        let supervisor = Supervisor::new(
            agent.clone(),
            desktop.clone(),
            desktop.clone(),
            Some(home),
            Activity::default(),
        );
        Self {
            _temp: temp,
            root,
            agent,
            desktop,
            supervisor,
        }
    }

    fn request(&self, root: &str, kind: Kind) -> PreviewAgentRequest {
        let root = self.root.join(root);
        fs::create_dir_all(&root).unwrap();
        PreviewAgentRequest {
            root: root.to_str().unwrap().into(),
            package: self.root.join("Fixture.app").to_str().unwrap().into(),
            kind: Some(kind),
        }
    }
}

fn task() -> Kind {
    Kind::Tasks(PreviewTasks {})
}

fn activity_is_idle(activity: &Activity) -> impl std::future::Future<Output = ()> {
    let mut activity = activity.subscribe();
    async move {
        tokio::time::timeout(
            Duration::from_secs(15),
            activity.wait_for(|value| value.preview_agents == 0),
        )
        .await
        .unwrap()
        .unwrap();
    }
}

#[tokio::test]
async fn preview_refuses_agent_and_desktop_roots_ancestors_children_and_aliases() {
    let fixture = Fixture::new();
    for (protected, different_case) in [(&fixture.agent, "AGENT"), (&fixture.desktop, "DESKTOP")] {
        let alias = fixture.root.join(format!("alias-{different_case}"));
        symlink(protected, &alias).unwrap();
        let other = fixture.root.join("elsewhere");
        fs::create_dir_all(&other).unwrap();
        symlink(&other, protected.join("escape")).unwrap();
        for forbidden in [
            protected.clone(),
            protected.join("missing"),
            fixture.root.clone(),
            fixture.root.join(different_case).join("missing"),
            alias.clone(),
            alias.join("missing"),
            alias.join("escape"),
            protected.join("escape/missing"),
        ] {
            let mut feed = fixture
                .supervisor
                .preview_agent(Request::new(PreviewAgentRequest {
                    root: forbidden.to_str().unwrap().into(),
                    package: "/nonexistent/Fixture.app".into(),
                    kind: Some(task()),
                }))
                .await
                .unwrap()
                .into_inner();
            let refusal = tokio_stream::StreamExt::next(&mut feed)
                .await
                .unwrap()
                .unwrap_err();
            assert!(
                refusal.message().contains("overlaps"),
                "{forbidden:?}: {refusal}"
            );
        }
    }
    assert!(!fixture.agent.join("preview").exists());
}

fn sign_fixture(fixture: &Fixture) -> PathBuf {
    let package = fixture.root.join("Fixture.app");
    let binary = package_binary(&package);
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::copy("/usr/bin/true", binary.with_file_name("fixture-app")).unwrap();
    fs::write(
        package.join("Contents/Info.plist"),
        r#"<?xml version="1.0"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.cree8.gitterm.gpui</string>
<key>CFBundleExecutable</key><string>fixture-app</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
    )
    .unwrap();
    let fixture_c = fixture.root.join("fixture.c");
    fs::write(&fixture_c, include_str!("fixture.c")).unwrap();
    let output = std::process::Command::new("/usr/bin/clang")
        .env_clear()
        .env("TMPDIR", &fixture.root)
        .arg(fixture_c)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    command(
        "/usr/bin/codesign",
        &[
            "--force",
            "--deep",
            "--sign",
            "-",
            package.to_str().unwrap(),
        ],
    );
    package
}

fn command(program: &str, args: &[&str]) {
    let output = std::process::Command::new(program)
        .env_clear()
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn owner_channel(root: &Path) -> Channel {
    let agent = LocalAgent::read(root).unwrap();
    local_owner::channel_with_connection(&agent, None)
        .await
        .unwrap()
        .0
}

async fn open(
    client: &mut PreviewClient<Channel>,
    request: PreviewAgentRequest,
) -> tonic::Streaming<PreviewAgentEndpoint> {
    let mut request = Request::new(request);
    local_owner_headers(&mut request);
    client.preview_agent(request).await.unwrap().into_inner()
}

#[tokio::test]
async fn preview_runs_bundle_agent() {
    let fixture = Fixture::new();
    let package = sign_fixture(&fixture);
    fs::write(fixture.desktop.join("tasks.json"), "fixture task seed").unwrap();
    fs::write(fixture.agent.join("token"), TOKEN).unwrap();
    let identity = DesktopIdentity::new(&fixture.agent, Arc::new(MemoryBinding::default()));
    let mut service = crate::agentd::server::GitTermAgentService::new("Preview fixture".into());
    service.preview_supervisor = Some(fixture.supervisor.clone());
    let bound = local_owner_server::bind(&fixture.agent).await.unwrap();
    let server = tokio::spawn(local_owner_server::serve(
        service,
        identity,
        Arc::new(TOKEN.into()),
        bound,
    ));
    let channel = owner_channel(&fixture.agent).await;
    let mut hello = Request::new(HandshakeRequest::default());
    local_owner_headers(&mut hello);
    assert!(GitTermAgentClient::new(channel.clone())
        .handshake(hello)
        .await
        .unwrap()
        .into_inner()
        .capabilities
        .contains(&PREVIEW_AGENT_CAPABILITY.to_owned()));
    let mut client = PreviewClient::new(channel);
    let request = fixture.request("tasks-preview", task());
    fs::set_permissions(&package, fs::Permissions::from_mode(0o775)).unwrap();
    let mut refused = open(&mut client, request.clone()).await;
    assert!(refused
        .message()
        .await
        .unwrap_err()
        .message()
        .contains("writable only"));
    fs::set_permissions(&package, fs::Permissions::from_mode(0o755)).unwrap();
    let info = package.join("Contents/Info.plist");
    let original = fs::read(&info).unwrap();
    fs::write(&info, [original.as_slice(), b" "].concat()).unwrap();
    let mut refused = open(&mut client, request.clone()).await;
    assert!(refused
        .message()
        .await
        .unwrap_err()
        .message()
        .contains("code signature"));
    fs::write(info, original).unwrap();

    let mut tasks = open(&mut client, request).await;
    let tasks_endpoint = tasks.message().await.unwrap().unwrap();
    let cwd = fixture.root.join("checkout");
    fs::create_dir(&cwd).unwrap();
    let chat_request = fixture.request("claude-preview", Kind::Claude(PreviewClaude {
        search_path: vec![],
        cwd: cwd.to_str().unwrap().into(),
        uid: "gpui-100-1".into(),
        tools: br#"{"task":{"endpoint":"http://127.0.0.1:1","token":"fixture-tool-marker"},"browser":null}"#.to_vec(),
    }));
    let mut chat = open(&mut client, chat_request).await;
    let chat_endpoint = chat.message().await.unwrap().unwrap();
    for endpoint in [&chat_endpoint.address, &tasks_endpoint.address] {
        assert!(tokio::net::TcpStream::connect(endpoint).await.is_ok());
    }
    let copy = fixture
        .agent
        .join("preview")
        .join(package_hash(&package).unwrap())
        .join(AGENT_EXECUTABLE);
    let tasks_scratch = Path::new(&tasks_endpoint.token_file)
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let chat_scratch = fs::read_dir(fixture.root.join("claude-preview"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(SCRATCH)
        })
        .unwrap();
    assert_eq!(
        chat_endpoint.workspace_uid,
        "10000000-0000-4000-8000-000000000001"
    );
    let task_args = [
        copy.as_path(),
        Path::new("serve"),
        Path::new("--preview-tasks"),
        tasks_scratch,
    ];
    let chat_root = fixture.root.join("claude-preview");
    let chat_args = [
        copy.as_path(),
        Path::new("serve"),
        Path::new("--preview-claude"),
        &chat_root,
        &cwd,
        Path::new("gpui-100-1"),
    ];
    for (scratch, args) in [
        (tasks_scratch, task_args.as_slice()),
        (&chat_scratch, chat_args.as_slice()),
    ] {
        let actual = fs::read_to_string(scratch.join("argv")).unwrap();
        assert_eq!(actual.lines().map(Path::new).collect::<Vec<_>>(), args);
        let env = fs::read_to_string(scratch.join("env")).unwrap();
        let env: std::collections::BTreeMap<_, _> = env
            .lines()
            .map(|line| line.split_once('=').unwrap())
            .collect();
        assert_eq!(env.len(), 6);
        for (key, path) in [
            ("HOME", scratch.join("home")),
            ("TMPDIR", scratch.to_owned()),
            (CONFIG_DIR_ENV, scratch.join("desktop")),
            (AGENT_CONFIG, scratch.join("agent")),
        ] {
            assert_eq!(Path::new(env[key]), path);
        }
        assert!(std::env::split_paths(env["PATH"]).all(|part| part.is_absolute()));
        assert!(Path::new(env[ACCOUNT_HOME]).is_absolute());
    }
    assert_eq!(
        fs::read_to_string(tasks_scratch.join("desktop/tasks.json")).unwrap(),
        "fixture task seed"
    );
    assert_eq!(
        fs::read_to_string(chat_scratch.join("received-tools")).unwrap(),
        "yes"
    );
    let descendant = fs::read_to_string(tasks_scratch.join("descendant"))
        .unwrap()
        .parse::<i32>()
        .unwrap();

    let activity = fixture.supervisor.activity.current();
    assert_eq!(activity.preview_agents, 2);
    use crate::agentd::update::{driver, receipt::UpdatePolicy};
    assert_eq!(driver::blocked(&activity), ["preview_agents"]);
    assert!(!driver::can_drain(UpdatePolicy::WhenIdle, &activity, 0));
    assert!(!fixture.supervisor.activity.close_for_update(false));
    drop(tasks);
    tokio::time::timeout(Duration::from_secs(15), async {
        while unsafe { libc::kill(descendant, 0) } == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Preview agent left a process in its group");
    assert!(fixture.supervisor.activity.close_for_update(true));
    fixture.supervisor.shutdown().await;
    assert!(chat.message().await.unwrap().is_none());
    activity_is_idle(&fixture.supervisor.activity).await;
    assert!(fixture
        .supervisor
        .preview_agent(Request::new(fixture.request("extra", task())))
        .await
        .is_err());
    server.abort();
}

#[tokio::test]
async fn killed_preview_client_drops_its_agent_lease() {
    let fixture = Fixture::new();
    sign_fixture(&fixture);
    fs::write(fixture.agent.join("token"), TOKEN).unwrap();
    let identity = DesktopIdentity::new(&fixture.agent, Arc::new(MemoryBinding::default()));
    let mut service = crate::agentd::server::GitTermAgentService::new("Preview fixture".into());
    service.preview_supervisor = Some(fixture.supervisor.clone());
    let bound = local_owner_server::bind(&fixture.agent).await.unwrap();
    let server = tokio::spawn(local_owner_server::serve(
        service,
        identity,
        Arc::new(TOKEN.into()),
        bound,
    ));
    let request = fixture.request("doomed-preview", task());
    let mut process = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "agentd::server::preview_agent::tests::preview_client_helper",
            "--nocapture",
        ])
        .env("PREVIEW_TEST_AGENT", &fixture.agent)
        .env("PREVIEW_TEST_ROOT", &request.root)
        .env("PREVIEW_TEST_PACKAGE", &request.package)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(process.stdout.take().unwrap()).lines();
    let (address, token) = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(fields) = line.strip_prefix("fixture-ready=") {
                let (address, path) = fields.split_once('\t').unwrap();
                return (address.parse::<SocketAddr>().unwrap(), PathBuf::from(path));
            }
        }
        panic!("Preview client exited before readiness");
    })
    .await
    .unwrap();
    assert!(token.is_file());
    assert_eq!(fixture.supervisor.activity.current().preview_agents, 1);
    process.kill().await.unwrap();
    activity_is_idle(&fixture.supervisor.activity).await;
    assert!(!token.exists());
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
    server.abort();
}

#[tokio::test]
async fn preview_client_helper() {
    let Some(root) = std::env::var_os("PREVIEW_TEST_AGENT") else {
        return;
    };
    let mut client = PreviewClient::new(owner_channel(Path::new(&root)).await);
    let mut stream = open(
        &mut client,
        PreviewAgentRequest {
            root: std::env::var("PREVIEW_TEST_ROOT").unwrap(),
            package: std::env::var("PREVIEW_TEST_PACKAGE").unwrap(),
            kind: Some(task()),
        },
    )
    .await;
    let endpoint = stream.message().await.unwrap().unwrap();
    println!(
        "fixture-ready={}\t{}",
        endpoint.address, endpoint.token_file
    );
    assert!(stream.message().await.unwrap().is_none());
}

#[test]
fn retention_keeps_three_copies_and_a_copy_pinned_by_another_supervisor() {
    let fixture = Fixture::new();
    let base = fixture.agent.join("preview");
    fs::create_dir(&base).unwrap();
    let copies: Vec<_> = (0..5)
        .map(|index| {
            let path = base.join(format!("{index:064x}"));
            fs::create_dir(&path).unwrap();
            drop(pin(&path).unwrap());
            std::thread::sleep(Duration::from_millis(10));
            path
        })
        .collect();
    let pin = pin(&copies[0]).unwrap();
    // Hold a kernel lease independent of the supervisor's in-memory state.
    lock(&pin, libc::LOCK_SH).unwrap();
    let restarted = Supervisor::new(
        fixture.agent.clone(),
        fixture.desktop.clone(),
        fixture.desktop.clone(),
        Some(fixture.root.join("home")),
        Activity::default(),
    );
    prune(&restarted.root.join("preview")).unwrap();
    assert!(copies[0].is_dir());
    assert!(!copies[1].exists());
    assert!(copies[2..].iter().all(|path| path.is_dir()));
    lock(&pin, libc::LOCK_UN).unwrap();
    drop(pin);
    prune(&base).unwrap();
    assert!(!copies[0].exists());
}

#[test]
fn scratch_recovery_uses_the_child_lease_and_keeps_unknown_legacy_children() {
    let fixture = Fixture::new();
    let root = fixture.root.join("scratch");
    fs::create_dir(&root).unwrap();
    let stale = root.join("agent-scratch-stale0");
    let live = root.join("agent-scratch-live00");
    let legacy = root.join("agent-scratch-legacy");
    for dir in [&stale, &live, &legacy] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("tasks.json"), b"fixture").unwrap();
    }
    drop(pin(&stale).unwrap());
    let holder = pin(&live).unwrap();
    lock(&holder, libc::LOCK_SH).unwrap();
    prune_scratch(&root, false).unwrap();
    assert!(!stale.exists());
    assert!(live.is_dir());
    assert!(legacy.is_dir());
    drop(holder);
    // A child another test is starting can hold the released lease until it
    // execs, and cleanup rightly keeps the directory until then.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        prune_scratch(&root, true).unwrap();
        if !live.exists() || std::time::Instant::now() > deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!live.exists());
    assert!(!legacy.exists());
}

#[test]
fn preview_claude_uses_the_desktops_version_manager_path_with_a_fixed_environment() {
    let fixture = Fixture::new();
    let home = fixture.root.join("home");
    let managed = home.join(".nvm/versions/node/test/bin");
    fs::create_dir_all(&managed).unwrap();
    fs::create_dir_all(home.join(".local/bin")).unwrap();
    fs::write(home.join(".local/bin/claude"), b"lower priority").unwrap();
    let executable = managed.join("claude");
    fs::write(&executable, b"#!/usr/bin/env fixture-runtime\n").unwrap();
    let runtime = managed.join("fixture-runtime");
    fs::write(&runtime, b"#!/bin/sh\ntest -z \"${USER-}${LANG-}${HTTP_PROXY-}${HTTPS_PROXY-}${ALL_PROXY-}\" && printf fixture-ready\n").unwrap();
    for path in [&executable, &runtime] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let root = fixture.root.join("claude-preview");
    fs::create_dir(&root).unwrap();
    let preview = Arc::new(
        Preview::validate(
            &root,
            ProtectedRoots::new(&home, [fixture.agent.clone()]).unwrap(),
        )
        .unwrap(),
    );
    let search_path =
        executable_search_path(&home, managed.as_os_str().as_encoded_bytes()).unwrap();
    let selected = std::env::split_paths(&search_path)
        .map(|dir| dir.join("claude"))
        .find(|file| file.is_file())
        .unwrap();
    assert_eq!(selected, executable);
    let provider = crate::agentd::claude_preview::Provider::new_with_path(
        preview,
        &selected,
        home,
        Some(search_path),
    )
    .unwrap();
    let output = std::process::Command::new(provider.spec.executable())
        .env_clear()
        .envs(provider.spec.environment())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"fixture-ready");
}
