use super::*;
use gitterm_core::state_lock::{StateLock, TASK_LOCK_FILE};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU16, Ordering};

fn reserve_ports() -> (TcpListener, TcpListener, TcpListener) {
    // These fixtures check real rebinds, so their addresses must stay out of
    // the default ephemeral range even after the listeners are closed. Keep a
    // third port bound so parallel test processes choose a different pair.
    // Never hand out a group twice in one process: a group another test just
    // shut down can still have connections in TIME_WAIT, which the agent's
    // own bind refuses even though these probe binds succeed.
    static NEXT: AtomicU16 = AtomicU16::new(16_000);
    loop {
        let port = NEXT.fetch_add(3, Ordering::Relaxed);
        if port > 16_252 {
            break;
        }
        let bind = || -> io::Result<_> {
            Ok((
                TcpListener::bind((Ipv4Addr::LOCALHOST, port))?,
                TcpListener::bind((Ipv4Addr::LOCALHOST, port + 1))?,
                TcpListener::bind((Ipv4Addr::LOCALHOST, port + 2))?,
            ))
        };
        match bind() {
            Ok(ports) => return ports,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => continue,
            Err(error) => panic!("reserve MCP restart test ports at {port}: {error}"),
        }
    }
    panic!("no free MCP restart test port group");
}

fn write_config(agent: &Path, task: SocketAddr, browser: SocketAddr) {
    std::fs::write(
        agent.join("config.json"),
        serde_json::to_vec(&serde_json::json!({
            "task_mcp_bind_addr": task.to_string(),
            "browser_mcp_bind_addr": browser.to_string(),
        }))
        .unwrap(),
    )
    .unwrap();
}

fn local(agent: &Path) -> Arc<LocalHost> {
    let chats = super::super::claude_chats::ClaudeChatRegistry::new(Default::default());
    LocalHost::new(&chats, agent, "fixture".into()).unwrap()
}

#[tokio::test]
async fn no_tokens_to_client() {
    use super::super::protocol::v6::{task_host_event::Message, TaskHostHello};
    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let (_held, task, browser) = reserve_ports();
    write_config(
        agent.path(),
        task.local_addr().unwrap(),
        browser.local_addr().unwrap(),
    );
    drop((task, browser));
    let local = local(agent.path());
    let owner = AgentTaskHost::start(
        desktop.path(),
        agent.path(),
        Arc::new(SessionManager::default()),
        &local,
    )
    .unwrap();
    let (send, mut events) = mpsc::unbounded_channel();
    let _link = local.register(TaskHostHello::default(), send).unwrap();
    local.snapshot();
    let Some(Message::ReplayDone(replay)) = events.recv().await.unwrap().unwrap().message else {
        panic!("a fresh local link should start with replay, without credentials");
    };
    assert!(!replay.link_generation.is_empty());
    local.set_task_host_error("fixture failure".into());
    local.set_task_host_error(String::new());
    for expected in ["fixture failure", ""] {
        assert!(matches!(events.try_recv().unwrap().unwrap().message,
            Some(Message::TaskHostErrorChanged(error)) if error == expected));
    }
    assert!(events.try_recv().is_err());
    owner.shutdown().await.unwrap();
}

fn endpoints(owner: &AgentTaskHost) -> (String, String, String, String) {
    let connection = owner.connection.lock().unwrap();
    let task = connection.as_ref().unwrap();
    (
        task.endpoint().into(),
        task.terminal_environment(None)[1].1.clone(),
        owner.browser_connection().unwrap().endpoint().into(),
        owner
            .browser_connection()
            .unwrap()
            .terminal_environment(None)[1]
            .1
            .clone(),
    )
}

async fn post(
    url: &str,
    token: &str,
    body: Value,
    session: Option<&str>,
) -> (hyper::StatusCode, hyper::HeaderMap, Value) {
    let mut request = hyper::Request::post(url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(session) = session {
        request = request.header("mcp-session-id", session);
    }
    let response = hyper::Client::new()
        .request(request.body(hyper::Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = hyper::body::to_bytes(response).await.unwrap();
    // rmcp's stateful path returns SSE even with json_response enabled.
    let value = serde_json::from_slice(&bytes)
        .ok()
        .or_else(|| {
            std::str::from_utf8(&bytes)
                .ok()?
                .lines()
                .find_map(|line| serde_json::from_str(line.strip_prefix("data:")?.trim()).ok())
        })
        .unwrap_or(Value::Null);
    (status, headers, value)
}

fn initialize() -> Value {
    serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
    }})
}

#[cfg(target_os = "macos")]
fn live_browser(root: &Path) -> (tokio::process::Child, std::path::PathBuf) {
    use std::{fs, os::unix::fs::symlink, process::Stdio};

    let profile = root.join("browser-profile");
    fs::create_dir(&profile).unwrap();
    let executable = root.join("Chromium");
    fs::copy("/bin/cat", &executable).unwrap();
    // A relocated copy cannot keep its macOS platform signature.
    assert!(std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&executable)
        .status()
        .unwrap()
        .success());
    let browser = tokio::process::Command::new(executable)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let lock = profile.join("SingletonLock");
    let singleton = std::path::PathBuf::from(format!("fixture-host-{}", browser.id().unwrap()));
    symlink(&singleton, &lock).unwrap();
    let refusal = gitterm_browser::browser_control::verify_profile_released(&profile).unwrap_err();
    assert!(refusal
        .to_string()
        .contains("refuse live browser-profile ownership"));
    (browser, singleton)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn tru150_task_host_restarts_while_an_unowned_browser_holds_the_profile() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let (mut browser, singleton) = live_browser(root.path());

    let local = local(agent.path());
    let start = || {
        AgentTaskHost::start(
            root.path(),
            agent.path(),
            Arc::new(SessionManager::default()),
            &local,
        )
        .unwrap()
    };
    let first = start();
    first
        .shutdown()
        .await
        .expect("shut down with Chrome still open");
    assert!(!agent.path().join(super::CRASH_MARKER).exists());
    assert!(!first.owns_tasks());
    drop(first);
    let second = start();
    second.shutdown().await.unwrap();
    assert!(browser.try_wait().unwrap().is_none());
    assert_eq!(
        std::fs::read_link(root.path().join("browser-profile/SingletonLock")).unwrap(),
        singleton
    );
    drop(browser.stdin.take());
    assert!(browser.wait().await.unwrap().success());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn tru150_refused_browser_profile_still_completes_task_host_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let (mut browser, _) = live_browser(root.path());
    let local = local(agent.path());
    let owner = AgentTaskHost::start(
        root.path(),
        agent.path(),
        Arc::new(SessionManager::default()),
        &local,
    )
    .unwrap();
    let marker = agent.path().join(CRASH_MARKER);
    let open_lease = |path| StateLock::try_acquire(path, TASK_LOCK_FILE).unwrap();
    assert!(marker.is_file());
    for path in [root.path(), agent.path()] {
        assert!(open_lease(path).is_none());
    }

    let result = owner.shutdown().await;
    assert!(!marker.exists(), "browser refusal left the crash marker");
    for path in [root.path(), agent.path()] {
        assert!(
            open_lease(path).is_some(),
            "task lease still held: {path:?}"
        );
    }
    result.unwrap();
    assert!(browser.try_wait().unwrap().is_none());
    drop(browser.stdin.take());
    assert!(browser.wait().await.unwrap().success());
}

#[tokio::test]
async fn tru150_fixed_endpoints_and_credentials_survive_two_host_starts() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let (_lease, task, browser) = reserve_ports();
    write_config(
        agent.path(),
        task.local_addr().unwrap(),
        browser.local_addr().unwrap(),
    );
    let local = local(agent.path());
    let start = || {
        AgentTaskHost::start(
            root.path(),
            agent.path(),
            Arc::new(SessionManager::default()),
            &local,
        )
        .unwrap()
    };
    drop((task, browser));
    let first = start();
    let before = endpoints(&first);
    assert!(before.1 != before.3);
    let init = post(&before.0, &before.1, initialize(), None).await;
    assert_eq!(init.0, hyper::StatusCode::OK);
    let old_session = init
        .1
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    post(
        &before.0,
        &before.1,
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        Some(&old_session),
    )
    .await;
    first.shutdown().await.unwrap();
    drop(first);
    // Browser cancellation closes its listener on the next runtime poll.
    tokio::task::yield_now().await;
    let second = start();
    assert!(before == endpoints(&second));
    let list = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}});
    assert_eq!(
        post(&before.0, &before.1, list.clone(), Some(&old_session))
            .await
            .0,
        hyper::StatusCode::NOT_FOUND
    );
    // This is the re-initialization sequence observed in both real CLI probes.
    let init = post(&before.0, &before.1, initialize(), None).await;
    let new_session = init.1.get("mcp-session-id").unwrap().to_str().unwrap();
    post(
        &before.0,
        &before.1,
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        Some(new_session),
    )
    .await;
    let result = post(&before.0, &before.1, list, Some(new_session)).await;
    assert_eq!(result.0, hyper::StatusCode::OK);
    assert!(result.2["result"]["tools"].is_array(), "{:?}", result.2);
    assert_eq!(
        post(&before.0, &before.3, initialize(), None).await.0,
        hyper::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&before.2, &before.1, initialize(), None).await.0,
        hyper::StatusCode::UNAUTHORIZED
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _link = local
        .register(
            super::super::protocol::v6::TaskHostHello {
                app_pid: std::process::id(),
                app_version: "fixture".into(),
                ..Default::default()
            },
            tx,
        )
        .unwrap();
    local.snapshot();
    let event = rx.recv().await.unwrap().unwrap();
    let Some(super::super::protocol::v6::task_host_event::Message::ReplayDone(replay)) =
        event.message
    else {
        panic!("first link event must be replay without MCP credentials")
    };
    local.ready().unwrap();
    local
        .set_browser_callers(&["closed".into()], &replay.link_generation)
        .unwrap();
    assert!(local.browser_terminal_caller("closed"));
    local
        .set_browser_callers(&[], &replay.link_generation)
        .unwrap();
    for caller in ["unregistered", "closed"] {
        let browser_url = format!("{}?caller={caller}", before.2);
        let init = post(&browser_url, &before.3, initialize(), None).await;
        let session = init.1.get("mcp-session-id").unwrap().to_str().unwrap();
        post(
            &browser_url,
            &before.3,
            serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            Some(session),
        )
        .await;
        let denied = post(&browser_url, &before.3, serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_status","arguments":{}}}), Some(session)).await;
        assert_eq!(denied.2["result"]["isError"], true);
    }
    second.shutdown().await.unwrap();
}

#[tokio::test]
async fn stage6_either_occupied_port_leaves_the_other_service_running() {
    for browser_busy in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let (_lease, task_port, browser_port) = reserve_ports();
        let task = task_port.local_addr().unwrap();
        let browser = browser_port.local_addr().unwrap();
        write_config(agent.path(), task, browser);
        let (name, busy_addr, busy, available) = if browser_busy {
            ("browser_mcp", browser, browser_port, task_port)
        } else {
            ("task_mcp", task, task_port, browser_port)
        };
        let os_error = TcpListener::bind(busy_addr).unwrap_err().to_string();
        let local = local(agent.path());
        drop(available);
        let host = AgentTaskHost::start(
            root.path(),
            agent.path(),
            Arc::new(SessionManager::default()),
            &local,
        )
        .unwrap();
        let statuses = host.readiness();
        let failure = statuses.iter().find(|status| status.name == name).unwrap();
        assert_eq!(failure.reason, "port_in_use");
        assert!(failure.error.contains(&busy_addr.to_string()));
        assert!(failure.error.contains(&os_error));
        assert!(statuses
            .iter()
            .filter(|status| status.name != name)
            .all(|status| status.ready));
        assert_eq!(local.owns_tasks(), browser_busy);
        assert!(StateLock::try_acquire(root.path(), TASK_LOCK_FILE)
            .unwrap()
            .is_none());

        drop(busy);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while host.readiness().iter().any(|status| !status.ready) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(local.owns_tasks());
        assert_eq!(endpoints(&host).0, format!("http://{task}/mcp"));
        assert_eq!(endpoints(&host).2, format!("http://{browser}/mcp"));
        host.shutdown().await.unwrap();
    }
}
