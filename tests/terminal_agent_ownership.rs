#![cfg(unix)]

use gitterm_core::remote::{
    client::{
        RemoteAgentBackend, RemoteAgentClientConfig, TerminalChannels, TerminalRecv, TerminalSend,
    },
    launch::{managed_terminal_id, AgentSessionLaunch},
    token::resolve_token_ref,
};
use std::{fs, net::TcpListener, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};
use tokio::process::Command;
use tokio_stream::StreamExt;

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn agent_records_its_launch_parent_before_startup() {
    let root = tempfile::tempdir().unwrap();
    let record = root.path().join("launch.json");
    let expected = std::process::id();
    let invoke = |shell: u32| {
        std::process::Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
            .env_clear()
            .env("HOME", root.path())
            .arg(gitterm_core::worker_process::RECORD_LAUNCH_ARG)
            .arg(&record)
            .arg(shell.to_string())
            .output()
            .unwrap()
    };
    let refused = invoke(expected);
    assert!(!refused.status.success());
    assert!(!record.exists());
    let recorded = invoke(0);
    assert!(recorded.status.success(), "{recorded:?}");
    let identity: gitterm_core::worker_process::LaunchIdentity =
        serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
    assert_eq!(identity.pid, expected);
}

fn check_parent(trace: &str, agent: u32) -> Result<(), String> {
    let mut runs = trace.lines();
    let first = runs.next().ok_or("provider produced no process trace")?;
    let (pid, parent) = first.split_once(' ').ok_or("invalid process trace")?;
    if runs.next().is_some() || pid.parse::<u32>().is_err() || parent.parse() != Ok(agent) {
        return Err(format!(
            "expected one child of agent {agent}, observed {trace:?}"
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn seed_closed_desktop_maintenance(
    root: &std::path::Path,
    desktop: &std::path::Path,
    agent: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    use gitterm_core::turn_snapshots::{store_path, SnapshotRoots};
    use std::os::unix::fs::DirBuilderExt;

    let artifacts = agent.join("artifacts");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&artifacts)
        .unwrap();
    let expired_page = artifacts.join("expired.html");
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    fs::File::create(&expired_page)
        .unwrap()
        .set_modified(old)
        .unwrap();
    fs::write(artifacts.join("recent.html"), "retained by the agent").unwrap();

    let git = |dir: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("/usr/bin/git")
            .env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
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
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let checkout = root.join("maintenance-checkout");
    fs::create_dir(&checkout).unwrap();
    git(&checkout, &["init", "-q"]);
    git(&checkout, &["commit", "-qm", "fixture", "--allow-empty"]);
    let roots = SnapshotRoots::new(desktop.join("turn-snapshots"), root.to_owned()).unwrap();
    let store = store_path(&roots, &checkout).await.unwrap();
    fs::create_dir_all(&store).unwrap();
    git(&store, &["init", "-q", "--bare"]);
    let tree = git(&store, &["mktree"]);
    let commit = git(
        &store,
        &["commit-tree", &tree, "-m", "expired turn snapshot"],
    );
    git(
        &store,
        &["update-ref", "refs/gitterm/turns/expired/1/start", &commit],
    );
    (expired_page, store)
}

#[tokio::test]
async fn managed_ptys_keep_the_provider_under_serve_across_detach() {
    const WORKSPACE: &str = "10000000-0000-4000-8000-000000000001";
    let root = tempfile::tempdir().unwrap();
    let desktop = root.path().join("desktop");
    let agent = root.path().join("agent");
    fs::create_dir(&desktop).unwrap();
    fs::create_dir(&agent).unwrap();
    #[cfg(target_os = "macos")]
    let (expired_page, snapshots) =
        seed_closed_desktop_maintenance(root.path(), &desktop, &agent).await;
    #[cfg(target_os = "macos")]
    {
        use gitterm::agentd::workspace_catalog::import::{activate, ImportPaths};

        fs::write(
            desktop.join("workspaces.json"),
            serde_json::json!({"active_workspace": 0, "workspaces": [{
                "workspace_uid": WORKSPACE, "name": "Fixture", "abbrev": "F",
                "dir": root.path(), "color": "blue", "tabs": []
            }]})
            .to_string(),
        )
        .unwrap();
        let root = root.path().canonicalize().unwrap();
        // Activation runs in this process; where netstat is empty the lsof
        // fallback must see this process listening.
        let _listening = TcpListener::bind("127.0.0.1:0").unwrap();
        activate(
            &ImportPaths {
                source: desktop.canonicalize().unwrap(),
                agent: agent.canonicalize().unwrap(),
                legacy_live_record: root.join("fixture-live-record.json"),
                backups: root.join("fixture-backups"),
            },
            &Default::default(),
            |_, _, _, _| std::ops::ControlFlow::Continue(()),
        )
        .unwrap();
    }
    let token = agent.join("token");
    fs::write(&token, uuid::Uuid::new_v4().to_string()).unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let provider = root.path().join("fixture-provider");
    fs::write(
        &provider,
        r#"#!/bin/sh
echo "$$ $PPID" >> "$TRACE"
stty -echo
if [ -n "$RUN_PORT" ]; then
    printf 'http://discard\r\033[2Khtt'
    printf 'p://localhost:%s\n' "$RUN_PORT"
fi
printf 'ready\n'
IFS= read -r line
stty size
printf 'final:%s' "$line"
exit 7
"#,
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let task_mcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let browser_mcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    fs::write(
        agent.join("config.json"),
        serde_json::json!({
            "phone_addr": "off",
            "task_mcp_bind_addr": task_mcp.local_addr().unwrap().to_string(),
            "browser_mcp_bind_addr": browser_mcp.local_addr().unwrap().to_string(),
        })
        .to_string(),
    )
    .unwrap();
    drop((listener, task_mcp, browser_mcp));
    let executable = std::env::var_os("GITTERM_TERMINAL_TEST_AGENT")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_gitterm-v6-agent").into());
    let mut serve = Command::new(executable)
        .args(["serve", "--addr", &address.to_string()])
        .env_clear()
        .env("HOME", root.path())
        .env("TMPDIR", root.path())
        .env("PATH", "/usr/bin:/bin")
        .env("GITTERM_V6_CONFIG_DIR", &desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &agent)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let agent_pid = serve.id().unwrap();
    #[cfg(target_os = "macos")]
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = Command::new("/usr/bin/git")
                .current_dir(&snapshots)
                .args(["show-ref", "--verify", "--quiet", "refs/gitterm/turns/expired/1/start"])
                .status().await.unwrap();
            if !expired_page.exists() && status.code() == Some(1) {
                assert_eq!(fs::read_to_string(agent.join("artifacts/recent.html")).unwrap(), "retained by the agent");
                break;
            }
            assert!(serve.try_wait().unwrap().is_none(), "agent exited before its startup maintenance");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("the standalone agent swept expired artifacts and turn snapshots before any client connected");
    let client = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "fixture".into(),
            name: "fixture".into(),
            endpoint: format!("http://{address}"),
            token_ref: format!("file:{}", token.display()),
        },
        resolve_token_ref,
        "terminal-fixture",
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while client.handshake().await.is_err() {
            assert!(
                serve.try_wait().unwrap().is_none(),
                "agent exited before handshake"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("isolated agent did not start");

    let direct = root.path().join("outside-serve");
    Command::new(&provider)
        .env("TRACE", &direct)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .unwrap();
    assert!(check_parent(&fs::read_to_string(direct).unwrap(), agent_pid).is_err());

    let channels = TerminalChannels::default();
    for kind in ["codex", "pi", "shell", "wrapper", "run", "run-restarted"] {
        tokio::time::timeout(Duration::from_secs(10), async {
            let trace = root.path().join(format!("{kind}-trace"));
            let program = provider.to_str().unwrap();
            let command = if kind == "wrapper" {
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("exec {}", gitterm_core::workers::shell_word(program)),
                ]
            } else {
                vec![program.into()]
            };
            let uid = format!("fixture-{kind}");
            let port = match kind {
                "run" => "4567",
                "run-restarted" => "4321",
                _ => "",
            };
            let launch = AgentSessionLaunch {
                kind: if port.is_empty() { kind } else { "run" }.into(),
                cwd: root.path().to_str().unwrap().into(),
                command,
                env: vec![
                    ("TRACE".into(), trace.to_str().unwrap().into()),
                    ("RUN_PORT".into(), port.into()),
                ],
                cols: 80,
                rows: 24,
                adopt_codex_session_id: None,
                local_browser: false,
                ensure_workspace_docs: false,
                preparation: None,
            };
            let started = client
                .start_managed_terminal_for(
                    WORKSPACE.into(),
                    launch.clone(),
                    uid.clone(),
                    cfg!(target_os = "macos"),
                )
                .await
                .unwrap();
            let derived_id = managed_terminal_id(&uid).unwrap();
            assert_eq!(started.session_id, derived_id);
            let (input, mut output) = client
                .attach_terminal(derived_id.clone(), 80, 24)
                .await
                .unwrap();
            let mut seen = Vec::new();
            while !seen.ends_with(b"ready\r\n") {
                let TerminalRecv::Data(bytes) = output.next().await.unwrap().unwrap() else {
                    panic!("{kind} exited before detach");
                };
                seen.extend(bytes);
            }
            drop(input);
            drop(output);
            let retry = client
                .start_managed_terminal_for(
                    WORKSPACE.into(),
                    launch,
                    uid,
                    cfg!(target_os = "macos"),
                )
                .await
                .unwrap();
            assert_eq!(retry.session_id, derived_id);
            let (input, mut output) = client
                .attach_terminal_replay_placed(
                    &channels,
                    derived_id,
                    None,
                    false,
                    None,
                    kind == "shell",
                )
                .await
                .unwrap();
            input
                .send(TerminalSend::Resize {
                    cols: 104,
                    rows: 35,
                })
                .await
                .unwrap();
            input
                .send(TerminalSend::Data(b"reattached\r".to_vec()))
                .await
                .unwrap();
            let mut replay = Vec::new();
            let mut run_url = None;
            let mut initial_folder = None;
            loop {
                match output.next().await.unwrap().unwrap() {
                    TerminalRecv::Data(bytes) | TerminalRecv::Replay { data: bytes, .. } => {
                        replay.extend(bytes)
                    }
                    TerminalRecv::RunUrl(url) => assert!(run_url.replace(url).is_none()),
                    TerminalRecv::Folder(folder) => {
                        assert_eq!(
                            kind, "shell",
                            "legacy attachments do not receive folder events"
                        );
                        assert!(folder.initial);
                        assert!(initial_folder.replace(folder.cwd).is_none());
                    }
                    TerminalRecv::Exited(code) => {
                        assert_eq!(code, 7);
                        break;
                    }
                }
            }
            assert_eq!(
                initial_folder.as_deref(),
                (kind == "shell").then_some(started.cwd.as_str())
            );
            let expected_url = (!port.is_empty()).then(|| format!("http://localhost:{port}"));
            assert_eq!(run_url, expected_url);
            let mut expected_text = String::new();
            if let Some(url) = expected_url {
                expected_text.push_str(&format!("http://discard\r\x1b[2K{url}\r\n"));
            }
            expected_text.push_str("ready\r\n35 104\r\nfinal:reattached");
            assert_eq!(String::from_utf8(replay).unwrap(), expected_text);
            check_parent(&fs::read_to_string(trace).unwrap(), agent_pid).unwrap();
        })
        .await
        .unwrap_or_else(|_| panic!("{kind} terminal did not complete"));
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    recorded_worker_through_agent_shell(&client, WORKSPACE, root.path()).await;
    serve.kill().await.unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn recorded_worker_through_agent_shell(
    client: &RemoteAgentBackend,
    workspace: &str,
    root: &std::path::Path,
) {
    use gitterm_core::{
        remote::protocol::v6::{TerminalPreparation, TerminalShell},
        worker_process::{LaunchIdentity, PID_FILE_ENV},
    };
    let shell = root.join("fixture-bash");
    fs::write(&shell, "#!/bin/sh\nexec /bin/bash --noprofile --norc -i\n").unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
    let record = root.join("wrapped launch's identity.json");
    let trace = root.join("wrapped-worker-parent");
    let launch = AgentSessionLaunch {
        cwd: root.to_str().unwrap().into(),
        kind: "shell".into(),
        command: vec![],
        env: vec![
            (PID_FILE_ENV.into(), record.to_str().unwrap().into()),
            ("TRACE".into(), trace.to_str().unwrap().into()),
            ("TERM".into(), "dumb".into()),
        ],
        cols: 80,
        rows: 24,
        adopt_codex_session_id: None,
        local_browser: false,
        ensure_workspace_docs: false,
        preparation: Some(TerminalPreparation {
            shell: Some(TerminalShell {
                startup_command: Some(
                    "/bin/sh -c 'printf \"%s\\n\" \"$PPID\"' > \"$TRACE\"\nprintf 'fixture worker done\\n'".into(),
                ),
                shell: Some(shell.to_str().unwrap().into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let terminal = client
            .start_managed_terminal(workspace.into(), launch, "recorded-worker".into())
            .await
            .unwrap();
        let (_input, mut output) = client
            .attach_terminal(terminal.session_id.clone(), 80, 24)
            .await
            .unwrap();
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("fixture worker done") {
            match output.next().await.unwrap().unwrap() {
                TerminalRecv::Data(bytes) | TerminalRecv::Replay { data: bytes, .. } => {
                    seen.extend(bytes)
                }
                TerminalRecv::Exited(code) => {
                    panic!("recorded worker exited {code} before its command: {seen:?}")
                }
                _ => {}
            }
        }
        let identity: LaunchIdentity = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
        assert_eq!(
            identity.pid.to_string(),
            fs::read_to_string(trace).unwrap().trim()
        );
        assert!(!identity.birth.is_empty());
        client.stop_session(terminal.session_id).await.unwrap();
    })
    .await
    .expect("recorded worker did not run through the agent's shell wrapper");
}
