use super::*;

struct Terminals;
impl WorkerTerminals for Terminals {
    fn spawn(&self, _: TerminalCommand, _: String) -> ExecFuture<'_, WorkerId> {
        Box::pin(async { Ok("agent-pty-id".into()) })
    }
    fn screen_text(&self, _: &str) -> Result<String, String> {
        Ok(String::new())
    }
    fn state(&self, _: &str) -> Result<WorkerState, String> {
        Ok(WorkerState::Running)
    }
    fn child_identity(&self, _: &str) -> Result<Option<LaunchIdentity>, String> {
        Ok(None)
    }
    fn paste<'a>(&'a self, _: &'a str, _: &'a str) -> ExecFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn terminate<'a>(
        &'a self,
        _: &'a str,
        _: &'a LaunchIdentity,
        _: Duration,
    ) -> ExecFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn take_exit_events(&self) -> Result<tokio::sync::mpsc::UnboundedReceiver<WorkerExit>, String> {
        Ok(tokio::sync::mpsc::unbounded_channel().1)
    }
}
struct Sink;
impl DeliverySink for Sink {
    fn chat_state(&self, _: &str) -> Result<Option<DeliveryChatState>, String> {
        Ok(None)
    }
    fn receipt(&self, _: &str) -> Result<Option<DeliveryStatus>, String> {
        Ok(None)
    }
    fn deliver(&self, _: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        Box::pin(async { Ok(DeliveryStatus::Held) })
    }
}
struct Callers;
impl CallerFacts for Callers {
    fn caller(&self, uid: &str) -> Result<Caller, String> {
        Err(format!("no open chat {uid}"))
    }
    fn chat_sessions(&self) -> Vec<session::State> {
        Vec::new()
    }
}
#[test]
fn adapters_and_executor_are_implementable_without_a_frontend() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Terminals>();
    assert_send_sync::<Sink>();
    // Type-check the constructor without opening an ingress or creating a host.
    assert_send_sync::<Callers>();
    type TestExecutor = Executor<Terminals, Sink>;
    type Constructor =
        fn(TaskHost, Terminals, Sink, Arc<dyn CallerFacts>, &Path, PathBuf) -> TestExecutor;
    let _: Constructor = Executor::new;
    // Both traits remain object-safe for a host's adapter boundary.
    let _: &dyn WorkerTerminals = &Terminals;
    let _: &dyn DeliverySink = &Sink;
    let _: &dyn CallerFacts = &Callers;
}

use super::effects::ExecutorEffect;
use crate::{
    delegations::CallerTab,
    preview::{
        service::{ServiceContext, FIXTURE_MARKER},
        Preview, ProtectedRoots,
    },
    task_commands::runtime::{command_channel, PendingReply},
    task_host::HostEffect,
    task_mcp::TaskControlOperation as Op,
    tasks::*,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Default)]
struct LiveCallers(
    Mutex<Vec<Caller>>,
    Mutex<Vec<crate::task_host::OpenSession>>,
);
impl CallerFacts for LiveCallers {
    fn open_sessions(&self) -> Vec<crate::task_host::OpenSession> {
        self.1.lock().unwrap().clone()
    }
    fn caller(&self, uid: &str) -> Result<Caller, String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.tab.session_uid == uid)
            .cloned()
            .ok_or_else(|| format!("no open chat {uid}"))
    }
    fn chat_sessions(&self) -> Vec<session::State> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|c| session::State {
                target: c.target.clone(),
                control: session::TurnControl::Harness,
                task_live: false,
                last_tab: false,
            })
            .collect()
    }
}
struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    root: PathBuf,
    callers: Arc<LiveCallers>,
    executor: Executor<Terminals, Sink>,
    receiver: Mutex<crate::task_mcp::TaskControlReceiver>,
}
fn req<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}
pub(super) fn git(dir: &Path, args: &[&str]) {
    let mut command = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_none_or(|n| n.starts_with("GIT_")) {
            command.env_remove(name);
        }
    }
    let output = command
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let fixture = base.join("fixture");
        let repo = fixture.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(fixture.join(FIXTURE_MARKER), "fixture").unwrap();
        git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("file.txt"), "initial\n").unwrap();
        git(&repo, &["add", "file.txt"]);
        git(&repo, &["commit", "-m", "fixture"]);
        let preview = Arc::new(
            Preview::validate(
                &base.join("state"),
                ProtectedRoots::new(&base.join("protected"), []).unwrap(),
            )
            .unwrap(),
        );
        let services = ServiceContext::fixture_launch(preview.clone(), [fixture.clone()]).unwrap();
        let root = services.state_root().to_path_buf();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"),serde_json::to_vec(&json!({"agent_presets":[{"name":"Codex","command":"codex"},{"name":"Claude","command":"claude"}],"review":{"max_concurrent_reviews":1}})).unwrap()).unwrap();
        let store = TaskStore::load(root.join("tasks.json")).unwrap();
        let (commands, receiver) = command_channel();
        let host = TaskHost::new(Some(store), services, commands, &root, &root);
        host.issue_caller("caller");
        let caller = Caller {
            tab: CallerTab {
                session_uid: "caller".into(),
                chat_session_id: Some("conversation".into()),
                workspace: "Fixture".into(),
                cwd: repo.clone(),
                remote: false,
                home: fixture.clone(),
                repos: vec![repo.clone()],
            },
            target: session::Target {
                tab_id: 1,
                session_uid: "caller".into(),
                task_id: None,
                task_session_id: None,
            },
            workspace_uid: 1,
            local_root: Some(fixture.clone()),
        };
        let callers = Arc::new(LiveCallers(Mutex::new(vec![caller]), Mutex::default()));
        let mut executor = Executor::new(
            host,
            Terminals,
            Sink,
            callers.clone(),
            &root,
            root.join("worktrees"),
        );
        executor.effects.fixtures = vec![fixture];
        executor.effects.preview = Some(preview);
        Self {
            _temp: temp,
            repo,
            root,
            callers,
            executor,
            receiver: Mutex::new(receiver),
        }
    }
    fn dispatch(&self, operation: Op) -> (HostEffect, PendingReply) {
        let sender = self.executor.host.command_sender();
        let pending = sender.enqueue(operation, Some("caller".into())).unwrap();
        let caller = self.callers.caller("caller").unwrap();
        let effect = self
            .executor
            .host
            .dispatch_with_caller(
                self.receiver.lock().unwrap().try_recv().unwrap(),
                caller.target.task_id.as_deref(),
                Some(&caller.tab.cwd),
            )
            .unwrap();
        (effect, pending)
    }
    async fn execute(
        &mut self,
        operation: Op,
        label: &'static str,
    ) -> (Result<Value, String>, Vec<ExecutorEffect>) {
        let (effect, pending) = self.dispatch(operation);
        let effects = self.executor.execute_effect(effect, label).await;
        (pending.await, effects)
    }
    async fn create(&mut self) -> Value {
        let (value,effects)=self.execute(Op::Create(req(json!({"title":"Fixture task","objective":"Change the fixture","repository_path":self.repo,"issue_key":"tru-1"}))),"task_create").await;
        assert!(effects.is_empty());
        value.unwrap()
    }
    fn saved(&self) -> TaskStore {
        TaskStore::load(self.root.join("tasks.json")).unwrap()
    }
    fn bind_chat(&self, task: &str, session: &str) {
        let mut callers = self.callers.0.lock().unwrap();
        callers[0].target.task_id = Some(task.into());
        callers[0].target.task_session_id = Some(session.into());
    }
}

#[tokio::test]
async fn executor_create_and_read_match_prepared_store() {
    let mut f = Fixture::new();
    let created = f.create().await;
    let task = f.saved().tasks()[0].clone();
    assert_eq!(created["task_id"], task.task_id);
    assert_eq!(task.issue.as_ref().unwrap().key, "TRU-1");
    assert_eq!(
        task.created_by.as_ref().unwrap().session_id.as_deref(),
        Some("caller")
    );
    assert_eq!(task.worktree.state, TaskWorktreeState::Ready);
    assert!(task
        .worktree
        .path
        .as_ref()
        .unwrap()
        .join("file.txt")
        .exists());
    let (read, _) = f
        .execute(Op::Get(req(json!({"task_id":task.task_id}))), "task_get")
        .await;
    assert_eq!(read.unwrap(), created);
    let (list, _) = f.execute(Op::List(req(json!({}))), "task_list").await;
    assert_eq!(
        list.unwrap()["available_presets"],
        json!(["Codex", "Claude"])
    );
}

#[tokio::test]
async fn executor_task_reads_preserve_fresh_open_session_labels_and_active_flags() {
    use crate::task_host::OpenSession;
    let mut f = Fixture::new();
    let created = f.create().await;
    let id = created["task_id"].as_str().unwrap().to_string();
    let stamp = "2026-01-01T00:00:00Z";
    f.executor.host.store_mut().as_mut().unwrap().upsert_session(
        &id,
        req(json!({"task_session_id":"saved-session","label":"Old saved label","created_at":stamp,"updated_at":stamp})),
        stamp,
    ).unwrap();
    // A frontend target can also be known before its session record is saved.
    f.bind_chat(&id, "live-session");
    let saved = OpenSession {
        session_id: Some("saved-session".into()),
        label: "Resolved folder label".into(),
        workspace: "Frontend workspace".into(),
        is_active: true,
    };
    let live = OpenSession {
        session_id: Some("live-session".into()),
        label: "Current pane title".into(),
        workspace: "Other frontend workspace".into(),
        is_active: false,
    };
    let unrelated = OpenSession {
        session_id: Some("other-task-session".into()),
        ..saved.clone()
    };
    let unbound = OpenSession {
        session_id: None,
        ..saved.clone()
    };
    *f.callers.1.lock().unwrap() = vec![saved.clone(), unrelated, unbound, live.clone()];
    for list in [false, true] {
        let operation = if list {
            Op::List(req(json!({})))
        } else {
            Op::Get(req(json!({"task_id":id})))
        };
        let (value, _) = f
            .execute(operation, if list { "task_list" } else { "task_get" })
            .await;
        let value = value.unwrap();
        let task = if list { &value["tasks"][0] } else { &value };
        assert_eq!(task["open_sessions"], json!([saved, live]));
    }
    {
        let mut open = f.callers.1.lock().unwrap();
        open[0].label = "Renamed pane".into();
        open[0].is_active = false;
    }
    let (value, _) = f
        .execute(Op::Get(req(json!({"task_id":id}))), "task_get")
        .await;
    let value = value.unwrap();
    assert_eq!(value["open_sessions"][0]["label"], "Renamed pane");
    assert_eq!(value["open_sessions"][0]["is_active"], false);
    f.callers.1.lock().unwrap().clear();
    let (value, _) = f
        .execute(Op::Get(req(json!({"task_id":id}))), "task_get")
        .await;
    // A bound live caller and a saved session do not invent frontend sessions.
    assert_eq!(value.unwrap()["open_sessions"], json!([]));
}

#[tokio::test]
async fn executor_preset_rename_after_launch_preserves_worker_count_admission() {
    let mut f = Fixture::new();
    let (effect, pending) = f.dispatch(Op::DelegateTask(req(
        json!({"title":"Worker","objective":"Work","preset_name":"Codex"}),
    )));
    let effects = f.executor.execute_effect(effect, "delegate_task").await;
    let ExecutorEffect::WorkerLaunch {
        reply,
        launch,
        delegation_id,
        response,
        ..
    } = effects.into_iter().next().unwrap()
    else {
        panic!("worker launch")
    };
    let stamp = "2026-01-01T00:00:00Z";
    let store = f.executor.host.store_mut().as_mut().unwrap();
    store.upsert_session(&launch.task_id, req(json!({"task_session_id":"worker","label":"Worker","harness":{"kind":{"kind":"terminal_preset","preset_name":"Codex"}},"created_at":stamp,"updated_at":stamp})), stamp).unwrap();
    store
        .attach_worker_session(&delegation_id, "worker", None, stamp)
        .unwrap();
    f.executor.worker_launch_finished(
        &delegation_id,
        reply,
        response,
        Ok(super::effects::WorkerLaunchResult::Session("worker".into())),
    );
    pending.await.unwrap();
    let (first, effects) = f
        .execute(
            Op::RequestConsult(req(json!({"brief":"First","checkout":f.repo}))),
            "consult_request",
        )
        .await;
    let first = first.unwrap();
    // S2 currently supplies zero live workers. Saved sessions confer no count.
    assert_eq!(
        f.executor
            .running_worker_count(crate::plan_limits::Provider::Codex),
        0
    );
    assert_eq!(first["queued"], false);
    assert_eq!(effects.len(), 1);
    std::fs::write(f.root.join("settings.json"), serde_json::to_vec(&json!({"agent_presets":[{"name":"Renamed","command":"claude"}],"review":{"max_concurrent_reviews":1}})).unwrap()).unwrap();
    let (second, effects) = f
        .execute(
            Op::RequestConsult(req(json!({"brief":"Second","checkout":f.repo}))),
            "consult_request",
        )
        .await;
    let second = second.unwrap();
    assert_eq!(second["queued"], true);
    assert!(effects.is_empty());
    let promoted = f
        .executor
        .finish_run(
            first["delegation_id"].as_str().unwrap(),
            Err(crate::delegations::RunFailure::Failed(
                "fixture stopped".into(),
            )),
        )
        .await;
    assert!(
        matches!(promoted.as_slice(), [ExecutorEffect::Run { id, .. }] if id == second["delegation_id"].as_str().unwrap())
    );
    assert_eq!(
        f.executor
            .running_worker_count(crate::plan_limits::Provider::Codex),
        0
    );
}

#[tokio::test]
async fn executor_worker_preparation_returns_launch_after_saved_delegation() {
    for preset in ["Codex", "Claude"] {
        let mut f = Fixture::new();
        let (effect,pending)=f.dispatch(Op::DelegateTask(req(json!({"title":"Fixture worker","objective":"Change fixture","preset_name":preset,"repo":f.repo,"add_dirs":[f.repo],"issue_key":"tru-1"}))));
        let effects = f.executor.execute_effect(effect, "delegate_task").await;
        assert_eq!(effects.len(), 1, "{effects:?}");
        let ExecutorEffect::WorkerLaunch {
            reply,
            launch,
            preset_index,
            delegation_id,
            response,
            ..
        } = effects.into_iter().next().unwrap()
        else {
            panic!("worker launch")
        };
        let saved = f.saved();
        let task = saved.get(&launch.task_id).unwrap();
        assert_eq!(task.worktree.state, TaskWorktreeState::Ready);
        let delegation = saved.delegation(&delegation_id).unwrap();
        assert_eq!(delegation.kind, DelegationKind::Implement);
        assert_eq!(delegation.parent.session_uid, "caller");
        assert_eq!(delegation.status, DelegationStatus::Requested);
        assert_eq!(launch.preset_name.as_deref(), Some(preset));
        assert_eq!(preset_index, usize::from(preset == "Claude"));
        assert_eq!(response["task_id"], launch.task_id);
        // S2 owns launching; this acceptance point is before it creates a session.
        assert!(task.sessions.is_empty());
        reply.send(Ok(response));
        pending.await.unwrap();
    }
}

#[tokio::test]
async fn executor_reuses_existing_checkout_without_changing_identity() {
    let mut f = Fixture::new();
    let created = f.create().await;
    let task_id = created["task_id"].as_str().unwrap();
    let path = f
        .saved()
        .get(task_id)
        .unwrap()
        .worktree
        .path
        .clone()
        .unwrap();
    let (effect, pending) = f.dispatch(Op::DelegateTask(req(
        json!({"title":"New work","objective":"New objective","checkout":path}),
    )));
    let effects = f.executor.execute_effect(effect, "delegate_task").await;
    assert_eq!(f.saved().tasks().len(), 1);
    let ExecutorEffect::WorkerLaunch {
        reply, response, ..
    } = effects.into_iter().next().unwrap()
    else {
        panic!("worker launch")
    };
    assert_eq!(response["task_id"], task_id);
    assert_eq!(f.saved().get(task_id).unwrap().objective, "New objective");
    reply.send(Ok(response));
    pending.await.unwrap();
}

#[tokio::test]
async fn executor_adopts_existing_checkout_and_refuses_busy_reuse() {
    let mut f = Fixture::new();
    let checkout = f.repo.parent().unwrap().join("adopted");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-b",
            "task/adopted",
            checkout.to_str().unwrap(),
            "main",
        ],
    );
    let (effect, pending) = f.dispatch(Op::DelegateTask(req(
        json!({"title":"Adopted","objective":"Work here","checkout":checkout}),
    )));
    let effects = f.executor.execute_effect(effect, "delegate_task").await;
    let ExecutorEffect::WorkerLaunch {
        reply, response, ..
    } = effects.into_iter().next().unwrap()
    else {
        panic!("worker launch")
    };
    assert_eq!(f.saved().tasks().len(), 1);
    assert_eq!(f.saved().tasks()[0].worktree.path.as_ref(), Some(&checkout));
    reply.send(Ok(response));
    pending.await.unwrap();
    let before = std::fs::read(f.root.join("tasks.json")).unwrap();
    let (refused, effects) = f
        .execute(
            Op::DelegateTask(req(
                json!({"title":"Again","objective":"Cannot overlap","checkout":checkout}),
            )),
            "delegate_task",
        )
        .await;
    assert!(refused.is_err());
    assert!(effects.is_empty());
    assert_eq!(std::fs::read(f.root.join("tasks.json")).unwrap(), before);
}

#[tokio::test]
#[cfg(unix)]
async fn executor_refuses_checkout_redirect_during_adoption() {
    use std::os::unix::fs::symlink;

    let mut f = Fixture::new();
    let parent = f.repo.parent().unwrap();
    let checkout = parent.join("requested");
    let alias = parent.join("alias");
    let sibling = parent.join("sibling");
    for (branch, path) in [("requested", &checkout), ("sibling", &sibling)] {
        git(
            &f.repo,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                path.to_str().unwrap(),
                "main",
            ],
        );
    }
    symlink(&checkout, &alias).unwrap();
    // Request the stable alias, then put its original target back before the
    // authorization fence. Only the adoption lookup sees the sibling.
    let displaced = parent.join("displaced");
    let requested = checkout.clone();
    f.executor.effects.adoption_resolution_hook = Some(Box::new(move |before| {
        if before {
            std::fs::rename(&requested, &displaced).unwrap();
            symlink(&sibling, &requested).unwrap();
        } else {
            std::fs::remove_file(&requested).unwrap();
            std::fs::rename(&displaced, &requested).unwrap();
        }
    }));
    let (effect, pending) = f.dispatch(Op::DelegateTask(req(
        json!({"title":"Redirect","objective":"Work here","checkout":alias}),
    )));
    let effects = f.executor.execute_effect(effect, "delegate_task").await;
    assert!(effects.is_empty());
    assert!(pending
        .await
        .unwrap_err()
        .contains("checkout resolution changed"));
    assert!(f.saved().tasks().is_empty());
    assert!(!f.root.join("task-briefs").exists());
}

#[tokio::test]
async fn executor_revoked_or_reincarnated_caller_writes_nothing_after_async_check() {
    for worker in [false, true] {
        for reincarnated in [false, true] {
            let mut f = Fixture::new();
            let operation = if worker {
                Op::DelegateTask(req(json!({"title":"Worker","objective":"Work"})))
            } else {
                Op::RequestConsult(req(json!({"brief":"Check fixture","checkout":f.repo})))
            };
            let (effect, pending) = f.dispatch(operation);
            let callers = f.callers.clone();
            let mut execute = Box::pin(f.executor.execute_effect(
                effect,
                if worker {
                    "delegate_task"
                } else {
                    "consult_request"
                },
            ));
            assert!(matches!(
                futures_util::poll!(&mut execute),
                std::task::Poll::Pending
            ));
            if reincarnated {
                callers.0.lock().unwrap()[0].workspace_uid += 1;
            } else {
                callers.0.lock().unwrap().clear();
            }
            assert!(execute.await.is_empty());
            let error = pending.await.unwrap_err();
            assert!(error.contains("changed"), "{error}");
            assert!(f.saved().tasks().is_empty());
            assert!(f.saved().delegations().is_empty());
            assert!(!f.root.join("tasks.json").exists());
        }
    }
}

#[tokio::test]
async fn executor_review_consult_admission_progress_and_completion() {
    for review in [false, true] {
        let mut f = Fixture::new();
        let op = if review {
            Op::RequestReview(req(json!({"target":"uncommitted","checkout":f.repo})))
        } else {
            Op::RequestConsult(req(json!({"brief":"Inspect fixture","checkout":f.repo})))
        };
        let (value, effects) = f
            .execute(
                op,
                if review {
                    "review_request"
                } else {
                    "consult_request"
                },
            )
            .await;
        let value = value.unwrap();
        let id = value["delegation_id"].as_str().unwrap();
        assert_eq!(value["queued"], false);
        assert_eq!(effects.len(), 1, "{effects:?}");
        let ExecutorEffect::Run {
            id: run_id,
            run,
            environment,
        } = effects.into_iter().next().unwrap()
        else {
            panic!("headless run")
        };
        assert_eq!(run_id, id);
        assert_eq!(run.cwd, f.repo);
        assert!(environment.stop.is_some());
        assert!(environment.child_env.is_some());
        f.executor.run_progress(
            id,
            crate::codex_runner::CodexRunEvent::Started {
                thread_id: "thread".into(),
            },
        );
        assert_eq!(
            f.saved().delegation(id).unwrap().status,
            DelegationStatus::Running
        );
        let outcome = crate::codex_runner::CodexRunOutcome {
            thread_id: "thread".into(),
            final_text: "Finished".into(),
            result: if review {
                DelegationResult {
                    findings: Some(ReviewFindings {
                        verdict: ReviewVerdict::Correct,
                        summary: "Checked".into(),
                        findings: vec![],
                        reviewer: Reviewer {
                            harness: "Codex".into(),
                            model: None,
                            conversation_id: Some("thread".into()),
                        },
                        structured: true,
                    }),
                    ..Default::default()
                }
            } else {
                DelegationResult {
                    handoff: Some(TaskHandoff {
                        summary: "Finished".into(),
                        decisions: vec![],
                        next_steps: vec![],
                        blockers: vec![],
                        updated_at: "2026-01-01T00:00:00Z".into(),
                        updated_by_session_id: None,
                    }),
                    ..Default::default()
                }
            },
            findings_source: None,
            rollout_note: None,
            usage: None,
            skipped_lines: 0,
        };
        assert!(f
            .executor
            .finish_run(id, Ok(Box::new(outcome)))
            .await
            .is_empty());
        let saved = f.saved();
        let d = saved.delegation(id).unwrap();
        assert_eq!(d.status, DelegationStatus::Completed);
        assert!(d.result.is_some());
        assert!(!d.delivered);
    }
}

#[tokio::test]
async fn executor_queued_run_rechecks_revocation_before_start() {
    let mut f = Fixture::new();
    let (first, _) = f
        .execute(
            Op::RequestConsult(req(json!({"brief":"First","checkout":f.repo}))),
            "consult_request",
        )
        .await;
    let first = first.unwrap();
    let (second, effects) = f
        .execute(
            Op::RequestConsult(req(json!({"brief":"Second","checkout":f.repo}))),
            "consult_request",
        )
        .await;
    let second = second.unwrap();
    assert_eq!(second["queued"], true);
    assert!(effects.is_empty());
    f.callers.0.lock().unwrap().clear();
    f.executor
        .finish_run(
            first["delegation_id"].as_str().unwrap(),
            Err(crate::delegations::RunFailure::Failed(
                "fixture stopped".into(),
            )),
        )
        .await;
    assert!(matches!(
        f.saved()
            .delegation(second["delegation_id"].as_str().unwrap())
            .unwrap()
            .status,
        DelegationStatus::Failed { .. }
    ));
}

#[tokio::test]
async fn executor_handoff_and_turn_end_tasks_json_matches_shell_store_path() {
    let mut f = Fixture::new();
    let created = f.create().await;
    let id = created["task_id"].as_str().unwrap().to_string();
    f.bind_chat(&id, "session");
    let session = req(
        json!({"task_session_id":"session","label":"Fixture session","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}),
    );
    f.executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .upsert_session(&id, session, "2026-01-01T00:00:00Z")
        .unwrap();
    let mirror = f.root.join("expected.json");
    std::fs::copy(f.root.join("tasks.json"), &mirror).unwrap();
    let mut expected = TaskStore::load(&mirror).unwrap();
    let (value,_)=f.execute(Op::UpdateHandoff(req(json!({"task_id":id,"summary":"Progress saved","decisions":["Keep scope"],"next_steps":["Finish"],"blockers":[],"status":"progress","session_id":"session"}))),"task_update_handoff").await;
    value.unwrap();
    let actual = f.saved().get(&id).unwrap().clone();
    let timestamp = actual.handoff.as_ref().unwrap().updated_at.clone();
    // The shell records precisely the reducer's handoff and hosted session.
    crate::delegations::record_handoff(
        &mut expected,
        &id,
        actual.handoff.clone().unwrap(),
        HandoffStatus::Progress,
        Some("session"),
        &timestamp,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(f.root.join("tasks.json")).unwrap())
            .unwrap(),
        serde_json::from_slice::<Value>(&std::fs::read(&mirror).unwrap()).unwrap()
    );
    let (value, _) = f
        .execute(
            Op::SessionEvent(req(
                json!({"task_id":id,"session_id":"session","event_type":"agent-turn-complete"}),
            )),
            "notify",
        )
        .await;
    assert_eq!(value.unwrap()["waiting_for_input"], true);
    assert_eq!(
        f.saved().get(&id).unwrap().lifecycle,
        TaskLifecycle::WaitingForInput
    );
}

#[tokio::test]
async fn executor_merge_plan_validates_and_uses_callers_conversation() {
    let mut f = Fixture::new();
    let (value, _) = f
        .execute(
            Op::MergePlanSet(req(json!({"entries":[]}))),
            "merge_plan_set",
        )
        .await;
    let value = value.unwrap();
    assert_eq!(value["root_chat_id"], "conversation");
    let (read, _) = f.execute(Op::MergePlanGet, "merge_plan_get").await;
    let mut expected = value;
    expected.as_object_mut().unwrap().remove("kept_holds");
    assert_eq!(read.unwrap(), expected);
    f.callers.0.lock().unwrap()[0].tab.chat_session_id = None;
    let (value, _) = f.execute(Op::MergePlanGet, "merge_plan_get").await;
    assert!(value.unwrap_err().contains("no conversation id yet"));
}

#[tokio::test]
async fn executor_launch_completion_distinguishes_queued_and_failed() {
    for fail in [false, true] {
        let mut f = Fixture::new();
        let (effect, pending) = f.dispatch(Op::DelegateTask(req(
            json!({"title":"Worker","objective":"Work"}),
        )));
        let effects = f.executor.execute_effect(effect, "delegate_task").await;
        let ExecutorEffect::WorkerLaunch {
            reply,
            delegation_id,
            response,
            ..
        } = effects.into_iter().next().unwrap()
        else {
            panic!("launch")
        };
        let result = if fail {
            Err("fixture spawn failed".into())
        } else {
            Ok(super::effects::WorkerLaunchResult::Queued(2))
        };
        f.executor
            .worker_launch_finished(&delegation_id, reply, response, result);
        if fail {
            assert!(pending.await.unwrap_err().contains("fixture spawn failed"));
            assert!(matches!(
                f.saved().delegation(&delegation_id).unwrap().status,
                DelegationStatus::Failed { .. }
            ));
        } else {
            let response = pending.await.unwrap();
            assert_eq!(response["queued"], true);
            assert_eq!(response["queue_position"], 2);
            assert_eq!(response["task_session_id"], Value::Null);
            assert_eq!(
                f.saved().delegation(&delegation_id).unwrap().status,
                DelegationStatus::Requested
            );
        }
    }
}

#[tokio::test]
async fn executor_worker_report_requires_hosted_session_and_matches_shell_tasks_json() {
    let mut f = Fixture::new();
    let (effect, pending) = f.dispatch(Op::DelegateTask(req(
        json!({"title":"Worker","objective":"Work"}),
    )));
    let effects = f.executor.execute_effect(effect, "delegate_task").await;
    let ExecutorEffect::WorkerLaunch {
        reply,
        launch,
        delegation_id,
        response,
        ..
    } = effects.into_iter().next().unwrap()
    else {
        panic!("launch")
    };
    let id = launch.task_id;
    let timestamp = chrono::Utc::now().to_rfc3339();
    let store = f.executor.host.store_mut().as_mut().unwrap();
    store.upsert_session(&id,req(json!({"task_session_id":"worker","label":"Fixture","created_at":timestamp,"updated_at":timestamp})),&timestamp).unwrap();
    store
        .record_lifecycle_signal(&id, TaskLifecycle::Running, None, &timestamp)
        .unwrap();
    store
        .attach_worker_session(&delegation_id, "worker", None, &timestamp)
        .unwrap();
    f.executor.worker_launch_finished(
        &delegation_id,
        reply,
        response,
        Ok(super::effects::WorkerLaunchResult::Session("worker".into())),
    );
    assert_eq!(pending.await.unwrap()["task_session_id"], "worker");
    let before = std::fs::read(f.root.join("tasks.json")).unwrap();
    // Persisted session IDs confer no authority on the unbound parent.
    let (result,_)=f.execute(Op::UpdateHandoff(req(json!({"task_id":id,"summary":"Unauthorized","status":"done","session_id":"worker"}))),"task_update_handoff").await;
    assert!(result.is_err());
    assert_eq!(std::fs::read(f.root.join("tasks.json")).unwrap(), before);
    f.bind_chat(&id, "worker");
    for status in [HandoffStatus::Blocked, HandoffStatus::Done] {
        let mirror = f.root.join("expected-worker.json");
        std::fs::copy(f.root.join("tasks.json"), &mirror).unwrap();
        let mut expected = TaskStore::load(&mirror).unwrap();
        let (result,effects)=f.execute(Op::UpdateHandoff(req(json!({"task_id":id,"summary":"Worker report","status":status.label(),"session_id":"worker","decisions":["Scoped"],"next_steps":[],"blockers":[]}))),"task_update_handoff").await;
        let result = result.unwrap();
        assert_eq!(result["delegation_id"], delegation_id);
        assert!(
            matches!(effects.as_slice(),[ExecutorEffect::WorkerHandoff {session_id,status:s}] if session_id=="worker" && s==&status)
        );
        let task = f.saved().get(&id).unwrap().clone();
        let stamp = task.handoff.as_ref().unwrap().updated_at.clone();
        let handoff = TaskHandoff {
            summary: "Worker report".into(),
            decisions: vec!["Scoped".into()],
            next_steps: vec![],
            blockers: vec![],
            updated_by_session_id: Some("worker".into()),
            updated_at: stamp.clone(),
        };
        crate::delegations::record_handoff(
            &mut expected,
            &id,
            handoff,
            status,
            Some("worker"),
            &stamp,
        )
        .unwrap();
        expected
            .record_lifecycle_signal(
                &id,
                if status == HandoffStatus::Done {
                    TaskLifecycle::Completed
                } else {
                    TaskLifecycle::WaitingForInput
                },
                None,
                &task.updated_at,
            )
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(f.root.join("tasks.json")).unwrap())
                .unwrap(),
            serde_json::from_slice::<Value>(&std::fs::read(&mirror).unwrap()).unwrap()
        );
        assert_eq!(
            f.saved().delegation(&delegation_id).unwrap().status,
            if status == HandoffStatus::Done {
                DelegationStatus::Completed
            } else {
                DelegationStatus::Blocked
            }
        );
    }
}

#[tokio::test]
async fn executor_rejects_remote_and_outside_fixture_without_writes() {
    for remote in [false, true] {
        let mut f = Fixture::new();
        if remote {
            f.callers.0.lock().unwrap()[0].tab.remote = true;
        }
        let request = if remote {
            json!({"title":"Worker","objective":"Work"})
        } else {
            json!({"title":"Worker","objective":"Work","add_dirs":[f.root]})
        };
        let pending = f
            .executor
            .host
            .command_sender()
            .enqueue(Op::DelegateTask(req(request)), Some("caller".into()))
            .unwrap();
        let caller = f.callers.caller("caller").unwrap();
        let effect = f.executor.host.dispatch_with_caller(
            f.receiver.lock().unwrap().try_recv().unwrap(),
            None,
            Some(&caller.tab.cwd),
        );
        let effects = if let Some(effect) = effect {
            f.executor.execute_effect(effect, "delegate_task").await
        } else {
            Vec::new()
        };
        let result = pending.await;
        assert!(result.is_err());
        assert!(effects.is_empty());
        assert!(f.saved().tasks().is_empty());
        assert!(f.saved().delegations().is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn executor_headless_effect_runs_fake_codex_and_saves_result() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    let (result, effects) = f
        .execute(
            Op::RequestConsult(req(json!({"brief":"Inspect fixture","checkout":f.repo}))),
            "consult_request",
        )
        .await;
    let id = result.unwrap()["delegation_id"]
        .as_str()
        .unwrap()
        .to_string();
    let ExecutorEffect::Run {
        run,
        mut environment,
        ..
    } = effects.into_iter().next().unwrap()
    else {
        panic!("run")
    };
    let bin = f.root.join("fake-bin");
    std::fs::create_dir(&bin).unwrap();
    let program = bin.join("codex");
    std::fs::write(&program,concat!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' ","'{\"type\":\"thread.started\",\"thread_id\":\"fake-thread\"}' ","'{\"type\":\"turn.started\"}' ","'{\"type\":\"item.completed\",\"item\":{\"id\":\"message\",\"type\":\"agent_message\",\"text\":\"Fixture inspected.\"}}' ","'{\"type\":\"turn.completed\"}'\n")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    environment.search_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&environment.search_path)),
    )
    .unwrap();
    let (progress, mut events) = tokio::sync::mpsc::unbounded_channel();
    let result = Executor::<Terminals, Sink>::run_codex(run, environment, progress).await;
    while let Some(event) = events.recv().await {
        f.executor.run_progress(&id, event);
    }
    f.executor.finish_run(&id, result).await;
    let store = f.saved();
    let delegation = store.delegation(&id).unwrap();
    assert_eq!(delegation.status, DelegationStatus::Completed);
    assert_eq!(
        delegation
            .result
            .as_ref()
            .unwrap()
            .handoff
            .as_ref()
            .unwrap()
            .summary,
        "Fixture inspected."
    );
}

#[cfg(unix)]
#[tokio::test]
async fn executor_preview_store_symlink_swap_is_refused() {
    let mut f = Fixture::new();
    f.create().await;
    let outside = f.root.parent().unwrap().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let moved = f.root.parent().unwrap().join("moved-state");
    std::fs::rename(&f.root, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &f.root).unwrap();
    let error = f.executor.writable_store().map(drop).unwrap_err();
    assert!(error.contains("task store"), "{error}");
    assert!(!outside.join("tasks.json").exists());
}

#[tokio::test]
async fn executor_merge_plan_get_overlays_agent_live_prs_and_discovered_prs() {
    let mut f = Fixture::new();
    let workspace_catalog: Arc<crate::workspace_config::WorkspacesFile> = Arc::new(
        serde_json::from_value(json!({"active_workspace": 0, "workspaces": [{
            "name": "Example", "dir": f.repo, "abbrev": "E", "color": "blue",
            "tabs": [], "chats": ["conversation"]
        }]}))
        .unwrap(),
    );
    let live = Arc::new(
        crate::work::pr_watch::LivePrs::new(
            f.root.clone(),
            f.root.join("tasks.json"),
            Arc::new(f.executor.host.services().clone()),
            None,
            Arc::new(|| Ok(Box::new(crate::work::pr_watch::tests::FakeGh))),
        )
        .with_catalog_source(move || Ok(workspace_catalog.clone())),
    );
    live.note_live_prs(
        "conversation",
        &[crate::merge_plan::PrRef {
            repo: "owner/repo".into(),
            number: 53,
            url: "https://github.com/owner/repo/pull/53".into(),
            extra: Default::default(),
        }],
    )
    .unwrap();
    f.executor.effects.prs = Some(live.clone());
    f.execute(
        Op::MergePlanSet(req(
            json!({"entries":[{"repo":"owner/repo","number":53,"step":1}]}),
        )),
        "merge_plan_set",
    )
    .await
    .0
    .unwrap();
    // A failed file save leaves newer fetched state only in the watcher.
    // Reading the saved file alone must fail this overlay regression test.
    std::fs::create_dir(crate::prs::WatchFile::path_in(&f.root)).unwrap();
    live.refresh().unwrap_err();
    let value = f
        .execute(Op::MergePlanGet, "merge_plan_get")
        .await
        .0
        .unwrap();
    assert_eq!(value["entries"][0]["live"]["title"], "Example");
    assert_eq!(value["entries"][0]["live"]["conflicting"], true);
    assert_eq!(value["root_chat_id"], "conversation");
}

#[tokio::test]
async fn task_create_preserves_the_caller_guard_through_repository_resolution() {
    struct Guarded(Arc<LiveCallers>);
    impl CallerFacts for Guarded {
        fn caller(&self, uid: &str) -> Result<Caller, String> {
            self.0.caller(uid)
        }
        fn task_caller_guard(&self, caller: Option<&str>) -> Result<Option<Caller>, String> {
            caller.map(|uid| self.0.caller(uid)).transpose()
        }
        fn task_workspace_uid(
            &self,
            _: Option<&str>,
            _: &str,
            _: &Path,
        ) -> Result<Option<String>, String> {
            Ok(Some("fixture-workspace".into()))
        }
        fn chat_sessions(&self) -> Vec<session::State> {
            self.0.chat_sessions()
        }
    }

    let mut fixture = Fixture::new();
    fixture.executor.callers = Arc::new(Guarded(fixture.callers.clone()));
    let (effect, reply) = fixture.dispatch(Op::Create(req(json!({
        "title":"Task","objective":"Work","repository_path":fixture.repo
    }))));
    let mut execute = Box::pin(fixture.executor.execute_effect(effect, "task_create"));
    assert!(futures_util::poll!(&mut execute).is_pending());
    fixture.callers.0.lock().unwrap()[0].workspace_uid += 1;
    assert!(execute.await.is_empty());
    assert!(reply.await.unwrap_err().contains("changed"));
    assert!(fixture.saved().tasks().is_empty());
}
