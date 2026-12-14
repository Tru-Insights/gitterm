use super::*;

const OLD: &str = "2026-12-13T00:00:00Z";
const RESTART: &str = "2026-12-14T00:00:00Z";

fn task(
    store: &mut TaskStore,
    root: &Path,
    id: &str,
    status: TaskLifecycle,
    pid: Option<u32>,
    session: bool,
) {
    let mut task = crate::delegation_test_support::test_task(id, root);
    task.lifecycle = TaskLifecycle::Ready;
    if session {
        task.sessions.push(TaskSessionRecord {
            task_session_id: id.to_string(),
            label: "Fixture".into(),
            harness: None,
            conversation: None,
            objective_delivery: ObjectiveDeliveryState::Delivered,
            launch_identity: pid.map(|pid| LaunchIdentity {
                pid,
                birth: "1".into(),
            }),
            worker: None,
            created_at: OLD.into(),
            updated_at: OLD.into(),
            extra: Default::default(),
        });
    }
    store.insert(task).unwrap();
    store
        .record_lifecycle_signal(id, status, None, OLD)
        .unwrap();
}

fn delegate(store: &mut TaskStore, root: &Path, id: &str) -> String {
    let delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: "parent".into(),
                chat_session_id: Some("parent-chat".into()),
                workspace: "Fixture".into(),
                cwd: root.into(),
            },
            child: DelegationChild::TaskSession {
                task_id: id.into(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Codex".into()),
                model: None,
                role: None,
            },
            brief: "Complete the fixture work".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        OLD,
    );
    let delegated = delegation.delegation_id.clone();
    store.insert_delegation(delegation).unwrap();
    store
        .attach_worker_session(&delegated, id, None, OLD)
        .unwrap();
    delegated
}

#[test]
fn december_worker_recovery_commits_once_and_can_recheck_a_live_fence() {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let december = [1156, 12785, 17107, 19140, 68605];
    let mut delegations = Vec::new();
    for pid in december {
        let id = pid.to_string();
        task(
            &mut store,
            root.path(),
            &id,
            TaskLifecycle::Running,
            Some(pid),
            true,
        );
        delegations.push(delegate(&mut store, root.path(), &id));
    }
    task(
        &mut store,
        root.path(),
        "live",
        TaskLifecycle::Running,
        Some(1000),
        true,
    );
    let live = delegate(&mut store, root.path(), "live");
    task(
        &mut store,
        root.path(),
        "missing",
        TaskLifecycle::Running,
        None,
        true,
    );
    task(
        &mut store,
        root.path(),
        "sessionless",
        TaskLifecycle::Running,
        None,
        false,
    );
    task(
        &mut store,
        root.path(),
        "queued",
        TaskLifecycle::Queued,
        None,
        false,
    );
    let queued_before = store.get("queued").unwrap().clone();
    let original_writes = store.write_count.load(std::sync::atomic::Ordering::Relaxed);

    let targets = store.worker_recovery_targets();
    assert_eq!(targets.len(), 8);
    assert!(!targets.iter().any(|target| target.task_id == "queued"));
    let observations = targets
        .into_iter()
        .map(|target| {
            let proof = match target.task_id.as_str() {
                "live" => WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::LiveWorker),
                "missing" => WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::MissingIdentity),
                "sessionless" => {
                    WorkerRecoveryEvidence::Fenced(WorkerRecoveryReason::MissingSession)
                }
                _ => {
                    assert!(december.contains(&target.identity.as_ref().unwrap().pid));
                    WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted)
                }
            };
            (target, proof)
        })
        .collect::<Vec<_>>();
    store
        .reconcile_worker_recovery(&observations, RESTART, true, || Ok(()))
        .unwrap();
    assert_eq!(
        store.write_count.load(std::sync::atomic::Ordering::Relaxed),
        original_writes + 1
    );
    for id in delegations {
        let row = store.delegation(&id).unwrap();
        assert_eq!(row.status, DelegationStatus::Interrupted);
        assert_eq!(
            row.result
                .as_ref()
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            RESTARTED
        );
    }
    assert_eq!(store.get("queued"), Some(&queued_before));
    assert_eq!(
        store.get("missing").unwrap().worker_recovery_fences[0].reason,
        WorkerRecoveryReason::MissingIdentity
    );
    assert_eq!(
        store.get("sessionless").unwrap().worker_recovery_fences[0].reason,
        WorkerRecoveryReason::MissingSession
    );
    let saved = std::fs::read(store.path()).unwrap();
    let path = store.path().to_owned();
    let mut reopened = TaskStore::load(path).unwrap();
    reopened
        .reconcile_worker_recovery(&observations, RESTART, true, || panic!("duplicate backup"))
        .unwrap();
    assert_eq!(std::fs::read(reopened.path()).unwrap(), saved);
    let target = reopened
        .worker_recovery_targets()
        .into_iter()
        .find(|row| row.task_id == "live")
        .unwrap();
    reopened
        .reconcile_worker_recovery(
            &[(
                target,
                WorkerRecoveryEvidence::Drained(WorkerExitDisposition::Interrupted),
            )],
            RESTART,
            false,
            || panic!("late receipt must not create another backup"),
        )
        .unwrap();
    assert!(reopened
        .get("live")
        .unwrap()
        .worker_recovery_fences
        .is_empty());
    assert_eq!(
        reopened.delegation(&live).unwrap().status,
        DelegationStatus::Interrupted
    );
}
