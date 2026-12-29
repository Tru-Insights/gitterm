#![cfg(unix)]
use gitterm_core::task_commands::mcp_protocol::*;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::mpsc,
};

struct Fixture {
    root: tempfile::TempDir,
    agy: PathBuf,
    trace: PathBuf,
    brief: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let agy = root.path().join("fake agy");
        std::fs::write(&agy, include_str!("fixtures/acp-worker/agy.py")).unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o700)).unwrap();
        let trace = root.path().join("trace.jsonl");
        let brief = root.path().join("brief.md");
        std::fs::write(&brief, "synthetic initial brief").unwrap();
        Self {
            root,
            agy,
            trace,
            brief,
        }
    }
    fn command(&self, endpoint: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gitterm-v6-agent"));
        cmd.arg("acp-worker")
            .arg("--agy")
            .arg(&self.agy)
            .arg("--model")
            .arg("gemini-4-neon-high")
            .arg("--effort")
            .arg("high")
            .arg("--add-dir")
            .arg(self.root.path().join("extra one"))
            .arg("--add-dir")
            .arg(self.root.path().join("extra two"))
            .arg("--brief-file")
            .arg(&self.brief)
            .current_dir(self.root.path())
            .env(
                TASK_MCP_URL_ENV,
                format!("{endpoint}/mcp?caller=fixture-session"),
            )
            .env(TASK_MCP_TOKEN_ENV, "fixture-task-secret")
            .env(
                BROWSER_MCP_URL_ENV,
                format!("{endpoint}/browser?caller=fixture-session"),
            )
            .env(BROWSER_MCP_TOKEN_ENV, "fixture-browser-secret")
            .env(
                WORKER_NOTIFY_URL_ENV,
                format!("{endpoint}/notify?task_id=fixture-task&session_id=fixture-session"),
            )
            .env("GITTERM_V6_CONFIG_DIR", self.root.path())
            .env("ACP_WORKER_TRACE", &self.trace)
            .env_remove("ACP_WORKER_FAIL")
            .env_remove(ACP_WORKER_AUTO_REPORT_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }
    fn frames(&self) -> Vec<Value> {
        frames(&self.trace)
    }
}
fn frames(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
async fn mock_http() -> (
    String,
    mpsc::UnboundedReceiver<(String, Value)>,
    tokio::task::JoinHandle<()>,
) {
    mock_http_with_replies(&["{}"]).await
}

async fn mock_http_with_replies(
    responses: &'static [&'static str],
) -> (
    String,
    mpsc::UnboundedReceiver<(String, Value)>,
    tokio::task::JoinHandle<()>,
) {
    mock_http_with_statuses(responses.iter().map(|body| ("200 OK", *body)).collect()).await
}

async fn mock_http_with_statuses(
    responses: Vec<(&'static str, &'static str)>,
) -> (
    String,
    mpsc::UnboundedReceiver<(String, Value)>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let mut responses = responses.into_iter();
        let mut unanswered = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut byte = [0];
                stream.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let headers = String::from_utf8(request).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    line.to_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_string)
                })
                .unwrap()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            let (status, response) = responses.next().unwrap_or(("200 OK", "{}"));
            if status.is_empty() {
                unanswered.push(stream);
            } else {
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            tx.send((headers, serde_json::from_slice(&body).unwrap()))
                .unwrap();
        }
    });
    (endpoint, rx, server)
}

#[tokio::test]
async fn acp_worker_retries_failed_and_unanswered_notifications_for_the_same_turn() {
    let fixture = Fixture::new();
    let (endpoint, mut notifications, server) = mock_http_with_statuses(vec![
        ("502 Bad Gateway", "{}"),
        ("", ""),
        ("200 OK", r#"{"acp_action":"report"}"#),
        ("200 OK", r#"{"acp_action":"close"}"#),
    ])
    .await;
    let mut child = fixture
        .command(&endpoint)
        .env(ACP_WORKER_AUTO_REPORT_ENV, "1")
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take().unwrap();
    let result = output(child).await;
    assert!(result.status.success(), "{result:?}");

    let first = notifications.try_recv().unwrap();
    assert_eq!(notifications.try_recv().unwrap(), first);
    assert_eq!(notifications.try_recv().unwrap(), first);
    let (_, followup) = notifications.try_recv().unwrap();
    assert_eq!(first.1["acp"]["after_report_prompt"], false);
    assert_eq!(followup["acp"]["after_report_prompt"], true);
    assert!(notifications.try_recv().is_err());
    let frames = fixture.frames();
    assert_eq!(
        frames
            .iter()
            .filter(|f| f["method"] == "session/prompt")
            .count(),
        2
    );
    assert_reaped(&frames[0]["pid"]);
    server.abort();
}

#[tokio::test]
async fn acp_worker_prompts_once_when_the_host_requests_a_missing_report() {
    let fixture = Fixture::new();
    let (endpoint, mut notifications, server) =
        mock_http_with_replies(&[r#"{"acp_action":"report"}"#, r#"{"acp_action":"close"}"#]).await;
    let mut child = fixture
        .command(&endpoint)
        .env(ACP_WORKER_AUTO_REPORT_ENV, "1")
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take().unwrap();
    let result = output(child).await;
    assert!(result.status.success());
    let prompts: Vec<_> = fixture
        .frames()
        .into_iter()
        .filter(|frame| frame["method"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert_eq!(
        prompts[0]["params"]["sessionId"],
        prompts[1]["params"]["sessionId"]
    );
    assert!(prompts[1]["params"]["prompt"][0]["text"]
        .as_str()
        .unwrap()
        .contains("task_update_handoff"));
    let (_, first) = notifications.try_recv().unwrap();
    let (_, second) = notifications.try_recv().unwrap();
    assert_eq!(first["acp"]["after_report_prompt"], false);
    assert_eq!(second["acp"]["after_report_prompt"], true);
    assert_eq!(second["acp"]["end"]["last_message"], "synthetic answer");
    assert!(notifications.try_recv().is_err());
    assert_reaped(&fixture.frames()[0]["pid"]);
    server.abort();
}

#[tokio::test]
async fn acp_worker_waits_for_the_prompt_reply_while_a_tool_runs() {
    let fixture = Fixture::new();
    let release = fixture.root.path().join("release-tool");
    let (endpoint, mut notifications, server) =
        mock_http_with_replies(&[r#"{"acp_action":"close"}"#]).await;
    let mut child = fixture
        .command(&endpoint)
        .env(ACP_WORKER_AUTO_REPORT_ENV, "1")
        .env("ACP_WORKER_FAIL", "long-tool")
        .env("ACP_WORKER_TOOL_RELEASE", &release)
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take().unwrap();
    wait_for_peer(&fixture, |frame| frame["tool_running"] == true).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), notifications.recv())
            .await
            .is_err()
    );
    assert!(child.try_wait().unwrap().is_none());
    std::fs::write(release, "").unwrap();
    assert!(output(child).await.status.success());
    let (_, body) = notifications.try_recv().unwrap();
    assert_eq!(body["acp"]["end"]["last_message"], "Tool finished");
    assert_eq!(
        fixture
            .frames()
            .iter()
            .filter(|f| f["method"] == "session/prompt")
            .count(),
        1
    );
    assert_reaped(&fixture.frames()[0]["pid"]);
    server.abort();
}

#[tokio::test]
async fn acp_worker_forwards_error_refusal_and_cancel_as_distinct_outcomes() {
    for (behavior, state, diagnostic) in [
        ("turn-error", "failed", "synthetic turn error"),
        ("refusal", "failed", "The model refused to continue."),
        ("cancelled", "interrupted", ""),
    ] {
        let fixture = Fixture::new();
        let (endpoint, mut notifications, server) =
            mock_http_with_replies(&[r#"{"acp_action":"close"}"#]).await;
        let mut child = fixture
            .command(&endpoint)
            .env(ACP_WORKER_AUTO_REPORT_ENV, "1")
            .env("ACP_WORKER_FAIL", behavior)
            .spawn()
            .unwrap();
        let _stdin = child.stdin.take().unwrap();
        assert!(output(child).await.status.success());
        let (_, body) = notifications.try_recv().unwrap();
        let status = &body["acp"]["end"]["status"];
        assert_eq!(status["state"], state);
        if !diagnostic.is_empty() {
            assert!(
                status["message"].as_str().unwrap().contains(diagnostic),
                "{status}"
            );
        }
        assert!(notifications.try_recv().is_err());
        assert_eq!(
            fixture
                .frames()
                .iter()
                .filter(|f| f["method"] == "session/prompt")
                .count(),
            1
        );
        assert_reaped(&fixture.frames()[0]["pid"]);
        server.abort();
    }
}
async fn notification(rx: &mut mpsc::UnboundedReceiver<(String, Value)>) {
    let (headers, body) = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        headers
            .starts_with("POST /notify?task_id=fixture-task&session_id=fixture-session HTTP/1.1"),
        "{headers}"
    );
    assert!(headers
        .to_lowercase()
        .contains("authorization: bearer fixture-task-secret\r\n"));
    assert_eq!(body, json!({"type":"agent-turn-complete"}));
}
async fn output(child: Child) -> std::process::Output {
    tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("worker did not exit")
        .unwrap()
}

async fn wait_for_peer(fixture: &Fixture, predicate: impl Fn(&Value) -> bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let trace = std::fs::read_to_string(&fixture.trace).unwrap_or_default();
            if trace
                .split_inclusive('\n')
                .filter(|line| line.ends_with('\n'))
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|frame| predicate(&frame))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fake ACP peer did not reach the expected state");
}
fn assert_reaped(pid: &Value) {
    assert_eq!(
        unsafe { libc::kill(pid.as_i64().unwrap() as i32, 0) },
        -1,
        "fake agy is still alive"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[tokio::test]
async fn acp_worker_brief_followup_permissions_notify_and_sigterm_reaps_child() {
    let fixture = Fixture::new();
    let (endpoint, mut notifications, server) = mock_http().await;
    let mut child = fixture
        .command(&endpoint)
        .arg("--auto-approve")
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    notification(&mut notifications).await;
    stdin.write_all(b"synthetic follow-up\n").await.unwrap();
    notification(&mut notifications).await;
    let pid = child.id().unwrap();
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    let result = output(child).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    for text in [
        "Antigravity ready",
        "synthetic thinking",
        "synthetic answer",
        "Synthetic tool",
        "turn complete",
        "> ",
    ] {
        assert!(stdout.contains(text), "{stdout}");
    }
    assert!(!stdout.contains("fixture-task-secret") && !stdout.contains("fixture-browser-secret"));
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(!stderr.contains("fixture-task-secret") && !stderr.contains("fixture-browser-secret"));
    let frames = fixture.frames();
    assert_eq!(
        frames[0]["args"],
        json!([
            "acp",
            "--dangerously-skip-permissions",
            "--add-dir",
            fixture.root.path().join("extra one"),
            "--add-dir",
            fixture.root.path().join("extra two")
        ])
    );
    assert!(frames[0]["env"]
        .as_object()
        .unwrap()
        .values()
        .all(Value::is_null));
    let new = frames
        .iter()
        .find(|f| f["method"] == "session/new")
        .unwrap();
    let servers = new["params"]["mcpServers"].as_array().unwrap();
    assert_eq!(servers.len(), 2);
    for (server, name, suffix, secret) in [
        (
            &servers[0],
            "gitterm-tasks",
            "/mcp?caller=fixture-session",
            "fixture-task-secret",
        ),
        (
            &servers[1],
            "gitterm-browser",
            "/browser?caller=fixture-session",
            "fixture-browser-secret",
        ),
    ] {
        assert_eq!(server["name"], name); // Existing Antigravity ACP wire-name normalization.
        assert_eq!(server["url"], format!("{endpoint}{suffix}"));
        assert_eq!(
            server["headers"],
            json!([{"name":"Authorization", "value":format!("Bearer {secret}")}])
        );
    }
    let model = frames
        .iter()
        .find(|f| f["method"] == "session/set_model")
        .unwrap();
    assert_eq!(model["params"]["modelId"], "gemini-4-neon-high");
    let effort = frames
        .iter()
        .find(|f| f["method"] == "session/set_config_option")
        .unwrap();
    assert_eq!(effort["params"]["configId"], "thought_level");
    assert_eq!(effort["params"]["value"], "high");
    let prompts: Vec<_> = frames
        .iter()
        .filter(|f| f["method"] == "session/prompt")
        .map(|f| f["params"]["prompt"][0]["text"].clone())
        .collect();
    assert_eq!(
        prompts,
        json!(["synthetic initial brief", "synthetic follow-up"])
            .as_array()
            .unwrap()
            .clone()
    );
    let decisions: Vec<_> = frames
        .iter()
        .filter(|f| {
            f["id"]
                .as_str()
                .is_some_and(|s| s.starts_with("permission-"))
        })
        .collect();
    assert_eq!(decisions.len(), 2);
    for decision in decisions {
        assert_eq!(
            decision["result"]["outcome"],
            json!({"outcome":"selected", "optionId":"allow"})
        );
    }
    assert_eq!(frames.last().unwrap()["eof"], true);
    assert_reaped(&frames[0]["pid"]);
    server.abort();
}

#[tokio::test]
async fn acp_worker_denies_without_auto_approve_and_finishes_brief_before_eof_shutdown() {
    let fixture = Fixture::new();
    let (endpoint, mut notifications, server) = mock_http().await;
    let mut child = fixture.command(&endpoint).spawn().unwrap();
    drop(child.stdin.take());
    let result = output(child).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    notification(&mut notifications).await;
    let frames = fixture.frames();
    assert!(!frames[0]["args"]
        .as_array()
        .unwrap()
        .contains(&json!("--dangerously-skip-permissions")));
    let decision = frames.iter().find(|f| f["id"] == "permission-1").unwrap();
    assert_eq!(
        decision["result"]["outcome"],
        json!({"outcome":"selected", "optionId":"deny"})
    );
    assert_eq!(frames.last().unwrap()["eof"], true);
    assert_reaped(&frames[0]["pid"]);
    server.abort();
}

#[tokio::test]
async fn acp_worker_fails_closed_before_spawning_on_invalid_credentials_urls_or_brief() {
    for (key, value) in [
        (TASK_MCP_TOKEN_ENV, None),
        (TASK_MCP_TOKEN_ENV, Some("")),
        (TASK_MCP_URL_ENV, None),
        (TASK_MCP_URL_ENV, Some(" ")),
        (TASK_MCP_URL_ENV, Some("http://example.com/mcp")),
        (TASK_MCP_URL_ENV, Some("https://127.0.0.1/mcp")),
        (BROWSER_MCP_TOKEN_ENV, None),
        (BROWSER_MCP_URL_ENV, None),
        (BROWSER_MCP_TOKEN_ENV, Some("")),
        (BROWSER_MCP_URL_ENV, Some("http://example.com/browser")),
        (WORKER_NOTIFY_URL_ENV, Some("http://example.com/notify")),
    ] {
        let fixture = Fixture::new();
        let mut cmd = fixture.command("http://127.0.0.1:1");
        match value {
            Some(value) => {
                cmd.env(key, value);
            }
            None => {
                cmd.env_remove(key);
            }
        }
        let result = output(cmd.spawn().unwrap()).await;
        assert!(!result.status.success(), "accepted {key} {value:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains(key));
        assert!(
            !fixture.trace.exists(),
            "spawned fake agy for invalid {key}"
        );
    }
    for contents in [None, Some("")] {
        let fixture = Fixture::new();
        match contents {
            None => std::fs::remove_file(&fixture.brief).unwrap(),
            Some(text) => std::fs::write(&fixture.brief, text).unwrap(),
        }
        let result = output(fixture.command("http://127.0.0.1:1").spawn().unwrap()).await;
        assert!(!result.status.success());
        assert!(!fixture.trace.exists());
    }
}

#[tokio::test]
async fn acp_worker_startup_failure_is_nonzero_and_reaps_child() {
    for failure in ["handshake", "exit"] {
        let fixture = Fixture::new();
        let mut cmd = fixture.command("http://127.0.0.1:1");
        cmd.env("ACP_WORKER_FAIL", failure)
            .env_remove(WORKER_NOTIFY_URL_ENV);
        let result = output(cmd.spawn().unwrap()).await;
        assert!(!result.status.success());
        assert_reaped(&fixture.frames()[0]["pid"]);
    }

    use std::os::unix::process::ExitStatusExt;
    let fixture = Fixture::new();
    let child = fixture
        .command("http://127.0.0.1:1")
        .env("ACP_WORKER_FAIL", "stall-handshake")
        .spawn()
        .unwrap();
    wait_for_peer(&fixture, |frame| frame["method"] == "initialize").await;
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGINT) },
        0
    );
    let result = output(child).await;
    assert!(
        !result.status.success(),
        "the ACP handshake never completed"
    );
    assert_eq!(
        result.status.signal(),
        None,
        "SIGINT killed the worker directly"
    );
    assert!(fixture.frames().last().unwrap()["eof"] == true);
    assert_reaped(&fixture.frames()[0]["pid"]);
}

#[tokio::test]
async fn acp_worker_browser_and_notify_are_optional_and_bare_agy_resolves_on_path() {
    let fixture = Fixture::new();
    let mut cmd = fixture.command("http://localhost:1");
    cmd.arg("--agy")
        .arg("fake agy")
        .env(
            "PATH",
            format!(
                "{}:{}",
                fixture.root.path().display(),
                std::env::var("PATH").unwrap()
            ),
        )
        .env_remove(BROWSER_MCP_URL_ENV)
        .env_remove(BROWSER_MCP_TOKEN_ENV)
        .env_remove(WORKER_NOTIFY_URL_ENV);
    let mut child = cmd.spawn().unwrap();
    drop(child.stdin.take());
    let result = output(child).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let frames = fixture.frames();
    let new = frames
        .iter()
        .find(|f| f["method"] == "session/new")
        .unwrap();
    let servers = new["params"]["mcpServers"].as_array().unwrap();
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["name"], "gitterm-tasks");
    assert_reaped(&frames[0]["pid"]);
}

#[tokio::test]
async fn acp_worker_redacts_reflected_mcp_headers_from_logs_errors_and_turn_status() {
    for (behavior, diagnostic) in [
        ("reflect-error", "reflected startup error:"),
        ("reflect-failed-turn", "reflected failed turn:"),
    ] {
        let fixture = Fixture::new();
        let child = fixture
            .command("http://127.0.0.1:1")
            .env("ACP_WORKER_FAIL", behavior)
            .env_remove(WORKER_NOTIFY_URL_ENV)
            .spawn()
            .unwrap();
        let result = output(child).await;
        let stdout = String::from_utf8_lossy(&result.stdout);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("reflected stderr: <redacted> / <redacted>"),
            "{stderr}"
        );
        let redacted = format!("{diagnostic} <redacted> / <redacted>");
        assert!(stderr.contains(&redacted), "{stderr}");
        if behavior == "reflect-failed-turn" {
            assert!(stdout.contains(&redacted), "{stdout}");
        }
        for secret in ["fixture-task-secret", "fixture-browser-secret"] {
            assert!(!stdout.contains(secret), "exposed credential in stdout");
            assert!(!stderr.contains(secret), "exposed credential in stderr");
        }
        assert_reaped(&fixture.frames()[0]["pid"]);
    }
}

const REFLECTED_TASK_TOKEN: &str = "task-token-3f3dba84-9e12-41f1-8b3e-069058290e04";
const REFLECTED_BROWSER_TOKEN: &str = "browser-token-7ee02aea-cb8f-4418-b3db-3e16fade22a4";

fn assert_no_reflected_credentials(text: &str) {
    for token in [REFLECTED_TASK_TOKEN, REFLECTED_BROWSER_TOKEN] {
        // Check a prefix too: the old formatter exposed only part of the token.
        assert!(!text.contains(&token[..18]), "exposed credential prefix");
    }
}

#[tokio::test]
async fn acp_worker_redacts_reflected_updates_and_rpc_error_data() {
    for behavior in [
        "reflect-startup-data",
        "reflect-setup-data",
        "reflect-updates",
    ] {
        let fixture = Fixture::new();
        let child = fixture
            .command("http://127.0.0.1:1")
            .env(TASK_MCP_TOKEN_ENV, REFLECTED_TASK_TOKEN)
            .env(BROWSER_MCP_TOKEN_ENV, REFLECTED_BROWSER_TOKEN)
            .env("ACP_WORKER_FAIL", behavior)
            .env_remove(WORKER_NOTIFY_URL_ENV)
            .spawn()
            .unwrap();
        let result = output(child).await;
        let stdout = String::from_utf8_lossy(&result.stdout);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_no_reflected_credentials(&stdout);
        assert_no_reflected_credentials(&stderr);
        if behavior == "reflect-updates" {
            assert!(
                stdout.contains("message: <redacted> / <redacted>"),
                "{stdout}"
            );
            assert!(
                stdout.contains(r#""reflection": String("<redacted> / <redacted>")"#),
                "{stdout}"
            );
            assert!(
                stdout
                    .lines()
                    .any(|line| line.contains("reflected prompt data")
                        && line.contains("<redacted>")),
                "{stdout}"
            );
            assert!(
                stderr.contains(r#""malformed":"<redacted> / <redacted>""#),
                "{stderr}",
            );
        } else {
            let expected = behavior.replace("reflect-", "reflected ").replace('-', " ");
            assert!(
                stderr
                    .lines()
                    .any(|line| line.contains(&expected) && line.contains("<redacted>")),
                "{stderr}"
            );
        }
        assert_reaped(&fixture.frames()[0]["pid"]);
    }
}

#[tokio::test]
async fn acp_worker_fixture_redacts_the_shared_interactive_harness_events() {
    use gitterm_core::{
        chat::types::{
            AcpAgent, HarnessCommand, HarnessEvent, ItemKind, RuntimeDecision, TurnStatus,
            UserPrompt,
        },
        harness::{
            acp::{run_session_harness, AcpMcpServer},
            acp_launch::{local_launch, AcpSessionConfig},
        },
    };
    let fixture = Fixture::new();
    let config = AcpSessionConfig {
        agent: AcpAgent::Antigravity,
        cwd: fixture.root.path().to_path_buf(),
        resume: None,
        model: Some("gemini-4-neon-high".into()),
        mode: None,
        effort: None,
        mcp_servers: [
            ("gitterm-tasks", REFLECTED_TASK_TOKEN),
            ("gitterm-browser", REFLECTED_BROWSER_TOKEN),
        ]
        .map(|(name, token)| AcpMcpServer {
            name: name.into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("Authorization".into(), format!("Bearer {token}"))],
        })
        .to_vec(),
        env: vec![
            ("ACP_WORKER_FAIL".into(), "reflect-interactive".into()),
            (
                "ACP_WORKER_TRACE".into(),
                fixture.trace.to_string_lossy().into_owned(),
            ),
        ],
        env_remove: Vec::new(),
        add_dirs: Vec::new(),
        dangerously_skip_permissions: false,
        wire_log_dir: None,
        guidelines: None,
        snapshot_facts_dir: None,
    };
    let (commands, rx) = mpsc::unbounded_channel();
    let (tx, mut events) = mpsc::unbounded_channel();
    let session = tokio::spawn(run_session_harness(
        local_launch(
            env!("CARGO_PKG_VERSION"),
            config,
            fixture.agy.clone(),
            Box::new(gitterm::turn_snapshots::Recorder::default()),
        ),
        rx,
        tx,
    ));
    let (mut message, mut tool, mut permission, mut setup) = (false, false, false, false);
    tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(event) = events.recv().await {
            assert_no_reflected_credentials(&serde_json::to_string(&event).unwrap());
            match event {
                HarnessEvent::Error(error) if error.contains("reflected setup data") => {
                    assert!(error.contains("<redacted>"), "{error}");
                    setup = true;
                }
                HarnessEvent::Ready { .. } => commands
                    .send(HarnessCommand::SendUserMessage(UserPrompt {
                        text: "Inspect fixture".into(),
                        images: Vec::new(),
                        id: None,
                    }))
                    .unwrap(),
                HarnessEvent::TextDelta(text) => {
                    assert_eq!(text, "message: <redacted> / <redacted>");
                    message = true;
                }
                HarnessEvent::ItemStarted {
                    id,
                    kind: ItemKind::ToolCall { input, .. },
                } => {
                    if id == "reflected-tool" {
                        assert_eq!(input["reflection"], "<redacted> / <redacted>");
                        tool = true;
                    }
                }
                HarnessEvent::RuntimeRequest {
                    request_id,
                    tool_use_id,
                    ..
                } => {
                    assert_eq!(tool_use_id, "reflected-permission");
                    permission = true;
                    commands
                        .send(HarnessCommand::Answer {
                            request_id,
                            decision: RuntimeDecision::Deny {
                                message: "Synthetic denial".into(),
                            },
                        })
                        .unwrap();
                }
                HarnessEvent::TurnCompleted {
                    status: TurnStatus::Failed(error),
                    ..
                } => {
                    assert!(
                        error.contains("reflected prompt data") && error.contains("<redacted>"),
                        "{error}"
                    );
                    break;
                }
                _ => {}
            }
        }
        assert!(message && tool && permission && setup);
        drop(commands);
        session.await.unwrap();
    })
    .await
    .expect("shared ACP harness stalled");
    assert_reaped(&fixture.frames()[0]["pid"]);
}

#[tokio::test]
async fn acp_worker_sigterm_interrupts_blocked_prompt_write_and_reaps_child() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.brief, "x".repeat(1024 * 1024)).unwrap();
    let child = fixture
        .command("http://127.0.0.1:1")
        .env("ACP_WORKER_FAIL", "stall-prompt")
        .env_remove(WORKER_NOTIFY_URL_ENV)
        .spawn()
        .unwrap();
    wait_for_peer(&fixture, |frame| frame["blocked_prompt"] == true).await;
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    let result = tokio::time::timeout(Duration::from_secs(8), child.wait_with_output())
        .await
        .expect("SIGTERM did not stop a worker with a blocked ACP write")
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_reaped(&fixture.frames()[0]["pid"]);
}

#[tokio::test]
async fn acp_worker_eof_reaps_child_even_when_initial_brief_write_stalls() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.brief, "x".repeat(1024 * 1024)).unwrap();
    let mut child = fixture
        .command("http://127.0.0.1:1")
        .env("ACP_WORKER_FAIL", "stall-prompt")
        .env_remove(WORKER_NOTIFY_URL_ENV)
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    wait_for_peer(&fixture, |frame| frame["blocked_prompt"] == true).await;
    let result = tokio::time::timeout(Duration::from_secs(13), child.wait_with_output())
        .await
        .expect("EOF did not stop a worker with a blocked ACP write")
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("timed out writing"));
    assert_reaped(&fixture.frames()[0]["pid"]);
}
