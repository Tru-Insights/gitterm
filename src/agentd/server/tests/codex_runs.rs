use super::*;
use gitterm_core::{
    chat::external::{RunState, RunView},
    codex_exec::{Libproc, Processes, CHAT_RUN_ENV},
};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    process::Command,
    time::Duration,
};

const FIXTURE_ENV: &str = "GITTERM_CODEX_RUN_FIXTURE";
const FAKE_CODEX: &str = r#"
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    // Keep failure paths self-cleaning, including a reparented child.
    alarm(45);
    if (argc != 4 && argc != 5) return 1;
    if (argc == 5) {
        FILE *pid = fopen(argv[4], "w");
        if (!pid) return 6;
        fprintf(pid, "%ld\n", (long)getpid());
        fclose(pid);
    }
    int gate = open(argv[3], O_RDONLY);
    char step;
    if (read(gate, &step, 1) != 1) return 2;
    FILE *rollout = fopen(argv[2], "w");
    if (!rollout) return 3;
    fprintf(rollout, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"%ld\",\"source\":\"exec\"}}\n", (long)getpid());
    fflush(rollout);
    if (read(gate, &step, 1) != 1) return 4;
    fputs("{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"last_agent_message\":\"fixture activity\"}}\n", rollout);
    fflush(rollout);
    if (read(gate, &step, 1) != 1) return 5;
    return fclose(rollout);
}
"#;

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
def emit(value):
    print(json.dumps(value), flush=True)
init = json.loads(sys.stdin.readline())
emit({'type':'control_response','response':{'subtype':'success','request_id':init['request_id'],'response':{'hooks_applied':True}}})
cwd = pathlib.Path.cwd()
if (cwd / 'mode').exists():
    mode = (cwd / 'mode').read_text()
    marker = os.environ['GITTERM_V6_CHAT_RUN']
    # Test-only evidence used by the parent to inspect the captured harness log.
    (cwd / 'marker').write_text(marker)
    binary = str(cwd.parent / 'codex')
    path = str(cwd.parent / 'home/.codex/sessions' / ('rollout-' + cwd.name + '.jsonl'))
    args = [binary, 'app-server' if mode == 'non-exec' else 'exec', path, str(cwd / 'run')]
    emit({'type':'stream_event','event':{'type':'content_block_start','index':0,'content_block':{'type':'tool_use','id':'fixture-bash','name':'Bash','input':{}}}})
    if mode == 'foreground':
        env = dict(os.environ)
        del env['GITTERM_V6_CHAT_RUN']
        child = subprocess.Popen(['/bin/bash', '-c', 'exec "$@"', 'fixture', *args], env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        (cwd / 'pid').write_text(str(child.pid))
        child.wait()
    else:
        # Hold before exec until after the non-interactive Bash has quit.
        result = subprocess.check_output(['/bin/bash', '-c', '(read ready < launch; exec "$@") </dev/null >/dev/null 2>&1 & echo $!', 'fixture', *args])
        (cwd / 'pid').write_bytes(result)
    emit({'type':'user','message':{'content':[{'type':'tool_result','tool_use_id':'fixture-bash','content':'finished Bash'}]}})
for line in sys.stdin:
    pass
"#;

fn fifo(dir: &Path, name: &str) -> File {
    let path = dir.join(name);
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: mkfifo receives a NUL-terminated path under the fixture directory.
    assert_eq!(unsafe { libc::mkfifo(path_c.as_ptr(), 0o600) }, 0);
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

struct FixtureRun {
    cwd: PathBuf,
    launch: File,
    steps: File,
}

impl FixtureRun {
    fn new(root: &Path, name: &str, mode: &str) -> Self {
        let cwd = root.join(name);
        fs::create_dir(&cwd).unwrap();
        fs::write(cwd.join("mode"), mode).unwrap();
        let launch = fifo(&cwd, "launch");
        let steps = fifo(&cwd, "run");
        Self { cwd, launch, steps }
    }

    async fn pid(&self) -> u32 {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(pid) = fs::read_to_string(self.cwd.join("pid"))
                    .ok()
                    .and_then(|pid| pid.trim().parse().ok())
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture Bash did not start its child")
    }
}

#[allow(clippy::result_large_err)]
async fn open(
    client: &mut GitTermAgentClient<tonic::transport::Channel>,
    first: ClaudeChatClientMessage,
    supported: bool,
) -> (
    tokio::sync::mpsc::UnboundedSender<ClaudeChatClientMessage>,
    tonic::Streaming<ClaudeChatServerMessage>,
    String,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tx.send(first).unwrap();
    let mut request = Request::new(tokio_stream::wrappers::UnboundedReceiverStream::new(rx));
    if supported {
        request.metadata_mut().insert(
            gitterm_core::remote::metadata::CHAT_EXTERNAL_RUNS_HEADER,
            "1".parse().unwrap(),
        );
    }
    let mut stream = client.claude_chat(request).await.unwrap().into_inner();
    let id = next_message(&mut stream).await.opened.unwrap().chat_id;
    (tx, stream, id)
}

async fn next_run(
    stream: &mut tonic::Streaming<ClaudeChatServerMessage>,
    matches: impl Fn(&RunView) -> bool,
) -> RunView {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = stream.message().await.unwrap().expect("chat stayed open");
            if let Ok(HarnessEvent::ExternalRuns(runs)) = serde_json::from_str(&message.event_json)
            {
                assert_eq!(runs.len(), 1, "each chat owns only its own run");
                let run = runs.into_iter().next().unwrap();
                if matches(&run) {
                    return run;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for a Codex card")
}

fn run_actor(root: PathBuf) {
    // A login shell allows 256 open files; the agent raises that at startup.
    gitterm_core::raise_open_file_limit().unwrap();
    let program = root.join("claude");
    fs::write(&program, FAKE_CLAUDE).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let source = root.join("codex.c");
    fs::write(&source, FAKE_CODEX).unwrap();
    assert!(Command::new("/usr/bin/cc")
        .arg(&source)
        .arg("-o")
        .arg(root.join("codex"))
        .status()
        .unwrap()
        .success());
    let home = root.join("home");
    let sessions = home.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let registry = ClaudeChatRegistry::with_codex_runs(ChatLimits::default(), move || {
                Ok(program.clone())
            });
            registry.watch_codex_sessions(&home);
            let prs = gitterm_core::work::pr_watch::LivePrs::new(
                root.clone(),
                root.join("tasks.json"),
                Arc::new(
                    gitterm_core::preview::service::ServiceContext::production(
                        &root,
                        "codex-cards-fixture",
                    )
                    .unwrap(),
                ),
                Some(home),
                Arc::new(|| Err("unused fixture PR client".into())),
            );
            prs.register_background().unwrap();
            let mut service = GitTermAgentService::new("fixture".into());
            service.claude_chats = registry.clone();
            let terminals = service.sessions.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                Server::builder()
                    .add_service(GitTermAgentServer::new(service))
                    .serve_with_incoming(TcpListenerStream::new(listener))
                    .await
                    .unwrap();
            });
            let mut client = GitTermAgentClient::connect(format!("http://{address}"))
                .await
                .unwrap();

            let idle_cwd = root.join("idle");
            fs::create_dir(&idle_cwd).unwrap();
            let mut idle = Vec::new();
            for _ in 0..70 {
                let config =
                    claude_chat_config(start_message(start_json(idle_cwd.to_str().unwrap())))
                        .unwrap();
                idle.push(registry.start_or_attach(config, None));
            }
            for chat in &mut idle {
                tokio::time::timeout(Duration::from_secs(20), chat.live.recv())
                    .await
                    .unwrap()
                    .unwrap();
            }
            assert_eq!(registry.list().len(), 70);
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(registry.codex_scans(), 0, "70 live idle chats do not scan");

            let mut foreground = FixtureRun::new(&root, "foreground", "foreground");
            let mut background = FixtureRun::new(&root, "background", "background");
            let mut non_exec = FixtureRun::new(&root, "non-exec", "non-exec");
            let start = |run: &FixtureRun| {
                attach_message("", None, &start_json(run.cwd.to_str().unwrap()).to_string())
            };
            let (_foreground_commands, mut a, a_id) =
                open(&mut client, start(&foreground), true).await;
            let (_background_commands, mut b, b_id) =
                open(&mut client, start(&background), true).await;
            let (_non_exec_commands, mut n, n_id) = open(&mut client, start(&non_exec), true).await;
            let (_old_commands, mut old, _) =
                open(&mut client, attach_message(&a_id, None, ""), false).await;

            let fore_pid = foreground.pid().await;
            let back_pid = background.pid().await;
            let non_pid = non_exec.pid().await;
            // Starting a Codex exec in the agent's terminal must not let
            // inherited or user-specified environment attribute it to a chat.
            let mut terminal = FixtureRun::new(&root, "terminal", "unused");
            let marker = fs::read_to_string(background.cwd.join("marker")).unwrap();
            let terminal_session = terminals
                .start_session(
                    "fixture".into(),
                    terminal.cwd.to_string_lossy().into_owned(),
                    "shell".into(),
                    [
                        root.join("codex"),
                        PathBuf::from("exec"),
                        sessions.join("rollout-terminal.jsonl"),
                        terminal.cwd.join("run"),
                        terminal.cwd.join("pid"),
                    ]
                    .into_iter()
                    .map(|value| value.to_string_lossy().into_owned())
                    .collect(),
                    vec![(CHAT_RUN_ENV.into(), marker)],
                    80,
                    24,
                )
                .unwrap();
            let user_pid = terminal.pid().await;
            assert_eq!(Libproc.info(back_pid).unwrap().unwrap().ppid, 1);
            assert!(!sessions.join("rollout-background.jsonl").exists());
            assert_ne!(Libproc.info(fore_pid).unwrap().unwrap().ppid, 1);
            for run in [&mut background, &mut non_exec] {
                run.launch.write_all(b"go\n").unwrap();
            }
            for run in [
                &mut foreground,
                &mut background,
                &mut terminal,
                &mut non_exec,
            ] {
                run.steps.write_all(b"1").unwrap();
            }
            let (a_run, b_run) = tokio::join!(
                next_run(&mut a, |run| run.thread_id.is_some()),
                next_run(&mut b, |run| run.thread_id.is_some()),
            );
            assert_eq!((a_run.pid, b_run.pid), (fore_pid, back_pid));
            assert_eq!(Libproc.info(back_pid).unwrap().unwrap().ppid, 1);
            assert_eq!(
                Libproc.args_and_marker(back_pid).unwrap().1,
                Some(
                    fs::read_to_string(background.cwd.join("marker"))
                        .unwrap()
                        .parse()
                        .unwrap()
                )
            );
            // The PID file comes from Bash, before the non-exec fixture
            // program replaces it. Wait for the program's own readiness.
            tokio::time::timeout(Duration::from_secs(5), async {
                while !fs::metadata(sessions.join("rollout-non-exec.jsonl"))
                    .is_ok_and(|info| info.len() > 0)
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("non-exec fixture did not start");
            assert!(Libproc.args_and_marker(non_pid).unwrap().1.is_some());
            assert_eq!(
                Libproc.args_and_marker(fore_pid).unwrap().1,
                None,
                "legacy ancestry fallback"
            );
            assert_eq!(Libproc.args_and_marker(user_pid).unwrap().1, None);
            assert_eq!(a_run.state, RunState::Running);
            assert_eq!(b_run.state, RunState::Running);
            assert!(
                matches!(registry.get(&n_id).unwrap().watch_external_runs().0,
            HarnessEvent::ExternalRuns(runs) if runs.is_empty())
            );

            drop(b);
            let (_reattach, mut b, _) =
                open(&mut client, attach_message(&b_id, Some(1), ""), true).await;
            assert_eq!(next_run(&mut b, |_| true).await, b_run);
            let (_second, mut second, _) =
                open(&mut client, attach_message(&a_id, None, ""), true).await;
            assert_eq!(next_run(&mut second, |_| true).await, a_run);

            // A file modification updates the existing card and does not discover a process.
            tokio::time::sleep(Duration::from_millis(450)).await;
            let scans = registry.codex_scans();
            for run in [
                &mut foreground,
                &mut background,
                &mut terminal,
                &mut non_exec,
            ] {
                run.steps.write_all(b"2").unwrap();
            }
            let fixture_activity = |run: &RunView| {
                run.activity
                    .as_ref()
                    .is_some_and(|a| a.text == "Finished: fixture activity")
            };
            let (a_update, b_update) = tokio::join!(
                next_run(&mut a, fixture_activity),
                next_run(&mut b, fixture_activity)
            );
            assert_eq!(a_update.key, a_run.key);
            assert_eq!(b_update.key, b_run.key);
            assert_eq!(next_run(&mut second, fixture_activity).await, a_update);
            assert_eq!(registry.codex_scans(), scans);

            let mut rollout = OpenOptions::new()
                .append(true)
                .open(sessions.join("rollout-background.jsonl"))
                .unwrap();
            let append = |file: &mut File, text: &str| {
                writeln!(
                    file,
                    "{}",
                    serde_json::json!({
                        "type": "event_msg",
                        "payload": { "type": "task_complete", "last_agent_message": text },
                    })
                )
                .unwrap();
            };
            let write_burst = async {
                for i in 0..50 {
                    append(&mut rollout, &format!("burst {i}"));
                    tokio::time::sleep(Duration::from_millis(12)).await;
                }
            };
            let read_burst = async {
                let mut updates = 0;
                loop {
                    let update = next_run(&mut b, |run| {
                        run.activity
                            .as_ref()
                            .is_some_and(|a| a.text.starts_with("Finished: burst "))
                    })
                    .await;
                    updates += 1;
                    if update.activity.unwrap().text == "Finished: burst 49" {
                        return updates;
                    }
                }
            };
            let started = std::time::Instant::now();
            let ((), updates) = tokio::join!(write_burst, read_burst);
            // One at once, then one per 500 ms. A loaded Mac stretches the burst.
            let allowed = started.elapsed().as_millis() / 500 + 2;
            assert!(
                (1..=allowed).contains(&updates),
                "50 rapid writes sent {updates} updates, at most {allowed} allowed"
            );
            append(&mut rollout, "exit tail");
            // This tool already finished. Its later process exit must not
            // rely on another Bash trigger or restart discovery.
            background.steps.write_all(b"3").unwrap();
            let finished = |run: &RunView| run.state == RunState::Finished;
            let b_end = next_run(&mut b, finished).await;
            assert_eq!(b_end.key, b_run.key);
            assert_eq!(b_end.activity.as_ref().unwrap().text, "Finished: exit tail");
            let (_reattach, mut reattached, _) =
                open(&mut client, attach_message(&b_id, None, ""), true).await;
            assert_eq!(next_run(&mut reattached, |_| true).await, b_end);

            foreground.steps.write_all(b"3").unwrap();
            terminal.steps.write_all(b"3").unwrap();
            non_exec.steps.write_all(b"3").unwrap();
            let a_end = next_run(&mut a, finished).await;
            assert_eq!(a_end.key, a_run.key);
            assert_eq!(next_run(&mut second, finished).await, a_end);
            assert!(a_end.ended_at_ms.is_some() && b_end.ended_at_ms.is_some());
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let sessions = terminals.list_sessions("fixture");
                    let user = sessions
                        .iter()
                        .find(|session| session.session_id == terminal_session.session_id)
                        .unwrap();
                    if !user.running {
                        assert_eq!(user.exit_code, 0);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("fixture terminal did not exit");
            // The foreground tool's finish is an independent discovery trigger.
            tokio::time::timeout(Duration::from_secs(5), async {
                while registry.codex_scans() == scans {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("foreground Bash finish did not trigger discovery");
            let drain = async {
                loop {
                    for stream in [&mut old, &mut n] {
                        if let Ok(Ok(Some(frame))) =
                            tokio::time::timeout(Duration::from_millis(30), stream.message()).await
                        {
                            assert!(!frame.event_json.contains("external_runs"));
                        }
                    }
                }
            };
            assert!(tokio::time::timeout(Duration::from_millis(250), drain)
                .await
                .is_err());
            for chat in registry.list() {
                registry
                    .get(&chat.chat_id)
                    .unwrap()
                    .send(HarnessCommand::Shutdown)
                    .unwrap();
            }
            drop(idle);
            prs.finish().unwrap();
            server.abort();
        });
}

#[test]
fn hosted_codex_cards_follow_the_launch_across_bash_and_reattach() {
    if let Some(root) = std::env::var_os(FIXTURE_ENV) {
        run_actor(root.into());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(
            concat!(
                module_path!(),
                "::hosted_codex_cards_follow_the_launch_across_bash_and_reattach"
            )
            .trim_start_matches("gitterm::"),
        )
        .arg("--nocapture")
        .env(FIXTURE_ENV, root.path())
        .env_remove(CHAT_RUN_ENV)
        .env("GITTERM_V6_CONFIG_DIR", root.path().join("config"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(!stdout.contains("0 tests"), "{stdout}");
    for name in ["foreground", "background", "non-exec"] {
        let marker = fs::read_to_string(root.path().join(name).join("marker")).unwrap();
        assert!(
            !stdout.contains(&marker) && !stderr.contains(&marker),
            "marker reached the logs"
        );
    }
    assert!(!stdout.contains(CHAT_RUN_ENV) && !stderr.contains(CHAT_RUN_ENV));
}
