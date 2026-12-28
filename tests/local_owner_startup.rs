#![cfg(target_os = "macos")]

use gitterm_core::remote::{
    client::{RemoteAgentBackend, RemoteAgentClientConfig, RemoteAgentClientError},
    local_owner::{self, ADDRESS_FILE},
    stage4_client::LocalAgent,
};
use std::{
    fs, net::TcpListener, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration,
};
use tokio::process::{Child, Command};

const HISTORY_ID: &str = "83299826-2be7-4e89-9f5f-08306c881736";
const STARTUP_CALLS: usize = 40;
const HISTORY_CALLS: usize = 8;

async fn start(root: &Path, name: &str) -> Child {
    let agent_root = root.join("agent");
    let desktop = root.join("desktop");
    let home = root.join("home");
    let provider = root.join("claude");
    let history = provider.join("projects/fixture");
    for dir in [&agent_root, &desktop, &home, &history] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        history.join(format!("{HISTORY_ID}.jsonl")),
        r#"{"type":"user","message":{"role":"user","content":"saved history"},"timestamp":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    // Unsupported receipt keeps this disposable agent out of the login Keychain.
    fs::write(
        agent_root.join("installation.json"),
        r#"{"version":4294967295,"installation_id":"fixture","created_unix_secs":0}"#,
    )
    .unwrap();
    let token = agent_root.join("token");
    fs::write(&token, uuid::Uuid::new_v4().to_string()).unwrap();
    fs::set_permissions(token, fs::Permissions::from_mode(0o600)).unwrap();
    let bind = || TcpListener::bind("127.0.0.1:0").unwrap();
    let [rpc, tasks, browser] = [bind(), bind(), bind()];
    let address = rpc.local_addr().unwrap();
    fs::write(
        agent_root.join("config.json"),
        serde_json::json!({
            "task_mcp_bind_addr": tasks.local_addr().unwrap().to_string(),
            "browser_mcp_bind_addr": browser.local_addr().unwrap().to_string(),
        })
        .to_string(),
    )
    .unwrap();
    drop((rpc, tasks, browser));
    let stderr = root.join(format!("{name}.stderr"));
    let mut agent = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"))
        .args(["serve", "--addr", &address.to_string(), "--name", name])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("TMPDIR", root)
        .env("GITTERM_V6_CONFIG_DIR", desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &agent_root)
        .env("CLAUDE_CONFIG_DIR", provider)
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(fs::File::create(&stderr).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if let Some(status) = agent.try_wait().unwrap() {
                panic!(
                    "fixture agent exited ({status}): {}",
                    fs::read_to_string(&stderr).unwrap()
                );
            }
            if LocalAgent::read(&agent_root).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        ready.is_ok(),
        "fixture owner listener did not publish its address: {}",
        fs::read_to_string(&stderr).unwrap()
    );
    agent
}

fn backend(root: &Path) -> RemoteAgentBackend {
    RemoteAgentBackend::local_owner(
        RemoteAgentClientConfig {
            remote_id: "local-owner".into(),
            name: "This Mac's agent".into(),
            endpoint: "http://127.0.0.1:1".into(),
            token_ref: String::new(),
        },
        root.join("agent"),
        env!("CARGO_PKG_VERSION"),
    )
}

async fn read_history(backend: &RemoteAgentBackend) -> Result<(), RemoteAgentClientError> {
    let timeline = backend
        .claude_chat_history(HISTORY_ID.into())
        .await?
        .expect("the real agent read the seeded transcript");
    assert!(!timeline.is_empty());
    Ok(())
}

#[tokio::test]
async fn startup_burst_keeps_history_and_other_local_calls_available() {
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let mut agent = start(root.path(), "startup").await;
    backend(root.path())
        .handshake_from_local_desktop()
        .await
        .unwrap();

    let results = tokio::time::timeout(
        Duration::from_secs(10),
        futures_util::future::join_all((0..STARTUP_CALLS).map(|index| {
            let root = root.path();
            async move {
                let client = backend(root);
                if index >= STARTUP_CALLS - HISTORY_CALLS {
                    read_history(&client).await
                } else {
                    client.handshake().await.map(|_| ())
                }
            }
        })),
    )
    .await
    .expect("40 local requests complete");
    let failures = results.iter().filter(|result| result.is_err()).count();
    let history_failures = results[STARTUP_CALLS - HISTORY_CALLS..]
        .iter()
        .filter(|result| result.is_err())
        .count();
    eprintln!("startup burst: calls={STARTUP_CALLS} refused={failures} history_refused={history_failures}");
    agent.kill().await.unwrap();
    assert_eq!(
        failures,
        0,
        "first refusal: {:?}",
        results.iter().find_map(|result| result.as_ref().err())
    );
}

#[tokio::test]
async fn stalled_proof_shares_one_failure_with_all_waiting_callers() {
    let root = tempfile::tempdir().unwrap();
    let agent_root = root.path().join("agent");
    fs::create_dir(&agent_root).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fs::write(
        agent_root.join(ADDRESS_FILE),
        listener.local_addr().unwrap().to_string(),
    )
    .unwrap();
    fs::write(agent_root.join("token"), "fixture-token").unwrap();

    let client = backend(root.path());
    let started = tokio::time::Instant::now();
    let callers = tokio::spawn({
        let client = client.clone();
        async move {
            futures_util::future::join_all((0..STARTUP_CALLS).map(|_| client.handshake())).await
        }
    });
    let _stalled = tokio::time::timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let (terminal, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(client.attach_terminal("fixture".into(), 80, 24), async {
            drop(listener.accept().await.unwrap());
        })
    })
    .await
    .expect("a terminal attachment can open while a general proof is stalled");
    assert!(terminal.is_err());

    let results = tokio::time::timeout_at(
        started + local_owner::PROOF_TIMEOUT + Duration::from_secs(2),
        callers,
    )
    .await
    .expect("all callers see the same proof timeout")
    .unwrap();
    eprintln!("40 waiting callers completed in {:?}", started.elapsed());
    let failure = results[0].as_ref().unwrap_err();
    assert!(results
        .iter()
        .all(|result| result.as_ref().err() == Some(failure)));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );

    let (next, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(client.handshake(), async {
            drop(listener.accept().await.unwrap());
        })
    })
    .await
    .expect("a later caller starts a new connection attempt");
    assert!(next.is_err());
}

#[tokio::test]
async fn owner_transport_outlives_callers_and_recovers_after_agent_restart() {
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let agent_root = root.path().join("agent");
    let mut original = start(root.path(), "original").await;
    let original_address = LocalAgent::read(&agent_root).unwrap().address;
    let original_token = fs::read(agent_root.join("token")).unwrap();
    let client = backend(root.path());

    let first = tokio::task::spawn_blocking({
        let client = client.clone();
        move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime
                .block_on(client.handshake_from_local_desktop())
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert_eq!(first.agent_name, "original");

    let mut prs = client.watch_prs(None).await.unwrap();
    assert!(prs.message().await.unwrap().is_some());
    // Leave the PR stream open across the history call. The channel driver
    // also survived the exit of the short-lived runtime that opened it.
    tokio::time::timeout(Duration::from_secs(2), read_history(&client))
        .await
        .expect("the PR stream must not block the history read")
        .unwrap();

    original.kill().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(Some(_)) = prs.message().await {}
    })
    .await
    .expect("the old agent's PR stream closed");
    fs::remove_file(agent_root.join(ADDRESS_FILE)).unwrap();
    let mut replacement = start(root.path(), "replacement").await;
    assert_ne!(
        LocalAgent::read(&agent_root).unwrap().address,
        original_address
    );
    assert!(fs::read(agent_root.join("token")).unwrap() != original_token);
    let handshake = client.handshake_from_local_desktop().await.unwrap();
    assert_eq!(handshake.agent_name, "replacement");
    read_history(&client).await.unwrap();
    replacement.kill().await.unwrap();
}

#[tokio::test]
async fn independent_owner_connections_log_proof_limit_once_per_burst() {
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let mut process = start(root.path(), "saturation").await;
    let agent = LocalAgent::read(&root.path().join("agent")).unwrap();
    let results = tokio::time::timeout(
        Duration::from_secs(10),
        futures_util::future::join_all(
            (0..STARTUP_CALLS).map(|_| local_owner::channel_with_connection(&agent, None)),
        ),
    )
    .await
    .expect("each independent proof completed or was refused");
    let refused = results.iter().filter(|result| result.is_err()).count();
    process.kill().await.unwrap();

    let log = fs::read_to_string(root.path().join("saturation.stderr")).unwrap();
    let notice = "[agent] local owner proof limit (16 pending): refused 1 connection(s)";
    assert!(
        refused > 1,
        "the burst must saturate the listener ({refused} refusals)"
    );
    assert_eq!(log.matches(notice).count(), 1, "{log}");
    assert_eq!(
        log.matches("[agent] local owner proof limit").count(),
        1,
        "{log}"
    );
}
