use super::*;
use crate::agentd::task_presence::tests::fixture_task;
use gitterm_core::{
    session,
    tasks::*,
    workspace_config::{initial_workspace, WorkspacesFile},
};

pub(in crate::agentd) fn stopped_task(id: usize, root: &Path) -> TaskRecord {
    let mut task = fixture_task(id, root, root.to_owned());
    task.lifecycle = TaskLifecycle::Stopped;
    task
}

pub(in crate::agentd) fn worker_round(task: &TaskRecord, stamp: &str) -> Delegation {
    Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: "10000000-0000-4000-8000-000000000001".into(),
                chat_session_id: None,
                workspace: task.workspace.name.clone(),
                cwd: task.repository.common_dir.parent().unwrap().into(),
            },
            child: DelegationChild::TaskSession {
                task_id: task.task_id.clone(),
                task_session_id: None,
                conversation: None,
                preset_name: None,
                model: None,
                role: None,
            },
            brief: "Fixture delegation".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        stamp,
    )
}

pub(in crate::agentd) fn end_worker_round(store: &mut TaskStore, task: &TaskRecord, stamp: &str) {
    let delegation = worker_round(task, stamp);
    let id = delegation.delegation_id.clone();
    store.insert_delegation(delegation).unwrap();
    store
        .set_delegation_status(
            &id,
            DelegationStatus::Failed {
                message: "Fixture worker stopped".into(),
            },
            stamp,
        )
        .unwrap();
}

#[test]
fn archive_age_uses_outcome_and_requires_a_valid_stop_time() {
    let root = tempfile::tempdir().unwrap();
    let mut task = stopped_task(0, root.path());
    task.lifecycle = TaskLifecycle::Failed;
    let exact = "2026-01-02T10:00:00Z";
    let now = "2026-01-03T10:00:00Z".parse().unwrap();
    let mut round = worker_round(&task, "2026-01-02T09:00:00Z");
    round.status = DelegationStatus::Interrupted;
    assert!(!worker_stopped_long_enough(&task, &round, now));

    for (stamp, eligible) in [
        (exact, true),
        ("2026-01-02T10:00:00.001Z", false),
        ("2026-01-04T10:00:00Z", false),
        ("invalid", false),
        ("", false),
    ] {
        round.result = Some(worker_outcome(stamp));
        round.updated_at = now.to_rfc3339();
        task.updated_at = now.to_rfc3339();
        assert_eq!(
            worker_stopped_long_enough(&task, &round, now),
            eligible,
            "{stamp}"
        );
    }

    round.time_limit_reached_at = Some(exact.into());
    assert!(worker_stopped_long_enough(&task, &round, now));
}

fn worker_outcome(stamp: &str) -> DelegationResult {
    DelegationResult {
        handoff: Some(TaskHandoff {
            summary: "Fixture worker outcome".into(),
            decisions: vec![],
            next_steps: vec![],
            blockers: vec![],
            updated_by_session_id: None,
            updated_at: stamp.into(),
        }),
        ..Default::default()
    }
}

fn record_attempt(task: &mut TaskRecord, start: &str, end: &str, session: &str) {
    task.attempts.push(TaskExecutionAttempt {
        attempt_id: "fixture-attempt".into(),
        executor: task.executor.clone(),
        harness: None,
        state: AttemptState::Interrupted,
        started_at: start.into(),
        ended_at: Some(end.into()),
        session_ref: Some(session.into()),
        failure: None,
        extra: Default::default(),
    });
}

#[test]
fn archive_age_accepts_an_interrupted_worker_with_a_different_attempt_session() {
    let root = tempfile::tempdir().unwrap();
    let mut task = stopped_task(0, root.path());
    let mut round = worker_round(&task, "2026-01-02T09:00:00Z");
    round.status = DelegationStatus::Interrupted;
    let DelegationChild::TaskSession {
        task_session_id, ..
    } = &mut round.child
    else {
        unreachable!();
    };
    *task_session_id = Some("fixture-session".into());
    record_attempt(
        &mut task,
        "2026-01-02T09:00:00Z",
        "2026-01-02T10:00:00Z",
        "different-session",
    );
    let now = "2026-02-03T10:00:00Z".parse().unwrap();
    assert!(worker_stopped_long_enough(&task, &round, now));
}

#[test]
fn archive_age_uses_the_latest_attempt_after_a_delegation_outcome() {
    let root = tempfile::tempdir().unwrap();
    let mut task = stopped_task(0, root.path());
    let mut round = worker_round(&task, "2026-01-02T09:00:00Z");
    round.status = DelegationStatus::Completed;
    round.result = Some(worker_outcome("2026-01-02T10:00:00Z"));
    record_attempt(
        &mut task,
        "2026-01-05T09:00:00Z",
        "2026-01-05T10:00:00Z",
        "later-session",
    );
    let now = "2026-02-03T10:00:00Z".parse().unwrap();
    assert!(worker_stopped_long_enough(&task, &round, now));
    task.attempts[0].ended_at = Some("2026-02-03T09:00:00Z".into());
    assert!(!worker_stopped_long_enough(&task, &round, now));
    task.attempts[0].ended_at = Some("2026-02-04T00:00:00Z".into());
    assert!(!worker_stopped_long_enough(&task, &round, now));
    task.attempts[0].ended_at = Some("malformed".into());
    assert!(!worker_stopped_long_enough(&task, &round, now));
    task.attempts[0].ended_at = Some("2026-01-03T10:00:00Z".into());
    assert!(!worker_stopped_long_enough(&task, &round, now));
}

#[test]
fn archive_stopped_safety_checks_each_busy_source() {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let stamp = "2026-01-01T00:00:00Z";
    for id in 0..9 {
        let mut task = stopped_task(id, root.path());
        task.lifecycle = TaskLifecycle::Failed;
        if matches!(id, 2 | 8) {
            task.sessions.push(TaskSessionRecord {
                task_session_id: format!("fixture-session-{id}"),
                label: "Fixture session".into(),
                harness: None,
                conversation: None,
                objective_delivery: Default::default(),
                launch_identity: None,
                worker: (id == 8).then(|| {
                    Box::new(WorkerSessionFacts {
                        guarded: true,
                        ..Default::default()
                    })
                }),
                extra: Default::default(),
                created_at: stamp.into(),
                updated_at: stamp.into(),
            });
        }
        if id == 7 {
            task.worker_recovery_fences.push(WorkerRecoveryFence {
                session_id: None,
                delegation_id: None,
                reason: WorkerRecoveryReason::MissingIdentity,
            });
        }
        store.insert(task.clone()).unwrap();
        if matches!(id, 5 | 6) {
            let mut delegation = worker_round(&task, stamp);
            delegation.worker_recovery_required = id == 6;
            let delegation_id = delegation.delegation_id.clone();
            store.insert_delegation(delegation).unwrap();
            if id == 6 {
                store
                    .set_delegation_status(&delegation_id, DelegationStatus::Interrupted, stamp)
                    .unwrap();
            }
        }
    }

    let mut workspace = initial_workspace(root.path());
    workspace.tabs[0].task_id = Some("fixture-1".into());
    let mut tab = workspace.tabs[0].clone();
    tab.task_id = None;
    tab.task_session_id = Some("fixture-session-2".into());
    workspace.tabs.push(tab);
    let workspaces = WorkspacesFile {
        workspaces: vec![workspace],
        ..Default::default()
    };
    let workers = [session::State {
        target: session::Target {
            tab_id: 0,
            session_uid: "fixture-worker".into(),
            task_id: Some("fixture-3".into()),
            task_session_id: None,
        },
        control: session::TurnControl::Terminal,
        task_live: true,
        last_tab: false,
    }];
    let queue = [gitterm_core::task_host::QueuedTaskLaunch {
        limit_label: None,
        task_id: "fixture-4".into(),
        preset_idx: None,
        origin: gitterm_core::task_commands::TaskLaunchOrigin::User,
        user_model_choice: false,
        worker_model_choice: false,
        caller_guard: None,
    }];
    let (eligible, busy) = select_stopped_tasks(&store, &workspaces, &workers, &queue, |_| true);
    assert_eq!(busy, 8);
    assert_eq!(
        eligible
            .iter()
            .map(|task| task.task_id.as_str())
            .collect::<Vec<_>>(),
        ["fixture-0"]
    );
}

#[test]
fn archive_automatic_batch_commits_workers_that_pass_the_gate() {
    let root = tempfile::tempdir().unwrap();
    let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
    let refused = stopped_task(0, root.path());
    let accepted = stopped_task(1, root.path());
    store.insert(refused.clone()).unwrap();
    store.insert(accepted.clone()).unwrap();
    let mut failures = Vec::new();
    let updates = archive_updates(
        vec![&refused, &accepted],
        "2026-02-03T10:00:00Z",
        |action| match action {
            TaskMutationAction::ArchiveTask { task_id } if task_id == &refused.task_id => {
                Err("Fixture gate refused".into())
            }
            _ => Ok(()),
        },
        |id, failure| failures.push((id.to_owned(), failure)),
    );
    assert!(
        matches!(&failures[..], [(id, ArchiveCheckFailure::Service(_))] if id == &refused.task_id)
    );
    assert_eq!(
        commit_automatic_archives(Some(&mut store), updates).unwrap(),
        1
    );
    assert_eq!(store.get(&refused.task_id), Some(&refused));
    assert_eq!(
        store.get(&accepted.task_id).unwrap().lifecycle,
        TaskLifecycle::Archived
    );
}
