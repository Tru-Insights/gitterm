use super::*;
use crate::preview::{Preview, ProtectedRoots};
use crate::task_commands::runtime::{command_channel, PendingReply};
use crate::task_commands::TaskProjection;
use crate::task_mcp::TaskControlOperation as Op;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn req<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

fn production(dir: &tempfile::TempDir) -> ServiceContext {
    ServiceContext::production(dir.path(), "host-test").unwrap()
}

fn task_host(
    store: Option<TaskStore>,
    services: ServiceContext,
    commands: TaskControlSender,
) -> TaskHost {
    let root = services.state_root().to_path_buf();
    TaskHost::new(store, services, commands, &root, &root)
}

fn preview(dir: &tempfile::TempDir) -> ServiceContext {
    let protected = ProtectedRoots::new(&dir.path().join("host"), []).unwrap();
    let preview = Preview::validate(&dir.path().join("preview"), protected).unwrap();
    ServiceContext::preview(Arc::new(preview)).unwrap()
}

/// Dispatches one operation on its own channel; the reply is still pending
/// when the host returned an effect.
fn dispatch(
    host: &TaskHost,
    operation: TaskControlOperation,
    caller: Option<&str>,
) -> (Option<HostEffect>, PendingReply) {
    let (sender, mut receiver) = command_channel();
    let pending = sender
        .enqueue(operation, caller.map(str::to_string))
        .unwrap();
    (host.dispatch(receiver.try_recv().unwrap()), pending)
}

fn answered(host: &TaskHost, operation: TaskControlOperation, caller: Option<&str>) -> Value {
    let (effect, pending) = dispatch(host, operation, caller);
    assert!(effect.is_none(), "{effect:?}");
    match wait(pending) {
        Ok(value) => value,
        Err(error) => Value::String(error),
    }
}

fn wait(pending: PendingReply) -> Result<Value, String> {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(pending)
}

#[test]
fn preview_gate_denies_writes_and_launches_before_dispatch_and_lets_reads_through() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, _receiver) = command_channel();
    let host = task_host(None, preview(&dir), commands);
    for (operation, label) in [
        (
            Op::Create(req(
                json!({"title": "t", "objective": "o", "repository_path": "/repo"}),
            )),
            "task_create",
        ),
        (
            Op::UpdateHandoff(req(json!({"task_id": "t", "summary": "s"}))),
            "task_update_handoff",
        ),
        (
            Op::SessionEvent(TaskSessionEventRequest {
                task_id: "t".into(),
                session_id: "s".into(),
                event_type: "other".into(),
                acp: None,
            }),
            "notify",
        ),
        (
            Op::MergePlanSet(req(json!({"entries": []}))),
            "merge_plan_set",
        ),
        (
            Op::LaunchSession(req(json!({"task_id": "t"}))),
            "task_launch_session",
        ),
        (
            Op::RequestReview(req(json!({"target": "uncommitted"}))),
            "review_request",
        ),
        (
            Op::RequestConsult(req(json!({"brief": "b"}))),
            "consult_request",
        ),
        (
            Op::DelegateTask(req(json!({"title": "t", "objective": "o"}))),
            "delegate_task",
        ),
    ] {
        assert_eq!(
            answered(&host, operation, Some("caller")),
            Value::String(format!("{label} · not available in preview"))
        );
    }
    // Reads reach their normal handling, including its own errors.
    assert_eq!(
        answered(&host, Op::ListDelegations(req(json!({}))), Some("c")),
        Value::String(STORE_UNAVAILABLE.into())
    );
    let (effect, _pending) = dispatch(&host, Op::PlanLimits, None);
    assert!(matches!(effect, Some(HostEffect::PlanLimits { .. })));
}

#[test]
fn mcp_launch_is_agent_origin_and_keeps_the_explicit_model_choice() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, _receiver) = command_channel();
    let host = task_host(None, production(&dir), commands);
    for choice in [false, true] {
        let operation = Op::LaunchSession(req(json!({
            "task_id": "t", "preset_name": "Codex", "user_model_choice": choice
        })));
        let (effect, _pending) = dispatch(&host, operation, Some("caller"));
        let Some(HostEffect::LaunchSession { launch, .. }) = effect else {
            panic!("expected a launch, got {effect:?}");
        };
        assert_eq!(launch.task_id, "t");
        assert_eq!(launch.preset_name.as_deref(), Some("Codex"));
        assert_eq!(launch.origin, TaskLaunchOrigin::Agent);
        assert_eq!(launch.user_model_choice, choice);
    }
}

#[test]
fn reads_carry_their_own_reply_and_the_authority_projection() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("tasks.json"),
        include_bytes!("../../../tests/fixtures/stage45/tasks/old.tasks.json"),
    )
    .unwrap();
    let store = TaskStore::load(dir.path().join("tasks.json")).unwrap();
    let (commands, _receiver) = command_channel();
    let host = task_host(Some(store), production(&dir), commands);
    let (effect, _pending) = dispatch(
        &host,
        Op::Get(req(json!({"task_id": "fixture-task"}))),
        None,
    );
    let Some(HostEffect::Read { reply, effect }) = effect else {
        panic!("expected a read");
    };
    assert_eq!(effect.reply, reply.id());
    let Ok(TaskProjection::Get(task)) = effect.projection else {
        panic!("expected the task");
    };
    assert_eq!(task.task_id, "fixture-task");
    let (effect, _pending) = dispatch(&host, Op::Get(req(json!({"task_id": "absent"}))), None);
    let Some(HostEffect::Read { effect, .. }) = effect else {
        panic!("expected a read");
    };
    assert_eq!(
        effect.projection.unwrap_err(),
        "Task absent is not available"
    );
}

#[test]
fn store_only_commands_are_answered_by_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, _receiver) = command_channel();
    let host = task_host(None, production(&dir), commands);
    let notify = |event_type: &str| {
        Op::SessionEvent(TaskSessionEventRequest {
            task_id: "t".into(),
            session_id: "s".into(),
            event_type: event_type.into(),
            acp: None,
        })
    };
    assert_eq!(
        answered(&host, notify("other"), None),
        json!({"ignored": "other"})
    );
    let (effect, _pending) = dispatch(&host, notify("agent-turn-complete"), None);
    assert!(matches!(
        effect,
        Some(HostEffect::TurnEnded { ref task_id, ref session_id, .. })
            if task_id == "t" && session_id == "s"
    ));
    assert_eq!(
        answered(&host, Op::ListDelegations(req(json!({}))), None),
        Value::String(missing_caller_error("delegation_list"))
    );
    assert_eq!(
        answered(
            &host,
            Op::GetDelegation(req(json!({"delegation_id": "d"}))),
            None
        ),
        Value::String(missing_caller_error("delegation_get"))
    );
}

#[tokio::test]
async fn shutdown_stops_ingress_and_resolves_replies_still_held_by_deferred_work() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, mut receiver) = command_channel();
    let host = task_host(None, production(&dir), commands.clone());
    let pending = commands.enqueue(Op::PlanLimits, None).unwrap();
    let Some(HostEffect::PlanLimits { reply }) = host.dispatch(receiver.try_recv().unwrap()) else {
        panic!("expected plan limits");
    };
    let queued = commands.enqueue(Op::PlanLimits, None).unwrap();
    host.shutdown();
    assert_eq!(
        pending.await.unwrap_err(),
        "GitTerm closed the task command without a response"
    );
    assert!(queued.await.is_err());
    assert!(commands.enqueue(Op::PlanLimits, None).is_err());
    assert!(receiver.recv().await.is_none());
    // A late answer from deferred work is harmless.
    reply.send(Ok(json!("late")));
}

#[tokio::test]
async fn command_stream_yields_in_admission_order_and_ends_with_ingress() {
    use tokio_stream::StreamExt;
    let (sender, receiver) = command_channel();
    let mut stream = commands(Some(receiver));
    let first = sender
        .enqueue(Op::PlanLimits, Some("first".into()))
        .unwrap();
    let _second = sender
        .enqueue(Op::MergePlanGet, Some("second".into()))
        .unwrap();
    let a = stream.next().await.unwrap();
    let b = stream.next().await.unwrap();
    assert!(matches!(a.operation, Op::PlanLimits));
    assert!(matches!(b.operation, Op::MergePlanGet));
    assert_eq!(
        (a.caller.as_deref(), b.caller.as_deref()),
        (Some("first"), Some("second"))
    );
    a.reply.send(Ok(json!(1)));
    assert_eq!(first.await.unwrap(), json!(1));
    sender.close();
    assert!(stream.next().await.is_none());
    assert!(stream.next().await.is_none());
    assert!(commands(None).next().await.is_none());
}

/// Stands in for an unpublished terminal: records when it is dropped.
struct Child(std::rc::Rc<std::cell::Cell<bool>>);
impl Drop for Child {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

fn session() -> LaunchedSession {
    LaunchedSession {
        guarded_identity: None,
        worker_launch_command: None,
        label: "Fake".into(),
        harness: None,
        conversation: None,
        objective_delivery: Default::default(),
        timestamp: "2000-01-01T00:00:00Z".into(),
    }
}

fn ticket(task_id: &str) -> launch::LaunchTicket {
    launch::LaunchTicket::for_test(task_id, Some("worker"))
}

#[test]
fn failed_publish_drops_the_unpublished_child_and_saves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, _receiver) = command_channel();
    for store in [
        None,
        Some(TaskStore::load(dir.path().join("tasks.json")).unwrap()),
    ] {
        let with_store = store.is_some();
        let mut host = task_host(store, production(&dir), commands.clone());
        let dropped = std::rc::Rc::new(std::cell::Cell::new(false));
        let error = host
            .publish_launch(ticket("absent"), session(), Child(dropped.clone()))
            .map(drop)
            .unwrap_err();
        assert!(dropped.get(), "{error}");
        if with_store {
            assert!(error.contains("task absent does not exist"), "{error}");
            assert!(host.store().as_ref().unwrap().tasks().is_empty());
        } else {
            assert_eq!(error, "GitTerm's task store became unavailable");
        }
    }
}

#[test]
fn preview_host_never_promotes_queued_work() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, _receiver) = command_channel();
    let mut host = task_host(None, preview(&dir), commands);
    host.restore_launch_queue(vec![QueuedTaskLaunch {
        limit_label: None,
        task_id: "t".into(),
        preset_idx: Some(0),
        origin: TaskLaunchOrigin::Agent,
        user_model_choice: false,
        worker_model_choice: false,
        caller_guard: None,
    }]);
    assert!(matches!(host.next_queued_launch(0, 1), Promotion::Stop));
    assert_eq!(host.launch_queue().len(), 1);
    let policy =
        crate::plan_limits::evaluate_policy(&crate::plan_limits::PlanLimitsFile::default(), 0);
    let running = std::collections::HashSet::new();
    let capacity = RunnerCapacity {
        running: &running,
        max_concurrent: 1,
        policy: &policy,
        running_workers: 0,
    };
    assert!(host
        .admit_delegations(capacity, &Default::default())
        .is_empty());
}

/// A host with a store at `dir/tasks.json` holding finished consults `ids`
/// requested by the chat [`chat`] returns.
fn delivery_host(dir: &tempfile::TempDir, services: ServiceContext, ids: &[&str]) -> TaskHost {
    let mut store = TaskStore::load(dir.path().join("tasks.json")).unwrap();
    for id in ids {
        insert_finished_consult(&mut store, id, Path::new("/fixture/repo"));
    }
    let (commands, _receiver) = command_channel();
    task_host(Some(store), services, commands)
}

/// A finished consult `id` run in `cwd`, requested by the chat [`chat`]
/// returns.
fn insert_finished_consult(store: &mut TaskStore, id: &str, cwd: &Path) {
    let caller = crate::delegations::CallerTab {
        session_uid: "chat-uid".into(),
        chat_session_id: None,
        workspace: "fixture".into(),
        cwd: cwd.to_path_buf(),
        remote: false,
        home: cwd.to_path_buf(),
        repos: vec![],
    };
    let new = crate::delegations::consult_delegation(
        &req(json!({"brief": format!("Inspect {id}")})),
        &caller,
        None,
        None,
    )
    .unwrap();
    let mut delegation = Delegation::new_requested(new, "t0");
    delegation.delegation_id = id.to_string();
    store.insert_delegation(delegation).unwrap();
    store
        .complete_delegation(
            id,
            crate::tasks::DelegationResult {
                handoff: Some(crate::tasks::TaskHandoff {
                    summary: format!("Result {id}"),
                    decisions: vec![],
                    next_steps: vec![],
                    blockers: vec![],
                    updated_by_session_id: None,
                    updated_at: "t1".into(),
                }),
                findings: None,
                reviewed: None,
            },
            "t1",
        )
        .unwrap();
}

#[test]
fn stage6_delegation_record_uses_current_or_historical_log() {
    let desktop = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(work.path().join("tasks.json")).unwrap();
    insert_finished_consult(&mut store, "consult", desktop.path());
    let (commands, _) = command_channel();
    let host = TaskHost::new(
        Some(store),
        production(&desktop),
        commands,
        desktop.path(),
        work.path(),
    );
    let read_log = || {
        let (effect, _) = dispatch(
            &host,
            Op::GetDelegation(req(json!({"delegation_id": "consult"}))),
            Some("chat-uid"),
        );
        let Some(HostEffect::DelegationRecord { record, .. }) = effect else {
            panic!("expected a delegation record");
        };
        PathBuf::from(record["log_path"].as_str().unwrap())
    };
    let write_log = |root| {
        let path = crate::delegations::log_path(root, "consult");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"fixture").unwrap();
        path
    };
    let historical = write_log(desktop.path());
    assert_eq!(read_log(), historical);
    let current = write_log(work.path());
    assert_eq!(read_log(), current);
}

fn chat(streaming: bool) -> Vec<DeliveryChat> {
    vec![DeliveryChat {
        tab_id: 7,
        session_uid: "chat-uid".into(),
        chat_session_id: None,
        remote: false,
        streaming,
    }]
}

fn submissions(effects: Vec<DeliveryEffect>) -> Vec<Submission> {
    effects
        .into_iter()
        .filter_map(|effect| match effect {
            DeliveryEffect::Submit(submission) => Some(submission),
            _ => None,
        })
        .collect()
}

fn is_delivered(host: &TaskHost, id: &str) -> bool {
    host.store()
        .as_ref()
        .unwrap()
        .delegation(id)
        .unwrap()
        .is_delivered()
}

#[test]
fn delivery_reserves_each_submission_until_its_identity_stamped_completion() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, production(&dir), &["a"]);
    let tick = host.deliver_finished(&chat(false), true);
    assert_eq!(tick.tabs, [7]);
    let out = submissions(host.flush_delivery(&chat(false), 7, true));
    assert_eq!(out.len(), 1);
    let first = out[0].clone();
    assert_eq!(first.batch.delegation_ids, ["a"]);
    assert!(host.delivery_pending(7, first.delivery));
    // A flush, a tick and a manual send while it is out submit nothing.
    assert!(submissions(host.flush_delivery(&chat(false), 7, true)).is_empty());
    assert!(host.deliver_finished(&chat(false), true).tabs == [7]);
    assert!(submissions(host.flush_delivery(&chat(false), 7, true)).is_empty());
    assert!(host
        .send_delegation(&chat(false), 7, "a", &[], true)
        .is_empty());
    assert!(!host.delivery_held(7, "a"));

    // Rejected: undelivered, and the next flush retries under a new stamp.
    assert_eq!(
        host.delivery_completed(7, first.delivery, DeliveryCompletion::Rejected),
        DeliveryReceipt::NotSubmitted
    );
    assert!(!is_delivered(&host, "a"));
    let second = submissions(host.flush_delivery(&chat(false), 7, true))
        .pop()
        .unwrap();
    assert_ne!(second.delivery, first.delivery);
    // The first stamp is stale now, even reporting acceptance.
    assert_eq!(
        host.delivery_completed(7, first.delivery, DeliveryCompletion::Accepted),
        DeliveryReceipt::Stale
    );
    assert!(!is_delivered(&host, "a"));
    assert!(host.delivery_pending(7, second.delivery));
    assert_eq!(
        host.delivery_completed(7, second.delivery, DeliveryCompletion::Accepted),
        DeliveryReceipt::Saved
    );
    let saved = TaskStore::load(dir.path().join("tasks.json")).unwrap();
    assert!(saved.delegation("a").unwrap().is_delivered());
    assert_eq!(
        host.delivery_completed(7, second.delivery, DeliveryCompletion::Accepted),
        DeliveryReceipt::Stale
    );
    assert!(submissions(host.flush_delivery(&chat(false), 7, true)).is_empty());
    assert!(matches!(
        host.send_delegation(&chat(false), 7, "a", &[], true)
            .as_slice(),
        [DeliveryEffect::AlreadyDelivered]
    ));
}

#[test]
fn delivery_receipt_save_failure_is_kept_and_saved_by_a_later_tick() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, production(&dir), &["a"]);
    let submission = submissions(host.flush_delivery(&chat(false), 7, true))
        .pop()
        .unwrap();
    let path = dir.path().join("tasks.json");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let receipt = host.delivery_completed(7, submission.delivery, DeliveryCompletion::Accepted);
    assert!(
        matches!(&receipt, DeliveryReceipt::SaveFailed(error) if error.contains("tasks.json")),
        "{receipt:?}"
    );
    assert!(is_delivered(&host, "a"));
    let tick = host.deliver_finished(&chat(false), true);
    assert!(tick.receipt_error.is_some());
    // The receipt is in memory: nothing is submitted again.
    for tab_id in tick.tabs {
        assert!(submissions(host.flush_delivery(&chat(false), tab_id, true)).is_empty());
    }
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, bytes).unwrap();
    assert!(host
        .deliver_finished(&chat(false), true)
        .receipt_error
        .is_none());
    let saved = TaskStore::load(&path).unwrap();
    assert!(saved.delegation("a").unwrap().is_delivered());
}

#[test]
fn delivery_holds_while_busy_and_waits_for_a_closed_chat() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, production(&dir), &["a", "b"]);
    assert!(submissions(host.flush_delivery(&chat(true), 7, true)).is_empty());
    assert!(host.delivery_held(7, "a") && host.delivery_held(7, "b"));
    let out = submissions(host.flush_delivery(&chat(false), 7, true));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].batch.delegation_ids, ["a", "b"]);
    // The requesting chat is closed: its results wait, one entry each.
    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, production(&dir), &["c"]);
    let tick = host.deliver_finished(&[], true);
    assert_eq!(tick.waiting, ["chat-uid"]);
    assert!(tick.tabs.is_empty());
    assert_eq!(
        host.chat_delegation(&[], 7, "c").unwrap_err(),
        "delegation c belongs to another tab"
    );
}

/// Only automatic delivery is gated here; a manual send's gate is H5b's.
#[test]
fn preview_host_never_delivers_automatically() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, preview(&dir), &["a"]);
    let tick = host.deliver_finished(&chat(false), true);
    assert!(tick.tabs.is_empty() && tick.waiting.is_empty());
    assert!(submissions(host.flush_delivery(&chat(false), 7, true)).is_empty());
    assert!(!host.delivery_held(7, "a"));
    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, production(&dir), &["a"]);
    assert_eq!(host.deliver_finished(&chat(false), true).tabs, [7]);
}

/// The `_where` variants send only eligible results, each gated for the
/// checkout it ran in: a fixture host sends fixture work alone, and a
/// preview host nothing.
#[test]
fn delivery_where_sends_only_eligible_results_gated_by_their_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo, outside) = target_host(&dir, true);
    let store = host.store_mut().as_mut().unwrap();
    insert_finished_consult(store, "inside", &repo);
    insert_finished_consult(store, "foreign", &repo);
    insert_finished_consult(store, "outside", &outside);
    let own = |d: &Delegation| d.delegation_id != "foreign";
    // The target-less gate denies every result in fixture mode.
    assert!(host.deliver_finished(&chat(false), true).tabs.is_empty());
    assert!(submissions(host.flush_delivery(&chat(false), 7, true)).is_empty());
    // auto_tell off: results stay on their cards.
    assert!(host
        .deliver_finished_where(&chat(false), false, own)
        .waiting
        .is_empty());
    assert!(submissions(host.flush_delivery_where(&chat(false), 7, false, own)).is_empty());
    let tick = host.deliver_finished_where(&chat(false), true, own);
    assert_eq!(tick.tabs, [7]);
    assert!(tick.waiting.is_empty());
    let out = submissions(host.flush_delivery_where(&chat(false), 7, true, own));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].batch.delegation_ids, ["inside"]);
    assert_eq!(
        host.delivery_completed(7, out[0].delivery, DeliveryCompletion::Accepted),
        DeliveryReceipt::Saved
    );
    assert!(submissions(host.flush_delivery_where(&chat(false), 7, true, own)).is_empty());
    assert!(!is_delivered(&host, "foreign") && !is_delivered(&host, "outside"));

    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, preview(&dir), &["a"]);
    assert!(host
        .deliver_finished_where(&chat(false), true, |_| true)
        .tabs
        .is_empty());
    assert!(submissions(host.flush_delivery_where(&chat(false), 7, true, |_| true)).is_empty());
}

/// A fixture-launch host over `dir`: its one fixture holds `repo/`, and the
/// store has a task `inside` (worktree `repo/`) and a task `outside`
/// (worktree a real checkout outside the temp dir). Returns the fixture's
/// `repo/` and the outside checkout.
fn target_host(dir: &tempfile::TempDir, fixture_mode: bool) -> (TaskHost, PathBuf, PathBuf) {
    use crate::delegation_test_support::test_task;
    let root = dir.path().join("fixture");
    std::fs::create_dir_all(root.join("repo")).unwrap();
    std::fs::write(root.join(crate::preview::service::FIXTURE_MARKER), b"").unwrap();
    let repo = std::fs::canonicalize(root.join("repo")).unwrap();
    let outside = std::env::current_dir().unwrap();
    let services = if fixture_mode {
        let protected = ProtectedRoots::new(&dir.path().join("host"), []).unwrap();
        let preview = Preview::validate(&dir.path().join("preview"), protected).unwrap();
        ServiceContext::fixture_launch(Arc::new(preview), [root]).unwrap()
    } else {
        production(dir)
    };
    let mut store = TaskStore::load(dir.path().join("tasks.json")).unwrap();
    store.insert(test_task("inside", &repo)).unwrap();
    store.insert(test_task("outside", &outside)).unwrap();
    let (commands, _receiver) = command_channel();
    (task_host(Some(store), services, commands), repo, outside)
}

/// The notice when the gate denied `operation`, else `None` (dispatched).
fn denial(
    host: &TaskHost,
    operation: TaskControlOperation,
    caller_task: Option<&str>,
) -> Option<String> {
    let label = crate::preview::service::classify_operation(&operation).label;
    let (sender, mut receiver) = command_channel();
    let pending = sender.enqueue(operation, Some("caller".into())).unwrap();
    let effect = host.dispatch_with_caller_task(receiver.try_recv().unwrap(), caller_task);
    if effect.is_some() {
        return None;
    }
    let notice = wait(pending).unwrap_err();
    assert_eq!(notice, format!("{label} · not available in preview"));
    Some(notice)
}

fn delegate(value: Value) -> TaskControlOperation {
    let mut request = json!({"title": "t", "objective": "o"});
    request
        .as_object_mut()
        .unwrap()
        .extend(value.as_object().unwrap().clone());
    Op::DelegateTask(req(request))
}

#[test]
fn fixture_write_allowed_only_for_resolved_target() {
    let dir = tempfile::tempdir().unwrap();
    let (host, repo, outside) = target_host(&dir, true);
    let path = |p: &Path| p.display().to_string();
    let allowed = [
        (Op::LaunchSession(req(json!({"task_id": "inside"}))), None),
        (
            Op::UpdateHandoff(req(json!({"task_id": "inside", "summary": "s"}))),
            None,
        ),
        (
            Op::Create(req(json!({
                "title": "t", "objective": "o", "repository_path": path(&repo)
            }))),
            None,
        ),
        (
            Op::RequestReview(req(
                json!({"target": "uncommitted", "checkout": path(&repo)}),
            )),
            None,
        ),
        // No checkout: the caller's task worktree.
        (
            Op::RequestConsult(req(json!({"brief": "b"}))),
            Some("inside"),
        ),
        (delegate(json!({})), Some("inside")),
    ];
    for (operation, caller_task) in allowed {
        assert_eq!(
            denial(&host, operation.clone(), caller_task),
            None,
            "{operation:?}"
        );
    }
    let denied = [
        (Op::LaunchSession(req(json!({"task_id": "outside"}))), None),
        // Unknown task: unresolved, so denied.
        (Op::LaunchSession(req(json!({"task_id": "absent"}))), None),
        (
            Op::UpdateHandoff(req(json!({"task_id": "outside", "summary": "s"}))),
            None,
        ),
        (
            Op::Create(req(json!({
                "title": "t", "objective": "o", "repository_path": path(&outside)
            }))),
            None,
        ),
        (
            Op::RequestReview(req(
                json!({"target": "uncommitted", "checkout": path(&outside)}),
            )),
            Some("inside"),
        ),
        // The caller's task is unknown, or its worktree is outside.
        (Op::RequestConsult(req(json!({"brief": "b"}))), None),
        (
            Op::RequestConsult(req(json!({"brief": "b"}))),
            Some("outside"),
        ),
        (delegate(json!({})), None),
        // No checkout at all.
        (Op::MergePlanSet(req(json!({"entries": []}))), None),
    ];
    for (operation, caller_task) in denied {
        assert!(
            denial(&host, operation.clone(), caller_task).is_some(),
            "{operation:?}"
        );
    }
    // Plain dispatch knows no caller task.
    let (effect, _pending) = dispatch(
        &host,
        Op::RequestConsult(req(json!({"brief": "b"}))),
        Some("c"),
    );
    assert!(effect.is_none());
    // Reads are not target-checked.
    let (effect, _pending) = dispatch(&host, Op::Get(req(json!({"task_id": "outside"}))), None);
    assert!(matches!(effect, Some(HostEffect::Read { .. })));
}

#[test]
fn fixture_checkout_with_outside_repo_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (host, repo, outside) = target_host(&dir, true);
    let (repo_text, outside_text) = (repo.display().to_string(), outside.display().to_string());
    assert_eq!(
        denial(&host, delegate(json!({"checkout": repo_text})), None),
        None
    );
    assert_eq!(
        denial(&host, delegate(json!({"repo": repo_text})), None),
        None
    );
    // Every named target is checked, even a pair the request handler refuses.
    assert!(denial(
        &host,
        delegate(json!({"checkout": repo_text, "repo": outside_text})),
        Some("inside")
    )
    .is_some());
    // A checkout in the fixture that is a worktree of a repository outside it.
    let worktree = repo.parent().unwrap().join("wt");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".git"), format!("gitdir: {outside_text}\n")).unwrap();
    let worktree_text = worktree.display().to_string();
    assert!(denial(&host, delegate(json!({"checkout": worktree_text})), None).is_some());
    assert!(denial(
        &host,
        Op::RequestReview(req(
            json!({"target": "uncommitted", "checkout": worktree_text})
        )),
        None
    )
    .is_some());
}

#[test]
fn fixture_add_dir_outside_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (host, repo, outside) = target_host(&dir, true);
    let inside_dir = repo.join("docs").display().to_string();
    let repo_text = repo.display().to_string();
    assert_eq!(
        denial(
            &host,
            delegate(json!({"checkout": repo_text, "add_dirs": [inside_dir]})),
            None
        ),
        None
    );
    assert!(denial(
        &host,
        delegate(json!({
            "checkout": repo_text,
            "add_dirs": [inside_dir, outside.display().to_string()]
        })),
        None
    )
    .is_some());
    // add_dirs alone do not stand in for the checkout the worker runs in.
    assert!(denial(&host, delegate(json!({"add_dirs": [inside_dir]})), None).is_some());
}

/// Two queued consults, `in` (checkout in the fixture) and `out` (checkout
/// outside), stored with the caller [`queue_caller`] admission expects.
fn queue_delegations(host: &mut TaskHost, repo: &Path, outside: &Path) {
    use crate::delegation_state::{Authority, Intent};
    let caller = queue_caller(repo);
    for (id, checkout) in [("in", repo), ("out", outside)] {
        let new = crate::delegations::consult_delegation(
            &req(json!({"brief": format!("Inspect {id}")})),
            &caller.tab,
            None,
            None,
        )
        .unwrap();
        let mut delegation = Delegation::new_requested(new, "t0");
        delegation.delegation_id = id.into();
        delegation.options.checkout = Some(checkout.to_path_buf());
        host.store_mut()
            .as_mut()
            .unwrap()
            .insert_delegation(delegation)
            .unwrap();
        host.delegations_mut().reduce(Intent::Stored {
            id: id.into(),
            caller: caller.clone(),
            authority: Authority {
                checkout: checkout.to_path_buf(),
                repository: crate::tasks::RepositoryIdentity {
                    common_dir: checkout.join(".git"),
                    remote_url: None,
                },
                workdir: checkout.to_path_buf(),
                roots: vec![Some(checkout.to_path_buf())],
            },
        });
    }
}

fn queue_caller(repo: &Path) -> crate::delegation_state::Caller {
    let tab = crate::delegations::CallerTab {
        session_uid: "caller".into(),
        chat_session_id: None,
        workspace: "fixture".into(),
        cwd: repo.to_path_buf(),
        remote: false,
        home: repo.to_path_buf(),
        repos: vec![],
    };
    crate::delegation_state::Caller {
        target: crate::session::Target {
            tab_id: 1,
            session_uid: tab.session_uid.clone(),
            task_id: None,
            task_session_id: None,
        },
        workspace_uid: 1,
        local_root: Some(repo.to_path_buf()),
        tab,
    }
}

/// The ids admission starts checking, and those it rejects.
fn admit(host: &mut TaskHost, repo: &Path) -> (Vec<String>, Vec<String>) {
    use crate::delegation_state::Effect;
    let policy =
        crate::plan_limits::evaluate_policy(&crate::plan_limits::PlanLimitsFile::default(), 0);
    let running = std::collections::HashSet::new();
    let capacity = RunnerCapacity {
        running: &running,
        max_concurrent: 4,
        policy: &policy,
        running_workers: 0,
    };
    let callers = std::collections::HashMap::from([("caller".to_string(), queue_caller(repo))]);
    let (mut started, mut rejected) = (Vec::new(), Vec::new());
    for effect in host.admit_delegations(capacity, &callers) {
        match effect {
            Effect::CheckStart { id, .. } => started.push(id),
            Effect::StartRejected { id, .. } => rejected.push(id),
            other => panic!("unexpected {other:?}"),
        }
    }
    (started, rejected)
}

#[test]
fn mixed_allowed_and_denied_headless_queue() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo, outside) = target_host(&dir, true);
    queue_delegations(&mut host, &repo, &outside);
    assert_eq!(admit(&mut host, &repo), (vec!["in".into()], vec![]));
    // The denied run stays queued, untouched, and is never admitted.
    let store = host.store().as_ref().unwrap();
    assert_eq!(
        store.delegation("out").unwrap().status,
        DelegationStatus::Requested
    );
    assert_eq!(admit(&mut host, &repo), (vec![], vec![]));
}

#[test]
fn production_dispatch_and_admission_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo, outside) = target_host(&dir, false);
    let outside_text = outside.display().to_string();
    for (operation, caller_task) in [
        (Op::LaunchSession(req(json!({"task_id": "outside"}))), None),
        (Op::LaunchSession(req(json!({"task_id": "absent"}))), None),
        (
            Op::Create(req(json!({
                "title": "t", "objective": "o", "repository_path": outside_text
            }))),
            None,
        ),
        (Op::RequestConsult(req(json!({"brief": "b"}))), None),
        (
            Op::RequestReview(req(
                json!({"target": "uncommitted", "checkout": outside_text}),
            )),
            Some("outside"),
        ),
        (
            delegate(json!({"repo": outside_text, "add_dirs": [outside_text]})),
            None,
        ),
        (delegate(json!({})), None),
        (Op::MergePlanSet(req(json!({"entries": []}))), None),
    ] {
        assert_eq!(
            denial(&host, operation.clone(), caller_task),
            None,
            "{operation:?}"
        );
    }
    queue_delegations(&mut host, &repo, &outside);
    let (mut started, rejected) = admit(&mut host, &repo);
    started.sort();
    assert_eq!(
        (started, rejected),
        (vec!["in".into(), "out".into()], vec![])
    );
}

/// Iced's `task_control_value` before it moved here, kept verbatim over a
/// stand-in for its tabs: the core fn must answer the same JSON.
#[test]
fn task_control_value_matches_iced() {
    struct Tab {
        id: u64,
        task_id: Option<String>,
        task_session_id: Option<String>,
        repo_name: String,
    }
    struct Workspace {
        name: String,
        tabs: Vec<Tab>,
        active_tab: usize,
    }
    let tab = |id, task: Option<&str>, session: Option<&str>, repo: &str| Tab {
        id,
        task_id: task.map(str::to_string),
        task_session_id: session.map(str::to_string),
        repo_name: repo.into(),
    };
    let workspaces = [
        Workspace {
            name: "First".into(),
            tabs: vec![
                tab(1, Some("t1"), Some("s1"), "api"),
                tab(2, None, None, "other"),
            ],
            active_tab: 0,
        },
        Workspace {
            name: "Second".into(),
            tabs: vec![
                tab(3, Some("t1"), None, "web"),
                tab(4, Some("t2"), Some("s4"), "api"),
            ],
            active_tab: 0,
        },
    ];
    let active_workspace_index = 1;
    let old = |task: &TaskRecord| -> Result<Value, String> {
        let mut value = serde_json::to_value(task)
            .map_err(|error| format!("could not serialize task {}: {error}", task.task_id))?;
        let sessions = workspaces
            .iter()
            .enumerate()
            .flat_map(|(workspace_idx, workspace)| {
                workspace
                    .tabs
                    .iter()
                    .filter(|tab| tab.task_id.as_deref() == Some(task.task_id.as_str()))
                    .map(move |tab| {
                        serde_json::json!({
                            "session_id": tab.task_session_id,
                            "label": tab.repo_name,
                            "workspace": workspace.name,
                            "is_active": workspace_idx == active_workspace_index
                                && workspace.active_tab < workspace.tabs.len()
                                && workspace.tabs[workspace.active_tab].id == tab.id,
                        })
                    })
            })
            .collect::<Vec<_>>();
        value
            .as_object_mut()
            .ok_or_else(|| format!("task {} did not serialize as an object", task.task_id))?
            .insert(
                "open_sessions".to_string(),
                serde_json::Value::Array(sessions),
            );
        Ok(value)
    };
    // The new call site, as Iced's main.rs now builds it.
    let new = |task: &TaskRecord| {
        let sessions: Vec<OpenSession> = workspaces
            .iter()
            .enumerate()
            .flat_map(|(workspace_idx, workspace)| {
                workspace
                    .tabs
                    .iter()
                    .filter(|tab| tab.task_id.as_deref() == Some(task.task_id.as_str()))
                    .map(move |tab| OpenSession {
                        session_id: tab.task_session_id.clone(),
                        label: tab.repo_name.clone(),
                        workspace: workspace.name.clone(),
                        is_active: workspace_idx == active_workspace_index
                            && workspace.active_tab < workspace.tabs.len()
                            && workspace.tabs[workspace.active_tab].id == tab.id,
                    })
            })
            .collect();
        task_control_value(task, &sessions)
    };
    for id in ["t1", "t2", "t3"] {
        let task = crate::delegation_test_support::test_task(id, Path::new("/repo/wt"));
        let expected = old(&task).unwrap();
        assert_eq!(new(&task).unwrap(), expected, "{id}");
        // Byte-identical too, not only equal as maps.
        assert_eq!(
            serde_json::to_string(&new(&task).unwrap()).unwrap(),
            serde_json::to_string(&expected).unwrap()
        );
    }
    let sessions = old(&crate::delegation_test_support::test_task(
        "t1",
        Path::new("/w"),
    ))
    .unwrap()["open_sessions"]
        .clone();
    assert_eq!(
        sessions,
        json!([
            {"session_id": "s1", "label": "api", "workspace": "First", "is_active": false},
            {"session_id": null, "label": "web", "workspace": "Second", "is_active": true},
        ])
    );
}

#[test]
fn fixture_merge_plan_set_targets_the_caller_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let (host, repo, outside) = target_host(&dir, true);
    let dispatched = |checkout: Option<&Path>| {
        let (sender, mut receiver) = command_channel();
        let _pending = sender
            .enqueue(
                Op::MergePlanSet(req(json!({"entries": []}))),
                Some("caller".into()),
            )
            .unwrap();
        host.dispatch_with_caller(receiver.try_recv().unwrap(), None, checkout)
            .is_some()
    };
    assert!(dispatched(Some(&repo)));
    assert!(!dispatched(Some(&outside)));
    assert!(!dispatched(None));
}

/// A `delegate_task` naming no checkout or repo makes its worktree from the
/// calling tab's repository: the gate checks the caller's checkout, and
/// falls back to the caller task's worktree only without one.
#[test]
fn fixture_delegate_without_place_targets_the_caller_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let (host, repo, outside) = target_host(&dir, true);
    let dispatched = |checkout: Option<&Path>, caller_task: Option<&str>| {
        let (sender, mut receiver) = command_channel();
        let _pending = sender
            .enqueue(delegate(json!({})), Some("caller".into()))
            .unwrap();
        host.dispatch_with_caller(receiver.try_recv().unwrap(), caller_task, checkout)
            .is_some()
    };
    assert!(dispatched(Some(&repo), None));
    assert!(!dispatched(Some(&outside), Some("inside")));
    assert!(dispatched(None, Some("inside")));
    assert!(!dispatched(None, None));
}

#[test]
fn closed_chat_results_log_once_until_the_count_changes() {
    let mut previous = std::collections::HashMap::new();
    let waiting = || vec!["closed-chat".to_string(); 3];
    assert_eq!(
        waiting_delegation_log_lines(&mut previous, waiting()),
        vec!["[delegation] 3 finished results wait for chat closed-chat until it is open"]
    );
    assert!(waiting_delegation_log_lines(&mut previous, waiting()).is_empty());
    let mut more = waiting();
    more.push("closed-chat".into());
    more.push("other-chat".into());
    let lines = waiting_delegation_log_lines(&mut previous, more);
    assert_eq!(lines.len(), 2);
    assert!(lines
        .iter()
        .any(|line| line.contains("4 finished results wait for chat closed-chat")));
    assert!(lines
        .iter()
        .any(|line| line.contains("1 finished results wait for chat other-chat")));
    assert!(waiting_delegation_log_lines(&mut previous, Vec::new()).is_empty());
    assert_eq!(
        waiting_delegation_log_lines(&mut previous, waiting()).len(),
        1
    );
}

#[test]
fn revoked_caller_is_unknown_until_reissued_and_other_callers_survive() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, _receiver) = command_channel();
    let host = task_host(None, production(&dir), commands);
    host.issue_caller("closed");
    host.issue_caller("open");
    assert!(host
        .require_issued_caller(Some("closed"), "task_create")
        .is_ok());
    host.revoke_caller("closed");
    host.revoke_caller("closed");
    assert_eq!(
        host.require_issued_caller(Some("closed"), "task_create"),
        host.require_issued_caller(Some("unknown"), "task_create")
    );
    assert!(host
        .require_issued_caller(Some("closed"), "task_create")
        .is_err());
    assert!(host
        .require_issued_caller(Some("open"), "task_create")
        .is_ok());
    host.issue_caller("closed");
    assert!(host
        .require_issued_caller(Some("closed"), "task_create")
        .is_ok());
}

const AGENT_UID: &str = "a4e417ed-43b1-4567-8958-ad26ea33aaf0";

fn agent_chats(streaming: bool) -> Vec<DeliveryChat> {
    let mut chats = chat(streaming);
    chats[0].session_uid = AGENT_UID.into();
    chats
}

fn agent_recipient() -> crate::tasks::AgentDeliveryRecipient {
    crate::tasks::AgentDeliveryRecipient {
        session_uid: AGENT_UID.into(),
        agent_chat_id: "agent-chat".into(),
        workspace: "fixture".into(),
        cwd: "/fixture/repo".into(),
        claude_session_id: None,
    }
}

fn reload_delivery_host(dir: &tempfile::TempDir) -> TaskHost {
    let (commands, _receiver) = command_channel();
    task_host(
        Some(TaskStore::load(dir.path().join("tasks.json")).unwrap()),
        production(dir),
        commands,
    )
}

fn agent_delivery_host(dir: &tempfile::TempDir) -> TaskHost {
    drop(delivery_host(dir, production(dir), &["a", "b"]));
    let path = dir.path().join("tasks.json");
    let document = std::fs::read_to_string(&path)
        .unwrap()
        .replace("chat-uid", AGENT_UID);
    std::fs::write(path, document).unwrap();
    reload_delivery_host(dir)
}

#[test]
fn task_host_gpui_outbox_preserves_caller_through_save_reload_and_receipt() {
    let dir = tempfile::tempdir().unwrap();
    drop(agent_delivery_host(&dir));
    let path = dir.path().join("tasks.json");
    let document = std::fs::read_to_string(&path)
        .unwrap()
        .replace(AGENT_UID, "gpui-42-7");
    std::fs::write(&path, document).unwrap();
    let mut host = reload_delivery_host(&dir);
    let mut chats = agent_chats(false);
    chats[0].session_uid = "gpui-42-7".into();
    let mut recipient = agent_recipient();
    recipient.session_uid = "gpui-42-7".into();
    let delivery = host
        .durable_manual_agent_send(&chats, 7, "a", &[], recipient)
        .unwrap();
    drop(host);
    let mut host = reload_delivery_host(&dir);
    assert_eq!(
        host.pending_agent_deliveries(),
        std::slice::from_ref(&delivery)
    );
    assert_eq!(
        host.complete_agent_delivery(&delivery.id, DeliveryCompletion::Accepted),
        DeliveryReceipt::Saved
    );
    drop(host);
    let host = reload_delivery_host(&dir);
    assert!(host.pending_agent_deliveries().is_empty());
    assert!(is_delivered(&host, "a"));
}

#[test]
fn task_host_agent_outbox_crash_replays_exact_uuid_prompt_and_excludes_results() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = agent_delivery_host(&dir);
    let submission = submissions(host.flush_delivery(&agent_chats(false), 7, true))
        .pop()
        .unwrap();
    let delivery = host
        .reserve_agent_delivery(&submission, agent_recipient())
        .unwrap();
    assert_eq!(delivery.delegation_ids, ["a", "b"]);
    assert_eq!(delivery.prompt, submission.batch.message);
    assert!(uuid::Uuid::parse_str(&delivery.id).is_ok());
    assert!(!host.delivery_pending(7, submission.delivery));
    assert_eq!(
        host.delivery_completed(7, submission.delivery, DeliveryCompletion::Accepted),
        DeliveryReceipt::Stale
    );
    drop(host);
    let mut host = reload_delivery_host(&dir);
    assert_eq!(
        host.pending_agent_deliveries(),
        std::slice::from_ref(&delivery)
    );
    // Exclusion is active before any agent registrations/fences are restored.
    assert!(host.deliver_finished(&[], true).waiting.is_empty());
    assert!(host
        .deliver_finished(&agent_chats(false), true)
        .tabs
        .is_empty());
    assert!(submissions(host.flush_delivery(&agent_chats(false), 7, true)).is_empty());
    assert!(host
        .send_delegation(&agent_chats(false), 7, "a", &[], true)
        .is_empty());
    assert_eq!(
        host.complete_agent_delivery(&delivery.id, DeliveryCompletion::Accepted),
        DeliveryReceipt::Saved
    );
    drop(host);
    let mut host = reload_delivery_host(&dir);
    assert!(host.pending_agent_deliveries().is_empty());
    assert!(is_delivered(&host, "a") && is_delivered(&host, "b"));
    assert!(submissions(host.flush_delivery(&agent_chats(false), 7, true)).is_empty());
    assert_eq!(
        host.complete_agent_delivery(&delivery.id, DeliveryCompletion::Accepted),
        DeliveryReceipt::Stale
    );
}

#[test]
fn task_host_agent_manual_busy_restart_with_auto_off_keeps_exact_intent() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = agent_delivery_host(&dir);
    let delivery = host
        .durable_manual_agent_send(&agent_chats(true), 7, "a", &[], agent_recipient())
        .unwrap();
    assert!(delivery.prompt.contains("Result a"));
    assert!(!host.delivery_held(7, "a"));
    assert_eq!(
        host.durable_manual_agent_send(&agent_chats(true), 7, "a", &[], agent_recipient())
            .unwrap(),
        delivery
    );
    drop(host);
    let mut host = reload_delivery_host(&dir);
    assert!(host
        .deliver_finished(&agent_chats(false), false)
        .tabs
        .is_empty());
    assert!(submissions(host.flush_delivery(&agent_chats(false), 7, false)).is_empty());
    assert_eq!(
        host.pending_agent_deliveries(),
        std::slice::from_ref(&delivery)
    );
    assert_eq!(
        host.complete_agent_delivery(&delivery.id, DeliveryCompletion::Accepted),
        DeliveryReceipt::Saved
    );
    assert!(is_delivered(&host, "a"));
    assert!(!is_delivered(&host, "b"));
}

#[test]
fn task_host_agent_failed_receipt_releases_only_after_persisted_removal() {
    for completion in [DeliveryCompletion::Rejected, DeliveryCompletion::Accepted] {
        let dir = tempfile::tempdir().unwrap();
        let mut host = agent_delivery_host(&dir);
        let delivery = host
            .durable_manual_agent_send(&agent_chats(true), 7, "a", &[], agent_recipient())
            .unwrap();
        let path = dir.path().join("tasks.json");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            host.complete_agent_delivery(&delivery.id, completion),
            DeliveryReceipt::SaveFailed(_)
        ));
        assert_eq!(
            host.pending_agent_deliveries(),
            std::slice::from_ref(&delivery)
        );
        assert!(!is_delivered(&host, "a"));
        let submissions = submissions(host.flush_delivery(&agent_chats(false), 7, true));
        assert!(submissions
            .iter()
            .all(|submission| !submission.batch.delegation_ids.contains(&"a".into())));
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, bytes).unwrap();
        // A crash during the failed commit also retains the original row.
        drop(host);
        let mut host = reload_delivery_host(&dir);
        assert_eq!(
            host.pending_agent_deliveries(),
            std::slice::from_ref(&delivery)
        );
        let expected = if completion == DeliveryCompletion::Accepted {
            DeliveryReceipt::Saved
        } else {
            DeliveryReceipt::NotSubmitted
        };
        assert_eq!(
            host.complete_agent_delivery(&delivery.id, completion),
            expected
        );
        drop(host);
        let mut host = reload_delivery_host(&dir);
        assert!(host.pending_agent_deliveries().is_empty());
        assert_eq!(
            is_delivered(&host, "a"),
            completion == DeliveryCompletion::Accepted
        );
        let out = submissions_for_agent(&mut host);
        assert_eq!(
            out.iter()
                .any(|submission| submission.batch.delegation_ids.contains(&"a".into())),
            completion == DeliveryCompletion::Rejected
        );
    }
}

fn submissions_for_agent(host: &mut TaskHost) -> Vec<Submission> {
    submissions(host.flush_delivery(&agent_chats(false), 7, true))
}

#[test]
fn task_host_agent_failed_reservation_never_returns_unpersisted_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = agent_delivery_host(&dir);
    let submission = submissions_for_agent(&mut host).pop().unwrap();
    let path = dir.path().join("tasks.json");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(host
        .reserve_agent_delivery(&submission, agent_recipient())
        .is_err());
    assert!(host.pending_agent_deliveries().is_empty());
    assert!(host.delivery_pending(7, submission.delivery));
    assert!(submissions_for_agent(&mut host).is_empty());
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, bytes).unwrap();
    let delivery = host
        .reserve_agent_delivery(&submission, agent_recipient())
        .unwrap();
    assert_eq!(
        reload_delivery_host(&dir).pending_agent_deliveries(),
        [delivery]
    );
}

#[test]
fn task_host_fenced_flush_preserves_manual_held_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = delivery_host(&dir, production(&dir), &["a"]);
    host.send_delegation(&chat(true), 7, "a", &[], false);
    assert!(host.delivery_held(7, "a"));
    let mut fenced = chat(false);
    fenced[0].remote = true;
    assert!(host.flush_delivery(&fenced, 7, false).is_empty());
    assert!(host
        .flush_delivery_where(&fenced, 7, false, |_| true)
        .is_empty());
    assert!(host.delivery_held(7, "a"));
    let out = submissions(host.flush_delivery(&chat(false), 7, false));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].batch.delegation_ids, ["a"]);
}

#[test]
fn task_host_agent_outbox_validates_persisted_identity_prompt_and_reservations() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = agent_delivery_host(&dir);
    host.durable_manual_agent_send(&agent_chats(true), 7, "a", &[], agent_recipient())
        .unwrap();
    let path = dir.path().join("tasks.json");
    let valid: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let cases = [
        ("/agent_outbox/0/id", json!("invalid")),
        ("/agent_outbox/0/prompt", json!(" ")),
        (
            "/agent_outbox/0/prompt",
            json!("x".repeat(crate::delegations::MAX_SEND_BYTES + 1)),
        ),
        ("/agent_outbox/0/delegation_ids", json!([])),
        ("/agent_outbox/0/delegation_ids", json!(["a", "a"])),
        ("/agent_outbox/0/delegation_ids", json!(["missing"])),
        ("/agent_outbox/0/recipient/session_uid", json!("not-a-uuid")),
        (
            "/agent_outbox/0/recipient/session_uid",
            json!(uuid::Uuid::new_v4().to_string()),
        ),
        ("/agent_outbox/0/recipient/agent_chat_id", json!(" ")),
        ("/agent_outbox/0/recipient/workspace", json!("other")),
        ("/agent_outbox/0/recipient/cwd", json!("relative")),
        ("/agent_outbox/0/recipient/cwd", json!("/other")),
    ];
    for (pointer, value) in cases {
        let mut document = valid.clone();
        *document.pointer_mut(pointer).unwrap() = value;
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(
            TaskStore::load(&path).is_err(),
            "accepted invalid {pointer}"
        );
    }
    let mut document = valid.clone();
    document["delegations"][0]["delivered"] = json!(true);
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    assert!(TaskStore::load(&path).is_err());
    let mut document = valid.clone();
    document["agent_outbox"][0]["recipient"]["claude_session_id"] = json!("");
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    assert!(TaskStore::load(&path).is_err());
    let mut document = valid.clone();
    document["delegations"][0]["parent"]["chat_session_id"] = json!("expected-session");
    document["agent_outbox"][0]["recipient"]["claude_session_id"] = json!("other-session");
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    assert!(TaskStore::load(&path).is_err());
    let mut document = valid.clone();
    let duplicate = document["agent_outbox"][0].clone();
    document["agent_outbox"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    assert!(TaskStore::load(&path).is_err());
    std::fs::write(&path, serde_json::to_vec(&valid).unwrap()).unwrap();
    assert_eq!(
        TaskStore::load(&path).unwrap().pending_agent_deliveries(),
        host.pending_agent_deliveries()
    );
}

#[test]
fn task_host_agent_manual_save_failure_preserves_held_intent_and_recipient_is_immutable() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = agent_delivery_host(&dir);
    host.send_delegation(&agent_chats(true), 7, "a", &[], false);
    let path = dir.path().join("tasks.json");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(host
        .durable_manual_agent_send(&agent_chats(true), 7, "a", &[], agent_recipient())
        .is_err());
    assert!(host.pending_agent_deliveries().is_empty());
    assert!(host.delivery_held(7, "a"));
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, bytes).unwrap();
    let delivery = host
        .durable_manual_agent_send(&agent_chats(true), 7, "a", &[], agent_recipient())
        .unwrap();
    assert!(!host.delivery_held(7, "a"));
    let mut different = agent_recipient();
    different.agent_chat_id = "another-agent-chat".into();
    assert!(host
        .durable_manual_agent_send(&agent_chats(false), 7, "a", &[], different)
        .is_err());
    assert_eq!(host.pending_agent_deliveries(), [delivery]);
}

#[test]
fn iced_task_access_read_only_projection_refuses_task_ingress() {
    let dir = tempfile::tempdir().unwrap();
    let (commands, _receiver) = command_channel();
    let mut host = TaskHost::read_only(None, production(&dir), commands, dir.path());
    let target = crate::session::Target {
        tab_id: 1,
        session_uid: "chat".into(),
        task_id: None,
        task_session_id: None,
    };
    let facts = crate::task_commands::TaskMutationFacts {
        sessions: vec![crate::session::State {
            target: target.clone(),
            control: crate::session::TurnControl::Terminal,
            task_live: false,
            last_tab: false,
        }],
        ..Default::default()
    };
    assert!(matches!(
        host.reduce_mutation(
            crate::task_commands::TaskMutationCommand {
                reply: None,
                mutation: crate::task_commands::TaskMutation::CloseSession {
                    target,
                    confirmed: false
                },
            },
            &facts
        )
        .action,
        Ok(crate::task_commands::TaskMutationAction::Session(
            crate::session::Effect::Close(_)
        ))
    ));
    for operation in [
        Op::Create(req(
            json!({"title": "t", "objective": "o", "repository_path": "/repo"}),
        )),
        Op::LaunchSession(req(json!({"task_id": "t"}))),
        Op::UpdateHandoff(req(json!({"task_id": "t", "summary": "s"}))),
        Op::MergePlanSet(req(json!({"entries": []}))),
        Op::RequestReview(req(json!({"target": "uncommitted"}))),
        Op::RequestConsult(req(json!({"brief": "b"}))),
        Op::DelegateTask(req(json!({"title": "t", "objective": "o"}))),
    ] {
        let (effect, pending) = dispatch(&host, operation, Some("caller"));
        assert!(effect.is_none());
        assert_eq!(wait(pending), Err(TASKS_READ_ONLY_NOTICE.into()));
    }
    assert!(!dir.path().join("tasks.json").exists());
}
