//! Closed-app rehearsal: only scripted harnesses, isolated config and provider homes.
use super::*;
use crate::harness::{HarnessCommand, RuntimeDecision};
use gitterm_core::{plan_limits::*, tasks::*};
use serde_json::{json, Value};
use std::{os::unix::fs::PermissionsExt, time::Instant};

const QUESTION: &str = "Continue the fixture?";
const QUESTION_ID: &str = "fixture-question";

#[test]
fn closed_app_delegation_and_consult_deliver_once() {
    run_fixture("closed_app_delegation_and_consult_deliver_once", false);
}

#[test]
fn closed_app_results_wait_for_claude_question_answer() {
    run_fixture("closed_app_results_wait_for_claude_question_answer", true);
}

#[test]
fn health_counters_match_enumeration() {
    run_fixture("health_counters_match_enumeration", true);
}

fn run_fixture(test: &str, question: bool) {
    if let Some(root) = std::env::var_os("GITTERM_EXECUTOR_FIXTURE") {
        unsafe {
            libc::alarm(60);
        }
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(rehearse(
                Path::new(&root),
                question,
                test == "health_counters_match_enumeration",
            ));
        return;
    }
    // Environment changes stay in the child, never racing the parallel suite.
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["claude", "codex"] {
        let path = bin.join(name);
        std::fs::write(&path, FAKE).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(format!("agentd::task_host::runtime_tests::{test}"))
        .arg("--nocapture")
        .env("GITTERM_EXECUTOR_FIXTURE", temp.path())
        .env("HOME", &home)
        .env("CODEX_HOME", home.join(".codex"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()),
        )
        .env("SHELL", "/bin/bash")
        .env_remove("GITTERM_V6_TASK_MCP_URL")
        .env_remove("GITTERM_V6_TASK_MCP_TOKEN")
        .status()
        .unwrap();
    assert!(status.success(), "fixture failed: {status}");
}
fn git(repo: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
async fn wait(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "fixture condition timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
fn read(path: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
async fn rehearse(root: &Path, question: bool, check_health: bool) {
    use super::super::claude_chats::ChatActivity;

    let desktop = root.join("desktop");
    let agent = root.join("agent");
    let repo = root.join("repo");
    for dir in [&desktop, &agent, &repo] {
        std::fs::create_dir_all(dir).unwrap();
    }
    git(&repo, &["init", "--initial-branch=main"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    );
    let other = root.join("other");
    std::fs::create_dir(&other).unwrap();
    let workspace = json!({"workspaces":[
        {"name":"fixture","abbrev":"fx","dir":repo,"repos":[repo],"color":"blue","tabs":[]},
        {"name":"Other Fixture","abbrev":"of","dir":other,"color":"blue","tabs":[]}
    ],"active_workspace":0});
    std::fs::write(desktop.join("workspaces.json"), workspace.to_string()).unwrap();
    // Drive delivery explicitly after both results finish, independent of the
    // background tick's phase relative to the worker and consult exits.
    std::fs::write(desktop.join("settings.json"), json!({"agent_presets":[{"name":"Codex","command":"codex"},{"name":"Claude","command":"claude"}],"delegations":{"auto_tell":false}}).to_string()).unwrap();
    // One Codex is allowed, but its busy burst window holds another parallel run.
    let now = chrono::Utc::now().timestamp();
    let mut limits = PlanLimitsFile::default();
    for provider in [Provider::Claude, Provider::Codex] {
        limits.absorb(PlanLimits {
            provider,
            observed_at: now,
            windows: vec![
                LimitWindow {
                    label: "7d".into(),
                    used_percent: Some(10.0),
                    resets_at: Some(now + 2 * 86400),
                },
                LimitWindow {
                    label: "5h".into(),
                    used_percent: Some(if provider == Provider::Codex {
                        80.0
                    } else {
                        0.0
                    }),
                    resets_at: Some(now + 7200),
                },
            ],
            alerts: vec![],
            plan_type: None,
            credits: None,
            local: Some(true),
        });
    }
    limits.pin = Some(RoutingPin {
        provider: Provider::Codex,
        until: now + 7200,
    });
    limits.save(&PlanLimitsFile::path_in(&desktop)).unwrap();
    let service = super::super::server::GitTermAgentService::new("fixture".into())
        .with_health(&agent)
        .with_local_host(&agent, "fixture".into())
        .unwrap();
    let chats = service.claude_chats();
    let (sessions, local) = service.rehearsal_owners();
    #[cfg(target_os = "macos")]
    local.install_catalog_fixture(&desktop, &agent);
    #[cfg(target_os = "macos")]
    let owner = {
        let home = root.join("home");
        let projects = home.join(".claude/projects/fixture");
        std::fs::create_dir_all(&projects).unwrap();
        let line = json!({"type":"user","cwd":repo,"message":{"content":"Synthetic worker history fixture"}});
        std::fs::write(projects.join("fixture-parent.jsonl"), format!("{line}\n")).unwrap();
        let owner = AgentTaskHost::start_with_roots(
            &desktop,
            &agent,
            (&desktop, &desktop),
            sessions.clone(),
            &local,
            None,
            Some(home),
        )
        .unwrap();
        owner.wait_for_fixture_chat("claude:fixture-parent").await;
        owner
    };
    #[cfg(not(target_os = "macos"))]
    let owner = AgentTaskHost::start(&desktop, &agent, sessions.clone(), &local).unwrap();
    let verify = || async {
        if check_health {
            verify_health(&chats, &sessions, &owner).await;
        }
    };
    let mut transitions = check_health.then(|| HealthTransitions::new(&repo));
    verify().await;
    let start = serde_json::from_value(json!({"cwd":repo,"workspace":"fixture","session_uid":"10000000-0000-4000-8000-000000000001","gitterm_tools":true,"persist":true,"allowed_tools":["mcp__gitterm_tasks__delegate_task","mcp__gitterm_tasks__consult_request"],"permission_mode":"default","chrome":false})).unwrap();
    let attachment = local.start(start, None, true).unwrap();
    let chat = chats.get(&attachment.opened.chat_id).unwrap();
    chat.send(crate::harness::HarnessCommand::SendUserMessage(
        "delegate".into(),
    ))
    .unwrap();
    wait(|| repo.join("delegated.json").exists() && root.join("worker-started").exists()).await;
    let browser = read(root.join("worker-browser"));
    assert!(browser["url"]
        .as_str()
        .unwrap()
        .starts_with(owner.browser_connection().unwrap().endpoint()));
    assert_eq!(
        browser["status"]["profile_dir"],
        json!(desktop.join("browser-profile"))
    );
    let delegated = read(repo.join("delegated.json"));
    let task = delegated["task_id"].as_str().unwrap();
    let session = delegated["task_session_id"].as_str().unwrap();
    let worker_id = {
        let exec = owner.executor.lock().await;
        assert_eq!(exec.running_worker_count(Provider::Codex), 1);
        exec.workers.worker_id(session).unwrap().to_string()
    };
    verify().await;
    assert_eq!(
        owner.task_activity().await,
        2,
        "live worker plus open delegation"
    );
    let snapshot = owner.snapshots.borrow().clone();
    assert!(snapshot
        .workers
        .iter()
        .any(|row| row.task_session_id == session
            && row.live
            && row.agent_session_id == worker_id));
    chat.send(crate::harness::HarnessCommand::SendUserMessage(
        "consult".into(),
    ))
    .unwrap();
    wait(|| repo.join("consulted.json").exists()).await;
    assert_eq!(read(repo.join("consulted.json"))["queued"], true);
    verify().await;
    assert!(!root.join("consult-ran").exists());
    assert_eq!(
        owner.task_activity().await,
        3,
        "live worker plus two open delegations"
    );
    let prompt = if question { "question" } else { "hold" };
    chat.send(HarnessCommand::SendUserMessage(prompt.into()))
        .unwrap();
    let expected_activity = if question {
        ChatActivity::AwaitingInput
    } else {
        ChatActivity::TurnRunning
    };
    wait(|| {
        root.join("parent-held").exists() && chat.info().unwrap().activity == expected_activity
    })
    .await;
    verify().await;
    if let Some(transitions) = &mut transitions {
        transitions.play(&chats, &sessions, &owner).await;
    }
    let expected_path = root.join("shell-tasks.json");
    std::fs::copy(agent.join("tasks.json"), &expected_path).unwrap();
    // The fake worker, not this test, posts the done handoff through its MCP URL.
    std::fs::write(root.join("allow-done"), "done").unwrap();
    wait(|| root.join("consult-ran").exists()).await;
    assert_eq!(owner.executor.lock().await.active_run_count(), 1);
    verify().await;
    if let Some(transitions) = &mut transitions {
        transitions.play(&chats, &sessions, &owner).await;
    }
    assert!(
        owner.task_activity().await >= 2,
        "active run plus its non-terminal delegation"
    );
    std::fs::write(root.join("allow-consult-done"), "done").unwrap();
    wait(|| {
        let store = TaskStore::load(agent.join("tasks.json")).unwrap();
        store.delegations().len() == 2
            && store
                .delegations()
                .iter()
                .all(|delegation| delegation.status == DelegationStatus::Completed)
    })
    .await;
    assert_eq!(read(agent.join("deliveries.json")), json!([]));
    let delivery_tick = || async {
        owner
            .executor
            .lock()
            .await
            .deliver_results(true)
            .await
            .unwrap();
    };
    delivery_tick().await;
    if question {
        assert_eq!(read(agent.join("deliveries.json")), json!([]));
        assert_eq!(
            std::fs::read_to_string(repo.join("submissions.jsonl"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        chat.send(HarnessCommand::Answer {
            request_id: QUESTION_ID.into(),
            decision: RuntimeDecision::AnswerQuestion {
                answers: [(QUESTION.into(), "Yes".into())].into(),
            },
        })
        .unwrap();
        wait(|| root.join("question-answer").exists() && !chat.awaits_answer(QUESTION_ID)).await;
        verify().await;
        let answer = read(root.join("question-answer"));
        assert_eq!(
            answer["response"]["response"]["updatedInput"]["answers"][QUESTION],
            "Yes"
        );
        delivery_tick().await;
    }
    wait(|| {
        let log = read(agent.join("deliveries.json"));
        root.join("batch-received").exists()
            && log
                .as_array()
                .unwrap()
                .iter()
                .any(|receipt| receipt["status"] == "delivered")
    })
    .await;
    delivery_tick().await;
    assert_eq!(chat.info().unwrap().activity, ChatActivity::TurnRunning);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let exec = owner.executor.lock().await;
            if exec.workers.worker_id(session).is_none() {
                break;
            }
            drop(exec);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    {
        let mut exec = owner.executor.lock().await;
        assert_eq!(exec.running_worker_count(Provider::Codex), 0);
        assert!(matches!(
            exec.terminals.state(&worker_id).unwrap(),
            WorkerState::Exited { .. }
        ));
        // Repeat delivery ticks while the fake still withholds TurnCompleted.
        for _ in 0..3 {
            exec.deliver_results(true).await.unwrap();
        }
    }
    assert_eq!(owner.task_activity().await, 0);
    verify().await;
    let log = read(agent.join("deliveries.json"));
    let receipts = log.as_array().unwrap();
    assert_eq!(receipts.len(), 1, "both results share one durable delivery");
    assert_eq!(receipts[0]["status"], "delivered");
    let submissions = std::fs::read_to_string(repo.join("submissions.jsonl")).unwrap();
    let rows: Vec<Value> = submissions
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 4, "three requests and one result batch");
    assert_eq!(rows[3]["uuid"], receipts[0]["id"]);
    assert_eq!(
        rows.iter()
            .filter(|row| row.to_string().contains("worker finished fixture"))
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.to_string().contains("consult finished fixture"))
            .count(),
        1
    );
    let store = TaskStore::load(agent.join("tasks.json")).unwrap();
    let saved = store.get(task).unwrap();
    assert_eq!(saved.lifecycle, TaskLifecycle::Completed);
    assert_eq!(saved.sessions.len(), 1);
    assert_eq!(
        saved.handoff.as_ref().unwrap().summary,
        "worker finished fixture"
    );
    assert_eq!(
        saved
            .handoff
            .as_ref()
            .unwrap()
            .updated_by_session_id
            .as_deref(),
        Some(session)
    );
    assert_eq!(
        saved.attempts.last().unwrap().state,
        AttemptState::Completed
    );
    assert!(store
        .delegations()
        .iter()
        .all(|delegation| delegation.is_delivered()));
    // Replay the shell's shared persistence operations from the launched snapshot.
    let mut expected = TaskStore::load(expected_path).unwrap();
    let handoff = saved.handoff.clone().unwrap();
    gitterm_core::delegations::record_handoff(
        &mut expected,
        task,
        handoff.clone(),
        HandoffStatus::Done,
        Some(session),
        &handoff.updated_at,
    )
    .unwrap();
    expected
        .record_lifecycle_signal(task, TaskLifecycle::Completed, None, &handoff.updated_at)
        .unwrap();
    let mut actual = serde_json::to_value(saved).unwrap();
    let mut expected = serde_json::to_value(expected.get(task).unwrap()).unwrap();
    normalize_timestamps(&mut actual);
    normalize_timestamps(&mut expected);
    assert_eq!(
        actual, expected,
        "agent task shape differs from shell persistence"
    );
    exercise_actions(
        &owner,
        &repo,
        read(repo.join("consulted.json"))["delegation_id"]
            .as_str()
            .unwrap(),
        check_health.then_some((&chats, &sessions)),
    )
    .await;
    let after_actions = TaskStore::load(agent.join("tasks.json")).unwrap();
    assert_eq!(
        serde_json::to_value(after_actions.get(task).unwrap()).unwrap(),
        serde_json::to_value(saved).unwrap()
    );
    chat.send(crate::harness::HarnessCommand::Shutdown).unwrap();
    if let Some(transitions) = transitions {
        wait(|| chats.get(chat.chat_id()).is_none()).await;
        verify().await;
        let live = transitions
            .start_terminal(&sessions, "/bin/sleep", "60")
            .unwrap();
        verify().await;
        let terminal = sessions.session(&live.session_id).unwrap();
        sessions.shutdown_terminals(false);
        wait(|| terminal.has_exited()).await;
        verify().await;
    }
    owner.shutdown().await.unwrap();
    verify().await;
}

struct HealthTransitions<'a> {
    repo: &'a Path,
    seed: u64,
}

impl<'a> HealthTransitions<'a> {
    fn new(repo: &'a Path) -> Self {
        let seed = std::env::var("GITTERM_HEALTH_TEST_SEED")
            .map(|seed| seed.parse().expect("numeric health test seed"))
            .unwrap_or(0x7192_490b);
        eprintln!("health transition seed: {seed}");
        Self { repo, seed }
    }

    fn start_terminal(
        &self,
        sessions: &SessionManager,
        command: &str,
        arg: &str,
    ) -> Result<super::super::sessions::SessionInfo, String> {
        sessions.start_session(
            "fixture".into(),
            self.repo.to_string_lossy().into_owned(),
            "bottom-terminal".into(),
            vec![command.into(), arg.into()],
            vec![],
            80,
            24,
        )
    }

    async fn play(
        &mut self,
        chats: &super::super::claude_chats::ClaudeChatRegistry,
        sessions: &SessionManager,
        owner: &AgentTaskHost,
    ) {
        // Shuffle independent steps around the active worker, consult and chat.
        let mut steps = [0, 0, 1, 1, 2, 2];
        for i in (1..steps.len()).rev() {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 7;
            self.seed ^= self.seed << 17;
            steps.swap(i, self.seed as usize % (i + 1));
        }
        for step in steps {
            match step {
                0 => {
                    assert!(self
                        .start_terminal(sessions, "/missing-fixture-program", "")
                        .is_err());
                }
                1 => {
                    let crash = sessions
                        .start_session(
                            "fixture".into(),
                            self.repo.to_string_lossy().into_owned(),
                            "bottom-terminal".into(),
                            vec!["/bin/sh".into(), "-c".into(), "read line; exit 23".into()],
                            vec![],
                            80,
                            24,
                        )
                        .unwrap();
                    verify_health(chats, sessions, owner).await;
                    let handle = sessions.session(&crash.session_id).unwrap();
                    handle.write_input(b"fixture\n").unwrap();
                    wait(|| {
                        sessions.list_sessions("fixture").iter().any(|row| {
                            row.session_id == crash.session_id
                                && !row.running
                                && row.exit_code == 23
                        })
                    })
                    .await;
                }
                _ => {
                    let live = self.start_terminal(sessions, "/bin/sleep", "60").unwrap();
                    verify_health(chats, sessions, owner).await;
                    let terminal = sessions.session(&live.session_id).unwrap();
                    sessions.stop_session(&live.session_id).unwrap();
                    wait(|| terminal.has_exited()).await;
                }
            }
            verify_health(chats, sessions, owner).await;
        }
    }
}

async fn verify_health(
    chats: &super::super::claude_chats::ClaudeChatRegistry,
    sessions: &SessionManager,
    owner: &AgentTaskHost,
) {
    use super::super::{claude_chats::ChatActivity, protocol::v6::AgentActivity};
    let exec = owner.executor.lock().await;
    let terminals = sessions.list_sessions("");
    let chats = chats.list_with_acp();
    let count = |activity| {
        chats
            .iter()
            .filter(|chat| chat.activity == activity)
            .count() as u64
    };
    assert_eq!(
        sessions.activity.current(),
        AgentActivity {
            chats_busy: count(ChatActivity::TurnRunning),
            chats_awaiting_input: count(ChatActivity::AwaitingInput),
            workers: terminals
                .iter()
                .filter(|session| session.running && session.kind == "worker")
                .count() as u64,
            runs: exec.active_run_count() as u64,
            delegations_open: exec
                .host
                .store()
                .as_ref()
                .unwrap()
                .delegations()
                .iter()
                .filter(|entry| entry.status.is_active())
                .count() as u64,
            terminals: terminals.iter().filter(|session| session.running).count() as u64,
            preview_agents: 0,
            dictations: 0,
        }
    );
}

async fn exercise_actions(
    owner: &AgentTaskHost,
    repo: &Path,
    consult: &str,
    health: Option<(
        &super::super::claude_chats::ClaudeChatRegistry,
        &SessionManager,
    )>,
) {
    let verify = || async {
        if let Some((chats, sessions)) = health {
            verify_health(chats, sessions, owner).await;
        }
    };
    use super::super::protocol::v6::{host_action_request::Action, *};
    use gitterm_core::task_mcp::CreateTaskRequest;
    let uid = "10000000-0000-4000-8000-000000000001";
    let task = owner
        .control(
            Some(uid.into()),
            TaskControlOperation::Create(CreateTaskRequest {
                title: "fixture actions".into(),
                objective: "exercise user actions".into(),
                repository_path: repo.into(),
                workspace_name: Some("fixture".into()),
                issue_key: Some("TRU-150".into()),
                base_reference: Some("main".into()),
                stopping_boundary: None,
            }),
        )
        .await
        .unwrap();
    let id = task["task_id"].as_str().unwrap();
    let worktree = PathBuf::from(task["worktree"]["path"].as_str().unwrap());
    let now = chrono::Utc::now().to_rfc3339();
    let queued = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: uid.into(),
                chat_session_id: None,
                workspace: "fixture".into(),
                cwd: repo.into(),
            },
            child: DelegationChild::TaskSession {
                task_id: id.into(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Codex".into()),
                model: None,
                role: None,
            },
            brief: "Queued fixture".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        &now,
    );
    {
        let mut exec = owner.executor.lock().await;
        let store = exec.host.store_mut().as_mut().unwrap();
        store.insert_delegation(queued.clone()).unwrap();
        store
            .record_lifecycle_signal(id, TaskLifecycle::Queued, None, &now)
            .unwrap();
    }
    verify().await;
    owner
        .action(HostActionRequest {
            action: Some(Action::CancelTaskQueue(CancelTaskQueueAction {
                task_id: id.into(),
            })),
        })
        .await
        .unwrap();
    {
        let exec = owner.executor.lock().await;
        let store = TaskStore::load(exec.host.store().as_ref().unwrap().path()).unwrap();
        assert_eq!(store.get(id).unwrap().lifecycle, TaskLifecycle::Ready);
        assert_eq!(
            store.delegation(&queued.delegation_id).unwrap().status,
            DelegationStatus::Cancelled
        );
    }
    verify().await;
    let cleanup = || HostActionRequest {
        action: Some(Action::CleanupTaskWorktree(CleanupTaskWorktreeAction {
            task_id: id.into(),
            expected_worktree: worktree.to_string_lossy().into_owned(),
            remove_checkout: true,
        })),
    };
    let launch = || HostActionRequest {
        action: Some(Action::LaunchFromUi(LaunchFromUiAction {
            task_id: id.into(),
            preset_name: None,
        })),
    };
    let started = owner.action(launch()).await.unwrap();
    verify().await;
    let session = started["session_id"].as_str().unwrap();
    assert!(owner
        .action(cleanup())
        .await
        .unwrap_err()
        .contains("active work"));
    assert!(owner
        .action(HostActionRequest {
            action: Some(Action::CloseWorker(CloseWorkerAction {
                task_id: "wrong-task".into(),
                task_session_id: session.into()
            }))
        })
        .await
        .is_err());
    owner
        .action(HostActionRequest {
            action: Some(Action::CloseWorker(CloseWorkerAction {
                task_id: id.into(),
                task_session_id: session.into(),
            })),
        })
        .await
        .unwrap();
    verify().await;
    let started = owner.action(launch()).await.unwrap();
    owner
        .action(HostActionRequest {
            action: Some(Action::StopTask(StopTaskAction { task_id: id.into() })),
        })
        .await
        .unwrap();
    verify().await;
    let exec = owner.executor.lock().await;
    assert!(exec
        .workers
        .worker_id(started["session_id"].as_str().unwrap())
        .is_none());
    assert_eq!(
        exec.host
            .store()
            .as_ref()
            .unwrap()
            .get(id)
            .unwrap()
            .lifecycle,
        TaskLifecycle::Stopped
    );
    drop(exec);
    let chat_id = uuid::Uuid::new_v4().to_string();
    let home = dirs::home_dir().unwrap();
    let transcripts = home.join(".claude/projects/mismatched-worktree");
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(
        transcripts.join(format!("{chat_id}.jsonl")),
        json!({"type":"user","cwd":repo,"message":{"content":"fixture conversation"}}).to_string(),
    )
    .unwrap();
    {
        let mut exec = owner.executor.lock().await;
        let store = exec.host.store_mut().as_mut().unwrap();
        let mut session = store.get(id).unwrap().sessions.last().unwrap().clone();
        session.conversation = Some(gitterm_core::tasks::HarnessConversationRef {
            backend: HarnessConversationBackend::Claude,
            session_id: chat_id.clone(),
        });
        store.upsert_session(id, session, &now).unwrap();
    }
    let error = owner
        .action(HostActionRequest {
            action: Some(Action::ResumeTaskWorker(ResumeTaskWorkerAction {
                task_id: id.into(),
                conversation_id: chat_id,
            })),
        })
        .await
        .unwrap_err();
    assert!(
        error.contains("recorded directory") && error.contains("does not match task worktree"),
        "{error}"
    );
    owner.action(cleanup()).await.unwrap();
    assert!(!worktree.exists());
    assert!(owner
        .executor
        .lock()
        .await
        .host
        .store()
        .as_ref()
        .unwrap()
        .get(id)
        .unwrap()
        .worktree
        .path
        .is_none());

    assert!(owner
        .action(HostActionRequest {
            action: Some(Action::SendDelegation(SendDelegationAction {
                session_uid: uid.into(),
                delegation_id: uuid::Uuid::new_v4().to_string(),
                finding_ids: vec![]
            }))
        })
        .await
        .is_err());
    owner
        .action(HostActionRequest {
            action: Some(Action::DismissDelegation(DismissDelegationAction {
                session_uid: uid.into(),
                delegation_id: consult.into(),
            })),
        })
        .await
        .unwrap();
    assert!(owner
        .executor
        .lock()
        .await
        .host
        .store()
        .as_ref()
        .unwrap()
        .delegation(consult)
        .unwrap()
        .dismissed_at
        .is_some());
}

fn normalize_timestamps(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key.ends_with("_at") || key == "since" {
                    *value = json!("timestamp");
                } else {
                    normalize_timestamps(value);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                normalize_timestamps(value);
            }
        }
        _ => {}
    }
}

const FAKE: &str = r##"#!/usr/bin/python3
import json,os,sys,time,signal,urllib.request,urllib.parse
signal.alarm(45)
root=os.environ.get('GITTERM_EXECUTOR_FIXTURE') or os.path.dirname(os.environ['HOME'])
def save(name,value):
    path=os.path.join(root,name)
    with open(path+'.tmp','w') as out: json.dump(value,out)
    os.rename(path+'.tmp',path)
def mcp(url,token,name,args,expected_error=None):
    headers={'Authorization':'Bearer '+token,'Content-Type':'application/json','Accept':'application/json, text/event-stream'}
    def post(body):
        response=urllib.request.urlopen(urllib.request.Request(url,json.dumps(body).encode(),headers),timeout=15)
        if response.headers.get('mcp-session-id'): headers['mcp-session-id']=response.headers['mcp-session-id']
        if response.status==202: return None
        body=response.read().decode()
        if any(line.startswith('data:') for line in body.splitlines()):
            body=[line[5:].strip() for line in body.splitlines() if line.startswith('data:') and line[5:].strip()][-1]
        return json.loads(body)
    post({'jsonrpc':'2.0','id':1,'method':'initialize','params':{'protocolVersion':'2025-03-26','capabilities':{},'clientInfo':{'name':'fixture','version':'1'}}})
    post({'jsonrpc':'2.0','method':'notifications/initialized'})
    reply=post({'jsonrpc':'2.0','id':2,'method':'tools/call','params':{'name':name,'arguments':args}})
    assert 'error' not in reply,reply
    value=reply['result']
    if expected_error:
        assert value.get('isError') and expected_error in value['content'][0]['text'],value
        return
    assert not value.get('isError'),value
    if value.get('structuredContent'): return value['structuredContent']
    return json.loads(value['content'][0]['text'])
if os.path.basename(sys.argv[0])=='codex':
    if 'exec' in sys.argv:
        sys.stdin.read()
        save('consult-ran',True)
        while not os.path.exists(os.path.join(root,'allow-consult-done')): time.sleep(.01)
        final='consult finished fixture'
        with open(sys.argv[sys.argv.index('-o')+1],'w') as out: out.write(final)
        print(json.dumps({'type':'thread.started','thread_id':'fixture-consult'}),flush=True)
        print(json.dumps({'type':'turn.completed','usage':{}}),flush=True)
    else:
        url=os.environ['GITTERM_V6_TASK_MCP_URL']
        uid=urllib.parse.parse_qs(urllib.parse.urlparse(url).query)['caller'][0]
        brief=sys.argv[-1]
        import re
        task=re.search(r'Continue GitTerm task ([a-f0-9-]+)',brief)[1]
        mcp(url,os.environ['GITTERM_V6_TASK_MCP_TOKEN'],'task_update_handoff',{'task_id':task,'session_id':uid,'status':'progress','summary':'worker started fixture','decisions':[],'next_steps':[],'blockers':[]})
        if sys.platform=='darwin':
            token=os.environ['GITTERM_V6_TASK_MCP_TOKEN']
            chats=mcp(url,token,'chat_list',{})['chats']
            assert [chat['source']['chat_id'] for chat in chats]==['claude:fixture-parent'],chats
            page=mcp(url,token,'chat_read',{'id':'claude:fixture-parent'})['page']
            assert page['messages'][0]['text']=='Synthetic worker history fixture',page
            for tool,args in [('chat_list',{}),('chat_read',{'id':'claude:fixture-parent'})]:
                mcp(url,token,tool,dict(args,workspace='Other Fixture'),'Workers may only read their own workspace')
        browser=os.environ['GITTERM_V6_BROWSER_MCP_URL']
        assert urllib.parse.parse_qs(urllib.parse.urlparse(browser).query)['caller'][0]==uid
        status=mcp(browser,os.environ['GITTERM_V6_BROWSER_MCP_TOKEN'],'browser_status',{})
        save('worker-browser',{'url':browser,'status':status})
        save('worker-started',True)
        while not os.path.exists(os.path.join(root,'allow-done')): time.sleep(.01)
        mcp(url,os.environ['GITTERM_V6_TASK_MCP_TOKEN'],'task_update_handoff',{'task_id':task,'session_id':uid,'status':'done','summary':'worker finished fixture','decisions':[],'next_steps':[],'blockers':[]})
        while True: time.sleep(1)
else:
    servers=[json.loads(arg.split('=',1)[1])['mcpServers'] for arg in sys.argv if arg.startswith('--mcp-config=')]
    server=next(server['gitterm_tasks'] for server in servers if 'gitterm_tasks' in server)
    url=server['url'];token=os.environ['GITTERM_V6_AGENT_MCP_TOKEN']
    holding=False
    asking=False
    for line in sys.stdin:
        frame=json.loads(line)
        if frame.get('type')=='control_request':
            print(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':frame['request_id'],'response':{'current_permission_mode':'default','models':[],'commands':[]}}}),flush=True)
            if frame['request']['subtype']=='initialize': print(json.dumps({'type':'system','subtype':'init','session_id':'fixture-parent','model':'fixture'}),flush=True)
        elif frame.get('type')=='control_response':
            if frame['response']['request_id']=='fixture-question':
                asking=False
                save('question-answer',frame)
        elif frame.get('type')=='user':
            assert not asking, 'user message written with a question open'
            with open('submissions.jsonl','a') as out: out.write(json.dumps(frame)+'\n')
            text=frame['message']['content']
            if isinstance(text,list): text=''.join(item.get('text','') for item in text)
            if text=='delegate':
                value=mcp(url,token,'delegate_task',{'title':'fixture worker','objective':'finish fixture','preset_name':'Codex','model':'fixture','issue_key':'TRU-150','workspace_name':'fixture'})
                save(os.path.abspath('delegated.json'),value)
            elif text in ('hold','question'):
                holding=True
                print(json.dumps({'type':'system','subtype':'init','session_id':'fixture-parent','model':'fixture'}),flush=True)
                if text=='question':
                    asking=True
                    question = {
                        'question': 'Continue the fixture?', 'header': 'Continue',
                        'options': [{'label': 'Yes', 'description': 'Continue'},
                                    {'label': 'No', 'description': 'Stop'}],
                        'multiSelect': False,
                    }
                    print(json.dumps({
                        'type': 'control_request', 'request_id': 'fixture-question',
                        'request': {'subtype': 'can_use_tool', 'tool_name': 'AskUserQuestion',
                                    'tool_use_id': 'fixture-tool', 'input': {'questions': [question]}},
                    }), flush=True)
                save('parent-held',True)
            elif text=='consult':
                value=mcp(url,token,'consult_request',{'brief':'fixture question','model':'fixture'})
                save(os.path.abspath('consulted.json'),value)
            elif holding:
                save('batch-received',True)
            if not holding: print(json.dumps({'type':'result','subtype':'success','is_error':False,'usage':{}}),flush=True)
"##;
