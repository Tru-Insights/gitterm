//! PTY adapter for process-scoped Antigravity task MCP sessions.
use gitterm_core::{
    chat::types::{HarnessCommand, HarnessEvent, RuntimeDecision, TurnStatus},
    harness::{
        acp::{run_worker_session_harness, AcpAgent, AcpMcpServer},
        acp_launch::{self, AcpSessionConfig},
    },
    task_commands::mcp_protocol::*,
    task_mcp::{AcpWorkerAction, AcpWorkerTurn},
    tasks::{AcpWorkerTurnEnd, ACP_WORKER_TURN_TEXT_MAX_BYTES},
};
use std::{
    error::Error,
    io::{BufRead, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{sleep_until, timeout_at, Instant},
};

type WorkerError = Box<dyn Error + Send + Sync>;

const REPORT_PROMPT: &str = "Your turn ended without a final handoff. Use the GitTerm tasks MCP \
    tool task_update_handoff now to report status done or blocked for this task, with a concise \
    summary. Use the task and session IDs from the brief. Then end your turn.";

#[derive(Default)]
struct Options {
    agy: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    add_dirs: Vec<PathBuf>,
    brief_file: Option<PathBuf>,
    auto_approve: bool,
}

impl Options {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, WorkerError> {
        let mut options = Self::default();
        let mut args = args;
        while let Some(arg) = args.next() {
            if arg == "--auto-approve" {
                options.auto_approve = true;
                continue;
            }
            let value = args
                .next()
                .ok_or_else(|| format!("{arg} requires a value"))?;
            match arg.as_str() {
                "--agy" => options.agy = Some(value),
                "--model" => options.model = Some(value),
                "--effort" => options.effort = Some(value),
                "--add-dir" => options.add_dirs.push(value.into()),
                "--brief-file" => options.brief_file = Some(value.into()),
                _ => return Err("unknown acp-worker option".into()),
            }
        }
        Ok(options)
    }
}

fn required_env(name: &str) -> Result<String, WorkerError> {
    std::env::var(name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{name} must be non-empty").into())
}

fn loopback_url(value: &str, name: &str) -> Result<String, WorkerError> {
    let url = url::Url::parse(value).map_err(|_| format!("{name} must be an http loopback URL"))?;
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
    {
        return Err(format!("{name} must be an http loopback URL").into());
    }
    Ok(url.to_string())
}

fn mcp_server(name: &str, url: String, token: &str) -> AcpMcpServer {
    AcpMcpServer {
        name: name.into(),
        url,
        headers: vec![("Authorization".into(), format!("Bearer {token}"))],
    }
}

async fn notify(
    url: &str,
    token: &str,
    turn: Option<AcpWorkerTurn>,
) -> Result<Option<AcpWorkerAction>, WorkerError> {
    let mut payload = serde_json::json!({"type":"agent-turn-complete"});
    if let Some(turn) = &turn {
        payload["acp"] = serde_json::to_value(turn)?;
    }
    let payload = hyper::body::Bytes::from(payload.to_string());
    let client = hyper::Client::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut backoff = Duration::from_millis(200);
    loop {
        let request = hyper::Request::post(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(hyper::Body::from(payload.clone()))?;
        let attempt_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
        let result: Result<Option<AcpWorkerAction>, WorkerError> =
            timeout_at(attempt_deadline, async {
                let response = client.request(request).await?;
                if !response.status().is_success() {
                    return Err("worker notify returned an unsuccessful status".into());
                }
                let body = hyper::body::to_bytes(response.into_body()).await?;
                if turn.is_some() {
                    #[derive(serde::Deserialize)]
                    struct Reply {
                        acp_action: AcpWorkerAction,
                    }
                    let reply: Reply = serde_json::from_slice(&body)?;
                    Ok(Some(reply.acp_action))
                } else {
                    Ok(None)
                }
            })
            .await
            .unwrap_or_else(|_| Err("worker notify timed out".into()));
        if result.is_ok() || Instant::now() + backoff >= deadline {
            return result;
        }
        sleep_until(Instant::now() + backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(1));
    }
}

// Register both Unix handlers before returning the future. The ACP child
// can start running as soon as the harness is spawned on another thread.
fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async {
            let _ = tokio::signal::ctrl_c().await;
        })
    }
}

pub async fn run(args: impl Iterator<Item = String>) -> Result<(), WorkerError> {
    let options = Options::parse(args)?;
    let task_url = loopback_url(&required_env(TASK_MCP_URL_ENV)?, TASK_MCP_URL_ENV)?;
    let task_token = required_env(TASK_MCP_TOKEN_ENV)?;
    let mut servers = vec![mcp_server("gitterm_tasks", task_url, &task_token)];
    let browser_token = if std::env::var_os(BROWSER_MCP_URL_ENV).is_some()
        || std::env::var_os(BROWSER_MCP_TOKEN_ENV).is_some()
    {
        let url = loopback_url(&required_env(BROWSER_MCP_URL_ENV)?, BROWSER_MCP_URL_ENV)?;
        let token = required_env(BROWSER_MCP_TOKEN_ENV)?;
        servers.push(mcp_server("gitterm_browser", url, &token));
        Some(token)
    } else {
        None
    };
    let notify_url = std::env::var_os(WORKER_NOTIFY_URL_ENV)
        .map(|_| {
            required_env(WORKER_NOTIFY_URL_ENV)
                .and_then(|url| loopback_url(&url, WORKER_NOTIFY_URL_ENV))
        })
        .transpose()?;
    let mut auto_report = std::env::var(ACP_WORKER_AUTO_REPORT_ENV).as_deref() == Ok("1");
    if auto_report && notify_url.is_none() {
        return Err("ACP worker reporting requires its notify endpoint".into());
    }
    let brief = options
        .brief_file
        .as_ref()
        .map(|path| {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("read brief {}: {e}", path.display()))?;
            if text.trim().is_empty() {
                return Err(format!("brief {} is empty", path.display()));
            }
            Ok(text)
        })
        .transpose()?;
    let agy = options.agy.as_deref().ok_or("--agy is required")?;
    let program = if agy.contains(['/', '\\']) {
        PathBuf::from(agy)
    } else {
        acp_launch::resolve_program(agy)?
    };
    let config = AcpSessionConfig {
        snapshot_facts_dir: None,
        agent: AcpAgent::Antigravity,
        cwd: std::env::current_dir()?,
        resume: None,
        model: options.model,
        mode: None,
        effort: options.effort,
        mcp_servers: servers,
        env: Vec::new(),
        env_remove: [
            TASK_MCP_TOKEN_ENV,
            BROWSER_MCP_TOKEN_ENV,
            WORKER_NOTIFY_URL_ENV,
            ACP_WORKER_AUTO_REPORT_ENV,
        ]
        .map(str::to_string)
        .to_vec(),
        add_dirs: options.add_dirs,
        dangerously_skip_permissions: options.auto_approve,
        wire_log_dir: None,
        guidelines: None,
    };
    // The host drains the worker PTY, and AgentWorkerTerminals::terminate kills the whole process group.
    let signal = shutdown_signal()?;
    tokio::pin!(signal);
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (stop, shutdown) = oneshot::channel();
    let mut stop = Some(stop);
    let harness = tokio::spawn(run_worker_session_harness(
        acp_launch::local_launch(
            env!("CARGO_PKG_VERSION"),
            config,
            program,
            Box::new(gitterm::turn_snapshots::Recorder::default()),
        ),
        command_rx,
        events,
        shutdown,
    ));
    let (input, mut input_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            if input.send(line).is_err() {
                break;
            }
        }
    });
    let mut ready = false;
    let mut pending = 0usize;
    let mut eof = false;
    let mut stopping = false;
    let mut failed = false;
    let mut brief = brief;
    let mut after_report_prompt = false;
    let mut answer = String::new();
    let mut last_message = String::new();
    let outcome: Result<(), WorkerError> = async {
        loop {
            if !stopping && eof && ready && pending == 0 {
                commands.send(HarnessCommand::Shutdown)?;
                stopping = true;
            }
            tokio::select! {
                _ = &mut signal, if !stopping => {
                    drop(stop.take());
                    stopping = true;
                }
                line = input_rx.recv(), if ready && !eof && !stopping && (!auto_report || pending == 0) => {
                    match line {
                        Some(Ok(line)) if !line.trim().is_empty() => {
                            commands.send(HarnessCommand::SendUserMessage(line.into()))?;
                            pending += 1;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) => { eprintln!("acp-worker: stdin read failed"); failed = true; eof = true; }
                        None => eof = true,
                    }
                }
                event = event_rx.recv() => {
                    let Some(event) = event else { failed = true; break };
                    match event {
                        HarnessEvent::Ready { .. } if !stopping => {
                            ready = true;
                            println!("[Antigravity ready]");
                            if let Some(brief) = brief.take() {
                                commands.send(HarnessCommand::SendUserMessage(brief.into()))?;
                                pending += 1;
                            }
                        }
                        HarnessEvent::TextDelta(text) => {
                            if auto_report {
                                let remaining = ACP_WORKER_TURN_TEXT_MAX_BYTES.saturating_sub(answer.len());
                                answer.push_str(&text[..text.floor_char_boundary(remaining.min(text.len()))]);
                            }
                            print!("{text}");
                        }
                        HarnessEvent::ThinkingDelta(text) => print!("{text}"),
                        HarnessEvent::ItemStarted { kind, .. } => {
                            let chunk = std::mem::take(&mut answer);
                            if !chunk.trim().is_empty() {
                                last_message = chunk;
                            }
                            println!("\n[tool: {kind:?}]");
                        }
                        HarnessEvent::ItemInputDelta { partial_json, .. } => print!("{partial_json}"),
                        HarnessEvent::ItemCompleted { output, .. } => println!("{output}"),
                        HarnessEvent::RuntimeRequest { request_id, .. } if !stopping => {
                            let decision = if options.auto_approve {
                                RuntimeDecision::Allow { updated_input: None, remember: None }
                            } else { RuntimeDecision::Deny { message: "acp-worker requires --auto-approve to allow tools".into() } };
                            commands.send(HarnessCommand::Answer { request_id, decision })?;
                        }
                        HarnessEvent::TurnCompleted { status, .. } => {
                            pending = pending.saturating_sub(1);
                            println!("\n[turn complete: {status:?}]");
                            if !auto_report {
                                print!("\n> ");
                            }
                            // A failed ACP process can emit Error before its final
                            // TurnCompleted. Still save that outcome after it stops.
                            let notify_end = !stopping || (auto_report && failed && matches!(status, TurnStatus::Failed(_)));
                            if let Some(url) = notify_url.as_ref().filter(|_| notify_end) {
                                let chunk = std::mem::take(&mut answer);
                                if !chunk.trim().is_empty() {
                                    last_message = chunk;
                                }
                                let can_follow_up = !after_report_prompt && status == TurnStatus::Completed;
                                let turn = auto_report.then(|| {
                                    // The harness redacts each delta. Recheck the
                                    // joined message for tokens split across deltas.
                                    let mut last_message = last_message.replace(task_token.trim(), "<redacted>");
                                    if let Some(token) = &browser_token {
                                        last_message = last_message.replace(token.trim(), "<redacted>");
                                    }
                                    let mut end = AcpWorkerTurnEnd { status, last_message };
                                    end.truncate_text();
                                    AcpWorkerTurn { after_report_prompt, end }
                                });
                                tokio::select! {
                                    _ = &mut signal, if !stopping => {
                                        drop(stop.take());
                                        stopping = true;
                                    }
                                    result = notify(url, &task_token, turn) => {
                                        match result {
                                            Ok(Some(AcpWorkerAction::Report)) if can_follow_up => {
                                                commands.send(HarnessCommand::SendUserMessage(REPORT_PROMPT.into()))?;
                                                pending += 1;
                                                after_report_prompt = true;
                                            }
                                            Ok(Some(AcpWorkerAction::Close)) => {
                                                if !stopping {
                                                    // A peer that exited mid-turn can have already dropped the command receiver.
                                                    let _ = commands.send(HarnessCommand::Shutdown);
                                                    stopping = true;
                                                }
                                            }
                                            Ok(Some(AcpWorkerAction::KeepOpen)) => {
                                                auto_report = false;
                                                print!("\n> ");
                                            }
                                            Ok(None) => {}
                                            Ok(Some(AcpWorkerAction::Report)) | Err(_) => {
                                                eprintln!("acp-worker: turn-complete notification failed");
                                                if auto_report && !stopping {
                                                    let _ = commands.send(HarnessCommand::Shutdown);
                                                    failed = true;
                                                    stopping = true;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        HarnessEvent::Error(error) => {
                            eprintln!("acp-worker: {error}");
                            failed = true;
                            drop(stop.take());
                            stopping = true;
                        }
                        HarnessEvent::ProcessExited { code } => {
                            failed |= !ready || (!stopping && code != Some(0));
                            break;
                        }
                        _ => {}
                    }
                    std::io::stdout().flush()?;
                }
            }
        }
        Ok(())
    }.await;
    drop(stop);
    let harness_result = harness.await;
    outcome?;
    harness_result?;
    if failed {
        return Err("Antigravity worker failed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn acp_worker_catches_sigint_before_first_poll() {
        // The unfixed code would apply the default SIGINT disposition here.
        // Use a subprocess so the regression cannot kill the whole suite.
        const CHILD: &str = "GITTERM_ACP_SIGINT_TEST";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "acp_worker::tests::acp_worker_catches_sigint_before_first_poll",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{status}");
            return;
        }
        let signal = shutdown_signal().unwrap();
        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        tokio::time::timeout(Duration::from_secs(3), signal)
            .await
            .expect("SIGINT was not registered synchronously");
    }

    #[test]
    fn acp_worker_urls_only_allow_http_loopback_without_credentials() {
        for url in [
            "http://127.0.0.1:123/mcp",
            "http://[::1]:123/mcp",
            "http://localhost:123/notify",
        ] {
            assert_eq!(loopback_url(url, "fixture").unwrap(), url);
        }
        for url in [
            "https://localhost/mcp",
            "http://example.com/mcp",
            "http://127.0.0.2/mcp",
            "http://localhost.example.com/mcp",
            "http://localhost@evil.example/mcp",
            "http://user:password@localhost/mcp",
            "http://localhost/mcp#fragment",
        ] {
            assert!(loopback_url(url, "fixture").is_err(), "{url}");
        }
    }
}
