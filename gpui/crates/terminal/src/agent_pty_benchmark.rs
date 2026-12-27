//! Agent PTY correctness tests and the opt-in paired throughput gate.
use crate::{AgentTerminal, AgentTerminalSource, Backend, BackendSettings, TerminalConfig};
use gitterm_core::remote::{
    client::{RemoteAgentBackend, RemoteAgentClientConfig, TerminalRecv, TerminalSend},
    launch::AgentSessionLaunch,
};
use std::{
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio_stream::StreamExt;

fn read_fixture_token(
    reference: &str,
) -> Result<String, gitterm_core::remote::client::RemoteAgentClientError> {
    use gitterm_core::remote::client::RemoteAgentClientError;
    let path = reference
        .strip_prefix("file:")
        .map(Path::new)
        // Fixture tokens live in a test temp dir: /tmp, or the system temp dir
        // (/private/var/folders/... on a Mac whose TMPDIR is not /tmp).
        .filter(|path| {
            let temp = std::env::temp_dir();
            let temp = temp.canonicalize().unwrap_or(temp);
            path.starts_with("/private/tmp") || path.starts_with("/tmp") || path.starts_with(&temp)
        })
        .ok_or_else(|| RemoteAgentClientError::new("fixture credential unavailable"))?;
    std::fs::read_to_string(path)
        .map(|value| value.trim().to_owned())
        .map_err(|_| RemoteAgentClientError::new("fixture credential unavailable"))
}

const COLS: usize = 80;
const ROWS: usize = 24;
const LINES: usize = 8192;
const SCROLLBACK: usize = LINES + 128;
const BULK_ROUNDS: usize = 8;
const SCRIPT: &str = r#"
import hashlib, os, sys, time, tty
payload = bytearray()
for number in range(int(sys.argv[1])):
    stamp = ("%08x" % number).encode()
    payload.extend(stamp + b" " + hashlib.sha256(stamp).hexdigest()[:55].encode() + b"\r\n")
payload = memoryview(payload)
tty.setraw(0)
os.write(1, b'R')
while key := os.read(0, 1):
    if key in (b'!', b'~'):
        os.write(1, b'\x1b[2J\x1b[3J\x1b[HR')
        for offset in range(0, len(payload), 128 * 66):
            chunk = payload[offset:offset + 128 * 66]
            while chunk:
                chunk = chunk[os.write(1, chunk):]
            if key == b'~':
                time.sleep(0.02)
        os.write(1, b'\x1b]2;DONE\x07')
        if len(sys.argv) > 2:
            break
    else:
        os.write(1, b'\x1b[H' + key)
"#;

struct TestAgent(Child, SocketAddr);

impl Drop for TestAgent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_agent(root: &Path) -> (TestAgent, RemoteAgentBackend) {
    let executable = std::env::var_os("GITTERM_PTY_BENCH_AGENT").expect("matched agent executable");
    launch_agent(Path::new(&executable), root, free_address())
}

fn fixture_agent(root: &Path, address: SocketAddr) -> (TestAgent, RemoteAgentBackend) {
    let executable = std::env::var_os("GITTERM_V6_FIXTURE_AGENT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .ancestors()
                        .nth(3)
                        .unwrap()
                        .join("target")
                })
                .join("debug/gitterm-v6-agent")
        });
    assert!(
        executable.is_absolute() && executable.is_file(),
        "Build the matching root gitterm-v6-agent for the GPUI fixture tests: {}",
        executable.display()
    );
    launch_agent(&executable, root, address)
}

fn free_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[cfg(test)]
#[cfg(target_os = "macos")]
fn seed_catalog_source(desktop: &Path) {
    std::fs::write(
        desktop.join("workspaces.json"),
        r#"{"active_workspace":0,"workspaces":[]}"#,
    )
    .unwrap();
}

fn launch_agent(
    executable: &Path,
    root: &Path,
    address: SocketAddr,
) -> (TestAgent, RemoteAgentBackend) {
    // The catalog refuses aliased legacy paths, and macOS temp dirs sit
    // behind the /var and /tmp symlinks.
    let root = &root.canonicalize().unwrap();
    let desktop = root.join("desktop");
    let config = root.join("agent");
    std::fs::create_dir(&desktop).unwrap();
    std::fs::create_dir(&config).unwrap();
    #[cfg(target_os = "macos")]
    seed_catalog_source(&desktop);
    let task_mcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let browser_mcp = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(
        config.join("config.json"),
        // Loopback socket addresses need no JSON escaping.
        format!(
            r#"{{"phone_addr":"off","task_mcp_bind_addr":"{}","browser_mcp_bind_addr":"{}"}}"#,
            task_mcp.local_addr().unwrap(),
            browser_mcp.local_addr().unwrap()
        ),
    )
    .unwrap();
    let token = config.join("token");
    std::fs::write(&token, "disposable-pty-benchmark-token").unwrap();
    std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    drop((task_mcp, browser_mcp));
    let child = Command::new(executable)
        .args(["serve", "--addr", &address.to_string()])
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin")
        .env("GITTERM_V6_CONFIG_DIR", &desktop)
        .env("GITTERM_V6_AGENT_CONFIG_DIR", &config)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let backend = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "pty-benchmark".into(),
            name: "pty-benchmark".into(),
            endpoint: format!("http://{address}"),
            token_ref: format!("file:{}", token.display()),
        },
        read_fixture_token,
        "pty-benchmark",
    );
    let mut agent = TestAgent(child, address);
    eprintln!(
        "isolated PTY benchmark agent PID {}, client PID {}",
        agent.0.id(),
        std::process::id()
    );
    let runtime = crate::agent::runtime().unwrap();
    await_model(|| {
        assert!(
            agent.0.try_wait().unwrap().is_none(),
            "isolated agent exited"
        );
        runtime.block_on(backend.handshake()).is_ok()
    });
    #[cfg(target_os = "macos")]
    {
        let mut owner = backend.config().clone();
        let owner_token = config.join(gitterm_core::remote::catalog::OWNER_TOKEN_FILE);
        owner.token_ref = format!("file:{}", owner_token.display());
        let owner = RemoteAgentBackend::new(owner, read_fixture_token, "pty-benchmark");
        let source = desktop.canonicalize().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(15),
                owner.activate_catalog(source.to_str().unwrap().into(), false, false, None),
            )
            .await
            .expect("terminal fixture catalog activation timed out")
            .expect("activate terminal fixture catalog");
        });
    }
    (agent, backend)
}

#[track_caller]
fn await_model(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "terminal deadline");
        std::thread::sleep(Duration::from_micros(200));
    }
}

fn launch_spec(root: &Path, active: bool) -> AgentSessionLaunch {
    let command = if active {
        vec![
            "/usr/bin/python3".into(),
            "-u".into(),
            "-c".into(),
            SCRIPT.into(),
            LINES.to_string(),
        ]
    } else {
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf R; exec /bin/cat".into(),
        ]
    };
    AgentSessionLaunch {
        kind: "shell".into(),
        cwd: root.to_str().unwrap().into(),
        command,
        env: vec![("HOME".into(), root.to_str().unwrap().into())],
        cols: COLS as u16,
        rows: ROWS as u16,
        adopt_codex_session_id: None,
        local_browser: false,
        ensure_workspace_docs: false,
        preparation: None,
    }
}

fn mount(root: &Path, client: Option<&RemoteAgentBackend>, id: String, active: bool) -> Backend {
    let launch = launch_spec(root, active);
    if let Some(client) = client {
        let client = client.clone();
        return Backend::agent_terminal(
            AgentTerminal {
                log_placement: None,
                backend: Box::new(move || Ok(client)),
                source: AgentTerminalSource::Start {
                    catalog_workspace: false,
                    workspace: "pty-benchmark".into(),
                    launch: Box::new(launch),
                    terminal_uid: id,
                    reattach: false,
                },
            },
            &TerminalConfig {
                cols: COLS,
                rows: ROWS,
                scrollback: SCROLLBACK,
                ..Default::default()
            },
        );
    }
    Backend::new_sized(
        BackendSettings {
            program: launch.command[0].clone(),
            args: launch.command[1..].to_vec(),
            working_directory: Some(root.into()),
            env: launch.env.into_iter().collect(),
            scrollback_lines: SCROLLBACK,
        },
        COLS,
        ROWS,
        1,
        1,
    )
    .unwrap()
}

#[track_caller]
fn wait_cell(terminal: &mut Backend, expected: char) {
    await_model(|| {
        assert!(
            !matches!(terminal.state(), crate::SessionState::Error(_)),
            "{:?}",
            terminal.state()
        );
        if terminal.needs_sync() {
            terminal.sync();
        }
        terminal.renderable_content().cells[0].cell.c == expected
    });
}

fn echo(terminal: &mut Backend, count: usize) -> Duration {
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        let key = b'a' + (i % 26) as u8;
        let start = Instant::now();
        assert!(terminal.input(vec![key]));
        wait_cell(terminal, char::from(key));
        samples.push(start.elapsed());
    }
    samples.sort_unstable();
    samples[(samples.len() * 95).div_ceil(100) - 1]
}

fn wait_bulk(peers: &mut [Backend]) {
    let mut done = [false; 4];
    await_model(|| {
        for (index, (done, peer)) in done.iter_mut().zip(&mut *peers).enumerate() {
            assert!(
                !matches!(peer.state(), crate::SessionState::Error(_)),
                "bulk peer {index}: {:?}",
                peer.state()
            );
            *done |= peer.take_events().title.as_deref() == Some("DONE");
        }
        done.iter().all(|done| *done)
    });
}

fn verify_bulk(terminal: &Backend, expected: &str) {
    let mut received = None;
    await_model(|| {
        received = terminal.get_all_text();
        received.is_some()
    });
    let received = received.unwrap();
    let received = received.trim_end();
    let expected = expected.trim_end();
    assert!(
        received == expected,
        "ordered stream mismatch at byte {}, expected {} bytes and got {}",
        received
            .bytes()
            .zip(expected.bytes())
            .position(|(actual, expected)| actual != expected)
            .unwrap_or(received.len().min(expected.len())),
        expected.len(),
        received.len()
    );
}

#[derive(Debug)]
struct Sample {
    idle: Duration,
    busy: Duration,
    bulk_bytes_per_sec: f64,
}

fn measure(
    root: &Path,
    client: Option<&RemoteAgentBackend>,
    pair: usize,
    expected: &str,
) -> Sample {
    let mut panes = (0..70)
        .map(|index| {
            // PTY allocation is outside the measurements. Wait for each pane
            // before starting the next so simultaneous opens cannot abort a pair.
            let mut pane = mount(root, client, format!("bench-{pair}-{index}"), index < 5);
            wait_cell(&mut pane, 'R');
            pane
        })
        .collect::<Vec<_>>();
    let (visible, peers) = panes.split_first_mut().unwrap();
    let idle_p95 = echo(visible, 130);
    for peer in &peers[..4] {
        assert!(peer.input(vec![b'~']));
    }
    let busy_p95 = echo(visible, 104);
    wait_bulk(&mut peers[..4]);
    for peer in &peers[..4] {
        verify_bulk(peer, expected);
    }
    let mut elapsed = Duration::ZERO;
    for _ in 0..BULK_ROUNDS {
        let start = Instant::now();
        for peer in &peers[..4] {
            assert!(peer.input(vec![b'!']));
        }
        wait_bulk(&mut peers[..4]);
        elapsed += start.elapsed();
        for peer in &peers[..4] {
            verify_bulk(peer, expected);
        }
    }
    let closing = panes
        .iter_mut()
        .filter_map(Backend::close_for_shutdown)
        .collect::<Vec<_>>();
    for acknowledgement in closing {
        acknowledgement
            .recv_timeout(Duration::from_secs(10))
            .expect("terminal shutdown acknowledgement")
            .expect("agent terminal shutdown");
    }
    if let Some(client) = client {
        let runtime = crate::agent::runtime().unwrap();
        await_model(|| {
            runtime
                .block_on(client.list_sessions("pty-benchmark".into()))
                .expect("isolated agent session inventory")
                .iter()
                .all(|session| !session.running)
        });
    }
    Sample {
        idle: idle_p95,
        busy: busy_p95,
        bulk_bytes_per_sec: (BULK_ROUNDS * 4 * LINES * 66) as f64 / elapsed.as_secs_f64(),
    }
}

fn paused_reader(root: &Path, client: &RemoteAgentBackend) -> Duration {
    let runtime = crate::agent::runtime().unwrap();
    let paused = runtime.block_on(async {
        let mut launch = launch_spec(root, true);
        *launch.command.last_mut().unwrap() = "524288".into();
        launch.command.push("once".into());
        let info = client
            .start_managed_terminal("pty-benchmark".into(), launch, "bench-paused".into())
            .await
            .unwrap();
        let (input, mut output) = client
            .attach_terminal_replay(
                crate::agent::terminal_channels(),
                info.session_id.clone(),
                None,
                true,
            )
            .await
            .unwrap();
        assert!(matches!(
            output.next().await,
            Some(Ok(TerminalRecv::Replay { .. }))
        ));
        let first = tokio::time::timeout(Duration::from_secs(10), output.next())
            .await
            .unwrap();
        assert!(matches!(first, Some(Ok(TerminalRecv::Data(bytes))) if bytes.ends_with(b"R")));
        (info.session_id, (input, output))
    });
    let (paused_id, paused) = paused;
    let mut independent = mount(root, Some(client), "bench-independent".into(), true);
    wait_cell(&mut independent, 'R');
    runtime
        .block_on(paused.0.send(TerminalSend::Data(vec![b'!'])))
        .unwrap();
    let paused_p95 = echo(&mut independent, 130);
    independent
        .close_for_shutdown()
        .expect("agent terminal shutdown acknowledgement")
        .recv_timeout(Duration::from_secs(10))
        .expect("agent acknowledged terminal close before shutdown")
        .unwrap();
    // The timing above has only a paused client and the independent pane.
    // Now add a competing attachment to exercise lossy lag recovery.
    runtime.block_on(async {
        let fast = drain_competing_attachment(client, paused_id.clone()).await;
        tokio::time::timeout(Duration::from_secs(30), fast)
            .await
            .expect("competing attachment did not drain")
            .unwrap();
    });
    await_model(|| {
        runtime
            .block_on(client.list_sessions("pty-benchmark".into()))
            .expect("isolated agent session inventory")
            .iter()
            .any(|session| session.session_id == paused_id && !session.running)
    });
    runtime.block_on(async {
        let (_input, mut output) = client
            .attach_terminal(paused_id, COLS as u16, ROWS as u16)
            .await
            .unwrap();
        let final_ready = tokio::time::timeout(Duration::from_secs(30), async {
            let mut tail = Vec::new();
            while let Some(frame) = output.next().await {
                match frame.unwrap() {
                    TerminalRecv::Data(bytes) => {
                        tail.extend(bytes);
                        if tail.ends_with(b"\x1b]2;DONE\x07") {
                            return true;
                        }
                        if tail.len() > 256 * 1024 {
                            tail.drain(..tail.len() - 64);
                        }
                    }
                    TerminalRecv::Replay { .. }
                    | TerminalRecv::RunUrl(_)
                    | TerminalRecv::Folder(_) => {
                        panic!("unexpected replay envelope")
                    }
                    TerminalRecv::Exited(_) => break,
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(
            final_ready,
            "paused reader was unable to recover the final marker"
        );
        let (_input, mut original) = paused;
        let recovered = tokio::time::timeout(Duration::from_secs(10), async {
            let mut recovered = false;
            while let Some(frame) = original.next().await {
                match frame.unwrap() {
                    TerminalRecv::RunUrl(_) | TerminalRecv::Folder(_) => {
                        panic!("unexpected run URL")
                    }
                    TerminalRecv::Replay { data, .. } => {
                        recovered |= data.ends_with(b"\x1b]2;DONE\x07");
                    }
                    TerminalRecv::Exited(0) => return recovered,
                    TerminalRecv::Exited(code) => panic!("unexpected paused reader exit {code}"),
                    TerminalRecv::Data(_) => {}
                }
            }
            false
        })
        .await
        .expect("lagged attachment never received the reset and replay");
        assert!(recovered, "lagged attachment missed the final output");
    });
    paused_p95
}

async fn drain_competing_attachment(
    client: &RemoteAgentBackend,
    id: String,
) -> tokio::task::JoinHandle<()> {
    let (input, mut output) = client
        .attach_terminal_replay(crate::agent::terminal_channels(), id, None, false)
        .await
        .unwrap();
    assert!(matches!(
        output.next().await,
        Some(Ok(TerminalRecv::Replay { .. }))
    ));
    tokio::spawn(async move {
        let _input = input;
        while let Some(frame) = output.next().await {
            if let TerminalRecv::Exited(code) = frame.unwrap() {
                assert_eq!(code, 0);
                return;
            }
        }
        panic!("competing attachment missed exit");
    })
}

fn slow_reader_is_byte_exact(root: &Path, client: &RemoteAgentBackend, expected: &str) {
    crate::agent::runtime().unwrap().block_on(async {
        let mut launch = launch_spec(root, true);
        launch.command.push("once".into());
        let info = client
            .start_managed_terminal("pty-benchmark".into(), launch, "bench-slow".into())
            .await
            .unwrap();
        let (input, mut output) = client
            .attach_terminal_replay(crate::agent::terminal_channels(), info.session_id, None, true)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            assert!(matches!(output.next().await, Some(Ok(TerminalRecv::Replay { .. }))));
            assert!(matches!(output.next().await, Some(Ok(TerminalRecv::Data(bytes))) if bytes.as_ref() == b"R"));
            input.send(TerminalSend::Data(vec![b'!'])).await.unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
            let mut actual = Vec::new();
            while let Some(frame) = output.next().await {
                match frame.unwrap() {
                    TerminalRecv::Data(bytes) => actual.extend(bytes),
                    TerminalRecv::Exited(code) => {
                        assert_eq!(code, 0);
                        break;
                    }
                    TerminalRecv::Replay { .. } | TerminalRecv::RunUrl(_) | TerminalRecv::Folder(_) => panic!("unexpected reset within live budget"),
                }
            }
            let mut encoded = b"\x1b[2J\x1b[3J\x1b[H".to_vec();
            encoded.extend(expected.replace('\n', "\r\n").bytes());
            encoded.extend(b"\x1b]2;DONE\x07");
            assert!(actual == encoded, "slow terminal stream differed at byte {} (got {} bytes, expected {})",
                actual.iter().zip(&encoded).position(|(a, b)| a != b).unwrap_or(actual.len().min(encoded.len())),
                actual.len(), encoded.len());
        }).await.expect("slow reader completed");
    });
}

#[test]
fn terminal_replay_ignores_stale_effects_and_restores_a_mode_outside_the_ring() {
    let root = tempfile::tempdir().unwrap();
    let (_agent, client) = fixture_agent(root.path(), free_address());
    let script = r#"
import os, sys, tty
tty.setraw(0)
os.write(1,b'\x1b[?1049h\x1b[?2004h')
for i in range(33):
    os.write(1,b'x'*8192)
os.write(1,b'\x1b[6n\x1b]52;c;Y2xpcGJvYXJk\x07\x07STATUS')
open(sys.argv[1], 'w').close()
first=os.read(0,1)
os.write(1,b'LIVE' if first == b'k' else b'STALE')
"#;
    let ready = root.path().join("ready");
    let launch = AgentSessionLaunch {
        command: vec![
            "/usr/bin/python3".into(),
            "-u".into(),
            "-c".into(),
            script.into(),
            ready.to_str().unwrap().into(),
        ],
        ..launch_spec(root.path(), false)
    };
    let runtime = crate::agent::runtime().unwrap();
    let info = runtime
        .block_on(client.start_managed_terminal(
            "pty-benchmark".into(),
            launch,
            "replay-effects".into(),
        ))
        .unwrap();
    await_model(|| ready.is_file());
    runtime.block_on(async {
        let (_input, mut output) = client
            .attach_terminal(info.session_id.clone(), 0, 0)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut data = Vec::new();
            while let Some(frame) = output.next().await {
                if let TerminalRecv::Data(bytes) = frame.unwrap() {
                    data.extend(bytes);
                    if data.ends_with(b"STATUS") {
                        return;
                    }
                }
            }
            panic!("fixture did not publish STATUS");
        })
        .await
        .unwrap();
    });
    let session_id = info.session_id;
    let live_client = client.clone();
    let mut pane = Backend::agent_terminal(
        AgentTerminal {
            log_placement: None,
            backend: Box::new(move || Ok(live_client)),
            source: AgentTerminalSource::Attach {
                session_id: session_id.clone(),
                stop_on_close: true,
            },
        },
        &TerminalConfig::default(),
    );
    await_model(|| {
        assert_eq!(pane.state(), crate::SessionState::Running);
        if pane.needs_sync() {
            pane.sync();
        }
        pane.mode().contains(
            alacritty_terminal::term::TermMode::BRACKETED_PASTE
                | alacritty_terminal::term::TermMode::ALT_SCREEN,
        ) && pane
            .get_all_text()
            .is_some_and(|text| text.contains("STATUS"))
    });
    let events = pane.take_events();
    assert!(!events.bell);
    assert!(events.clipboard_store.is_none());
    assert!(pane.input(vec![b'k']));
    await_model(|| pane.state() == crate::SessionState::Exited(Some(0)));
    let text = pane.get_all_text().unwrap();
    assert!(
        text.contains("LIVE") && !text.contains("STALE"),
        "query answered during replay"
    );
    pane.close_for_shutdown()
        .unwrap()
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    let lost = Backend::agent_terminal(
        AgentTerminal {
            log_placement: None,
            backend: Box::new(move || Ok(client)),
            source: AgentTerminalSource::Attach {
                session_id,
                stop_on_close: false,
            },
        },
        &TerminalConfig::default(),
    );
    await_model(|| lost.state() == crate::SessionState::TerminalEnded);
}

const BURST_LINES: usize = 49_152;
const EARLY: &[u8] = b"EARLY_SCROLLBACK\r\n";
const BURST_LINE: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n";
const FINAL: &[u8] = b"FINAL";

fn burst_launch(root: &Path) -> AgentSessionLaunch {
    AgentSessionLaunch {
        command: vec![
            "/usr/bin/python3".into(),
            "-c".into(),
            r#"
import os, sys, tty
tty.setraw(0)
os.write(1, b'EARLY_SCROLLBACK\r\n')
os.read(0, 1)
for _ in range(int(sys.argv[1]) // 128):
    data = memoryview(b'0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n' * 128)
    while data:
        data = data[os.write(1, data):]
os.write(1, b'FINAL')
"#
            .into(),
            BURST_LINES.to_string(),
        ],
        ..launch_spec(root, false)
    }
}

async fn attach_burst(
    root: &Path,
    client: &RemoteAgentBackend,
) -> (String, gitterm_core::remote::client::TerminalAttachment) {
    let id = client
        .start_managed_terminal(
            "pty-benchmark".into(),
            burst_launch(root),
            "test-burst".into(),
        )
        .await
        .unwrap()
        .session_id;
    let (input, mut output) = client
        .attach_terminal_replay(crate::agent::terminal_channels(), id.clone(), None, true)
        .await
        .unwrap();
    assert!(matches!(
        output.next().await,
        Some(Ok(TerminalRecv::Replay { .. }))
    ));
    let mut first = Vec::new();
    while first.len() < EARLY.len() {
        let Some(Ok(TerminalRecv::Data(bytes))) = output.next().await else {
            panic!("burst fixture did not produce its initial line");
        };
        first.extend(bytes);
    }
    assert_eq!(first, EARLY);
    (id, (input, output))
}

#[test]
fn slow_sole_reader_retains_scrollback_and_every_byte() {
    use alacritty_terminal::{
        event::VoidListener,
        grid::Dimensions,
        index::Column,
        term::{Config, Term, test::TermSize},
        vte::ansi::Processor,
    };

    let root = tempfile::tempdir().unwrap();
    let (_agent, client) = fixture_agent(root.path(), free_address());
    crate::agent::runtime().unwrap().block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            let (id, (input, mut output)) = attach_burst(root.path(), &client).await;
            input.send(TerminalSend::Data(vec![b'!'])).await.unwrap();
            // Let the receiver's flow-control window fill before reading.
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert!(
                client
                    .list_sessions("pty-benchmark".into())
                    .await
                    .unwrap()
                    .iter()
                    .any(|session| session.session_id == id && session.running)
            );
            let mut actual = Vec::new();
            let mut term = Term::new(
                Config {
                    scrolling_history: BURST_LINES + 32,
                    ..Config::default()
                },
                &TermSize::new(80, 24),
                VoidListener,
            );
            let mut parser: Processor = Processor::new();
            parser.advance(&mut term, EARLY);
            loop {
                match output.next().await.expect("terminal exit").unwrap() {
                    TerminalRecv::Data(bytes) => {
                        parser.advance(&mut term, &bytes);
                        actual.extend(bytes);
                    }
                    TerminalRecv::Exited(code) => {
                        assert_eq!(code, 0);
                        break;
                    }
                    TerminalRecv::Replay { .. }
                    | TerminalRecv::RunUrl(_)
                    | TerminalRecv::Folder(_) => {
                        panic!("sole reader lost its live cursor")
                    }
                }
            }
            let mut expected = BURST_LINE.repeat(BURST_LINES);
            expected.extend(FINAL);
            assert!(
                actual == expected,
                "received {} bytes, expected {}",
                actual.len(),
                expected.len()
            );
            let first = term.grid().topmost_line();
            assert!(first.0 < 0, "initial line moved to scrollback");
            let line: String = (0..16)
                .map(|index| term.grid()[first][Column(index)].c)
                .collect();
            assert_eq!(line, "EARLY_SCROLLBACK");
        })
        .await
        .expect("slow sole reader completed");
    });
}

#[test]
fn competing_reader_recovers_lag_with_replay() {
    let root = tempfile::tempdir().unwrap();
    let (_agent, client) = fixture_agent(root.path(), free_address());
    crate::agent::runtime().unwrap().block_on(async {
        tokio::time::timeout(Duration::from_secs(12), async {
            let (id, (input, mut output)) = attach_burst(root.path(), &client).await;
            let fast = drain_competing_attachment(&client, id).await;
            input.send(TerminalSend::Data(vec![b'!'])).await.unwrap();
            fast.await.unwrap();
            let mut reset = false;
            let mut tail = Vec::new();
            loop {
                match output.next().await.expect("lagged terminal exit").unwrap() {
                    TerminalRecv::Data(bytes) => tail.extend(bytes),
                    TerminalRecv::RunUrl(_) | TerminalRecv::Folder(_) => {
                        panic!("unexpected run URL")
                    }
                    TerminalRecv::Replay { data, .. } => {
                        reset = true;
                        tail = data.to_vec();
                    }
                    TerminalRecv::Exited(code) => {
                        assert_eq!(code, 0);
                        break;
                    }
                }
            }
            assert!(
                reset && tail.ends_with(FINAL),
                "lag recovery missed final output"
            );
        })
        .await
        .expect("competing readers completed");
    });
}

#[test]
fn close_after_start_error_stops_the_agent_session() {
    use gitterm_core::remote::client::RemoteAgentClientError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fail_start_once(token_ref: &str) -> Result<String, RemoteAgentClientError> {
        static REQUESTS: AtomicUsize = AtomicUsize::new(0);
        // Handshake succeeds. The next token lookup belongs to Start.
        if REQUESTS.fetch_add(1, Ordering::Relaxed) == 1 {
            return Err(RemoteAgentClientError::new("fixture start failure"));
        }
        read_fixture_token(token_ref)
    }

    let root = tempfile::tempdir().unwrap();
    let (_agent, client) = fixture_agent(root.path(), free_address());
    let launch = launch_spec(root.path(), false);
    let runtime = crate::agent::runtime().unwrap();
    let uid = "pty-start-error";
    // Model a child already started by a request whose acknowledgement was lost.
    let info = runtime
        .block_on(client.start_managed_terminal("pty-benchmark".into(), launch, uid.into()))
        .unwrap();
    let failing_client =
        RemoteAgentBackend::new(client.config().clone(), fail_start_once, "fixture");
    let mut pane = mount(root.path(), Some(&failing_client), uid.into(), false);
    await_model(|| {
        matches!(pane.state(), crate::SessionState::Error(error) if error.contains("fixture start failure"))
            && pane.take_events().exited
    });
    assert!(
        pane.close_for_shutdown()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err()
    );
    assert!(
        runtime
            .block_on(client.stop_session(info.session_id))
            .unwrap_err()
            .is_not_found()
    );
}

#[test]
fn positional_reattach_checks_the_launch_and_preserves_the_unrelated_pty() {
    let root = tempfile::tempdir().unwrap();
    let (_agent, client) = fixture_agent(root.path(), free_address());
    let launch = launch_spec(root.path(), true);
    let runtime = crate::agent::runtime().unwrap();
    let uid = "bottom-positional";
    let info = runtime
        .block_on(client.start_managed_terminal("pty-benchmark".into(), launch.clone(), uid.into()))
        .unwrap();
    let mount = |launch| {
        let client = client.clone();
        Backend::agent_terminal(
            AgentTerminal {
                log_placement: None,
                backend: Box::new(move || Ok(client)),
                source: AgentTerminalSource::Start {
                    catalog_workspace: false,
                    workspace: "pty-benchmark".into(),
                    launch: Box::new(launch),
                    terminal_uid: uid.into(),
                    reattach: true,
                },
            },
            &TerminalConfig::default(),
        )
    };
    let mut wrong = launch.clone();
    wrong.kind = "command".into();
    let mut refused = mount(wrong);
    await_model(|| {
        matches!(refused.state(), crate::SessionState::Error(error)
        if error.contains("launch") || error.contains("identity"))
    });
    assert!(refused.take_events().exited);
    assert!(
        refused
            .close_for_shutdown()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .is_err()
    );

    let mut matched = mount(launch);
    wait_cell(&mut matched, 'R');
    matched
        .close_for_shutdown()
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert!(
        runtime
            .block_on(client.stop_session(info.session_id))
            .unwrap_err()
            .is_not_found()
    );
}

#[test]
fn broken_stream_retries_then_reports_replacement_agent() {
    let root = tempfile::tempdir().unwrap();
    let (agent, client) = fixture_agent(root.path(), free_address());
    let address = agent.1;
    let mut backend = mount(root.path(), Some(&client), "test-restart".into(), true);
    wait_cell(&mut backend, 'R');
    drop(agent);
    // Leave the endpoint down beyond the first retry, then serve an agent
    // with an empty registry and a distinct instance on the same address.
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(backend.state(), crate::SessionState::Running);
    let replacement = tempfile::tempdir().unwrap();
    let (_agent, _) = fixture_agent(replacement.path(), address);
    await_model(|| backend.state() == crate::SessionState::AgentRestarted);
    assert!(backend.take_events().exited);
}

#[test]
#[ignore = "five paired 70-pane PTY benchmark runs"]
fn paired_agent_pty_budget() {
    let root = tempfile::tempdir().unwrap();
    let (_agent, client) = start_agent(root.path());
    let paused_p95 = paused_reader(root.path(), &client);
    eprintln!("paused subscriber, unrelated echo p95 {paused_p95:?}");
    let output = Command::new("/usr/bin/python3")
        .args(["-c", "import hashlib; print(''.join('%08x %s\\n' % (n, hashlib.sha256(('%08x' % n).encode()).hexdigest()[:55]) for n in range(8192)), end='')"])
        .output().unwrap();
    assert!(output.status.success());
    let expected = format!("R{}", String::from_utf8(output.stdout).unwrap());
    slow_reader_is_byte_exact(root.path(), &client, &expected);
    let mut results = Vec::new();
    for pair in 0..5 {
        let (baseline, agent) = if pair % 2 == 0 {
            (
                measure(root.path(), None, pair, &expected),
                measure(root.path(), Some(&client), pair, &expected),
            )
        } else {
            let agent = measure(root.path(), Some(&client), pair, &expected);
            (measure(root.path(), None, pair, &expected), agent)
        };
        let ratio = agent.bulk_bytes_per_sec / baseline.bulk_bytes_per_sec;
        eprintln!(
            "pair {} direct {baseline:?} agent {agent:?} ({:.1}%)",
            pair + 1,
            ratio * 100.
        );
        results.push((baseline, agent));
    }
    let direct_idle = results.iter().map(|(direct, _)| direct.idle).min().unwrap();
    assert!(
        paused_p95 <= direct_idle + Duration::from_millis(10),
        "paused reader raised unrelated echo p95 to {paused_p95:?} against {direct_idle:?}"
    );

    let report_throughput = std::env::var_os("GITTERM_PTY_BENCH_REPORT_THROUGHPUT").is_some();
    for (pair, (baseline, agent)) in results.into_iter().enumerate() {
        let pair = pair + 1;
        assert!(
            agent.idle <= baseline.idle + Duration::from_millis(5),
            "pair {pair} idle echo p95 {:?} against {:?}",
            agent.idle,
            baseline.idle
        );
        assert!(
            agent.busy <= baseline.busy + Duration::from_millis(10),
            "pair {pair} busy echo p95 {:?} against {:?}",
            agent.busy,
            baseline.busy
        );
        if !report_throughput {
            assert!(
                agent.bulk_bytes_per_sec >= baseline.bulk_bytes_per_sec * 0.9,
                "pair {pair} agent bulk throughput was {:.1}% of direct PTY throughput",
                100. * agent.bulk_bytes_per_sec / baseline.bulk_bytes_per_sec
            );
        }
    }
}
