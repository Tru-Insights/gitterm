// Runs inside live_writes' subprocess harness: HOME and the absolute V6 root
// are synthetic before any GPUI/core service is constructed.
struct LiveFake {
    trace: tempfile::TempDir,
    spec:
        std::rc::Rc<std::cell::RefCell<Option<gitterm_core::task_host::command::TerminalCommand>>>,
}
impl LiveFake {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let trace = tempfile::tempdir().unwrap();
        let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = r#"#!/bin/sh
n=$(/usr/bin/find 'DIR' -name 'pid-*' | /usr/bin/wc -l | /usr/bin/tr -d ' ')
n=$((n + 1))
echo $$ > "DIR/pid-$n"
/usr/bin/env | /usr/bin/sort > "DIR/env-$n"
printf '%s\n' "$@" > "DIR/args-$n"
pwd -P > "DIR/pwd-$n"
/bin/ps -o pid,ppid,pgid,tpgid,sess,stat,command -p "$$,$PPID" > "DIR/ps-$n"
printf ready > "DIR/ready-$n"
if [ "$1" = exec ]; then
  cat > "DIR/stdin-$n"
  echo '{"type":"thread.started","thread_id":"placeholder-thread"}'
  echo '{"type":"turn.started"}'
  echo '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Placeholder result"}}'
  echo '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}'
  exit 0
fi
trap 'echo term >> "DIR/term-'"$n"'"; exec /bin/sleep 60' TERM
read -r placeholder
echo "read $?" >> "DIR/eof-$n"
exec /bin/sleep 60
"#.replace("DIR", &trace.path().display().to_string());
        for name in ["claude", "codex", "codex-wrapper"] {
            let path = bin.join(name);
            std::fs::write(&path, &script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Only this already isolated test subprocess changes PATH. Codex's
        // detected production environment now resolves the fake before all else.
        unsafe {
            std::env::set_var(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin",
                    bin.display()
                ),
            );
            std::env::set_var("SHELL", "/bin/zsh");
            std::env::remove_var("CODEX_HOME");
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }
        Self {
            trace,
            spec: Default::default(),
        }
    }
    fn ignore_hup(&self) {
        let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin");
        for name in ["claude", "codex", "codex-wrapper"] {
            let path = bin.join(name);
            let script = std::fs::read_to_string(&path).unwrap();
            std::fs::write(
                path,
                script.replacen("#!/bin/sh\n", "#!/bin/sh\ntrap '' HUP\n", 1),
            )
            .unwrap();
        }
    }
    fn file(&self, name: &str, run: usize) -> PathBuf {
        self.trace.path().join(format!("{name}-{run}"))
    }
    fn text(&self, name: &str, run: usize) -> String {
        std::fs::read_to_string(self.file(name, run)).unwrap()
    }
    fn prepare_recorder(&self, owner: &Entity<TaskHostOwner>, cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let exe = std::env::current_exe().unwrap();
        let recorder = self.trace.path().join("recorder");
        let quote = gitterm_core::workers::shell_word;
        std::fs::write(&recorder, format!(
            "#!/bin/sh\nexport GITTERM_TEST_RECORD_PATH=\"$2\" GITTERM_TEST_RECORD_SHELL=\"$3\"\nexec {} --exact task_host_tests::live_writes::live_recorder --nocapture\n", quote(exe.to_str().unwrap())
        )).unwrap();
        std::fs::set_permissions(&recorder, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old = format!("'{}'", exe.display().to_string().replace('\'', "'\\''"));
        let new = format!("'{}'", recorder.display());
        let captured = self.spec.clone();
        owner.update(cx, |owner, _| {
            owner.pause_live_worker_tick();
            owner.terminal_spec_hook = Some(Box::new(move |spec| {
                let command = spec.env.get_mut("GITTERM_STARTUP_CMD").unwrap();
                assert!(command.contains(&old));
                *command = command.replace(&old, &new);
                *captured.borrow_mut() = Some(spec.clone());
            }));
        });
    }
}

struct LiveProbe {
    child: std::process::Child,
    process: Option<gitterm_core::worker_process::WorkerProcess>,
}
impl Drop for LiveProbe {
    fn drop(&mut self) {
        if let Some(process) = self.process.take()
            && let Err(error) = process.stop()
        {
            eprintln!("stop fake probe: {error}");
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn live_recorder() {
    let Some(path) = std::env::var_os("GITTERM_TEST_RECORD_PATH") else {
        return;
    };
    let shell = std::env::var("GITTERM_TEST_RECORD_SHELL")
        .unwrap()
        .parse()
        .unwrap();
    gitterm_core::worker_process::record_launch(Path::new(&path), shell).unwrap();
}

fn worker_settings(fixture: &Fixture) {
    std::fs::write(
        fixture.iced.join("settings.json"),
        serde_json::to_vec(&json!({
            "agent_presets": [
                {"name": "Claude", "command": "claude --model placeholder"},
                {"name": "Codex", "command": "codex -m placeholder"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
}

fn fresh_limits(fixture: &Fixture, held: bool) {
    use gitterm_core::plan_limits::{LimitWindow, PlanLimits, PlanLimitsFile, Provider};
    let now = chrono::Utc::now().timestamp();
    let mut file = PlanLimitsFile::default();
    for provider in [Provider::Codex, Provider::Claude] {
        file.absorb(PlanLimits {
            provider,
            observed_at: now,
            local: Some(true),
            windows: vec![LimitWindow {
                label: "7d".into(),
                used_percent: Some(if held { 99.0 } else { 0.0 }),
                resets_at: Some(now + 86400),
            }],
            alerts: vec![],
            plan_type: None,
            credits: None,
        });
    }
    file.save(&PlanLimitsFile::path_in(&fixture.iced)).unwrap();
}

fn launch_live(
    cx: &mut TestAppContext,
    sender: &TaskControlSender,
    id: &str,
    preset: &str,
) -> Result<serde_json::Value, String> {
    dispatch(
        cx,
        sender,
        TaskControlOperation::LaunchSession(req(json!({"task_id": id, "preset_name": preset}))),
    )
}

#[gpui::test]
fn live_workers_launch_record_identity_and_restart_without_adoption(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_workers_launch_record_identity_and_restart_without_adoption") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    for (n, preset) in [(1, "Claude"), (3, "Codex")] {
        let created = dispatch(cx, &sender, TaskControlOperation::Create(req(json!({
            "title": format!("Placeholder {preset}"), "objective": "Placeholder objective", "repository_path": git.repo, "issue_key": "TRU-274"
        })))).unwrap();
        let id = created["task_id"].as_str().unwrap();
        let result = launch_live(cx, &sender, id, preset).unwrap();
        let session = result["session_id"].as_str().unwrap();
        wait_until(cx, |_| fake.file("ready", n).exists());
        wait_until(cx, |cx| {
            owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
            TaskStore::load(fixture.source())
                .unwrap()
                .get(id)
                .unwrap()
                .sessions[0]
                .launch_identity
                .is_some()
        });
        assert_eq!(
            PathBuf::from(fake.text("pwd", n).trim()),
            PathBuf::from(created["worktree"]["path"].as_str().unwrap())
                .canonicalize()
                .unwrap()
        );
        let env = fake.text("env", n);
        assert!(env.contains(&format!("HOME={}\n", std::env::var("HOME").unwrap())));
        assert!(env.contains(&format!(
            "GITTERM_V6_CONFIG_DIR={}\n",
            fixture.iced.display()
        )));
        assert!(env.contains("GITTERM_V6_TASK_MCP_URL="));
        assert!(fake.text("args", n).contains("placeholder"));
        // The core terminal spec is pinned against pre-extraction Iced by
        // command_tests. Execute its startup in the same empty synthetic
        // home, and compare what the provider actually receives from GPUI.
        let mut iced = fake.spec.borrow().clone().unwrap();
        let startup = iced.env.remove("GITTERM_STARTUP_CMD").unwrap().replace(
            &format!("'{}'", fake.trace.path().join("recorder").display()),
            "/usr/bin/true",
        );
        let probe = std::process::Command::new(&iced.program)
            .args(["-l", "-c", &startup])
            .envs(&iced.env)
            // Iced's PTY receives its tab id; GPUI's backend currently uses
            // 278. Give the Iced probe the same synthetic terminal id.
            .env("ALACRITTY_WINDOW_ID", "278")
            .env("WINDOWID", "278")
            .current_dir(&iced.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut process = gitterm_core::worker_process::WorkerProcess::new().unwrap();
        gitterm_core::worker_process::record_process(&process.pid_file(), probe.id()).unwrap();
        process.persisted_identity = process.launch_identity().unwrap();
        let probe = LiveProbe {
            child: probe,
            process: Some(process),
        };
        wait_until(cx, |_| fake.file("ready", n + 1).exists());
        for file in ["args", "pwd"] {
            assert_eq!(
                fake.text(file, n),
                fake.text(file, n + 1),
                "{preset}: {file}"
            );
        }
        let environment = |run| -> std::collections::BTreeMap<String, String> {
            fake.text("env", run)
                .lines()
                .filter_map(|line| line.split_once('='))
                .filter(|(key, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(key))
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect()
        };
        let actual = environment(n);
        let expected = environment(n + 1);
        let differing: Vec<_> = actual
            .keys()
            .chain(expected.keys())
            .filter(|key| actual.get(*key) != expected.get(*key))
            .collect();
        assert!(
            differing.is_empty(),
            "{preset} environment names differ: {differing:?}"
        );
        drop(probe);

        assert!(owner.read_with(cx, |owner, _| {
            owner
                .host()
                .store()
                .as_ref()
                .unwrap()
                .get(id)
                .unwrap()
                .sessions
                .iter()
                .any(|record| record.task_session_id == session)
        }));
    }
    owner.update(cx, |owner, cx| {
        let callers: Vec<_> = owner.host_terminals();
        assert_eq!(callers.len(), 2);
        owner.quit(cx);
        for caller in callers {
            assert!(owner.host().require_issued_caller(Some(&caller), "consult_request").is_err());
        }
    });
    let (restarted, _) = start(&fixture, cx);
    restarted.read_with(cx, |owner, _| {
        assert!(owner.host_terminals().is_empty());
        assert!(owner.terminal_working_sessions().is_empty());
    });
    restarted.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn live_plan_hold_and_queue_promotion(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_plan_hold_and_queue_promotion") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, true);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    assert_eq!(
        launch_live(cx, &sender, id, "Codex").unwrap()["queued"],
        true
    );
    owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
    assert!(!fake.file("ready", 1).exists());
    fresh_limits(&fixture, false);
    owner.update(cx, |owner, cx| {
        owner.test_reset_plan_limits(&fixture.iced);
        owner.live_worker_tick(cx);
    });
    wait_until(cx, |_| fake.file("ready", 1).exists());
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_save_failure_stops_unpublished_fake(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_save_failure_stops_unpublished_fake") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    fake.ignore_hup();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let trace = fake.trace.path().to_path_buf();
    let root = fixture.iced.clone();
    owner.update(cx, |owner, _| {
        owner.before_publish = Some(Box::new(move |_| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !trace.join("ready-1").exists() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            live_set_mode(&root, 0o500);
        }))
    });
    let began = Instant::now();
    let failed = launch_live(cx, &sender, id, "Claude");
    live_set_mode(&fixture.iced, 0o700);
    assert!(failed.unwrap_err().contains("atomically write"));
    assert!(owner.read_with(cx, |owner, _| owner.host_terminals().is_empty()));
    let spec = fake.spec.borrow();
    let url = &spec.as_ref().unwrap().env["GITTERM_V6_TASK_MCP_URL"];
    let caller = url.split("caller=").nth(1).unwrap();
    assert!(owner.read_with(cx, |owner, _| {
        owner.host().require_issued_caller(Some(caller), "consult_request").is_err()
    }));
    let pid: u32 = fake.text("pid", 1).trim().parse().unwrap();
    wait_until(cx, |_| {
        gitterm_core::worker_process::macos::info(pid)
            .unwrap()
            .is_none()
    });
    eprintln!("DIAG eof={:?} term={:?} elapsed={:?}\n{}", std::fs::read_to_string(fake.file("eof", 1)).ok(), fake.file("term", 1).exists(), began.elapsed(), fake.text("ps", 1));
    assert!(
        fake.file("term", 1).exists(),
        "worker must receive TERM despite ignoring HUP"
    );
    assert!(
        began.elapsed() >= Duration::from_secs(2),
        "KILL must wait for grace"
    );
    owner.update(cx, |owner, cx| owner.quit(cx));
}

fn live_set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn open_live_caller(
    fixture: &Fixture,
    git: &GitFixture,
    cx: &mut TestAppContext,
) -> (Chats, String) {
    let chats = Chats::new(fixture, cx);
    let workspace = req(
        json!({"name": "FX", "abbrev": "FX", "color": "blue", "dir": git.root, "repos": [git.repo], "tabs": []}),
    );
    chats.set_workspaces(vec![workspace], cx);
    let caller = chats.open_in(fixture, Some("placeholder-chat"), &git.repo, cx);
    (chats, caller)
}

#[gpui::test]
fn live_review_consult_match_iced_runner_argv_env_cwd(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_review_consult_match_iced_runner_argv_env_cwd") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    fresh_limits(&fixture, false);
    let (_chats, caller) = open_live_caller(&fixture, &git, cx);
    let (owner, sender) = start(&fixture, cx);
    owner.read_with(cx, |owner, _| owner.claude_mcp_servers(&caller));
    for (n, review) in [(1, true), (3, false)] {
        let operation = if review {
            TaskControlOperation::RequestReview(req(
                json!({"target": "uncommitted", "checkout": git.repo, "model": "placeholder"}),
            ))
        } else {
            TaskControlOperation::RequestConsult(req(
                json!({"brief": "Placeholder advice", "checkout": git.repo, "model": "placeholder"}),
            ))
        };
        let result = dispatch_as(cx, &sender, operation, Some(&caller)).unwrap();
        assert_eq!(result["queued"], false, "{result}");
        let id = result["delegation_id"].as_str().unwrap();
        wait_until(cx, |cx| {
            owner.read_with(cx, |owner, _| {
                owner
                    .host()
                    .store()
                    .as_ref()
                    .unwrap()
                    .delegation(id)
                    .unwrap()
                    .status
                    .is_final()
            })
        });
        let record = TaskStore::load(fixture.source())
            .unwrap()
            .delegation(id)
            .unwrap()
            .clone();
        assert!(record.result.is_some());
        assert!(!record.is_delivered());
        let mut iced_run = gitterm_core::delegations::codex_run(&record, &fixture.iced).unwrap();
        iced_run.guidelines = owner.read_with(cx, |owner, cx| {
            owner.launch_instructions(
                &iced_run.cwd,
                gitterm_core::guidelines::InstructionFile::AgentsMd,
                &record.parent.workspace,
                false,
                cx,
            )
        });
        // This is Iced's exact runner entry, with the same detected environment.
        // Only the scripts installed by LiveFake can be resolved on PATH.
        let outcome = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let (progress, _events) = tokio::sync::mpsc::unbounded_channel();
            runtime.block_on(gitterm_core::codex_runner::run(iced_run, progress))
        })
        .join()
        .unwrap();
        assert!(outcome.is_ok(), "{outcome:?}");
        for file in ["args", "env", "pwd", "stdin"] {
            assert_eq!(
                fake.text(file, n),
                fake.text(file, n + 1),
                "{file}, review={review}"
            );
        }
    }
    let delivered = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let captured = delivered.clone();
    owner.update(cx, |owner, cx| {
        owner.submit_hook = Some(Box::new(move |submission| { captured.borrow_mut().push(submission.clone()); Some(true) }));
        owner.deliver_results(cx);
        owner.deliver_results(cx);
    });
    assert_eq!(delivered.borrow().len(), 1);
    assert_eq!(delivered.borrow()[0].batch.delegation_ids.len(), 2);
    assert!(TaskStore::load(fixture.source()).unwrap().delegations().iter().all(|d| d.is_delivered()));
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_delegate_final_stop_grace_and_reused_identity_refusal(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_delegate_final_stop_grace_and_reused_identity_refusal") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (_chats, caller) = open_live_caller(&fixture, &git, cx);
    let (owner, sender) = start(&fixture, cx);
    owner.read_with(cx, |owner, _| owner.claude_mcp_servers(&caller));
    fake.prepare_recorder(&owner, cx);
    for (n, refused) in [(1, false), (2, true)] {
        let result = dispatch_as(cx, &sender, TaskControlOperation::DelegateTask(req(json!({
            "title": format!("Placeholder work {n}"), "objective": "Placeholder objective", "repo": git.repo,
            "preset_name": "Codex", "issue_key": "TRU-274", "time_limit_minutes": 5
        }))), Some(&caller)).unwrap();
        assert_eq!(result["queued"], false, "{result}");
        let session = result["task_session_id"].as_str().unwrap();
        let id = result["task_id"].as_str().unwrap();
        wait_until(cx, |_| fake.file("ready", n).exists());
        wait_until(cx, |cx| {
            owner.update(cx, |owner, cx| {
                owner.live_worker_tick(cx);
                owner.test_worker_identity(session, None)
            })
        });
        if refused {
            assert!(owner.update(cx, |owner, _| {
                owner.test_worker_identity(session, Some("reused-pid-birth"))
            }));
        }
        dispatch_as(
            cx,
            &sender,
            TaskControlOperation::UpdateHandoff(req(json!({
                "task_id": id, "status": "done", "summary": "Placeholder result"
            }))),
            Some(session),
        )
        .unwrap();
        owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
        assert!(!fake.file("term", n).exists(), "open parent must receive its result before final close");
        let began = Instant::now();
        owner.update(cx, |owner, cx| {
            owner.submit_hook = Some(Box::new(|_| Some(true)));
            owner.deliver_results(cx);
            owner.live_worker_tick(cx);
        });
        assert!(owner.read_with(cx, |owner, _| {
            owner.host_terminals().iter().any(|id| id == session)
        }));
        if refused {
            wait_until(cx, |cx| {
                owner.read_with(cx, |owner, _| owner.test_worker_stop_refused(session))
            });
            assert!(!fake.file("term", n).exists());
            assert!(owner.read_with(cx, |owner, _| {
                owner.host_terminals().iter().any(|id| id == session)
            }));
            owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
            assert!(owner.read_with(cx, |owner, _| owner.test_worker_stop_refused(session)));
        } else {
            wait_until(cx, |_| fake.file("term", n).exists());
            wait_until(cx, |cx| {
                owner.read_with(cx, |owner, _| {
                    !owner.host_terminals().iter().any(|id| id == session)
                })
            });
            assert!(began.elapsed() >= Duration::from_secs(2));
        }
    }
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_attach_failure_stops_unpublished_fake(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_attach_failure_stops_unpublished_fake") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    fake.ignore_hup();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let other = dispatch(cx, &sender, TaskControlOperation::Create(req(json!({
        "title": "Other placeholder", "objective": "Placeholder objective", "repository_path": git.repo, "issue_key": "TRU-274"
    })))).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    let id = created["task_id"].as_str().unwrap();
    owner.update(cx, |owner, _| {
        let mut worker = worker_delegation("placeholder-worker", id, "gone");
        if let gitterm_core::tasks::DelegationChild::TaskSession { model, .. } = &mut worker.child {
            *model = None;
        }
        owner.own_worker(worker);
    });
    let trace = fake.trace.path().to_path_buf();
    owner.update(cx, |owner, _| {
        owner.before_publish = Some(Box::new(move |owner| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !trace.join("ready-1").exists() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            let path = owner.host().store().as_ref().unwrap().path().to_path_buf();
            let mut document: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            document["delegations"][0]["child"]["task_id"] = json!(other);
            std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
            owner
                .host_mut()
                .replace_store(Some(TaskStore::load(&path).unwrap()));
        }))
    });
    let began = Instant::now();
    let failed = launch_live(cx, &sender, id, "Codex").unwrap_err();
    assert!(failed.contains("could not attach"), "{failed}");
    assert!(owner.read_with(cx, |owner, _| owner.host_terminals().is_empty()));
    let spec = fake.spec.borrow();
    let url = &spec.as_ref().unwrap().env["GITTERM_V6_TASK_MCP_URL"];
    let caller = url.split("caller=").nth(1).unwrap();
    assert!(owner.read_with(cx, |owner, _| {
        owner.host().require_issued_caller(Some(caller), "consult_request").is_err()
    }));
    assert!(
        TaskStore::load(fixture.source())
            .unwrap()
            .get(id)
            .unwrap()
            .sessions
            .is_empty()
    );
    let pid: u32 = fake.text("pid", 1).trim().parse().unwrap();
    wait_until(cx, |_| {
        gitterm_core::worker_process::macos::info(pid)
            .unwrap()
            .is_none()
    });
    assert!(
        fake.file("term", 1).exists(),
        "worker must receive TERM despite ignoring HUP"
    );
    assert!(
        began.elapsed() >= Duration::from_secs(2),
        "KILL must wait for grace"
    );
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_row60_worker_deadline_logs_attention_pr_lookup_and_stop(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_row60_worker_deadline_logs_attention_pr_lookup_and_stop") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (chats, caller) = open_live_caller(&fixture, &git, cx);
    let (owner, sender) = start(&fixture, cx);
    owner.read_with(cx, |owner, _| owner.claude_mcp_servers(&caller));
    fake.prepare_recorder(&owner, cx);
    let result = dispatch_as(
        cx,
        &sender,
        TaskControlOperation::DelegateTask(req(json!({
            "title": "Placeholder deadline", "objective": "Placeholder objective", "repo": git.repo,
            "preset_name": "Codex", "issue_key": "TRU-274", "time_limit_minutes": 5
        }))),
        Some(&caller),
    )
    .unwrap();
    chats.owner.update(cx, |owner, _| {
        owner.notifications = Some(crate::notifications::Notifications::new(Instant::now()))
    });
    let session = result["task_session_id"].as_str().unwrap();
    let id = result["delegation_id"].as_str().unwrap();
    let branch = gitterm_core::work::pr_discovery::TaskBranch {
        repo: "placeholder/repo".into(),
        branch: "placeholder-branch".into(),
    };
    let other = gitterm_core::work::pr_discovery::TaskBranch {
        repo: "placeholder/other".into(),
        branch: "other-branch".into(),
    };
    let mut snapshot = crate::pr_live::Snapshot::default();
    snapshot
        .branch_reads
        .insert(branch.clone(), ("already-read".into(), vec![]));
    snapshot
        .branch_reads
        .insert(other.clone(), ("unrelated-read".into(), vec![]));
    let prs = crate::pr_live::LivePrs::with_client(
        &fixture.iced,
        snapshot,
        Arc::new(|| Err("fake PR lookup: must only request on the owner".into())),
    );
    cx.update(|cx| cx.set_global(prs.clone()));
    edit_background_store(&owner, cx, |doc| {
        doc["tasks"][0]["repository"]["remote_url"] = json!("https://github.com/placeholder/repo");
        doc["tasks"][0]["branch"] = json!("placeholder-branch");
    });
    wait_until(cx, |_| fake.file("ready", 1).exists());
    wait_until(cx, |cx| {
        owner.update(cx, |owner, cx| {
            owner.live_worker_tick(cx);
            owner.test_worker_identity(session, None)
        })
    });
    owner.update(cx, |owner, cx| {
        let path = owner.host().store().as_ref().unwrap().path().to_path_buf();
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let record = document["delegations"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|record| record["delegation_id"] == id)
            .unwrap();
        record["time_limit_deadline_unix_ms"] = json!(1);
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        owner
            .host_mut()
            .replace_store(Some(TaskStore::load(&path).unwrap()));
        owner.live_worker_tick(cx);
    });
    let saved = TaskStore::load(fixture.source()).unwrap();
    let record = saved.delegation(id).unwrap();
    settle(cx);
    let reason = chats.owner.read_with(cx, |owner, cx| {
        owner.chats[&caller]
            .read(cx)
            .notification_attention
            .test_reason()
    });
    assert_eq!(
        reason,
        Some(gitterm_core::attention::AttentionReason::DelegationFailed(
            gitterm_core::tasks::DelegationKind::Implement
        ))
    );
    assert!(
        prs.read(|snapshot| snapshot.branch_reads[&branch].0.is_empty()),
        "deadline must request its task branch PR lookup"
    );
    assert_eq!(
        prs.read(|snapshot| snapshot.branch_reads[&other].0.clone()),
        "unrelated-read"
    );
    assert!(record.time_limit_reached_at.is_some());
    assert!(record.status.is_final());
    assert!(!record.is_delivered());
    owner.update(cx, |owner, cx| {
        owner.submit_hook = Some(Box::new(|_| Some(true)));
        owner.deliver_results(cx);
        owner.live_worker_tick(cx);
    });
    wait_until(cx, |cx| {
        owner.read_with(cx, |owner, _| {
            !owner.host_terminals().iter().any(|id| id == session)
        })
    });
    assert!(fake.file("term", 1).exists());
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_worker_terminal_can_request_consult_and_delegate(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_worker_terminal_can_request_consult_and_delegate") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (_chats, caller) = open_live_caller(&fixture, &git, cx);
    let (owner, sender) = start(&fixture, cx);
    owner.read_with(cx, |owner, _| owner.claude_mcp_servers(&caller));
    fake.prepare_recorder(&owner, cx);
    let first = dispatch_as(
        cx,
        &sender,
        TaskControlOperation::DelegateTask(req(json!({
            "title": "Placeholder parent", "objective": "Placeholder objective", "repo": git.repo,
            "preset_name": "Codex", "issue_key": "TRU-274"
        }))),
        Some(&caller),
    )
    .unwrap();
    let worker = first["task_session_id"].as_str().unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    let consult = dispatch_as(
        cx,
        &sender,
        TaskControlOperation::RequestConsult(req(json!({
            "brief": "Placeholder advice"
        }))),
        Some(worker),
    )
    .unwrap();
    let id = consult["delegation_id"].as_str().unwrap();
    wait_until(cx, |cx| {
        owner.read_with(cx, |owner, _| {
            owner
                .host()
                .store()
                .as_ref()
                .unwrap()
                .delegation(id)
                .unwrap()
                .status
                .is_final()
        })
    });
    assert_eq!(
        TaskStore::load(fixture.source())
            .unwrap()
            .delegation(id)
            .unwrap()
            .parent
            .session_uid,
        worker
    );
    assert_eq!(
        PathBuf::from(fake.text("pwd", 2).trim()),
        PathBuf::from(fake.text("pwd", 1).trim())
    );
    let second = dispatch_as(
        cx,
        &sender,
        TaskControlOperation::DelegateTask(req(json!({
            "title": "Placeholder child", "objective": "Placeholder objective", "repo": git.repo,
            "preset_name": "Codex", "issue_key": "TRU-274"
        }))),
        Some(worker),
    )
    .unwrap();
    assert_eq!(second["queued"], false);
    wait_until(cx, |_| fake.file("ready", 3).exists());
    let child_session = second["task_session_id"].as_str().unwrap();
    owner.update(cx, |owner, cx| {
        // Both callers were usable after publication; teardown must revoke
        // only the ended session, even while another worker stays alive.
        assert!(owner.host().require_issued_caller(Some(child_session), "consult_request").is_ok());
        owner.test_terminal_exited(worker, cx);
        assert!(owner.host().require_issued_caller(Some(worker), "consult_request").is_err());
        assert!(owner.host().require_issued_caller(Some(child_session), "consult_request").is_ok());
        owner.session_closed(child_session, cx);
        assert!(owner.host().require_issued_caller(Some(child_session), "consult_request").is_err());
    });
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_worker_notify_releases_slot_but_imported_notify_stays_closed(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_worker_notify_releases_slot_but_imported_notify_stays_closed") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    let settings = fixture.iced.join("settings.json");
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    value["max_concurrent_local_tasks"] = json!(1);
    std::fs::write(settings, serde_json::to_vec(&value).unwrap()).unwrap();
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let first = create(cx, &sender, &git.repo);
    let id = first["task_id"].as_str().unwrap();
    let session = launch_live(cx, &sender, id, "Codex").unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    let next = dispatch(cx, &sender, TaskControlOperation::Create(req(json!({
        "title": "Next placeholder", "objective": "Placeholder objective", "repository_path": git.repo, "issue_key": "TRU-274"
    })))).unwrap();
    assert_eq!(
        launch_live(cx, &sender, next["task_id"].as_str().unwrap(), "Codex").unwrap()["queued"],
        true
    );
    let event = |session: &str, event_type: &str| {
        TaskControlOperation::SessionEvent(req(
            json!({"task_id": id, "session_id": session, "event_type": event_type}),
        ))
    };
    assert_eq!(
        dispatch(cx, &sender, event("imported-worker", "agent-turn-complete")),
        Err(gitterm_core::preview::service::preview_notice("notify"))
    );
    assert_eq!(
        dispatch(cx, &sender, event(&session, "other-event")),
        Err(gitterm_core::preview::service::preview_notice("notify"))
    );
    assert_eq!(
        dispatch(cx, &sender, event(&session, "agent-turn-complete")).unwrap()["waiting_for_input"],
        true
    );
    owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
    wait_until(cx, |_| fake.file("ready", 2).exists());
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_observed_limits_hold_later_launches(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_observed_limits_hold_later_launches") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let now = chrono::Utc::now().timestamp() + 1;
    let sessions = gitterm_core::limits::local_codex_sessions().unwrap();
    assert!(sessions.starts_with(std::env::var_os("HOME").unwrap()));
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("rollout-placeholder.jsonl"), serde_json::to_string(&json!({
        "timestamp": chrono::DateTime::from_timestamp(now, 0).unwrap().to_rfc3339(),
        "type": "event_msg", "payload": {"type": "token_count", "rate_limits": {
            "limit_id": "codex", "primary": {"used_percent": 100, "window_minutes": 300, "resets_at": now + 3600},
            "rate_limit_reached_type": "primary"
        }}
    })).unwrap() + "\n").unwrap();
    let polled_at = Instant::now();
    owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
    wait_until(cx, |cx| {
        owner.update(cx, |owner, _| {
            owner
                .test_plan_limits()
                .file()
                .codex
                .as_ref()
                .is_some_and(|limits| limits.observed_at == now)
        })
    });
    let first = create(cx, &sender, &git.repo);
    assert_eq!(
        launch_live(cx, &sender, first["task_id"].as_str().unwrap(), "Codex").unwrap()["queued"],
        true
    );
    owner.update(cx, |owner, cx| {
        owner.test_claude_limit(
            &gitterm_core::chat::types::RateLimitReading {
                observed_at: now,
                info: json!({
                    "status": "rejected", "rateLimitType": "five_hour", "resetsAt": now + 3600
                }),
            },
            cx,
        )
    });
    let second = dispatch(cx, &sender, TaskControlOperation::Create(req(json!({
        "title": "Claude held", "objective": "Placeholder", "repository_path": git.repo, "issue_key": "TRU-274"
    })))).unwrap();
    assert_eq!(
        launch_live(cx, &sender, second["task_id"].as_str().unwrap(), "Claude").unwrap()["queued"],
        true
    );
    assert!(!fake.file("ready", 1).exists());
    owner.update(cx, |owner, _| {
        let state = owner.test_plan_limits();
        assert!(!state.codex_read_due(polled_at + Duration::from_secs(59)));
        assert!(state.codex_read_due(
            polled_at + gitterm_core::limits::CODEX_READ_EVERY + Duration::from_secs(1)
        ));
    });
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_notify_idle_input_reclaims_worker_capacity(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_notify_idle_input_reclaims_worker_capacity") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let launched = launch_live(cx, &sender, id, "Codex").unwrap();
    let session = launched["session_id"].as_str().unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    dispatch(
        cx,
        &sender,
        TaskControlOperation::SessionEvent(req(json!({
            "task_id": id, "session_id": session, "event_type": "agent-turn-complete"
        }))),
    )
    .unwrap();
    owner.update(cx, |owner, cx| {
        assert_eq!(owner.test_worker_counts(cx), (0, 0));
        owner.test_terminal_input(session, cx);
        assert_eq!(owner.test_worker_counts(cx), (1, 1));
    });
    assert_eq!(
        stored_task(&owner, id, cx).lifecycle,
        TaskLifecycle::Running
    );
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn live_explicit_relaunch_attaches_saved_worker_constraints(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_explicit_relaunch_attaches_saved_worker_constraints") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    std::fs::write(
        fixture.iced.join("settings.json"),
        serde_json::to_vec(&json!({
            "agent_presets": [{"name": "Codex", "command": "codex"}]
        }))
        .unwrap(),
    )
    .unwrap();
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    owner.update(cx, |owner, _| {
        let mut worker = worker_delegation("saved-worker", id, "old-session");
        worker.options =
            req(json!({"effort": "high", "add_dirs": [git.repo], "time_limit_minutes": 5}));
        owner.own_worker(worker);
        owner.shutdown();
    });
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let launched = launch_live(cx, &sender, id, "Codex").unwrap();
    let session = launched["session_id"].as_str().unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    let args = fake.text("args", 1);
    assert!(args.contains("fixture-model"), "{args}");
    assert!(args.contains("high"), "{args}");
    assert!(args.contains(git.repo.to_str().unwrap()), "{args}");
    let saved = TaskStore::load(fixture.source()).unwrap();
    let worker = saved.delegation("saved-worker").unwrap();
    assert!(
        matches!(&worker.child, gitterm_core::tasks::DelegationChild::TaskSession {
        task_session_id: Some(attached), ..
    } if attached == session)
    );
    assert!(saved.worker_time_limit("saved-worker").unwrap().is_some());
    wait_until(cx, |cx| {
        owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
        TaskStore::load(fixture.source())
            .unwrap()
            .get(id)
            .unwrap()
            .sessions
            .iter()
            .any(|record| record.task_session_id == session && record.launch_identity.is_some())
    });
    owner.update(cx, |owner, cx| {
        let path = owner.host().store().as_ref().unwrap().path().to_path_buf();
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        document["delegations"][0]["time_limit_deadline_unix_ms"] = json!(1);
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        owner
            .host_mut()
            .replace_store(Some(TaskStore::load(&path).unwrap()));
        owner.live_worker_tick(cx);
    });
    assert!(
        TaskStore::load(fixture.source())
            .unwrap()
            .delegation("saved-worker")
            .unwrap()
            .time_limit_reached_at
            .is_some()
    );
    wait_until(cx, |cx| {
        owner.read_with(cx, |owner, _| {
            !owner.host_terminals().iter().any(|id| id == session)
        })
    });
    assert!(fake.file("term", 1).exists());
    owner.update(cx, |owner, cx| owner.quit(cx));
}

// These parity rows exercise persistence and activity, not TERM grace. Keep
// their fake children finite even if an assertion interrupts normal teardown.
fn w6a_fake() -> LiveFake {
    let fake = LiveFake::new();
    let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin");
    for name in ["claude", "codex", "codex-wrapper"] {
        let path = bin.join(name);
        let script = std::fs::read_to_string(&path).unwrap().replace(
            "read -r placeholder\nexec /bin/sleep 60",
            "printf 'placeholder activity\n'\nexec /bin/sleep 20",
        );
        std::fs::write(path, script).unwrap();
    }
    fake
}

#[gpui::test]
fn tru274_w6a_it1_input_resumes_interrupted_terminal(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_it1_input_resumes_interrupted_terminal") { return; }
    cx.background_executor.allow_parking();
    let fake = w6a_fake();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let session = launch_live(cx, &sender, id, "Codex").unwrap()["session_id"].as_str().unwrap().to_string();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    owner.update(cx, |owner, cx| {
        owner.test_set_terminal_idle(&session);
        owner.host_mut().store_mut().as_mut().unwrap().record_lifecycle_signal(
            id, TaskLifecycle::Interrupted, None, &chrono::Utc::now().to_rfc3339()
        ).unwrap();
        owner.test_terminal_input(&session, cx);
        assert!(owner.notification_session_working(&session));
        assert_eq!(owner.host().store().as_ref().unwrap().get(id).unwrap().lifecycle, TaskLifecycle::Running);
        owner.quit(cx);
    });
}

fn w6a_quit_worker(name: &str, cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child(name) { return; }
    cx.background_executor.allow_parking();
    let fake = w6a_fake();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    launch_live(cx, &sender, id, "Codex").unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    assert!(TaskStore::load(fixture.source()).unwrap().get(id).unwrap().sessions[0].launch_identity.is_none());
    owner.update(cx, |owner, cx| owner.quit(cx));
    assert!(TaskStore::load(fixture.source()).unwrap().get(id).unwrap().sessions[0].launch_identity.is_some());
}

#[gpui::test]
fn tru274_w6a_bg78_quit_saves_last_worker_identity(cx: &mut TestAppContext) {
    w6a_quit_worker("tru274_w6a_bg78_quit_saves_last_worker_identity", cx);
}

#[gpui::test]
fn tru274_w6a_bg116_quit_logs_surviving_children(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg116_quit_logs_surviving_children") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    owner.update(cx, |owner, _| {
        owner.pause_live_worker_tick();
        owner.terminal_spec_hook = Some(Box::new(|spec| {
            // No launch recorder: Iced logs an unknown PTY child when no
            // persisted identity can prove that it has exited.
            spec.program = "/bin/sh".into();
            spec.args = vec!["-c".into(), "exec /bin/sleep 20".into()];
        }));
    });
    let created = create(cx, &sender, &git.repo);
    launch_live(cx, &sender, created["task_id"].as_str().unwrap(), "Codex").unwrap();
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg130_quit_removes_only_own_instance(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg130_quit_removes_only_own_instance") { return; }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let (owner, _) = start(&fixture, cx);
    let own = fixture.iced.join(format!("instance-{}", std::process::id()));
    let other = fixture.iced.join("instance-other-placeholder");
    for dir in [&own, &other] { std::fs::create_dir(dir).unwrap(); std::fs::write(dir.join("instructions.md"), "placeholder").unwrap(); }
    owner.update(cx, |owner, cx| owner.quit(cx));
    assert!(!own.exists());
    assert!(other.join("instructions.md").is_file());
}

#[gpui::test]
fn tru274_w6a_ev53_selected_missing_worktree_records_missing(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_ev53_selected_missing_worktree_records_missing") { return; }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (owner, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let mut task = owner.read_with(cx, |o, _| o.host().store().as_ref().unwrap().get(id).unwrap().clone());
    task.worktree.path = Some(fixture.iced.join("missing-placeholder"));
    owner.update(cx, |owner, _| {
        owner.host_mut().store_mut().as_mut().unwrap().replace(task).unwrap();
    });
    let (shell, vcx) = golive10_shell(&fixture, &owner, cx);
    shell.update_in(vcx, |shell, window, cx| {
        shell.activate_task_in(crate::WorkspaceId::fixture(1), id, window, cx);
    });
    assert_eq!(TaskStore::load(fixture.source()).unwrap().get(id).unwrap().worktree.state, gitterm_core::tasks::TaskWorktreeState::Missing);
    owner.update(vcx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_w6a_ev267_worktree_snapshot_saves_task_change_counts(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_ev267_worktree_snapshot_saves_task_change_counts") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (owner, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let path = PathBuf::from(created["worktree"]["path"].as_str().unwrap());
    std::fs::write(path.join("placeholder-staged"), "staged").unwrap();
    std::fs::write(path.join("placeholder-untracked"), "untracked").unwrap();
    super::git(&path, &["add", "placeholder-staged"]);
    let (shell, vcx) = golive10_shell(&fixture, &owner, cx);
    shell.update(vcx, |s, cx| s.show_task_rail(cx));
    vcx.run_until_parked();
    vcx.executor().advance_clock(Duration::from_secs(5));
    wait_until(vcx, |cx| {
        // Keep worker ticks running while the real five-second flush debounce elapses.
        cx.executor().advance_clock(Duration::from_millis(250));
        TaskStore::load(fixture.source()).unwrap().get(id).unwrap().changes.checked_at.is_some()
    });
    let task = TaskStore::load(fixture.source()).unwrap().get(id).unwrap().clone();
    assert_eq!((task.changes.changed, task.changes.staged), (1, 1));
    owner.update(vcx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg62_pty_output_saves_activity_on_tick(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg62_pty_output_saves_activity_on_tick") { return; }
    cx.background_executor.allow_parking();
    let fake = w6a_fake();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    launch_live(cx, &sender, id, "Codex").unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    owner.update(cx, |owner, _| {
        let store = owner.host_mut().store_mut().as_mut().unwrap();
        let mut task = store.get(id).unwrap().clone();
        let old = (chrono::Utc::now() - chrono::Duration::minutes(3)).to_rfc3339();
        task.created_at = old.clone();
        for session in &mut task.sessions { session.created_at = old.clone(); }
        task.progress = None;
        store.replace(task).unwrap();
    });
    owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
    std::thread::sleep(Duration::from_secs(5));
    owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
    let progress = TaskStore::load(fixture.source()).unwrap().get(id).unwrap().progress.clone().unwrap();
    assert!(progress.last_activity_at.unwrap().ends_with(":00+00:00"));
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg56_startup_prunes_and_saves_phantom_claude_refs(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg56_startup_prunes_and_saves_phantom_claude_refs") { return; }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut task = task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree);
    task.sessions.push(req(json!({
        "task_session_id":"placeholder-session", "label":"Placeholder",
        "conversation":{"backend":"claude","session_id":"missing-placeholder"},
        "created_at":task.created_at, "updated_at":task.updated_at
    })));
    fixture.write_iced(vec![task], vec![]);
    let (owner, _) = start(&fixture, cx);
    let saved = TaskStore::load(fixture.source()).unwrap();
    assert!(saved.get("placeholder-task").unwrap().sessions[0].conversation.is_none());
    owner.update(cx, |owner, cx| owner.quit(cx));
}

fn w6a_terminal_save(name: &str, quit: bool, cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child(name) { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    let tabs = if quit {
        json!([{"dir":git.repo,"session_uid":"placeholder-shell"}, {"dir":git.repo,"session_uid":"placeholder-pending-close"}])
    } else { json!([{"dir":git.repo,"session_uid":"placeholder-shell"}]) };
    golive10_workspace(&fixture, &git.repo, tabs, json!([]));
    let (config, _) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = crate::workspace_config::live_desktop_store(lock.clone()).unwrap();
    let services = Arc::new(ServiceContext::production(&fixture.iced, std::process::id().to_string()).unwrap().for_gpui_live());
    let host = cx.update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx)).unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone())));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let cwd = git.repo.join("placeholder-cwd");
    std::fs::create_dir(&cwd).unwrap();
    shell.update(vcx, |shell, cx| {
        let pane = shell.active(cx).panes[&crate::session_pane_id(shell.active(cx).active_session.unwrap())].clone();
        pane.update(cx, |pane, cx| { pane.terminal_directory_changed(&cwd, cx); cx.notify(); });
    });
    vcx.run_until_parked();
    if quit {
        desktop.try_edit_workspaces(|file| {
            file.workspaces[0].tabs.retain(|tab| tab.session_uid.as_deref() != Some("placeholder-pending-close"));
            Ok(())
        }).wait().unwrap();
        if fixture.iced.join("settings.json").is_file() { std::fs::remove_file(fixture.iced.join("settings.json")).unwrap(); }
        std::fs::create_dir(fixture.iced.join("settings.json")).unwrap();
        assert!(desktop.edit_settings(|settings| settings.theme = "light".into()).wait().is_err());
        std::fs::remove_dir(fixture.iced.join("settings.json")).unwrap();
        shell.read_with(vcx, |shell, cx| shell.save_remote_tabs_on_quit(cx)).detach();
    } else {
        vcx.executor().advance_clock(Duration::from_millis(1500));
    }
    wait_until(vcx, |_| {
        let file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap()).unwrap();
        file.workspaces[0].tabs[0].dir == cwd.display().to_string()
    });
    if quit {
        wait_until(vcx, |_| fixture.iced.join("settings.json").is_file());
        let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(fixture.iced.join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings["theme"], "light");
        let saved: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap()).unwrap();
        assert_eq!(saved.workspaces[0].tabs.len(), 1, "quit must not resurrect the pending close");
    }
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg49_cwd_change_is_saved_after_debounce(cx: &mut TestAppContext) {
    w6a_terminal_save("tru274_w6a_bg49_cwd_change_is_saved_after_debounce", false, cx);
}

#[gpui::test]
fn tru274_w6a_bg112_quit_saves_local_cwd_and_retries_dirty_settings(cx: &mut TestAppContext) {
    w6a_terminal_save("tru274_w6a_bg112_quit_saves_local_cwd_and_retries_dirty_settings", true, cx);
}

#[gpui::test]
fn tru274_w6a_bg65_task_update_refreshes_roster_before_periodic_poll(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg65_task_update_refreshes_roster_before_periodic_poll") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (host, sender) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let created = create(vcx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap().to_owned();
    wait_until(vcx, |cx| shell.read_with(cx, |s, _| s.roster_facts.as_ref().is_some_and(|f| f.tasks.iter().any(|t| t.task_id == id))));
    settle(vcx);
    host.update(vcx, |host, cx| {
        let store = host.host_mut().store_mut().as_mut().unwrap();
        let mut task = store.get(&id).unwrap().clone();
        task.title = "Updated placeholder".into();
        store.replace(task).unwrap();
        cx.notify();
    });
    wait_until(vcx, |cx| shell.read_with(cx, |s, _| s.roster_facts.as_ref().is_some_and(|f|
        f.tasks.iter().any(|t| t.task_id == id && t.title == "Updated placeholder")
    )));
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg77_visible_task_rail_reads_unmanaged_worktrees(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg77_visible_task_rail_reads_unmanaged_worktrees") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    super::git(&git.repo, &["worktree", "add", "-q", "-b", "placeholder-rail", git.worktree.to_str().unwrap()]);
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    shell.update(vcx, |s, cx| s.show_task_rail(cx));
    vcx.run_until_parked();
    vcx.executor().advance_clock(Duration::from_secs(5));
    let selector: &'static str = Box::leak(format!("rail-Adopt-{}", git.worktree.display()).into_boxed_str());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        if vcx.debug_bounds(selector).is_some() { break; }
        assert!(Instant::now() < deadline, "unmanaged rail row was not shown");
        std::thread::sleep(Duration::from_millis(20));
    }
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg101_bottom_browser_caller_is_labelled_and_removed(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg101_bottom_browser_caller_is_labelled_and_removed") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([{"dir":git.repo,"session_uid":"placeholder-main"}]), json!([{"dir":git.repo}]));
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    shell.update(vcx, |s, cx| {
        let bottom = crate::bottom_pane_ids(s.active(cx), cx)[0].clone();
        let pane = s.active(cx).panes[&bottom].read(cx);
        let caller = format!("terminal-{}", pane.session.as_ref().unwrap().tab_id);
        let expected = format!("{} terminal", git.repo.file_name().unwrap().to_string_lossy());
        assert_eq!(s.browser_labels(cx).get(&caller), Some(&expected));
        s.workspaces[0].panes.remove(&bottom);
        assert!(!s.browser_labels(cx).contains_key(&caller));
    });
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_w6a_ev53_discovery_saves_bytes_and_draft_behind_copy(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_ev53_discovery_saves_bytes_and_draft_behind_copy") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (host, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let url = "https://example.invalid/placeholder/pull/1";
    host.update(cx, |host, _| host.delivery_probe_result = Some(gitterm_core::task_worktree::DeliveryDiscovery {
        local_head: "a".repeat(40),
        pull_request: Some(gitterm_core::task_worktree::DiscoveredPullRequest {
            url: url.into(), number: 1, head_sha: "b".repeat(40), is_draft: true,
        }),
    }));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    shell.update_in(vcx, |shell, window, cx| shell.activate_task_in(crate::WorkspaceId::fixture(1), id, window, cx));
    wait_until(vcx, |_| TaskStore::load(fixture.source()).unwrap().get(id).unwrap().delivery.commit_sha.is_some());
    shell.read_with(vcx, |shell, cx| {
        let saved = TaskStore::load(fixture.source()).unwrap().get(id).unwrap().clone();
        assert_eq!(saved.delivery.commit_sha, Some("a".repeat(40)));
        assert_eq!(saved.delivery.pr_url.as_deref(), Some(url));
        assert_eq!(saved.delivery.pr_number, Some(1));
        let rows = crate::task_panel::detail_rows(&saved, &shell.task_inputs(cx));
        assert!(rows.contains(&("DELIVERY", format!("PR #1 · draft · behind local work · {url}"))));
    });
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_w6a_bg62_chat_notes_match_iced_phase_and_line(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_w6a_bg62_chat_notes_match_iced_phase_and_line") { return; }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (host, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    use gitterm_core::chat::{runtime::RuntimeEvent, types::{HarnessEvent, ItemKind}};
    for (event, phase) in [
        (HarnessEvent::ItemStarted { id:"placeholder".into(), kind:ItemKind::ToolCall { name:"Read".into(), input:json!({}) } }, "Running Read"),
        (HarnessEvent::ThinkingDelta("placeholder".into()), "Thinking"),
        (HarnessEvent::TextDelta(format!("\n  {}  \nignored", "é".repeat(130))), "Responding"),
    ] {
        host.update(cx, |host, cx| {
            host.chat_progress(id, &RuntimeEvent::Harness(event));
            host.test_flush_progress(cx);
        });
        let saved = TaskStore::load(fixture.source()).unwrap().get(id).unwrap().progress.clone().unwrap();
        assert_eq!(saved.phase.as_deref(), Some(phase));
        if phase == "Responding" {
            assert_eq!(saved.last_update_line, Some(format!("{}…", "é".repeat(120))));
        }
    }
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_review_f1_quit_snapshot_survives_failed_write(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_review_f1_quit_snapshot_survives_failed_write") { return; }
    cx.background_executor.allow_parking();
    let _fake = w6a_fake();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([{"dir":git.repo,"session_uid":"placeholder-shell"}]), json!([]));
    let (config, _) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = crate::workspace_config::live_desktop_store(lock.clone()).unwrap();
    let services = Arc::new(ServiceContext::production(&fixture.iced, "placeholder").unwrap().for_gpui_live());
    let host = cx.update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx)).unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone())));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let cwd = git.repo.join("placeholder-final-cwd");
    std::fs::create_dir(&cwd).unwrap();
    shell.update(vcx, |shell, cx| {
        let pane = shell.active(cx).panes[&crate::session_pane_id(shell.active(cx).active_session.unwrap())].clone();
        pane.update(cx, |pane, cx| pane.terminal_directory_changed(&cwd, cx));
    });
    let path = fixture.iced.join("workspaces.json");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let save = shell.read_with(vcx, |shell, cx| shell.save_remote_tabs_on_quit(cx));
    let (sent, received) = std::sync::mpsc::channel();
    vcx.background_executor.spawn(async move { save.await; sent.send(()).unwrap(); }).detach();
    wait_until(vcx, |_| received.try_recv().is_ok());
    std::fs::remove_dir(&path).unwrap();
    desktop.drain().wait().unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved.workspaces[0].tabs[0].dir, cwd.display().to_string());
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_review_f5_changes_wait_for_progress_flush(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_review_f5_changes_wait_for_progress_flush") { return; }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (host, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let path = PathBuf::from(created["worktree"]["path"].as_str().unwrap());
    let before = std::fs::read(fixture.iced.join("tasks.json")).unwrap();
    host.update(cx, |host, cx| {
        host.worktree_changes(vec![(path.clone(), [1, 2, 3])], cx);
        assert_eq!(std::fs::read(fixture.iced.join("tasks.json")).unwrap(), before, "snapshot must only queue counts");
        host.chat_progress(id, &gitterm_core::chat::runtime::RuntimeEvent::Harness(gitterm_core::chat::types::HarnessEvent::ThinkingDelta("placeholder".into())));
        host.test_flush_progress(cx);
    });
    let saved = TaskStore::load(fixture.source()).unwrap().get(id).unwrap().clone();
    assert_eq!((saved.changes.staged, saved.changes.changed), (1, 5));
    assert_eq!(saved.progress.unwrap().phase.as_deref(), Some("Thinking"));
    // The latest snapshot must replace an unflushed snapshot, even if it matches the store.
    host.update(cx, |host, cx| {
        host.worktree_changes(vec![(path.clone(), [7, 8, 9])], cx);
        host.worktree_changes(vec![(path, [1, 2, 3])], cx);
        host.test_flush_progress(cx);
    });
    assert_eq!(TaskStore::load(fixture.source()).unwrap().get(id).unwrap().changes.changed, 5);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_review_f6_grid_edits_do_not_stamp_task_activity(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_review_f6_grid_edits_do_not_stamp_task_activity") { return; }
    cx.background_executor.allow_parking();
    let fake = w6a_fake();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (host, sender) = start(&fixture, cx);
    fake.prepare_recorder(&host, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    launch_live(cx, &sender, id, "Codex").unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    host.update(cx, |host, cx| {
        host.test_grid_changes_do_not_stamp_activity(id, cx);
    });
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn safe_mode_preserves_restored_worker_queue_for_normal_restart(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("safe_mode_preserves_restored_worker_queue_for_normal_restart") { return; }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, true);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    assert_eq!(launch_live(cx, &sender, id, "Codex").unwrap()["queued"], true);
    owner.update(cx, |owner, cx| owner.quit(cx));
    wait_until(cx, |_| HostLock::acquire(&fixture.iced).is_ok());
    fresh_limits(&fixture, false);
    cx.update(|cx| cx.set_global(crate::safe_mode::SafeMode(true)));
    let (safe, _) = start(&fixture, cx);
    fake.prepare_recorder(&safe, cx);
    safe.update(cx, |owner, cx| { owner.live_worker_tick(cx); owner.start_queued_runs(cx); });
    assert!(!fake.file("ready", 1).exists());
    assert_eq!(stored_task(&safe, id, cx).lifecycle, TaskLifecycle::Queued);
    safe.update(cx, |owner, cx| owner.quit(cx));
    wait_until(cx, |_| HostLock::acquire(&fixture.iced).is_ok());
    cx.update(|cx| cx.set_global(crate::safe_mode::SafeMode(false)));
    let (normal, _) = start(&fixture, cx);
    fake.prepare_recorder(&normal, cx);
    normal.update(cx, |owner, cx| owner.live_worker_tick(cx));
    wait_until(cx, |_| fake.file("ready", 1).exists());
    normal.update(cx, |owner, cx| owner.quit(cx));
}
