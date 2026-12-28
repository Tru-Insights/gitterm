//! Isolated task-owner latency probe. Arguments: endpoint, token file, seconds.
//! Run only against a scratch agent with copied desktop state.
use gitterm::agentd::client::{RemoteAgentBackend, RemoteAgentClientConfig};
use gitterm_core::{
    remote::client::{HostAction, PrWatchAction},
    work::pr_watch::Command,
};
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() {
    let args: Vec<_> = std::env::args().collect();
    let backend = RemoteAgentBackend::new(RemoteAgentClientConfig {
        remote_id: "scale-probe".into(),
        name: "scale-probe".into(),
        endpoint: args.get(1).expect("endpoint").clone(),
        token_ref: format!("file:{}", args.get(2).expect("token file")),
    });
    let duration = Duration::from_secs(args.get(3).expect("seconds").parse().unwrap());
    let deadline = Instant::now() + duration;
    let mut jobs = Vec::new();
    for kind in [
        "handshake",
        "watch_tasks",
        "mirror",
        "pr_action",
        "facts_action",
    ] {
        let backend = backend.clone();
        jobs.push(tokio::spawn(async move {
            let mut times = Vec::new();
            let mut failures = 0;
            while Instant::now() < deadline {
                let start = Instant::now();
                let result = tokio::time::timeout(Duration::from_secs(5), async {
                    match kind {
                        "handshake" => backend.handshake().await.map(|_| ()),
                        "mirror" => {
                            use gitterm_core::remote::task_host_link::{self, Event, Hello};
                            let mut connection = task_host_link::connect(
                                &backend,
                                Hello {
                                    task_mcp_url: String::new(),
                                    task_mcp_token: String::new(),
                                    browser_mcp_url: String::new(),
                                    browser_mcp_token: String::new(),
                                    app_pid: std::process::id(),
                                    app_version: "scale-probe".into(),
                                },
                            )
                            .await?;
                            while let Some(event) = connection.events.recv().await {
                                if matches!(event, Event::ReplayDone { .. }) {
                                    return Ok(());
                                }
                            }
                            Err(gitterm_core::remote::client::RemoteAgentClientError::new(
                                "mirror closed before replay",
                            ))
                        }
                        "watch_tasks" => match backend.watch_tasks().await {
                            Ok(mut stream) => stream
                                .message()
                                .await
                                .map(|_| ())
                                .map_err(|e| e.to_string()),
                            Err(e) => Err(e.to_string()),
                        }
                        .map_err(gitterm_core::remote::client::RemoteAgentClientError::new),
                        _ => {
                            let command = if kind == "pr_action" {
                                Command::WindowFocused
                            } else {
                                Command::FlushFacts {
                                    chat: "scale-probe".into(),
                                    pending: Box::default(),
                                    children: Vec::new(),
                                    transcript: None,
                                    home: None,
                                    repos: Vec::new(),
                                }
                            };
                            backend
                                .host_action(HostAction::PrWatch(PrWatchAction {
                                    review_scope: None,
                                    command_json: serde_json::to_string(&command).unwrap(),
                                }))
                                .await
                                .map(|_| ())
                        }
                    }
                })
                .await;
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                let ok = matches!(result, Ok(Ok(())));
                if !ok {
                    failures += 1;
                }
                times.push(elapsed);
                let error = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(_) => Some("timeout".into()),
                };
                println!("sample {kind} ms={elapsed:.2} ok={ok} error={error:?}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            times.sort_by(f64::total_cmp);
            let p95 = times[((times.len() as f64 * 0.95).ceil() as usize).saturating_sub(1)];
            println!(
                "summary {kind} n={} failures={failures} p95_ms={p95:.2} max_ms={:.2}",
                times.len(),
                times.last().unwrap()
            );
        }));
    }
    for job in jobs {
        job.await.unwrap();
    }
}
