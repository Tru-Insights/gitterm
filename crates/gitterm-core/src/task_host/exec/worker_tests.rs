use super::*;
use crate::{
    delegation_state::Caller,
    preview::service::ServiceContext,
    settings::{AgentPreset, WorkspaceColor},
    task_commands::{runtime::command_channel, TaskLaunchOrigin},
    tasks::{
        Delegation, DelegationChild, DelegationKind, DelegationParent, DelegationStatus,
        NewDelegation, TaskStore,
    },
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

#[derive(Default)]
struct FakeState {
    receiver: Option<tokio::sync::mpsc::UnboundedReceiver<WorkerExit>>,
    sender: Option<tokio::sync::mpsc::UnboundedSender<WorkerExit>>,
    screens: HashMap<String, String>,
    identities: HashMap<String, LaunchIdentity>,
    states: HashMap<String, WorkerState>,
    commands: Vec<(TerminalCommand, String, String)>,
    terminations: Vec<(String, LaunchIdentity)>,
    exit_on_spawn: bool,
    publication_block: Option<PathBuf>,
    revoke_on_spawn: Option<Arc<AtomicBool>>,
    guarded: bool,
    receipt: Option<crate::tasks::WorkerExitReceipt>,
}
#[derive(Default)]
struct FakeTerminals(Mutex<FakeState>);
impl WorkerTerminals for FakeTerminals {
    fn uses_worker_guard(&self) -> bool {
        self.0.lock().unwrap().guarded
    }
    fn guarded_exit_receipt(
        &self,
        session: &str,
    ) -> Result<Option<crate::tasks::WorkerExitReceipt>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .receipt
            .as_ref()
            .filter(|receipt| receipt.session_id == session)
            .cloned())
    }
    fn take_exit_events(&self) -> Result<tokio::sync::mpsc::UnboundedReceiver<WorkerExit>, String> {
        let mut state = self.0.lock().unwrap();
        if state.sender.is_some() {
            return Err("exit receiver already taken".into());
        }
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        state.sender = Some(sender);
        state.receiver = Some(receiver);
        Ok(state.receiver.take().unwrap())
    }
    fn spawn(&self, command: TerminalCommand, session: String) -> ExecFuture<'_, WorkerId> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            assert!(
                state.sender.is_some(),
                "receiver must be taken before spawn"
            );
            let id = format!("pty-{}", state.commands.len());
            let identity = LaunchIdentity {
                pid: 100 + state.commands.len() as u32,
                birth: "fixture-birth".into(),
            };
            state.identities.insert(id.clone(), identity);
            state.screens.insert(id.clone(), String::new());
            let exited = state.exit_on_spawn;
            state.states.insert(
                id.clone(),
                if exited {
                    WorkerState::Exited { code: Some(0) }
                } else {
                    WorkerState::Running
                },
            );
            state.commands.push((command, session.clone(), id.clone()));
            if exited {
                state
                    .sender
                    .as_ref()
                    .unwrap()
                    .send(WorkerExit {
                        id: id.clone(),
                        session_id: session,
                        code: Some(0),
                    })
                    .unwrap();
            }
            if let Some(revoked) = &state.revoke_on_spawn {
                revoked.store(true, Ordering::SeqCst);
            }
            if let Some(path) = &state.publication_block {
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
            }
            Ok(id)
        })
    }
    fn screen_text(&self, id: &str) -> Result<String, String> {
        self.0
            .lock()
            .unwrap()
            .screens
            .get(id)
            .cloned()
            .ok_or("unknown worker".into())
    }
    fn state(&self, id: &str) -> Result<WorkerState, String> {
        self.0
            .lock()
            .unwrap()
            .states
            .get(id)
            .cloned()
            .ok_or("unknown worker".into())
    }
    fn child_identity(&self, id: &str) -> Result<Option<LaunchIdentity>, String> {
        Ok(self.0.lock().unwrap().identities.get(id).cloned())
    }
    fn paste<'a>(&'a self, _: &'a str, _: &'a str) -> ExecFuture<'a, ()> {
        Box::pin(async { panic!("watchdogs must never write input") })
    }
    fn terminate<'a>(
        &'a self,
        id: &'a str,
        expected: &'a LaunchIdentity,
        _: Duration,
    ) -> ExecFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.terminations.push((id.into(), expected.clone()));
            if state.identities.get(id) != Some(expected) {
                return Err("birth identity mismatch".into());
            }
            state
                .states
                .insert(id.into(), WorkerState::Exited { code: None });
            Ok(())
        })
    }
}
#[derive(Default)]
struct Sink {
    delivered: Mutex<Vec<DeliveryRequest>>,
}
const FIXTURE_PARENT: &str = "9fb83240-e1ee-42b9-ab22-f4deba365e8e";
impl DeliverySink for Sink {
    fn chat_state(&self, uid: &str) -> Result<Option<DeliveryChatState>, String> {
        Ok((uid == FIXTURE_PARENT).then_some(DeliveryChatState { busy: false }))
    }
    fn receipt(&self, _: &str) -> Result<Option<DeliveryStatus>, String> {
        Ok(None)
    }
    fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        Box::pin(async move {
            self.delivered.lock().unwrap().push(request);
            Ok(DeliveryStatus::Delivered)
        })
    }
}
#[derive(Default)]
struct Callers {
    caller: Option<Caller>,
    revoked: Arc<AtomicBool>,
    catalog_unavailable: bool,
}
impl CallerFacts for Callers {
    fn caller(&self, _: &str) -> Result<Caller, String> {
        self.caller
            .clone()
            .filter(|_| !self.revoked.load(Ordering::SeqCst))
            .ok_or("calling chat closed".into())
    }
    fn chat_sessions(&self) -> Vec<session::State> {
        Vec::new()
    }
    fn workspace_document(
        &self,
    ) -> Option<Result<Arc<crate::workspace_config::WorkspacesFile>, String>> {
        (!self.catalog_unavailable).then(|| Ok(Arc::new(Default::default())))
    }
}
type TestExecutor = Executor<FakeTerminals, Sink>;
fn fixture() -> (tempfile::TempDir, TestExecutor, DesktopSettings) {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    git2::Repository::init(root.path()).unwrap();
    let repository = crate::task_worktree::resolve_repository(root.path()).unwrap();
    for id in ["first", "second", "third"] {
        let mut task = crate::delegation_test_support::test_task(id, root.path());
        task.repository = repository.identity.clone();
        task.worktree.path = Some(repository.top_level.clone());
        task.workspace.location = WorkspaceLocationIdentity::Local {
            directory: repository.top_level.clone(),
        };
        task.branch = format!("task/TRU-150-{id}");
        task.lifecycle = TaskLifecycle::Ready;
        store.insert(task).unwrap();
    }
    let (commands, _receiver) = command_channel();
    let host = TaskHost::new(
        Some(store),
        ServiceContext::production(root.path(), "worker-tests").unwrap(),
        commands,
        root.path(),
        root.path(),
    );
    let mut executor = Executor::new(
        host,
        FakeTerminals::default(),
        Sink::default(),
        Arc::new(Callers::default()),
        root.path(),
        root.path().join("worktrees"),
    );
    executor.initialize_workers().unwrap();
    let settings = DesktopSettings {
        max_concurrent_local_tasks: 1,
        agent_presets: vec![AgentPreset {
            name: "Worker".into(),
            command: "fixture-worker".into(),
            resume_command: None,
            icon: String::new(),
            color: WorkspaceColor::Blue,
        }],
        ..Default::default()
    };
    (root, executor, settings)
}
fn context<'a>(
    root: &'a Path,
    settings: &'a DesktopSettings,
    env: &'a [(String, String)],
) -> LaunchContext<'a> {
    LaunchContext {
        settings,
        env,
        notify_endpoint: "",
        home: root,
        caller: None,
        codex_runs: 0,
        configure_browser: |command, _| command.to_string(),
        test_executable: None,
    }
}
fn request(task: &str) -> SessionLaunch {
    SessionLaunch {
        task_id: task.into(),
        preset_name: Some("Worker".into()),
        origin: TaskLaunchOrigin::Agent,
        user_model_choice: false,
    }
}
async fn launch(
    executor: &mut TestExecutor,
    root: &Path,
    settings: &DesktopSettings,
    task: &str,
) -> String {
    let env = [("HOME".into(), root.to_string_lossy().into_owned())];
    match executor
        .launch_worker(&request(task), &context(root, settings, &env))
        .await
        .unwrap()
    {
        Started::Session(value) => value["session_id"].as_str().unwrap().into(),
        Started::Queued(_) => panic!("expected session"),
    }
}
fn worker(executor: &mut TestExecutor, task: &str, minutes: Option<u32>) -> String {
    configured_worker(
        executor,
        task,
        None,
        crate::tasks::DelegationRunOptions {
            time_limit_minutes: minutes,
            ..Default::default()
        },
    )
}

fn configured_worker(
    executor: &mut TestExecutor,
    task: &str,
    model: Option<&str>,
    options: crate::tasks::DelegationRunOptions,
) -> String {
    let root = executor.host.services().state_root().to_path_buf();
    let delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: FIXTURE_PARENT.into(),
                chat_session_id: None,
                workspace: "GitTerm".into(),
                cwd: root,
            },
            child: DelegationChild::TaskSession {
                task_id: task.into(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Worker".into()),
                model: model.map(str::to_string),
                role: None,
            },
            brief: "Run fixture".into(),
            target: None,
            previous: None,
            options,
        },
        chrono::Utc::now().to_rfc3339(),
    );
    let id = delegation.delegation_id.clone();
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .insert_delegation(delegation)
        .unwrap();
    id
}

#[tokio::test]
async fn progress_handoff_resets_prompt_watch_without_releasing_the_worker() {
    let (root, mut executor, settings) = fixture();
    worker(&mut executor, "first", None);
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let at = Instant::now();
    let screen = "Would you like to proceed?";
    assert!(!executor
        .workers
        .launched
        .get_mut(&session)
        .unwrap()
        .prompt
        .observe(screen, at));
    assert!(executor
        .workers
        .launched
        .get_mut(&session)
        .unwrap()
        .prompt
        .observe(screen, at + Duration::from_secs(60)));
    let (commands, mut input) = command_channel::<()>();
    let pending = commands.enqueue((), None).unwrap();
    let reply = input.recv().await.unwrap().reply;
    executor.execute_effect(crate::task_host::HostEffect::UpdateHandoff {
        reply,
        caller: Some(session.clone()),
        request: serde_json::from_value(serde_json::json!({
            "task_id":"first", "session_id":session, "summary":"Still working", "status":"progress"
        })).unwrap(),
    }, "task_update_handoff").await;
    pending.await.unwrap();
    let worker = executor.workers.launched.get_mut(&session).unwrap();
    assert_eq!(worker.live, Some(TaskSessionLiveState::Working));
    assert!(!worker.needs_input);
    assert!(!worker.prompt.observe(screen, at + Duration::from_secs(60)));
    assert_eq!(executor.worker_slot_holders(), vec!["first"]);
}

#[tokio::test]
async fn unavailable_workspace_catalog_prevents_spawning_or_publishing_a_worker() {
    let (root, mut executor, settings) = fixture();
    executor.callers = Arc::new(Callers {
        catalog_unavailable: true,
        ..Default::default()
    });
    let error = executor
        .launch_worker(&request("first"), &context(root.path(), &settings, &[]))
        .await
        .unwrap_err();
    assert_eq!(error, "workspace catalog unavailable");
    assert!(executor.terminals.0.lock().unwrap().commands.is_empty());
    assert!(executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .sessions
        .is_empty());
}

#[tokio::test]
async fn launch_publishes_identical_session_and_identity_facts_and_exits_once() {
    let (root, mut executor, settings) = fixture();
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let id = executor.workers.worker_id(&session).unwrap().to_string();
    let store = executor.host.store().as_ref().unwrap();
    let saved = store.get("first").unwrap();
    assert_eq!(saved.lifecycle, TaskLifecycle::Running);
    assert_eq!(saved.sessions.len(), 1);
    assert_eq!(
        saved.sessions[0].launch_identity,
        executor.terminals.child_identity(&id).unwrap()
    );
    assert_eq!(executor.workers.working_sessions(), vec![session.clone()]);
    assert!(executor.workers.session_states()[0].task_live);
    let persisted = TaskStore::load(root.path().join("tasks.json")).unwrap();
    assert_eq!(
        serde_json::to_value(saved).unwrap(),
        serde_json::to_value(persisted.get("first").unwrap()).unwrap()
    );
    let event = WorkerExit {
        id,
        session_id: session.clone(),
        code: Some(1),
    };
    let sender = executor.terminals.0.lock().unwrap().sender.clone().unwrap();
    sender.send(event.clone()).unwrap();
    sender.send(event).unwrap();
    assert_eq!(executor.drain_worker_exits().unwrap(), 1);
    let revision = executor.host.store().as_ref().unwrap().revision();
    assert_eq!(executor.drain_worker_exits().unwrap(), 0);
    assert_eq!(executor.host.store().as_ref().unwrap().revision(), revision);
    assert_eq!(
        executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .get("first")
            .unwrap()
            .lifecycle,
        TaskLifecycle::Stopped
    );
    assert!(!executor.workers.session_states()[0].task_live);
    assert!(executor.workers.working_sessions().is_empty());
    assert!(executor
        .host
        .require_issued_caller(Some(&session), "worker")
        .is_err());
}

#[tokio::test]
async fn early_exit_before_spawn_returns_is_saved_and_consumed() {
    let (root, mut executor, settings) = fixture();
    executor.terminals.0.lock().unwrap().exit_on_spawn = true;
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    assert!(executor.workers.launched[&session].exited);
    assert_eq!(
        executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .get("first")
            .unwrap()
            .lifecycle,
        TaskLifecycle::Stopped
    );
    assert_eq!(executor.drain_worker_exits().unwrap(), 0);
}

#[tokio::test]
async fn queued_worker_label_follows_the_scheduler_hold() {
    let (root, mut executor, mut settings) = fixture();
    let first = launch(&mut executor, root.path(), &settings, "first").await;
    settings.agent_presets[0].command = "codex".into();
    let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
    let ctx = context(root.path(), &settings, &env);
    assert!(matches!(
        executor
            .launch_worker(&request("second"), &ctx)
            .await
            .unwrap(),
        Started::Queued(1)
    ));
    assert_eq!(executor.host.launch_queue()[0].limit_label, None);

    let now = chrono::Utc::now().timestamp();
    executor.update_worker_plan_limits(crate::limits::PlanLimitsEvent::CodexRead(Some(Box::new(
        crate::plan_limits::PlanLimits {
            provider: Provider::Codex,
            observed_at: now,
            local: Some(true),
            windows: vec![crate::plan_limits::LimitWindow {
                label: "5h".into(),
                used_percent: Some(100.0),
                resets_at: None,
            }],
            alerts: vec![],
            plan_type: None,
            credits: None,
        },
    ))));
    executor.workers.worker_reported_live(&first, false);
    executor.promote_worker_queue(&ctx).await.unwrap();
    assert_eq!(
        executor.host.launch_queue()[0].limit_label.as_deref(),
        Some("queued: Codex limit")
    );
    assert!(matches!(
        executor
            .launch_worker(&request("third"), &ctx)
            .await
            .unwrap(),
        Started::Queued(2)
    ));
    assert_eq!(
        executor.host.launch_queue()[1].limit_label.as_deref(),
        Some("queued: Codex limit")
    );
}

#[tokio::test]
async fn queue_obeys_slots_preserves_fifo_and_rechecks_plan_limits() {
    let (root, mut executor, settings) = fixture();
    let first = launch(&mut executor, root.path(), &settings, "first").await;
    let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
    let ctx = context(root.path(), &settings, &env);
    for (task, position) in [("second", 1), ("third", 2)] {
        assert!(
            matches!(executor.launch_worker(&request(task), &ctx).await.unwrap(), Started::Queued(index) if index == position)
        );
    }
    assert_eq!(executor.terminals.0.lock().unwrap().commands.len(), 1);
    executor.promote_worker_queue(&ctx).await.unwrap();
    assert_eq!(executor.host.launch_queue().len(), 2);
    executor.workers.worker_reported_live(&first, false);
    executor.promote_worker_queue(&ctx).await.unwrap();
    assert_eq!(executor.terminals.0.lock().unwrap().commands.len(), 2);
    assert_eq!(executor.host.launch_queue()[0].task_id, "third");
    let second = executor
        .workers
        .launched
        .iter()
        .find(|(_, worker)| worker.task_id == "second")
        .unwrap()
        .0
        .clone();
    executor.workers.worker_reported_live(&second, true);
    // Change the preset's provider while queued, exactly as current settings
    // are re-read by the shell, so the newest policy must be enforced.
    let mut codex = settings.clone();
    codex.agent_presets[0].command = "codex".into();
    let now = chrono::Utc::now().timestamp();
    executor.update_worker_plan_limits(crate::limits::PlanLimitsEvent::CodexRead(Some(Box::new(
        crate::plan_limits::PlanLimits {
            provider: Provider::Codex,
            observed_at: now,
            local: Some(true),
            windows: vec![crate::plan_limits::LimitWindow {
                label: "7d".into(),
                used_percent: Some(99.0),
                resets_at: Some(now + 86_400),
            }],
            alerts: vec![],
            plan_type: None,
            credits: None,
        },
    ))));
    executor
        .promote_worker_queue(&context(root.path(), &codex, &env))
        .await
        .unwrap();
    assert_eq!(executor.terminals.0.lock().unwrap().commands.len(), 2);
    assert_eq!(executor.host.launch_queue()[0].task_id, "third");
    assert_eq!(
        executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .get("third")
            .unwrap()
            .lifecycle,
        TaskLifecycle::Queued
    );
}

#[tokio::test]
async fn terminate_uses_original_identity_and_refuses_replacement() {
    let (root, mut executor, settings) = fixture();
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let worker = &executor.workers.launched[&session];
    let identity = worker.identity.clone().unwrap();
    let id = worker.id.clone();
    executor
        .terminals
        .0
        .lock()
        .unwrap()
        .identities
        .get_mut(&id)
        .unwrap()
        .birth = "reused".into();
    assert!(executor
        .stop_worker(&session)
        .await
        .unwrap_err()
        .contains("identity mismatch"));
    assert_eq!(
        executor.terminals.0.lock().unwrap().terminations,
        vec![(id, identity)]
    );
    assert!(executor.workers.launched[&session].shutdown_refused);
    assert!(!executor.workers.launched[&session].closing);
}

#[tokio::test]
async fn ordinary_guarded_resume_uses_the_conversation_command() {
    use crate::task_host::launch::WORKER_LAUNCH_COMMAND;

    for saved in [None, Some("pi --model old && run-extra-step")] {
        let (root, mut executor, settings) = fixture();
        executor.terminals.0.lock().unwrap().guarded = true;
        let store = executor.host.store_mut().as_mut().unwrap();
        store
            .record_lifecycle_signal(
                "first",
                TaskLifecycle::Stopped,
                None,
                &chrono::Utc::now().to_rfc3339(),
            )
            .unwrap();
        let mut task = store.get("first").unwrap().clone();
        let mut session: crate::tasks::TaskSessionRecord =
            serde_json::from_value(serde_json::json!({
                "task_session_id": "ordinary",
                "label": "Renamed preset",
                "harness": {"kind": {"kind": "terminal_preset", "preset_name": "Renamed preset"}},
                "conversation": {"backend": "pi", "session_id": "conversation"},
                "created_at": task.created_at,
                "updated_at": task.updated_at,
                "worker": {"guarded": true, "exit": "stopped"},
            }))
            .unwrap();
        if let Some(command) = saved {
            session
                .extra
                .insert(WORKER_LAUNCH_COMMAND.into(), command.into());
        }
        task.sessions.push(session);
        store.replace(task).unwrap();

        executor
            .resume_worker(
                "first",
                "conversation".into(),
                &context(root.path(), &settings, &[]),
                Vec::new(),
            )
            .await
            .unwrap();
        let terminals = executor.terminals.0.lock().unwrap();
        let command = &terminals.commands[0].0.env["GITTERM_STARTUP_CMD"];
        let argv = shell_words::split(command).unwrap();
        assert_eq!(argv[0], "pi");
        assert_eq!(argv[argv.len() - 2..], ["--session", "conversation"]);
        assert!(!argv.iter().any(|arg| arg == "--model"));
        let store = executor.host.store().as_ref().unwrap();
        let saved = store.get("first").unwrap().sessions.last().unwrap();
        assert_eq!(
            saved.extra[WORKER_LAUNCH_COMMAND],
            "pi --session conversation"
        );
    }
}

#[tokio::test]
async fn refused_guard_stop_is_forgotten_after_its_exit_is_committed() {
    use crate::tasks::{WorkerExitDisposition, WorkerExitReceipt};

    let (root, mut executor, settings) = fixture();
    executor.terminals.0.lock().unwrap().guarded = true;
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    assert!(executor.request_guarded_stop(&session).is_err());
    let worker = &executor.workers.launched[&session];
    assert!(worker.shutdown_refused);
    let mut state = executor.terminals.0.lock().unwrap();
    state.receipt = Some(WorkerExitReceipt {
        session_id: session.clone(),
        leader: worker.identity.clone().unwrap(),
        disposition: WorkerExitDisposition::Stopped,
        code: Some(0),
        groups: Some(Vec::new()),
        tracking_failed: false,
        tracking: None,
        checkout_busy: false,
    });
    state
        .sender
        .as_ref()
        .unwrap()
        .send(WorkerExit {
            id: worker.id.clone(),
            session_id: session.clone(),
            code: Some(0),
        })
        .unwrap();
    drop(state);
    assert_eq!(executor.drain_worker_exits().unwrap(), 1);
    assert!(!executor.workers.launched.contains_key(&session));
    let row = executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap();
    assert_eq!(
        row.sessions[0].worker.as_ref().unwrap().exit,
        Some(WorkerExitDisposition::Stopped)
    );
}

#[tokio::test]
async fn startup_timeout_reports_once_without_input() {
    let (root, mut executor, settings) = fixture();
    let delegation = worker(&mut executor, "first", None);
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let now = chrono::Utc::now();
    let mut record = executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .sessions[0]
        .clone();
    record.objective_delivery = ObjectiveDeliveryState::Pending;
    record.created_at = (now - chrono::Duration::seconds(31)).to_rfc3339();
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .upsert_session("first", record, &now.to_rfc3339())
        .unwrap();
    executor.workers.launched.get_mut(&session).unwrap().backend =
        Some(HarnessConversationBackend::Codex);
    let at = Instant::now();
    executor
        .poll_task_watchdogs_at(root.path(), at, now)
        .await
        .unwrap();
    let store = executor.host.store().as_ref().unwrap();
    assert_eq!(
        store.delegation(&delegation).unwrap().status,
        DelegationStatus::Blocked
    );
    assert!(store
        .delegation(&delegation)
        .unwrap()
        .result
        .as_ref()
        .unwrap()
        .handoff
        .as_ref()
        .unwrap()
        .summary
        .contains("stuck at startup"));
    let revision = store.revision();
    executor
        .poll_task_watchdogs_at(root.path(), at + Duration::from_secs(5), now)
        .await
        .unwrap();
    assert_eq!(executor.host.store().as_ref().unwrap().revision(), revision);
    assert!(executor.workers.needs_input(&session));
}

#[tokio::test]
async fn stable_prompt_blocks_at_sixty_seconds_without_sending_input() {
    let (root, mut executor, settings) = fixture();
    let delegation = worker(&mut executor, "first", None);
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let id = executor.workers.worker_id(&session).unwrap().to_string();
    executor
        .terminals
        .0
        .lock()
        .unwrap()
        .screens
        .insert(id, "Would you like to proceed?".into());
    let at = Instant::now();
    let now = chrono::Utc::now();
    executor
        .poll_task_watchdogs_at(root.path(), at, now)
        .await
        .unwrap();
    executor
        .poll_task_watchdogs_at(root.path(), at + Duration::from_secs(59), now)
        .await
        .unwrap();
    assert_ne!(
        executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .delegation(&delegation)
            .unwrap()
            .status,
        DelegationStatus::Blocked
    );
    executor
        .poll_task_watchdogs_at(root.path(), at + Duration::from_secs(64), now)
        .await
        .unwrap();
    assert_eq!(
        executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .delegation(&delegation)
            .unwrap()
            .status,
        DelegationStatus::Blocked
    );
    assert_eq!(
        executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .get("first")
            .unwrap()
            .lifecycle,
        TaskLifecycle::WaitingForInput
    );
    assert!(executor.workers.working_sessions().is_empty());
}

#[tokio::test]
async fn time_limit_fails_and_closes_worker_with_recorded_identity() {
    let (root, mut executor, settings) = fixture();
    let delegation = worker(&mut executor, "first", Some(1));
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    executor
        .expire_worker_limits_at(chrono::Utc::now() + chrono::Duration::minutes(2))
        .unwrap();
    let ready = executor.host.final_workers_ready(&[], true);
    executor.close_final_workers(&ready).await.unwrap();
    assert!(executor.workers.worker_id(&session).is_none());
    let store = executor.host.store().as_ref().unwrap();
    assert!(store
        .delegation(&delegation)
        .unwrap()
        .time_limit_reached_at
        .is_some());
    assert_eq!(
        store.get("first").unwrap().lifecycle,
        TaskLifecycle::Stopped
    );
    assert_eq!(executor.terminals.0.lock().unwrap().terminations.len(), 1);
}

#[tokio::test]
async fn confirmed_startup_saves_conversation_and_objective_delivery() {
    let (root, mut executor, settings) = fixture();
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let mut record = executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .sessions[0]
        .clone();
    record.objective_delivery = ObjectiveDeliveryState::Pending;
    let now = chrono::Utc::now();
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .upsert_session("first", record, &now.to_rfc3339())
        .unwrap();
    executor
        .task_startup_checked(
            "first",
            &session,
            Ok(Some(HarnessConversationRef {
                backend: HarnessConversationBackend::Codex,
                session_id: "conversation".into(),
            })),
            now,
        )
        .unwrap();
    let store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let record = &store.get("first").unwrap().sessions[0];
    assert_eq!(record.objective_delivery, ObjectiveDeliveryState::Delivered);
    assert_eq!(
        record.conversation.as_ref().unwrap().session_id,
        "conversation"
    );
}

#[tokio::test]
async fn revoked_caller_after_spawn_stops_unpublished_worker_and_saves_nothing() {
    let (root, mut executor, settings) = fixture();
    let revoked = Arc::new(AtomicBool::new(false));
    let caller = Caller {
        tab: crate::delegations::CallerTab {
            session_uid: "parent".into(),
            chat_session_id: None,
            workspace: "GitTerm".into(),
            cwd: root.path().into(),
            remote: false,
            home: root.path().into(),
            repos: vec![],
        },
        target: session::Target {
            tab_id: 8,
            session_uid: "parent".into(),
            task_id: None,
            task_session_id: None,
        },
        workspace_uid: 1,
        local_root: Some(root.path().into()),
    };
    executor.callers = Arc::new(Callers {
        caller: Some(caller),
        revoked: revoked.clone(),
        ..Default::default()
    });
    executor.terminals.0.lock().unwrap().revoke_on_spawn = Some(revoked);
    let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
    let mut ctx = context(root.path(), &settings, &env);
    ctx.caller = Some("parent");
    assert!(executor
        .launch_worker(&request("first"), &ctx)
        .await
        .unwrap_err()
        .contains("chat closed"));
    assert!(executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .sessions
        .is_empty());
    assert!(executor.workers.session_states().is_empty());
    let state = executor.terminals.0.lock().unwrap();
    assert_eq!(state.terminations.len(), 1);
    assert_eq!(
        state.terminations[0].1,
        state.identities[&state.terminations[0].0]
    );
}

#[tokio::test]
async fn stale_exit_does_not_change_an_owned_session() {
    let (root, mut executor, settings) = fixture();
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let revision = executor.host.store().as_ref().unwrap().revision();
    executor
        .terminals
        .0
        .lock()
        .unwrap()
        .sender
        .as_ref()
        .unwrap()
        .send(WorkerExit {
            id: "another-pty".into(),
            session_id: session.clone(),
            code: None,
        })
        .unwrap();
    assert_eq!(executor.drain_worker_exits().unwrap(), 0);
    assert_eq!(executor.host.store().as_ref().unwrap().revision(), revision);
    assert_eq!(executor.workers.working_sessions(), vec![session]);
}

#[tokio::test]
async fn exit_store_failure_retains_event_for_one_successful_retry() {
    let (root, mut executor, settings) = fixture();
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let id = executor.workers.worker_id(&session).unwrap().to_string();
    let path = root.path().join("tasks.json");
    let original = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    executor
        .terminals
        .0
        .lock()
        .unwrap()
        .sender
        .as_ref()
        .unwrap()
        .send(WorkerExit {
            id,
            session_id: session.clone(),
            code: None,
        })
        .unwrap();
    assert!(executor.drain_worker_exits().is_err());
    assert!(!executor.workers.launched[&session].exited);
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, original).unwrap();
    assert_eq!(executor.drain_worker_exits().unwrap(), 1);
    assert_eq!(executor.drain_worker_exits().unwrap(), 0);
    assert_eq!(
        executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .get("first")
            .unwrap()
            .lifecycle,
        TaskLifecycle::Stopped
    );
}

#[tokio::test]
async fn plain_terminal_saves_no_worker_identity_or_running_signal() {
    let (root, mut executor, settings) = fixture();
    let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
    let mut launch = request("first");
    launch.preset_name = None;
    assert!(matches!(
        executor
            .launch_worker(&launch, &context(root.path(), &settings, &env))
            .await
            .unwrap(),
        Started::Session(_)
    ));
    let store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let task = store.get("first").unwrap();
    assert_eq!(task.lifecycle, TaskLifecycle::Ready);
    assert_eq!(task.sessions[0].label, "Terminal");
    assert!(task.sessions[0].harness.is_none());
    assert!(task.sessions[0].launch_identity.is_none());
    assert_eq!(
        task.sessions[0].objective_delivery,
        ObjectiveDeliveryState::NotDelivered
    );
    assert!(executor.worker_slot_holders().is_empty());
    assert!(executor.workers.working_sessions().is_empty());
}

#[tokio::test]
async fn codex_startup_probe_requires_the_launched_cwd_marker_and_current_session() {
    let (root, mut executor, settings) = fixture();
    worker(&mut executor, "first", None);
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    let mut record = executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .sessions[0]
        .clone();
    record.objective_delivery = ObjectiveDeliveryState::Pending;
    let now = chrono::Utc::now();
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .upsert_session("first", record.clone(), &now.to_rfc3339())
        .unwrap();
    executor.workers.launched.get_mut(&session).unwrap().backend =
        Some(HarnessConversationBackend::Codex);
    let day = root
        .path()
        .join(".codex/sessions")
        .join(chrono::Local::now().format("%Y/%m/%d").to_string());
    std::fs::create_dir_all(&day).unwrap();
    let transcript = |cwd: &Path, marker: &str| {
        [
        serde_json::json!({"timestamp":record.created_at,"type":"session_meta","payload":{"id":"fixture-conversation","cwd":cwd,"originator":"codex_cli_rs"}}),
        serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("GitTerm task session: {marker}")}]}}),
    ].iter().map(|value| value.to_string()).collect::<Vec<_>>().join("\n")
    };
    let file = day.join("rollout-fixture.jsonl");
    let at = Instant::now();
    std::fs::write(&file, transcript(root.path(), "another-session")).unwrap();
    executor
        .poll_task_watchdogs_at(root.path(), at, now)
        .await
        .unwrap();
    assert!(executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .sessions[0]
        .conversation
        .is_none());
    std::fs::write(&file, transcript(root.path(), &session)).unwrap();
    // The task's prepared path may change; the probe must still use the
    // launched worker's cwd, as the shell does.
    let mut task = executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .clone();
    task.worktree.path = Some(root.path().join("different-checkout"));
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .replace(task)
        .unwrap();
    executor
        .poll_task_watchdogs_at(root.path(), at + Duration::from_secs(5), now)
        .await
        .unwrap();
    let store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let confirmed = &store.get("first").unwrap().sessions[0];
    assert_eq!(
        confirmed.objective_delivery,
        ObjectiveDeliveryState::Delivered
    );
    assert_eq!(
        confirmed.conversation.as_ref().unwrap().session_id,
        "fixture-conversation"
    );
}

#[tokio::test]
async fn publication_failure_stops_unpublished_child_with_its_recorded_identity() {
    let (root, mut executor, settings) = fixture();
    executor.terminals.0.lock().unwrap().publication_block = Some(root.path().join("tasks.json"));
    let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
    assert!(executor
        .launch_worker(&request("first"), &context(root.path(), &settings, &env))
        .await
        .is_err());
    assert!(executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap()
        .sessions
        .is_empty());
    assert!(executor.workers.session_states().is_empty());
    let state = executor.terminals.0.lock().unwrap();
    assert_eq!(state.terminations.len(), 1);
    assert_eq!(
        state.terminations[0].1,
        state.identities[&state.terminations[0].0]
    );
}

/// Compare the complete persisted document with the shell's host sequence,
/// ignoring only generated UUIDs and wall-clock timestamps.
#[tokio::test]
async fn agent_and_plain_launch_documents_match_the_shell_host_sequence() {
    fn normalize(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                for value in fields.values_mut() {
                    normalize(value);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    normalize(value);
                }
            }
            serde_json::Value::String(value) if uuid::Uuid::parse_str(value).is_ok() => {
                *value = "<uuid>".into()
            }
            serde_json::Value::String(value)
                if chrono::DateTime::parse_from_rfc3339(value).is_ok() =>
            {
                *value = "<timestamp>".into()
            }
            _ => {}
        }
    }
    for agent in [false, true] {
        let (root, mut executor, settings) = fixture();
        if agent {
            worker(&mut executor, "first", Some(2));
        }
        let reference = tempfile::tempdir().unwrap();
        std::fs::copy(
            root.path().join("tasks.json"),
            reference.path().join("tasks.json"),
        )
        .unwrap();
        let store = TaskStore::load(reference.path().join("tasks.json")).unwrap();
        let (commands, _receiver) = command_channel();
        let mut host = TaskHost::new(
            Some(store),
            ServiceContext::production(reference.path(), "reference-host").unwrap(),
            commands,
            reference.path(),
            reference.path(),
        );
        let facts = executor.worker_launch_facts(&settings);
        let mut launch = request("first");
        if !agent {
            launch.preset_name = None;
        }
        let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
        executor
            .launch_worker(&launch, &context(root.path(), &settings, &env))
            .await
            .unwrap();
        let actual_session = &executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .get("first")
            .unwrap()
            .sessions[0];
        let harness = agent.then(|| HarnessSelection {
            kind: HarnessKind::TerminalPreset {
                preset_name: "Worker".into(),
            },
            model: None,
        });
        let awaiting = agent.then(|| {
            host.worker_awaiting_launch("first", "Worker", |_| false)
                .unwrap()
        });
        let evaluation = crate::plan_limits::evaluate_policy(
            &crate::plan_limits::PlanLimitsFile::default(),
            chrono::Utc::now().timestamp(),
        );
        let admitted = host
            .admit_launch(
                LaunchRequest {
                    task_id: "first".into(),
                    preset_idx: agent.then_some(0),
                    preset_name: agent.then(|| "Worker".into()),
                    origin: launch.origin,
                    user_model_choice: false,
                    caller_guard: None,
                    worker: awaiting,
                    provider: None,
                    harness: harness.clone(),
                    launched_agent: agent,
                    worktree: root.path().into(),
                },
                LaunchPolicy {
                    reason: evaluation.report.routing.reason.clone(),
                    evaluation,
                    running_workers: 0,
                    codex_runs: 0,
                },
                facts,
            )
            .unwrap();
        let LaunchAdmission::Open(ticket) = admitted else {
            panic!("reference launch unexpectedly queued");
        };
        let reference_id = ticket.session_id().to_string();
        host.publish_launch(
            ticket,
            LaunchedSession {
                guarded_identity: None,
                worker_launch_command: None,
                label: if agent { "Worker" } else { "Terminal" }.into(),
                harness,
                conversation: None,
                objective_delivery: ObjectiveDeliveryState::NotDelivered,
                timestamp: actual_session.created_at.clone(),
            },
            (),
        )
        .unwrap();
        if agent {
            let store = host.store_mut().as_mut().unwrap();
            store
                .record_lifecycle_signal(
                    "first",
                    TaskLifecycle::Running,
                    None,
                    &chrono::Utc::now().to_rfc3339(),
                )
                .unwrap();
            crate::worker_process::persist_identity_record(
                store,
                "first",
                &reference_id,
                &LaunchIdentity {
                    pid: 100,
                    birth: "fixture-birth".into(),
                },
            )
            .unwrap();
        }
        let mut actual: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("tasks.json")).unwrap())
                .unwrap();
        let mut expected: serde_json::Value =
            serde_json::from_slice(&std::fs::read(reference.path().join("tasks.json")).unwrap())
                .unwrap();
        normalize(&mut actual);
        normalize(&mut expected);
        assert_eq!(actual, expected, "agent={agent}");
    }
}

#[cfg(feature = "codex-trust")]
#[tokio::test]
async fn provider_launches_embed_briefs_and_preassign_only_claude_conversations() {
    for (command, backend) in [
        ("codex", HarnessConversationBackend::Codex),
        ("claude", HarnessConversationBackend::Claude),
    ] {
        let (root, mut executor, mut settings) = fixture();
        settings.agent_presets[0].command = command.into();
        git2::Repository::init(root.path()).unwrap();
        worker(&mut executor, "first", None);
        let session = launch(&mut executor, root.path(), &settings, "first").await;
        let saved = &executor
            .host
            .store()
            .as_ref()
            .unwrap()
            .get("first")
            .unwrap()
            .sessions[0];
        assert_eq!(saved.objective_delivery, ObjectiveDeliveryState::Pending);
        if backend == HarnessConversationBackend::Claude {
            assert_eq!(saved.conversation.as_ref().unwrap().backend, backend);
            assert!(
                uuid::Uuid::parse_str(&saved.conversation.as_ref().unwrap().session_id).is_ok()
            );
        } else {
            assert!(saved.conversation.is_none());
        }
        let brief = root
            .path()
            .join("task-briefs")
            .join(format!("{session}.md"));
        assert!(std::fs::read_to_string(&brief)
            .unwrap()
            .contains(&format!("GitTerm task session: {session}")));
        let state = executor.terminals.0.lock().unwrap();
        let terminal = &state.commands[0].0;
        assert_eq!(terminal.env["HOME"], root.path().to_string_lossy());
        assert!(terminal.env["GITTERM_STARTUP_CMD"].contains(&brief.to_string_lossy().to_string()));
        assert!(!terminal
            .env
            .contains_key(crate::worker_process::PID_FILE_ENV));
    }
}

#[tokio::test]
async fn final_lifecycle_save_failure_still_terminates_and_reaps_the_worker() {
    let (root, mut executor, settings) = fixture();
    worker(&mut executor, "first", Some(1));
    let session = launch(&mut executor, root.path(), &settings, "first").await;
    executor
        .expire_worker_limits_at(chrono::Utc::now() + chrono::Duration::minutes(2))
        .unwrap();
    let ready = executor.host.final_workers_ready(&[], true);
    let path = root.path().join("tasks.json");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(path).unwrap();
    assert!(executor
        .close_final_workers(&ready)
        .await
        .unwrap_err()
        .contains("finalize worker task first"));
    assert!(executor.workers.worker_id(&session).is_none());
    assert_eq!(executor.terminals.0.lock().unwrap().terminations.len(), 1);
}

#[tokio::test]
async fn queue_promotion_preserves_the_recorded_preset_index_with_duplicate_names() {
    let (root, mut executor, mut settings) = fixture();
    let mut second = settings.agent_presets[0].clone();
    second.command = "fixture-second".into();
    settings.agent_presets.push(second);
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .record_lifecycle_signal(
            "first",
            TaskLifecycle::Queued,
            None,
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
    executor
        .host
        .launch_queue_mut()
        .push(crate::task_host::QueuedTaskLaunch {
            limit_label: None,
            task_id: "first".into(),
            preset_idx: Some(1),
            origin: TaskLaunchOrigin::Agent,
            user_model_choice: false,
            worker_model_choice: false,
            caller_guard: None,
        });
    let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
    executor
        .promote_worker_queue(&context(root.path(), &settings, &env))
        .await
        .unwrap();
    assert_eq!(
        executor.terminals.0.lock().unwrap().commands[0].0.env["GITTERM_STARTUP_CMD"],
        "fixture-second"
    );
    assert!(executor.host.launch_queue().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_launch_binds_notify_and_brief_for_quoted_executable() {
    let (root, mut executor, mut settings) = fixture();
    let agy = "/opt/Antigravity CLI/agy";
    settings.agent_presets[0].command = format!("'{agy}'");
    let extra = root.path().join("extra dir");
    std::fs::create_dir(&extra).unwrap();
    configured_worker(
        &mut executor,
        "first",
        Some("gemini-4-neon-high"),
        crate::tasks::DelegationRunOptions {
            effort: Some(crate::workers::ReasoningEffort::High),
            add_dirs: vec![extra.clone()],
            ..Default::default()
        },
    );
    let env = [
        ("HOME".into(), root.path().to_string_lossy().into_owned()),
        (
            crate::task_mcp::TASK_MCP_URL_ENV.into(),
            "http://127.0.0.1:1234/mcp".into(),
        ),
        (
            crate::task_mcp::TASK_MCP_TOKEN_ENV.into(),
            "fixture-secret".into(),
        ),
    ];
    let mut context = context(root.path(), &settings, &env);
    let (exe, sibling) = fixture_worker_executables(root.path());
    context.test_executable = Some(&exe);
    context.notify_endpoint = "http://127.0.0.1:1234/notify";
    let Started::Session(value) = executor
        .launch_worker(&request("first"), &context)
        .await
        .unwrap()
    else {
        panic!("expected launch")
    };
    let session = value["session_id"].as_str().unwrap();
    let state = executor.terminals.0.lock().unwrap();
    let terminal = &state.commands[0].0;
    assert_eq!(
        terminal.env[crate::task_commands::mcp_protocol::WORKER_NOTIFY_URL_ENV],
        format!("http://127.0.0.1:1234/notify?task_id=first&session_id={session}")
    );
    assert_eq!(
        terminal.env[crate::task_mcp::TASK_MCP_URL_ENV],
        format!("http://127.0.0.1:1234/mcp?caller={session}")
    );
    let command = &terminal.env["GITTERM_STARTUP_CMD"];
    let brief = root
        .path()
        .join("task-briefs")
        .join(format!("{session}.md"));
    assert_eq!(
        shell_words::split(command).unwrap(),
        [
            sibling.to_str().unwrap(),
            "acp-worker",
            "--agy",
            agy,
            "--model",
            "gemini-4-neon-high",
            "--effort",
            "high",
            "--add-dir",
            extra.to_str().unwrap(),
            "--brief-file",
            brief.to_str().unwrap(),
            "--auto-approve",
        ]
    );
    assert!(std::fs::read_to_string(brief).unwrap().contains(session));
    assert!(!command.contains("fixture-secret") && !command.contains("http://"));
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_launch_accepts_only_git_term_command_forms() {
    for (command, expected) in [
        ("agy", &["agy"][..]),
        ("/opt/bin/agy", &["/opt/bin/agy"][..]),
        (
            "'/opt/Antigravity CLI/agy'",
            &["/opt/Antigravity CLI/agy"][..],
        ),
        (
            "agy --model x --effort=high",
            &["agy", "--model", "x", "--effort", "high"][..],
        ),
        (
            "agy --model=x --effort high",
            &["agy", "--model", "x", "--effort", "high"][..],
        ),
        (
            "agy --add-dir '/extra one' --add-dir /extra-two",
            &["agy", "--add-dir", "/extra one", "--add-dir", "/extra-two"][..],
        ),
    ] {
        let (root, mut executor, mut settings) = fixture();
        settings.agent_presets[0].command = command.into();
        let (exe, sibling) = fixture_worker_executables(root.path());
        let mut context = context(root.path(), &settings, &[]);
        context.test_executable = Some(&exe);
        let Started::Session(value) = executor
            .launch_worker(&request("first"), &context)
            .await
            .unwrap()
        else {
            panic!("expected launch for {command}");
        };
        let session = value["session_id"].as_str().unwrap();
        let brief = root
            .path()
            .join("task-briefs")
            .join(format!("{session}.md"));
        let state = executor.terminals.0.lock().unwrap();
        let argv = shell_words::split(&state.commands[0].0.env["GITTERM_STARTUP_CMD"]).unwrap();
        assert_eq!(
            argv[..3],
            [sibling.to_str().unwrap(), "acp-worker", "--agy"]
        );
        assert_eq!(&argv[3..][..expected.len()], expected, "{command}");
        assert_eq!(
            &argv[3 + expected.len()..],
            ["--brief-file", brief.to_str().unwrap(), "--auto-approve"],
            "{command}",
        );
        assert!(brief.is_file(), "{command}");
    }

    for command in [
        "$(pwd)/agy",
        "~/bin/agy",
        "agy # default",
        "agy --unknown option",
        "agy --model='unterminated",
        "agy; echo unexpected",
        "\"/opt/Antigravity CLI/agy\"",
        "/opt/{a,b}/agy",
        "agy --add-dir relative",
        "agy --add-dir '/extra; unsafe'",
        "agy --prompt-interactive \"$(cat '/unexpected.md')\"",
    ] {
        let (root, mut executor, mut settings) = fixture();
        settings.agent_presets[0].command = command.into();
        let (exe, _) = fixture_worker_executables(root.path());
        let mut context = context(root.path(), &settings, &[]);
        context.test_executable = Some(&exe);
        let error = executor
            .launch_worker(&request("first"), &context)
            .await
            .unwrap_err();
        assert!(
            error.contains("Antigravity worker command form"),
            "{command}: {error}"
        );
        assert!(
            executor.terminals.0.lock().unwrap().commands.is_empty(),
            "{command}"
        );
        let store = executor.host.store().as_ref().unwrap();
        assert!(store.get("first").unwrap().sessions.is_empty(), "{command}");
    }
}

#[tokio::test]
async fn acp_worker_launch_refuses_unsupported_preset_before_inserting_worker_options() {
    let (root, mut executor, mut settings) = fixture();
    settings.agent_presets[0].command = "$(pwd)/agy".into();
    configured_worker(
        &mut executor,
        "first",
        Some("gemini-4-neon-high"),
        crate::tasks::DelegationRunOptions::default(),
    );
    let (exe, _) = fixture_worker_executables(root.path());
    let mut context = context(root.path(), &settings, &[]);
    context.test_executable = Some(&exe);
    let error = executor
        .launch_worker(&request("first"), &context)
        .await
        .unwrap_err();
    assert!(error.contains("Antigravity worker command form"), "{error}");
    assert!(executor.terminals.0.lock().unwrap().commands.is_empty());
    let store = executor.host.store().as_ref().unwrap();
    assert!(store.get("first").unwrap().sessions.is_empty());
}

fn fixture_worker_executables(root: &Path) -> (PathBuf, PathBuf) {
    let dir = root.join("app binaries");
    std::fs::create_dir(&dir).unwrap();
    let exe = dir.join("gitterm-v6");
    let sibling = dir.join(format!("gitterm-v6-agent{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&sibling, "").unwrap();
    (exe, sibling)
}

#[cfg(unix)]
async fn managed_acp(minutes: Option<u32>) -> (tempfile::TempDir, TestExecutor, String, String) {
    let (root, mut executor, mut settings) = fixture();
    executor.terminals.0.lock().unwrap().guarded = true;
    settings.agent_presets[0].command = "agy".into();
    let delegation = worker(&mut executor, "first", minutes);
    let (exe, _) = fixture_worker_executables(root.path());
    let mut launch_context = context(root.path(), &settings, &[]);
    launch_context.test_executable = Some(&exe);
    launch_context.notify_endpoint = "http://127.0.0.1:1234/notify";
    let Started::Session(value) = executor
        .launch_worker(&request("first"), &launch_context)
        .await
        .unwrap()
    else {
        panic!("expected managed ACP launch")
    };
    let session = value["session_id"].as_str().unwrap().to_owned();
    let state = executor.terminals.0.lock().unwrap();
    let env = &state.commands[0].0.env;
    assert!(env["GITTERM_STARTUP_CMD"].starts_with("exec "));
    assert_eq!(
        env[crate::task_commands::mcp_protocol::ACP_WORKER_AUTO_REPORT_ENV],
        "1"
    );
    drop(state);
    (root, executor, session, delegation)
}

#[cfg(unix)]
async fn acp_command(
    executor: &mut TestExecutor,
    operation: crate::task_mcp::TaskControlOperation,
    caller: Option<&str>,
) -> Result<serde_json::Value, String> {
    let label = crate::preview::service::classify_operation(&operation).label;
    let (commands, mut input) = command_channel();
    let pending = commands
        .enqueue(operation, caller.map(str::to_owned))
        .unwrap();
    let checkout = executor.host.services().state_root().to_path_buf();
    if let Some(effect) = executor.host.dispatch_with_caller(
        input.recv().await.unwrap(),
        caller.map(|_| "first"),
        caller.map(|_| checkout.as_path()),
    ) {
        assert!(executor.execute_effect(effect, label).await.is_empty());
    }
    pending.await
}

#[cfg(unix)]
async fn acp_report(
    executor: &mut TestExecutor,
    session: &str,
    status: &str,
) -> Result<serde_json::Value, String> {
    use crate::task_mcp::TaskControlOperation;
    acp_command(executor, TaskControlOperation::UpdateHandoff(serde_json::from_value(
        serde_json::json!({"task_id":"first", "session_id":session, "summary":"Explicit report", "status":status})
    ).unwrap()), Some(session)).await
}

#[cfg(unix)]
async fn acp_ended(
    executor: &mut TestExecutor,
    session: &str,
    after_report_prompt: bool,
    status: crate::chat::types::TurnStatus,
) -> serde_json::Value {
    use crate::task_mcp::{AcpWorkerTurn, TaskControlOperation, TaskSessionEventRequest};
    acp_command(
        executor,
        TaskControlOperation::SessionEvent(TaskSessionEventRequest {
            task_id: "first".into(),
            session_id: session.into(),
            event_type: "agent-turn-complete".into(),
            acp: Some(AcpWorkerTurn {
                after_report_prompt,
                end: crate::tasks::AcpWorkerTurnEnd {
                    status,
                    last_message: "Last ACP message".into(),
                },
            }),
        }),
        None,
    )
    .await
    .unwrap()["acp_action"]
        .clone()
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_delivers_once_after_its_guard_drains() {
    use crate::{
        chat::types::TurnStatus,
        tasks::{WorkerExitDisposition, WorkerExitReceipt},
    };

    for (followup, report, status, expected, summary) in [
        (
            false,
            Some("done"),
            TurnStatus::Completed,
            "completed",
            "Explicit report",
        ),
        (
            true,
            Some("blocked"),
            TurnStatus::Completed,
            "blocked",
            "Explicit report",
        ),
        (
            true,
            None,
            TurnStatus::Completed,
            "failed",
            "Last ACP message",
        ),
        (
            false,
            None,
            TurnStatus::Failed("The model refused to continue.".into()),
            "failed",
            "The model refused to continue.",
        ),
        (
            false,
            None,
            TurnStatus::Failed(" ".into()),
            "failed",
            "Antigravity turn failed",
        ),
        (
            false,
            Some("done"),
            TurnStatus::Failed("fixture turn error".into()),
            "completed",
            "The Antigravity turn ended with an error.\n\nExplicit report",
        ),
        (
            false,
            Some("blocked"),
            TurnStatus::Interrupted,
            "blocked",
            "The Antigravity turn was cancelled.\n\nExplicit report",
        ),
        (
            false,
            None,
            TurnStatus::Interrupted,
            "interrupted",
            "Antigravity turn cancelled",
        ),
    ] {
        let (root, mut executor, session, delegation) = managed_acp(None).await;
        if followup {
            assert_eq!(
                acp_ended(&mut executor, &session, false, TurnStatus::Completed).await,
                "report"
            );
        }
        if let Some(report) = report {
            assert_eq!(
                acp_report(&mut executor, &session, report).await.unwrap()["delegation_id"],
                delegation
            );
            assert!(acp_report(&mut executor, &session, report).await.is_err());
        }
        // Even a prompt-like tool output and a staged report leave the worker live.
        let worker = &executor.workers.launched[&session];
        executor
            .terminals
            .0
            .lock()
            .unwrap()
            .screens
            .insert(worker.id.clone(), "> ".into());
        let time = Instant::now();
        for now in [time, time + Duration::from_secs(65)] {
            executor
                .poll_task_watchdogs_at(root.path(), now, chrono::Utc::now())
                .await
                .unwrap();
        }
        executor.deliver_results(true).await.unwrap();
        assert!(executor.sink.delivered.lock().unwrap().is_empty());
        assert_eq!(executor.worker_slot_holders(), ["first"]);

        assert_eq!(
            acp_ended(&mut executor, &session, followup, status.clone()).await,
            "close"
        );
        assert_eq!(
            acp_ended(&mut executor, &session, followup, status).await,
            "close"
        );
        executor.deliver_results(true).await.unwrap();
        assert!(executor.sink.delivered.lock().unwrap().is_empty());

        let worker = &executor.workers.launched[&session];
        {
            let mut terminals = executor.terminals.0.lock().unwrap();
            terminals.receipt = Some(WorkerExitReceipt {
                session_id: session.clone(),
                leader: worker.identity.clone().unwrap(),
                disposition: WorkerExitDisposition::Exited,
                code: Some(0),
                groups: Some(Vec::new()),
                tracking: None,
                tracking_failed: false,
                checkout_busy: false,
            });
            for _ in 0..2 {
                terminals
                    .sender
                    .as_ref()
                    .unwrap()
                    .send(WorkerExit {
                        id: worker.id.clone(),
                        session_id: session.clone(),
                        code: Some(0),
                    })
                    .unwrap();
            }
        }
        assert_eq!(executor.drain_worker_exits().unwrap(), 1);
        assert!(executor.workers.worker_id(&session).is_none());
        assert!(executor.worker_slot_holders().is_empty());
        executor.deliver_results(true).await.unwrap();
        *executor.host.store_mut() = Some(TaskStore::load(root.path().join("tasks.json")).unwrap());
        executor.deliver_results(true).await.unwrap();
        let delivered = executor.sink.delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].session_uid, FIXTURE_PARENT);
        assert!(delivered[0].prompt.contains(summary));
        let store = executor.host.store().as_ref().unwrap();
        executor
            .check_worker_drain(store.get("first").unwrap())
            .unwrap();
        let result = store.delegation(&delegation).unwrap();
        assert_eq!(result.status.label(), expected);
        assert_eq!(
            result
                .result
                .as_ref()
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            summary
        );
        assert!(result.is_delivered());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_replays_turn_actions_without_restarting_the_deadline() {
    use crate::chat::types::TurnStatus;

    let (root, mut executor, session, _) = managed_acp(None).await;
    let path = root.path().join("tasks.json");
    assert_eq!(
        acp_ended(&mut executor, &session, false, TurnStatus::Completed).await,
        "report"
    );
    acp_report(&mut executor, &session, "blocked")
        .await
        .unwrap();
    let staged = std::fs::read(&path).unwrap();
    *executor.host.store_mut() = Some(TaskStore::load(&path).unwrap());
    assert_eq!(
        acp_ended(&mut executor, &session, false, TurnStatus::Completed).await,
        "report"
    );
    assert_eq!(std::fs::read(&path).unwrap(), staged);
    assert_eq!(
        acp_ended(&mut executor, &session, true, TurnStatus::Completed).await,
        "close"
    );
    let closed = std::fs::read(&path).unwrap();
    assert_eq!(
        acp_ended(&mut executor, &session, true, TurnStatus::Interrupted).await,
        "close"
    );
    assert_eq!(std::fs::read(&path).unwrap(), closed);
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_finishing_deadline_delivers_before_checkout_recovery() {
    use crate::{
        chat::types::TurnStatus,
        tasks::{WorkerExitDisposition, WorkerRecoveryEvidence, WorkerRecoveryReason},
    };
    use chrono::{DateTime, TimeDelta, Utc};

    for (restart, report, expected_status, expected_text) in [
        (false, Some("blocked"), "blocked", "Explicit report"),
        (true, Some("done"), "completed", "Explicit report"),
        (true, None, "failed", "Last ACP message"),
    ] {
        let (root, mut executor, session, delegation) = managed_acp(Some(1)).await;
        if let Some(report) = report {
            acp_report(&mut executor, &session, report).await.unwrap();
        } else {
            assert_eq!(
                acp_ended(&mut executor, &session, false, TurnStatus::Completed).await,
                "report"
            );
        }
        assert_eq!(
            acp_ended(
                &mut executor,
                &session,
                report.is_none(),
                TurnStatus::Completed
            )
            .await,
            "close"
        );
        let path = root.path().join("tasks.json");
        let mut store = TaskStore::load(&path).unwrap();
        let task = store.get("first").unwrap();
        let closed_at = DateTime::parse_from_rfc3339(&task.updated_at).unwrap();
        let deadline = DateTime::<Utc>::from_timestamp_millis(
            store
                .delegation(&delegation)
                .unwrap()
                .acp_close_deadline_unix_ms
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            deadline.timestamp_millis() - closed_at.timestamp_millis(),
            180_000
        );
        let target = store
            .worker_recovery_target_for_session("first", &session)
            .unwrap();
        if restart {
            store
                .reconcile_worker_recovery(
                    &[(
                        target.clone(),
                        WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::TrackedGroupsLive),
                    )],
                    &closed_at.to_rfc3339(),
                    true,
                    None,
                    || Ok(()),
                )
                .unwrap();
            executor.workers.launched.clear();
        }
        *executor.host.store_mut() = Some(store);
        executor
            .expire_worker_limits_at(deadline - TimeDelta::milliseconds(1))
            .unwrap();
        executor.deliver_results(true).await.unwrap();
        assert!(executor.sink.delivered.lock().unwrap().is_empty());

        executor.expire_worker_limits_at(deadline).unwrap();
        executor.deliver_results(true).await.unwrap();
        let store = executor.host.store().as_ref().unwrap();
        let result = store.delegation(&delegation).unwrap();
        assert_eq!(result.status.label(), expected_status);
        assert!(result.worker_recovery_required);
        assert!(result.is_delivered());
        assert!(store.worker_recovery_is_current(&target));
        if !restart {
            let ready = executor.host.final_workers_ready(&[], true);
            // This fixture refuses guarded stops, simulating a checkout that
            // cannot immediately be drained by the normal stop path.
            assert!(executor.close_final_workers(&ready).await.is_err());
            assert!(executor.workers.launched[&session].shutdown_refused);
        }
        let store = executor.host.store().as_ref().unwrap();
        assert!(executor
            .check_worker_drain(store.get("first").unwrap())
            .is_err());

        let mut store = TaskStore::load(&path).unwrap();
        store
            .reconcile_worker_recovery(
                &[(
                    target,
                    WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Stopped),
                )],
                &deadline.to_rfc3339(),
                false,
                None,
                || Ok(()),
            )
            .unwrap();
        assert!(
            !store
                .delegation(&delegation)
                .unwrap()
                .worker_recovery_required
        );
        executor
            .check_worker_drain(store.get("first").unwrap())
            .unwrap();
        *executor.host.store_mut() = Some(store);
        executor
            .expire_worker_limits_at(deadline + TimeDelta::seconds(1))
            .unwrap();
        executor.deliver_results(true).await.unwrap();
        let delivered = executor.sink.delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0].prompt.contains(expected_text));
        if report.is_some() {
            assert!(delivered[0]
                .prompt
                .contains("The worker session reached its three-minute finishing deadline."));
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_work_time_limit_keeps_a_staged_report_without_turn_end() {
    use chrono::{TimeDelta, Utc};

    let (_root, mut executor, session, delegation) = managed_acp(Some(1)).await;
    acp_report(&mut executor, &session, "blocked")
        .await
        .unwrap();
    executor
        .expire_worker_limits_at(Utc::now() + TimeDelta::minutes(2))
        .unwrap();
    executor.deliver_results(true).await.unwrap();
    let store = executor.host.store().as_ref().unwrap();
    let result = store.delegation(&delegation).unwrap();
    assert_eq!(result.status, DelegationStatus::Blocked);
    assert!(result.worker_recovery_required);
    let delivered = executor.sink.delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0]
        .prompt
        .contains("The worker session reached its time limit.\n\nExplicit report"));
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_recovery_delivers_the_staged_report_once() {
    use crate::{
        chat::types::TurnStatus,
        tasks::{WorkerExitDisposition, WorkerRecoveryEvidence, WorkerRecoveryReason},
    };

    for (evidence, restart, note) in [
        (
            WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted),
            true,
            "The agent restarted before the worker session closed.",
        ),
        (
            WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::TrackedGroupsLive),
            true,
            "The agent restarted before the worker session closed.",
        ),
        (
            WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Exited),
            false,
            "The Antigravity adapter exited before confirming the turn ended.",
        ),
    ] {
        let (root, mut executor, session, delegation) = managed_acp(None).await;
        assert_eq!(
            acp_ended(&mut executor, &session, false, TurnStatus::Completed).await,
            "report"
        );
        acp_report(&mut executor, &session, "done").await.unwrap();
        let path = root.path().join("tasks.json");
        let mut store = TaskStore::load(&path).unwrap();
        let target = store
            .worker_recovery_target_for_session("first", &session)
            .unwrap();
        let observations = [(target, evidence)];
        let now = chrono::Utc::now().to_rfc3339();
        // A worker seen alive is still finishing its own turn.
        let live = [(
            observations[0].0.clone(),
            WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker),
        )];
        store
            .reconcile_worker_recovery(&live, &now, restart, None, || Ok(()))
            .unwrap();
        let row = store.delegation(&delegation).unwrap();
        assert!(row.status.is_active() && row.result.is_none());
        store
            .reconcile_worker_recovery(&observations, &now, restart, None, || Ok(()))
            .unwrap();
        assert_eq!(
            store.delegation(&delegation).unwrap().status,
            DelegationStatus::Completed
        );
        executor.workers.launched.clear();
        *executor.host.store_mut() = Some(store);
        executor.deliver_results(true).await.unwrap();
        let mut reopened = TaskStore::load(&path).unwrap();
        reopened
            .reconcile_worker_recovery(&observations, &now, false, None, || Ok(()))
            .unwrap();
        *executor.host.store_mut() = Some(reopened);
        executor.deliver_results(true).await.unwrap();
        let delivered = executor.sink.delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert!(delivered[0]
            .prompt
            .contains(&format!("{note}\n\nExplicit report")));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn acp_worker_stop_tracking_keeps_the_terminal_open() {
    let (_root, mut executor, session, delegation) = managed_acp(None).await;
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .cancel_delegation(&delegation, &chrono::Utc::now().to_rfc3339())
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            acp_ended(
                &mut executor,
                &session,
                false,
                crate::chat::types::TurnStatus::Completed
            )
            .await,
            "keep_open"
        );
    }
    assert!(executor.workers.worker_id(&session).is_some());
    assert!(executor.workers.needs_input(&session));
    executor.deliver_results(true).await.unwrap();
    assert!(executor.sink.delivered.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn acp_policy_blocked_queue_skips_grants_until_promotion_and_rechecks_add_dirs() {
    use std::sync::atomic::AtomicUsize;

    struct Guarded {
        caller: Caller,
        primary: PathBuf,
        grants: AtomicUsize,
        resolutions: AtomicUsize,
        catalog_reads: AtomicUsize,
    }
    impl CallerFacts for Guarded {
        fn caller(&self, _: &str) -> Result<Caller, String> {
            self.resolutions.fetch_add(1, Ordering::Relaxed);
            Ok(self.caller.clone())
        }
        fn task_caller_guard(&self, uid: Option<&str>) -> Result<Option<Caller>, String> {
            uid.map(|uid| self.caller(uid)).transpose()
        }
        fn task_workspace_uid(
            &self,
            _: Option<&str>,
            _: &str,
            primary: &Path,
        ) -> Result<Option<String>, String> {
            self.grants.fetch_add(1, Ordering::Relaxed);
            assert_eq!(primary, self.primary);
            Ok(Some("fixture-acp-workspace".into()))
        }
        fn workspace_document(
            &self,
        ) -> Option<Result<Arc<crate::workspace_config::WorkspacesFile>, String>> {
            self.catalog_reads.fetch_add(1, Ordering::Relaxed);
            Some(Ok(Arc::new(Default::default())))
        }

        fn chat_sessions(&self) -> Vec<session::State> {
            Vec::new()
        }
    }

    let (root, mut executor, mut settings) = fixture();
    settings.max_concurrent_local_tasks = 2;
    settings.agent_presets[0].command = "codex".into();
    let live = launch(&mut executor, root.path(), &settings, "second").await;
    worker(&mut executor, "second", None);
    let shared = launch(&mut executor, root.path(), &settings, "second").await;
    let sessions = executor.workers.working_sessions();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.contains(&live) && sessions.contains(&shared));
    let home = root.path().join("home");
    let extra = root.path().join("additional");
    let replacement = root.path().join("replacement");
    let alias = root.path().join("repo-alias");
    std::fs::create_dir(&home).unwrap();
    for path in [&extra, &replacement] {
        git2::Repository::init(path).unwrap();
    }
    std::os::unix::fs::symlink(&extra, &alias).unwrap();
    let store = executor.host.store_mut().as_mut().unwrap();
    let mut task = store.get("first").unwrap().clone();
    task.workspace_uid = Some("fixture-acp-workspace".into());
    let crate::tasks::WorkspaceLocationIdentity::Local { directory: primary } =
        &task.workspace.location
    else {
        panic!("expected local task");
    };
    let primary = primary.clone();
    store.replace(task).unwrap();
    let caller = Caller {
        tab: crate::delegations::CallerTab {
            session_uid: FIXTURE_PARENT.into(),
            chat_session_id: Some("fixture-provider".into()),
            workspace: "Fixture".into(),
            cwd: primary.clone(),
            home: home.clone(),
            repos: vec![primary.clone(), alias.clone()],
            remote: false,
        },
        target: session::Target {
            tab_id: 1,
            session_uid: FIXTURE_PARENT.into(),
            task_id: None,
            task_session_id: None,
        },
        workspace_uid: 1,
        local_root: Some(home),
    };
    let extra = crate::delegations::resolve_add_dir(&alias, &caller.tab).unwrap();
    configured_worker(
        &mut executor,
        "first",
        None,
        crate::tasks::DelegationRunOptions {
            add_dirs: vec![extra],
            ..Default::default()
        },
    );
    let task_file = root.path().join("tasks.json");
    let mut history: crate::tasks::TaskStoreDocument =
        serde_json::from_slice(&std::fs::read(&task_file).unwrap()).unwrap();
    let mut cancelled = history.delegations[0].clone();
    cancelled.status = crate::tasks::DelegationStatus::Cancelled;
    let padding = 10_001 - history.delegations.len();
    history.delegations.extend((0..padding).map(|index| {
        let mut entry = cancelled.clone();
        entry.delegation_id = format!("cancelled-{index}");
        entry
    }));
    std::fs::write(&task_file, serde_json::to_vec(&history).unwrap()).unwrap();
    *executor.host.store_mut() = Some(TaskStore::load(&task_file).unwrap());
    assert_eq!(
        executor.host.store().as_ref().unwrap().delegations().len(),
        10_001
    );
    let facts = Arc::new(Guarded {
        caller: caller.clone(),
        primary,
        grants: AtomicUsize::new(0),
        resolutions: AtomicUsize::new(0),
        catalog_reads: AtomicUsize::new(0),
    });
    executor.callers = facts.clone();
    let now = chrono::Utc::now().timestamp();
    executor.update_worker_plan_limits(crate::limits::PlanLimitsEvent::CodexRead(Some(Box::new(
        crate::plan_limits::PlanLimits {
            provider: Provider::Codex,
            observed_at: now,
            local: Some(true),
            windows: vec![crate::plan_limits::LimitWindow {
                label: "7d".into(),
                used_percent: Some(99.0),
                resets_at: Some(now + 86_400),
            }],
            alerts: vec![],
            plan_type: None,
            credits: None,
        },
    ))));
    let env = [("HOME".into(), root.path().to_string_lossy().into_owned())];
    let ctx = context(root.path(), &settings, &env);
    assert!(matches!(
        executor
            .launch_delegated_worker(&request("first"), &ctx, Some(&caller))
            .await
            .unwrap(),
        Started::Queued(1)
    ));
    crate::tasks::store::WORKER_DELEGATION_ROWS_SCANNED.with(|rows| rows.set(0));
    crate::tasks::store::WORKER_FINALITY_ROWS_SCANNED.with(|rows| rows.set(0));
    facts.grants.store(0, Ordering::Relaxed);
    facts.resolutions.store(0, Ordering::Relaxed);
    let before = std::fs::read(root.path().join("tasks.json")).unwrap();
    for _ in 0..40 {
        executor.promote_worker_queue(&ctx).await.unwrap();
    }
    assert_eq!(
        crate::tasks::store::WORKER_DELEGATION_ROWS_SCANNED.with(|rows| rows.get()),
        0
    );
    assert_eq!(
        crate::tasks::store::WORKER_FINALITY_ROWS_SCANNED.with(|rows| rows.get()),
        0
    );
    assert_eq!(facts.grants.load(Ordering::Relaxed), 0);
    assert_eq!(facts.resolutions.load(Ordering::Relaxed), 0);
    assert_eq!(facts.catalog_reads.load(Ordering::Relaxed), 0);
    assert_eq!(
        std::fs::read(root.path().join("tasks.json")).unwrap(),
        before
    );
    assert_eq!(executor.host.launch_queue().len(), 1);

    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&replacement, &alias).unwrap();
    executor.host.launch_queue_mut()[0].user_model_choice = true;
    executor.promote_worker_queue(&ctx).await.unwrap();
    assert!(facts.grants.load(Ordering::Relaxed) > 0);
    assert!(facts.resolutions.load(Ordering::Relaxed) > 0);
    let task = executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap();
    assert_eq!(task.lifecycle, TaskLifecycle::Failed);
    assert!(executor.host.launch_queue().is_empty());
    assert_eq!(executor.terminals.0.lock().unwrap().commands.len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn queued_worker_rejects_redirects_before_writing_a_brief() {
    for same_repository in [false, true] {
        check_queued_worker_redirect(same_repository).await;
    }
}

#[cfg(unix)]
async fn check_queued_worker_redirect(same_repository: bool) {
    let (root, mut executor, mut settings) = fixture();
    settings.agent_presets[0].command = "codex".into();
    let repo = root.path().join("source");
    let replacement = root.path().join("replacement");
    std::fs::create_dir(&repo).unwrap();
    crate::task_host::exec::tests::git(&repo, &["init", "-b", "main"]);
    crate::task_host::exec::tests::git(&repo, &["commit", "--allow-empty", "-m", "Fixture"]);
    if same_repository {
        crate::task_host::exec::tests::git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "sibling",
                replacement.to_str().unwrap(),
            ],
        );
    } else {
        std::fs::create_dir(&replacement).unwrap();
        crate::task_host::exec::tests::git(&replacement, &["init", "-b", "main"]);
        crate::task_host::exec::tests::git(
            &replacement,
            &["commit", "--allow-empty", "-m", "Fixture"],
        );
    }
    let source = crate::task_worktree::resolve_repository(&repo).unwrap();
    let checkout = root.path().join("queued-checkout");
    crate::task_host::exec::tests::git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "worker",
            checkout.to_str().unwrap(),
        ],
    );
    let store = executor.host.store_mut().as_mut().unwrap();
    let mut task = store.get("first").unwrap().clone();
    task.repository = source.identity;
    task.workspace.location = crate::tasks::WorkspaceLocationIdentity::Local {
        directory: source.top_level,
    };
    task.worktree.path = Some(checkout.canonicalize().unwrap());
    store.replace(task).unwrap();
    store
        .record_lifecycle_signal(
            "first",
            TaskLifecycle::Queued,
            None,
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
    executor
        .host
        .launch_queue_mut()
        .push(crate::task_host::QueuedTaskLaunch {
            limit_label: None,
            task_id: "first".into(),
            preset_idx: Some(0),
            origin: TaskLaunchOrigin::Agent,
            user_model_choice: false,
            worker_model_choice: false,
            caller_guard: None,
        });
    let env = [("HOME".into(), root.path().display().to_string())];
    std::fs::rename(&checkout, root.path().join("displaced-checkout")).unwrap();
    std::os::unix::fs::symlink(&replacement, &checkout).unwrap();
    executor
        .promote_worker_queue(&context(root.path(), &settings, &env))
        .await
        .unwrap();
    let task = executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .get("first")
        .unwrap();
    assert_eq!(task.lifecycle, TaskLifecycle::Failed);
    assert!(!root.path().join("task-briefs").exists());
    assert!(task.sessions.is_empty());
    assert!(executor.terminals.0.lock().unwrap().commands.is_empty());
}

#[tokio::test]
async fn queued_worker_override_stays_with_its_preset_and_restores_from_the_delegation() {
    let (root, mut executor, mut settings) = fixture();
    let holder = launch(&mut executor, root.path(), &settings, "first").await;
    settings.agent_presets[0].command = "codex".into();
    let mut alternate = settings.agent_presets[0].clone();
    alternate.name = "Alternate".into();
    settings.agent_presets.push(alternate);
    configured_worker(
        &mut executor,
        "second",
        None,
        crate::tasks::DelegationRunOptions {
            user_model_choice: true,
            ..Default::default()
        },
    );
    let env = [("HOME".into(), root.path().display().to_string())];
    let ctx = context(root.path(), &settings, &env);
    let mut launch = request("second");
    assert!(matches!(
        executor.launch_worker(&launch, &ctx).await.unwrap(),
        Started::Queued(1)
    ));
    launch.preset_name = Some("Alternate".into());
    assert!(matches!(
        executor.launch_worker(&launch, &ctx).await.unwrap(),
        Started::Queued(1)
    ));
    let entry = &executor.host.launch_queue()[0];
    assert_eq!(entry.preset_idx, Some(0));
    assert!(entry.worker_model_choice);
    assert!(!entry.user_model_choice);

    let mut restored = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let queue = crate::task_host::restore_task_launch_queue(&mut restored, &settings.agent_presets)
        .unwrap();
    assert_eq!(queue[0].preset_idx, Some(0));
    assert!(queue[0].worker_model_choice);
    assert!(!queue[0].user_model_choice);

    executor.workers.worker_reported_live(&holder, false);
    executor.promote_worker_queue(&ctx).await.unwrap();
    assert!(executor.host.launch_queue().is_empty());
    assert_eq!(executor.terminals.0.lock().unwrap().commands.len(), 2);
}

#[test]
fn restoring_one_hundred_queued_tasks_traverses_delegations_once() {
    use crate::tasks::{
        DelegationResult, HarnessKind, HarnessSelection, TaskHandoff, TaskStoreDocument,
    };

    let (root, mut executor, settings) = fixture();
    configured_worker(
        &mut executor,
        "first",
        None,
        crate::tasks::DelegationRunOptions {
            user_model_choice: true,
            ..Default::default()
        },
    );
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .record_lifecycle_signal(
            "first",
            TaskLifecycle::Queued,
            None,
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
    let file = root.path().join("tasks.json");
    let mut document: TaskStoreDocument =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let template = document.tasks.remove(0);
    let original = document.delegations.remove(0);
    let delegation = |id: usize, sequence: usize, status, choice, result| {
        let mut row = original.clone();
        row.delegation_id = format!("fixture-{id}-{sequence}");
        row.status = status;
        row.options.user_model_choice = choice;
        row.result = result;
        if let DelegationChild::TaskSession {
            task_id,
            preset_name,
            ..
        } = &mut row.child
        {
            *task_id = format!("queued-{id}");
            *preset_name = Some(settings.agent_presets[0].name.clone());
        }
        row
    };
    document.tasks = (0..100)
        .map(|id| {
            let mut task = template.clone();
            task.task_id = format!("queued-{id}");
            task.harness = Some(HarnessSelection {
                kind: HarnessKind::TerminalPreset {
                    preset_name: settings.agent_presets[0].name.clone(),
                },
                model: None,
            });
            task
        })
        .collect();
    let result = || {
        Some(DelegationResult {
            handoff: Some(TaskHandoff {
                summary: "Synthetic worker report".into(),
                decisions: Vec::new(),
                next_steps: Vec::new(),
                blockers: Vec::new(),
                updated_by_session_id: None,
                updated_at: template.updated_at.clone(),
            }),
            ..Default::default()
        })
    };
    document.delegations = (0..10_001)
        .map(|index| match index {
            0..100 => delegation(index, 0, DelegationStatus::Requested, true, None),
            100 => delegation(0, 1, DelegationStatus::Requested, false, None),
            101 => delegation(1, 1, DelegationStatus::Interrupted, false, result()),
            102 => delegation(2, 1, DelegationStatus::Blocked, true, result()),
            _ => delegation(index % 100, index, DelegationStatus::Cancelled, false, None),
        })
        .collect();
    std::fs::write(&file, serde_json::to_vec(&document).unwrap()).unwrap();
    let mut store = TaskStore::load(file).unwrap();
    assert_eq!(store.delegations().len(), 10_001);
    crate::tasks::store::WORKER_DELEGATION_ROWS_SCANNED.with(|rows| rows.set(0));
    let queue =
        crate::task_host::restore_task_launch_queue(&mut store, &settings.agent_presets).unwrap();
    assert_eq!(
        crate::tasks::store::WORKER_DELEGATION_ROWS_SCANNED.with(|rows| rows.get()),
        10_000 // The oldest row is already shadowed by a newer choice.
    );
    assert_eq!(queue.len(), 100);
    for (i, entry) in queue.iter().enumerate() {
        assert_eq!(entry.task_id, format!("queued-{i}"));
        assert_eq!(entry.worker_model_choice, !matches!(i, 0 | 2));
        assert!(!entry.user_model_choice);
    }
}

#[tokio::test]
async fn worker_assessment_shares_finality_across_provider_counts_and_local_slots() {
    let (root, mut executor, mut settings) = fixture();
    settings.max_concurrent_local_tasks = 2;
    settings.agent_presets[0].command = "claude".into();
    let claude_id = worker(&mut executor, "first", None);
    launch(&mut executor, root.path(), &settings, "first").await;
    settings.agent_presets[0].command = "codex".into();
    let codex_id = worker(&mut executor, "first", None);
    launch(&mut executor, root.path(), &settings, "first").await;
    worker(&mut executor, "second", None);
    launch(&mut executor, root.path(), &settings, "second").await;

    let counts = || crate::tasks::store::WORKER_FINALITY_ROWS_SCANNED.with(|rows| rows.get());
    crate::tasks::store::WORKER_FINALITY_ROWS_SCANNED.with(|rows| rows.set(0));
    let usage = executor.working_worker_usage();
    assert_eq!(usage.slot_holders, ["first", "second"]);
    assert_eq!(usage.provider_count(Provider::Claude), 1);
    assert_eq!(usage.provider_count(Provider::Codex), 2);
    assert_eq!(counts(), 6);

    let store = executor.host.store_mut().as_mut().unwrap();
    let timestamp = chrono::Utc::now().to_rfc3339();
    store
        .set_delegation_status(
            &claude_id,
            DelegationStatus::Failed {
                message: "Synthetic final worker".into(),
            },
            &timestamp,
        )
        .unwrap();
    store.cancel_delegation(&codex_id, &timestamp).unwrap();
    crate::tasks::store::WORKER_FINALITY_ROWS_SCANNED.with(|rows| rows.set(0));
    let usage = executor.working_worker_usage();
    assert_eq!(usage.slot_holders, ["first", "second"]);
    assert_eq!(usage.provider_count(Provider::Claude), 0);
    assert_eq!(usage.provider_count(Provider::Codex), 2);
    assert_eq!(counts(), 6);
}
