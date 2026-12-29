use super::*;
use crate::{
    delegation_state::Caller,
    preview::{service::ServiceContext, Preview, ProtectedRoots},
    task_commands::runtime::command_channel,
    tasks::{
        Delegation, DelegationChild, DelegationKind, DelegationParent, NewDelegation, TaskHandoff,
        TaskStore,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Mutex,
};

const PARENT_UID: &str = "c85f4a93-080f-4654-a10f-aa1c6efe3784";
const OTHER_UID: &str = "5fbdc4a4-8fbf-446b-8f1f-3f26012f6232";

struct Terminals;
impl WorkerTerminals for Terminals {
    fn spawn(&self, _: TerminalCommand, _: String) -> ExecFuture<'_, WorkerId> {
        panic!("delivery must not launch workers")
    }
    fn screen_text(&self, _: &str) -> Result<String, String> {
        panic!("delivery must not read terminals")
    }
    fn state(&self, _: &str) -> Result<WorkerState, String> {
        panic!("delivery must not inspect workers")
    }
    fn child_identity(&self, _: &str) -> Result<Option<LaunchIdentity>, String> {
        panic!("delivery must not inspect processes")
    }
    fn paste<'a>(&'a self, _: &'a str, _: &'a str) -> ExecFuture<'a, ()> {
        panic!("delivery must not write terminals")
    }
    fn terminate<'a>(
        &'a self,
        _: &'a str,
        _: &'a LaunchIdentity,
        _: Duration,
    ) -> ExecFuture<'a, ()> {
        panic!("delivery must not stop workers")
    }
    fn take_exit_events(&self) -> Result<tokio::sync::mpsc::UnboundedReceiver<WorkerExit>, String> {
        panic!("delivery must not own workers")
    }
}
struct Callers;
impl CallerFacts for Callers {
    fn caller(&self, _: &str) -> Result<Caller, String> {
        panic!("delivery authority belongs to the sink")
    }
    fn chat_sessions(&self) -> Vec<session::State> {
        panic!("delivery must not use frontend tab ids")
    }
}

#[derive(Default)]
struct SinkState {
    chats: HashMap<String, DeliveryChatState>,
    attempts: Vec<DeliveryRequest>,
    answers: VecDeque<Result<DeliveryStatus, String>>,
    receipt_error: bool,
    block_store: Option<PathBuf>,
    chat_reads: usize,
    close_after_reads: Option<usize>,
}
struct Sink {
    state: Mutex<SinkState>,
    receipts: PathBuf,
}
impl Sink {
    fn new(dir: &Path) -> Self {
        Self {
            state: Mutex::new(SinkState::default()),
            receipts: dir.join("receipts.json"),
        }
    }
    fn chat(&self, uid: &str, busy: Option<bool>) {
        let mut state = self.state.lock().unwrap();
        match busy {
            Some(busy) => {
                state.chats.insert(uid.into(), DeliveryChatState { busy });
            }
            None => {
                state.chats.remove(uid);
            }
        }
    }
    fn answer(&self, answer: Result<DeliveryStatus, String>) {
        self.state.lock().unwrap().answers.push_back(answer);
    }
    fn attempts(&self) -> Vec<DeliveryRequest> {
        self.state.lock().unwrap().attempts.clone()
    }
    fn saved(&self) -> HashMap<String, String> {
        if self.receipts.exists() {
            serde_json::from_slice(&std::fs::read(&self.receipts).unwrap()).unwrap()
        } else {
            HashMap::new()
        }
    }
}
impl DeliverySink for Sink {
    fn chat_state(&self, uid: &str) -> Result<Option<DeliveryChatState>, String> {
        let mut state = self.state.lock().unwrap();
        state.chat_reads += 1;
        if state
            .close_after_reads
            .is_some_and(|limit| state.chat_reads > limit)
        {
            return Ok(None);
        }
        Ok(state.chats.get(uid).copied())
    }
    fn receipt(&self, id: &str) -> Result<Option<DeliveryStatus>, String> {
        if self.state.lock().unwrap().receipt_error {
            return Err("receipt link lost".into());
        }
        Ok(self.saved().get(id).map(|status| {
            if status == "delivered" {
                DeliveryStatus::Delivered
            } else {
                DeliveryStatus::Failed {
                    detail: status.clone(),
                }
            }
        }))
    }
    fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        Box::pin(async move {
            let old = self.receipt(&request.id)?;
            let mut state = self.state.lock().unwrap();
            state.attempts.push(request.clone());
            if let Some(old) = old {
                return Ok(old);
            }
            let answer = state
                .answers
                .pop_front()
                .unwrap_or(Ok(DeliveryStatus::Delivered));
            if let Ok(status @ (DeliveryStatus::Delivered | DeliveryStatus::Failed { .. })) =
                &answer
            {
                let mut receipts = self.saved();
                receipts.insert(
                    request.id.clone(),
                    match status {
                        DeliveryStatus::Delivered => "delivered".into(),
                        DeliveryStatus::Failed { detail } => detail.clone(),
                        _ => unreachable!(),
                    },
                );
                std::fs::write(&self.receipts, serde_json::to_vec(&receipts).unwrap()).unwrap();
            }
            if let Some(path) = state.block_store.take() {
                std::fs::rename(&path, path.with_extension("saved")).unwrap();
                std::fs::create_dir(path).unwrap();
            }
            answer
        })
    }
}

type TestExecutor = Executor<Terminals, Sink>;

fn host(dir: &Path) -> TaskHost {
    let (sender, _receiver) = command_channel();
    TaskHost::new(
        Some(TaskStore::load(dir.join("tasks.json")).unwrap()),
        ServiceContext::production(dir, "delivery-test").unwrap(),
        sender,
        dir,
        dir,
    )
}
fn executor(dir: &Path) -> TestExecutor {
    let executor = Executor::new(
        host(dir),
        Terminals,
        Sink::new(dir),
        Arc::new(Callers),
        dir,
        dir.join("worktrees"),
    );
    executor.sink.chat(PARENT_UID, Some(false));
    executor
}
fn request(executor: &mut TestExecutor, id: &str, uid: &str) {
    let cwd = executor.host.services().state_root().to_path_buf();
    let store = executor.host.store_mut().as_mut().unwrap();
    if store.get("worker-task").is_none() {
        store
            .insert(crate::delegation_test_support::test_task(
                "worker-task",
                &cwd,
            ))
            .unwrap();
    }
    let mut delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: uid.into(),
                chat_session_id: Some("provider-chat".into()),
                workspace: "fixture".into(),
                cwd,
            },
            child: DelegationChild::TaskSession {
                task_id: "worker-task".into(),
                task_session_id: Some(format!("worker-{id}")),
                conversation: None,
                preset_name: None,
                model: None,
                role: None,
            },
            brief: format!("Inspect {id}"),
            target: None,
            previous: None,
            options: Default::default(),
        },
        "2026-11-20T12:00:00Z",
    );
    delegation.delegation_id = id.into();
    store.insert_delegation(delegation).unwrap();
}
fn result(executor: &mut TestExecutor, id: &str, uid: &str) {
    request(executor, id, uid);
    executor
        .host
        .store_mut()
        .as_mut()
        .unwrap()
        .complete_delegation(
            id,
            crate::delegations::worker_result(TaskHandoff {
                summary: format!("Result of {id}"),
                decisions: vec![],
                next_steps: vec![],
                blockers: vec![],
                updated_at: "2026-11-20T12:02:00Z".into(),
                updated_by_session_id: None,
            }),
            "2026-11-20T12:02:00Z",
        )
        .unwrap();
}
fn delivered(executor: &TestExecutor, id: &str) -> bool {
    executor
        .host
        .store()
        .as_ref()
        .unwrap()
        .delegation(id)
        .unwrap()
        .is_delivered()
}

#[tokio::test]
async fn boot_recovery_delivery_preserves_reports_and_skips_unreported_workers() {
    use crate::tasks::{
        DelegationStatus, TaskLifecycle, TaskSessionRecord, WorkerExitDisposition,
        WorkerRecoveryEvidence, WorkerRecoveryReason, WorkerSessionFacts,
    };

    const OLD: &str = "2026-11-20T12:00:00Z";
    const BOOT: &str = "2026-12-01T00:00:00Z";
    const NOW: &str = "2026-12-02T00:00:00Z";
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    let mut task = crate::delegation_test_support::test_task("worker-task", dir.path());
    task.lifecycle = TaskLifecycle::Ready;
    e.host.store_mut().as_mut().unwrap().insert(task).unwrap();
    e.sink.chat(OTHER_UID, Some(false));
    request(&mut e, "quiet", OTHER_UID);
    request(&mut e, "normal", PARENT_UID);
    result(&mut e, "pending-report", PARENT_UID);
    result(&mut e, "delivered-report", PARENT_UID);

    let store = e.host.store_mut().as_mut().unwrap();
    store
        .mark_delegation_delivered("delivered-report", OLD)
        .unwrap();
    let mut task = store.get("worker-task").unwrap().clone();
    for id in ["quiet", "normal", "pending-report", "delivered-report"] {
        task.sessions.push(TaskSessionRecord {
            task_session_id: format!("worker-{id}"),
            label: id.into(),
            harness: None,
            conversation: None,
            objective_delivery: Default::default(),
            launch_identity: None,
            worker: Some(Box::new(WorkerSessionFacts {
                guarded: true,
                ..Default::default()
            })),
            created_at: OLD.into(),
            updated_at: OLD.into(),
            extra: Default::default(),
        });
    }
    store.replace(task).unwrap();
    store
        .record_lifecycle_signal("worker-task", TaskLifecycle::Stopped, None, OLD)
        .unwrap();
    let observations: Vec<_> = store
        .worker_recovery_targets()
        .into_iter()
        .map(|target| {
            (
                target,
                WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::MissingIdentity),
            )
        })
        .collect();
    assert_eq!(observations.len(), 4);
    store
        .reconcile_worker_recovery(&observations, OLD, false, None, || Ok(()))
        .unwrap();
    let (normal, boot): (Vec<_>, Vec<_>) = observations
        .into_iter()
        .partition(|(target, _)| target.delegation_id.as_deref() == Some("normal"));
    let existing = ["pending-report", "delivered-report"].map(|id| {
        let mut row = store.delegation(id).unwrap().clone();
        assert!(row.worker_recovery_required);
        row.worker_recovery_required = false;
        row
    });
    let quiet_before = store.delegation("quiet").unwrap().clone();
    assert!(quiet_before.worker_recovery_required);
    assert_eq!(
        store
            .reconcile_worker_recovery(&boot, NOW, true, Some(BOOT.parse().unwrap()), || Ok(()))
            .unwrap(),
        3
    );
    let quiet = store.delegation("quiet").unwrap();
    assert_eq!(quiet.status, DelegationStatus::Interrupted);
    assert!(!quiet.worker_recovery_required);
    assert_eq!(quiet.updated_at, quiet_before.updated_at);
    assert!(quiet.result.is_none());
    assert!(!quiet.has_result());
    assert!(store.pending_agent_deliveries().is_empty());
    for row in existing {
        assert_eq!(store.delegation(&row.delegation_id), Some(&row));
    }

    e.deliver_results(true).await.unwrap();
    assert!(delivered(&e, "pending-report"));
    assert!(!delivered(&e, "quiet"));
    let attempts = e.sink.attempts();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].session_uid, PARENT_UID);
    assert!(attempts[0].prompt.contains("Result of pending-report"));
    assert!(!attempts[0].prompt.contains("delivered-report"));
    assert!(!attempts[0].prompt.contains("quiet"));

    let [(target, _)] = normal.as_slice() else {
        panic!("missing normal recovery target")
    };
    let store = e.host.store_mut().as_mut().unwrap();
    store
        .reconcile_worker_recovery(
            &[(
                target.clone(),
                WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted),
            )],
            NOW,
            false,
            None,
            || Ok(()),
        )
        .unwrap();
    let normal = store.delegation("normal").unwrap();
    assert_eq!(normal.status, DelegationStatus::Interrupted);
    assert!(normal.has_result());
    assert_eq!(normal.updated_at, NOW);
    e.deliver_results(true).await.unwrap();
    assert!(delivered(&e, "normal"));
    assert!(!delivered(&e, "quiet"));
    let attempts = e.sink.attempts();
    assert_eq!(attempts.len(), 2);
    assert!(attempts[1]
        .prompt
        .contains("Agent restarted while this worker was active"));
}

#[tokio::test]
async fn busy_chat_holds_and_turn_end_flushes_new_and_held_results() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "first", PARENT_UID);
    e.sink.chat(PARENT_UID, Some(true));
    e.deliver_results(true).await.unwrap();
    assert!(e.delivery_held(PARENT_UID, "first"));
    assert!(e.sink.attempts().is_empty());
    result(&mut e, "second", PARENT_UID);
    e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    assert!(
        e.sink.attempts().is_empty(),
        "turn-end does not override busy"
    );
    e.sink.chat(PARENT_UID, Some(false));
    e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    assert!(delivered(&e, "first") && delivered(&e, "second"));
    assert_eq!(e.sink.attempts().len(), 1);
    assert!(!e.delivery_held(PARENT_UID, "first"));
}

#[tokio::test]
async fn unavailable_chat_holds_without_failing_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.chat(PARENT_UID, None);
    for _ in 0..3 {
        e.deliver_results(true).await.unwrap();
    }
    assert!(e.sink.attempts().is_empty());
    assert!(!delivered(&e, "result"));
    assert_eq!(e.delivery.waiting_counts.get(PARENT_UID), Some(&1));
    e.sink.chat(PARENT_UID, Some(false));
    e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    assert!(delivered(&e, "result"));
}

#[tokio::test]
async fn closed_chat_keeps_reducer_held_results_until_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.chat(PARENT_UID, Some(true));
    e.deliver_results(true).await.unwrap();
    e.sink.chat(PARENT_UID, None);
    e.deliver_results(true).await.unwrap();
    assert!(e.delivery_held(PARENT_UID, "result"));
    assert!(!delivered(&e, "result"));
    e.sink.chat(PARENT_UID, Some(false));
    e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    assert!(delivered(&e, "result"));
}

#[tokio::test]
async fn held_and_unknown_outcomes_reuse_uuid_and_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.answer(Ok(DeliveryStatus::Held));
    e.deliver_results(true).await.unwrap();
    let reserved = e.host.pending_agent_deliveries();
    assert_eq!(reserved.len(), 1);
    assert!(uuid::Uuid::parse_str(&reserved[0].id).is_ok());
    e.sink.answer(Err("link lost after submit".into()));
    assert!(e
        .deliver_results(true)
        .await
        .unwrap_err()
        .contains("link lost after submit"));
    assert_eq!(e.host.pending_agent_deliveries(), reserved);
    e.chat_turn_ended(PARENT_UID, false).await.unwrap();
    let attempts = e.sink.attempts();
    assert_eq!(attempts.len(), 3);
    assert!(attempts.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(attempts[0].session_uid, PARENT_UID);
    assert!(delivered(&e, "result"));
}

#[tokio::test]
async fn pending_delivery_waits_while_busy_or_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.answer(Ok(DeliveryStatus::Held));
    e.deliver_results(true).await.unwrap();
    let reserved = e.host.pending_agent_deliveries();
    for busy in [Some(true), None] {
        e.sink.chat(PARENT_UID, busy);
        e.deliver_results(true).await.unwrap();
        e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    }
    assert_eq!(e.sink.attempts().len(), 1);
    assert_eq!(e.host.pending_agent_deliveries(), reserved);
    e.sink.chat(PARENT_UID, Some(false));
    e.deliver_results(true).await.unwrap();
    assert_eq!(e.sink.attempts()[0], e.sink.attempts()[1]);
}

#[tokio::test]
async fn app_closing_between_selection_and_send_holds_the_durable_uuid() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.state.lock().unwrap().close_after_reads = Some(2);
    e.deliver_results(true).await.unwrap();
    assert!(e.sink.attempts().is_empty());
    let reserved = e.host.pending_agent_deliveries();
    assert_eq!(reserved.len(), 1);
    assert!(!delivered(&e, "result"));
    e.sink.state.lock().unwrap().close_after_reads = None;
    e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    assert_eq!(e.sink.attempts()[0].id, reserved[0].id);
    assert!(delivered(&e, "result"));
}

#[tokio::test]
async fn durable_receipt_after_restart_prevents_a_second_submission() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    let path = dir.path().join("tasks.json");
    e.sink.state.lock().unwrap().block_store = Some(path.clone());
    assert!(e
        .deliver_results(true)
        .await
        .unwrap_err()
        .contains("save delivery receipt"));
    assert_eq!(e.sink.attempts().len(), 1);
    let id = e.sink.attempts()[0].id.clone();
    drop(e);
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(path.with_extension("saved"), &path).unwrap();
    let mut e = executor(dir.path());
    e.sink.chat(PARENT_UID, None);
    assert_eq!(
        e.sink.receipt(&id).unwrap(),
        Some(DeliveryStatus::Delivered)
    );
    e.deliver_results(true).await.unwrap();
    assert!(e.sink.attempts().is_empty());
    assert!(e.host.pending_agent_deliveries().is_empty());
    assert!(delivered(&e, "result"));
    let reloaded = TaskStore::load(path).unwrap();
    assert!(reloaded.delegation("result").unwrap().is_delivered());
}

#[tokio::test]
async fn restart_without_receipt_replays_exact_outbox_request() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.answer(Ok(DeliveryStatus::Held));
    e.deliver_results(true).await.unwrap();
    let request = e.sink.attempts()[0].clone();
    drop(e);
    let mut e = executor(dir.path());
    e.deliver_results(false).await.unwrap();
    assert_eq!(e.sink.attempts(), [request]);
    assert!(delivered(&e, "result"));
}

#[tokio::test]
async fn failed_is_rejected_like_shell_and_next_tick_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.answer(Ok(DeliveryStatus::Failed {
        detail: "chat rejected result".into(),
    }));
    e.deliver_results(true).await.unwrap();
    assert!(!delivered(&e, "result"));
    assert!(e.host.pending_agent_deliveries().is_empty());
    e.deliver_results(true).await.unwrap();
    assert!(delivered(&e, "result"));
    let attempts = e.sink.attempts();
    assert_ne!(
        attempts[0].id, attempts[1].id,
        "terminal rejection guarantees no submission"
    );
    assert_eq!(attempts[0].prompt, attempts[1].prompt);
}

#[tokio::test]
async fn receipt_lookup_error_preserves_reservation_and_never_sends() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.state.lock().unwrap().receipt_error = true;
    assert!(e
        .deliver_results(true)
        .await
        .unwrap_err()
        .contains("receipt link lost"));
    assert!(e.sink.attempts().is_empty());
    let reserved = e.host.pending_agent_deliveries();
    e.sink.state.lock().unwrap().receipt_error = false;
    e.deliver_results(true).await.unwrap();
    assert_eq!(e.sink.attempts()[0].id, reserved[0].id);
}

#[tokio::test]
async fn reservation_save_failure_never_calls_sink_and_releases_reducer() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    let path = dir.path().join("tasks.json");
    std::fs::rename(&path, path.with_extension("saved")).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(e
        .deliver_results(true)
        .await
        .unwrap_err()
        .contains("reserve delivery before send"));
    assert!(e.sink.attempts().is_empty());
    assert!(e.host.pending_agent_deliveries().is_empty());
    assert!(e.delivery.handles.values().all(|handle| e
        .host
        .delegations()
        .submitting(*handle)
        .is_none()));
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(path.with_extension("saved"), path).unwrap();
    e.deliver_results(true).await.unwrap();
    assert!(delivered(&e, "result"));
}

#[tokio::test]
async fn automatic_off_manual_busy_send_flushes_once_and_rejects_other_uid() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    e.sink.chat(OTHER_UID, Some(false));
    e.deliver_results(false).await.unwrap();
    assert!(e.sink.attempts().is_empty());
    assert!(e
        .send_delegation(OTHER_UID, "result", &[])
        .await
        .unwrap_err()
        .contains("belongs to another tab"));
    e.sink.chat(PARENT_UID, Some(true));
    e.send_delegation(PARENT_UID, "result", &[]).await.unwrap();
    assert!(e.delivery_held(PARENT_UID, "result"));
    let reserved = e.host.pending_agent_deliveries();
    assert_eq!(reserved.len(), 1);
    assert!(e.sink.attempts().is_empty());
    drop(e);
    let mut e = executor(dir.path());
    assert_eq!(e.host.pending_agent_deliveries(), reserved);
    e.sink.chat(PARENT_UID, Some(false));
    e.chat_turn_ended(PARENT_UID, false).await.unwrap();
    e.deliver_results(false).await.unwrap();
    assert!(delivered(&e, "result"));
    assert_eq!(e.sink.attempts().len(), 1);
}

#[tokio::test]
async fn uid_handles_are_independent_and_waiting_chat_does_not_block_another() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "a", PARENT_UID);
    result(&mut e, "b", OTHER_UID);
    e.sink.chat(PARENT_UID, Some(true));
    e.sink.chat(OTHER_UID, Some(false));
    e.deliver_results(true).await.unwrap();
    assert!(!delivered(&e, "a") && delivered(&e, "b"));
    assert_eq!(e.sink.attempts()[0].session_uid, OTHER_UID);
    assert_ne!(
        e.delivery.handles[PARENT_UID],
        e.delivery.handles[OTHER_UID]
    );
    e.sink.chat(PARENT_UID, Some(false));
    e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    e.deliver_results(true).await.unwrap();
    assert_eq!(e.sink.attempts().len(), 2);
}

#[tokio::test]
async fn ready_set_matches_shell_before_hold_after_hold_and_after_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "result", PARENT_UID);
    assert!(!e.final_workers_ready(true).unwrap().contains("result"));
    assert!(e.final_workers_ready(false).unwrap().contains("result"));
    e.sink.chat(PARENT_UID, None);
    assert!(e.final_workers_ready(true).unwrap().contains("result"));
    e.sink.chat(PARENT_UID, Some(true));
    e.deliver_results(true).await.unwrap();
    assert!(e.final_workers_ready(true).unwrap().contains("result"));
    e.sink.chat(PARENT_UID, Some(false));
    e.chat_turn_ended(PARENT_UID, true).await.unwrap();
    assert!(e.final_workers_ready(true).unwrap().contains("result"));
}

#[tokio::test]
async fn plain_preview_does_not_deliver_and_shell_batch_has_same_store_result() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = executor(dir.path());
    result(&mut e, "first", PARENT_UID);
    result(&mut e, "second", PARENT_UID);
    let mut shell = host(dir.path());
    let chats = vec![DeliveryChat {
        tab_id: 99,
        session_uid: PARENT_UID.into(),
        chat_session_id: None,
        streaming: false,
        remote: false,
    }];
    let tick = shell.deliver_finished(&chats, true);
    assert_eq!(tick.tabs, [99]);
    let submission = shell
        .flush_delivery(&chats, 99, true)
        .into_iter()
        .find_map(|effect| {
            if let DeliveryEffect::Submit(submission) = effect {
                Some(submission)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(
        shell.delivery_completed(99, submission.delivery, DeliveryCompletion::Accepted),
        DeliveryReceipt::Saved
    );
    e.deliver_results(true).await.unwrap();
    assert_eq!(e.sink.attempts()[0].prompt, submission.batch.message);
    for id in ["first", "second"] {
        assert_eq!(
            delivered(&e, id),
            shell
                .store()
                .as_ref()
                .unwrap()
                .delegation(id)
                .unwrap()
                .is_delivered()
        );
    }
    let protected = ProtectedRoots::new(&dir.path().join("protected"), []).unwrap();
    let preview = Preview::validate(&dir.path().join("preview"), protected).unwrap();
    let services = ServiceContext::preview(Arc::new(preview)).unwrap();
    let (sender, _receiver) = command_channel();
    let root = services.state_root().to_path_buf();
    let mut preview = Executor::new(
        TaskHost::new(
            Some(TaskStore::load(root.join("tasks.json")).unwrap()),
            services,
            sender,
            &root,
            &root,
        ),
        Terminals,
        Sink::new(dir.path()),
        Arc::new(Callers),
        &root,
        root.join("worktrees"),
    );
    result(&mut preview, "inert", PARENT_UID);
    preview.sink.chat(PARENT_UID, Some(false));
    preview.deliver_results(true).await.unwrap();
    assert!(!delivered(&preview, "inert"));
    assert!(preview.sink.attempts().is_empty());
}
