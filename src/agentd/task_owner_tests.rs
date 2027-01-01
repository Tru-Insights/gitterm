//! S5 acceptance: all roots and repositories are disposable fixtures.
use super::super::protocol::v6::*;
use super::*;
use gitterm_core::{
    state_lock::{StateLock, TASK_LOCK_FILE},
    task_mcp::{CreateTaskRequest, GetTaskRequest, TaskControlOperation},
    tasks::*,
};
use std::time::Duration;
use tokio_stream::StreamExt;

fn request<T>(value: T) -> Request<T> {
    let mut request = Request::new(value);
    request
        .metadata_mut()
        .insert("authorization", "Bearer owner-token".parse().unwrap());
    request
        .extensions_mut()
        .insert(tonic::transport::server::TcpConnectInfo {
            local_addr: None,
            remote_addr: Some("127.0.0.1:1234".parse().unwrap()),
        });
    request
}

fn service(root: &Path, agent: &Path) -> GitTermAgentService {
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(root.into())
        .with_local_host(agent, "owner-token".into())
        .unwrap();
    #[cfg(target_os = "macos")]
    service
        .local
        .as_ref()
        .unwrap()
        .0
        .install_catalog_fixture(root, agent);
    service.with_task_host(agent).unwrap()
}
fn hello() -> TaskHostHello {
    TaskHostHello {
        ..Default::default()
    }
}
const FIXTURE_PARENT_UID: &str = "10000000-0000-4000-8000-000000000001";
fn git(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn archive_finished_rechecks_the_folder_at_action_time() {
    use super::super::task_presence::tests::fixture_task;

    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let workspace = desktop.path().canonicalize().unwrap();
    let restored = workspace.join("restored");
    let missing = workspace.join("missing");
    let document = TaskStoreDocument {
        tasks: vec![
            fixture_task(0, &workspace, restored.clone()),
            fixture_task(1, &workspace, missing),
        ],
        ..Default::default()
    };
    std::fs::write(
        workspace.join("tasks.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    let service = service(&workspace, agent.path());
    let scope = TaskWorkspaceScope {
        dir: workspace.to_str().unwrap().into(),
        root: workspace.to_str().unwrap().into(),
        remote_id: None,
    };
    let mut watch = service
        .watch_tasks(request(WatchTasksRequest {
            presence: Some(scope.clone()),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let missing = tokio::time::timeout(Duration::from_secs(5), watch.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .task_presence
        .unwrap();
    assert!(missing.replace);
    assert_eq!(missing.rows.len(), 2);
    std::fs::create_dir(restored).unwrap();

    let action = HostActionRequest {
        action: Some(host_action_request::Action::ArchiveFinishedTasks(
            ArchiveFinishedTasksAction {
                workspace: Some(scope),
                stopped_task_ids: Vec::new(),
            },
        )),
    };
    assert_eq!(
        service
            .host_action(Request::new(action.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let receipt = service
        .host_action(request(action))
        .await
        .unwrap()
        .into_inner();
    let result: serde_json::Value = serde_json::from_str(&receipt.result_json).unwrap();
    assert_eq!(result["archived"], serde_json::json!(["fixture-1"]));
    assert_eq!(result["errors"], serde_json::json!([]));
    let owner = service.task_host().unwrap();
    let actual = TaskStore::load_read_only(owner.task_store_path()).unwrap();
    assert_eq!(
        actual.get("fixture-0").unwrap().lifecycle,
        TaskLifecycle::Completed
    );
    assert_eq!(
        actual.get("fixture-1").unwrap().lifecycle,
        TaskLifecycle::Archived
    );
    drop(watch);
    owner.shutdown().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn archive_stopped_is_scoped_atomic_and_retry_safe() {
    use super::super::task_presence::tests::fixture_task;
    use gitterm_core::workspace_config::{initial_workspace, WorkspacesFile};

    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let workspace = desktop.path().canonicalize().unwrap();
    let checkout = workspace.join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let sentinel = checkout.join("transcript.txt");
    std::fs::write(&sentinel, "fixture history").unwrap();
    let uid = "10000000-0000-4000-8000-000000000002";
    let sibling_uid = "10000000-0000-4000-8000-000000000003";
    let mut catalog_row = initial_workspace(&workspace);
    catalog_row.name = "Fixture".into();
    catalog_row.workspace_uid = Some(uid.into());
    catalog_row.tabs[0].session_uid = Some("10000000-0000-4000-8000-000000000004".into());
    catalog_row.tabs[0].task_id = Some("fixture-150".into());
    catalog_row.tabs[0].task_session_id = Some("fixture-open-session".into());
    let mut parked = catalog_row.clone();
    parked.name = "Parked fixture".into();
    parked.workspace_uid = Some(sibling_uid.into());
    parked.active = false;
    parked.tabs[0].session_uid = Some("10000000-0000-4000-8000-000000000005".into());
    parked.tabs[0].task_id = Some("fixture-0".into());
    parked.tabs[0].task_session_id = Some("fixture-parked-session".into());
    let mut running_park = parked.clone();
    running_park.name = "Running park fixture".into();
    running_park.workspace_uid = Some("10000000-0000-4000-8000-000000000006".into());
    running_park.tabs[0].session_uid = Some("10000000-0000-4000-8000-000000000007".into());
    running_park.tabs[0].task_id = Some("fixture-1000".into());
    running_park.tabs[0].task_session_id = Some("fixture-running-park-session".into());
    running_park.extra.insert(
        "running_park_id".into(),
        "10000000-0000-4000-8000-000000000008".into(),
    );
    let catalog = WorkspacesFile {
        workspaces: vec![catalog_row, parked, running_park],
        ..Default::default()
    };
    std::fs::write(
        workspace.join("workspaces.json"),
        serde_json::to_vec(&catalog).unwrap(),
    )
    .unwrap();

    let fixture = |id, lifecycle| {
        let mut task = fixture_task(id, &workspace, checkout.clone());
        // Most saved tasks have no uid and carry the repository's name.
        task.workspace.name = "some-repository".into();
        task.workspace_uid = (id % 3 == 0).then(|| uid.into());
        task.lifecycle = lifecycle;
        if matches!(
            lifecycle,
            TaskLifecycle::WaitingForInput | TaskLifecycle::Queued
        ) {
            task.active_attempt_id = Some(format!("attempt-{id}"));
            task.attempts.push(TaskExecutionAttempt {
                attempt_id: format!("attempt-{id}"),
                executor: task.executor.clone(),
                harness: None,
                state: if lifecycle == TaskLifecycle::Queued {
                    AttemptState::Queued
                } else {
                    AttemptState::WaitingForInput
                },
                started_at: task.created_at.clone(),
                ended_at: None,
                session_ref: None,
                failure: None,
                extra: Default::default(),
            });
        }
        task
    };
    let mut tasks: Vec<_> = (0..149)
        .map(|id| {
            fixture(
                id,
                match id {
                    0 => TaskLifecycle::Failed,
                    id if id % 2 == 0 => TaskLifecycle::Stopped,
                    _ => TaskLifecycle::Interrupted,
                },
            )
        })
        .chain((157..1000).map(|id| fixture(id, TaskLifecycle::Completed)))
        .collect();
    let mut sibling = fixture(154, TaskLifecycle::Stopped);
    sibling.workspace_uid = Some(sibling_uid.into());
    tasks.push(sibling);
    tasks.push(fixture(1000, TaskLifecycle::Stopped));
    let document = TaskStoreDocument {
        tasks,
        ..Default::default()
    };
    std::fs::write(
        workspace.join("tasks.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();

    let service = service(&workspace, agent.path());
    let owner = service.task_host().unwrap();
    let (before, delegation_records) = owner
        .update_test_task_store(|store| {
            let now = "2026-01-01T00:00:00Z";
            store
                .insert(fixture(149, TaskLifecycle::WaitingForInput))
                .unwrap();
            store
                .insert(fixture(150, TaskLifecycle::WaitingForInput))
                .unwrap();
            let mut queued = fixture(151, TaskLifecycle::Queued);
            queued.worker_recovery_fences.push(WorkerRecoveryFence {
                session_id: None,
                delegation_id: None,
                reason: WorkerRecoveryReason::MissingIdentity,
            });
            store.insert(queued).unwrap();
            store.insert(fixture(152, TaskLifecycle::Stopped)).unwrap();
            store.insert(fixture(155, TaskLifecycle::Stopped)).unwrap();
            store
                .insert(fixture(156, TaskLifecycle::Interrupted))
                .unwrap();
            let mut draining = fixture(153, TaskLifecycle::Interrupted);
            draining.sessions.push(TaskSessionRecord {
                task_session_id: "fixture-draining".into(),
                label: "Draining worker".into(),
                harness: None,
                conversation: None,
                objective_delivery: Default::default(),
                launch_identity: None,
                worker: Some(Box::new(WorkerSessionFacts {
                    guarded: true,
                    ..Default::default()
                })),
                extra: Default::default(),
                created_at: now.into(),
                updated_at: now.into(),
            });
            store.insert(draining).unwrap();
            let mut held = fixture(1001, TaskLifecycle::Stopped);
            held.worker_recovery_fences.push(WorkerRecoveryFence {
                session_id: None,
                delegation_id: None,
                reason: WorkerRecoveryReason::MissingIdentity,
            });
            store.insert(held).unwrap();
            let mut manual = fixture(1002, TaskLifecycle::Stopped);
            manual.created_by = Some(TaskCreator {
                kind: TaskCreatorKind::Manual,
                session_id: None,
                harness_label: None,
                created_at: now.into(),
            });
            store.insert(manual).unwrap();
            store.insert(fixture(1003, TaskLifecycle::Stopped)).unwrap();
            for task in (0..=157).chain(1000..=1002) {
                let status = match task {
                    152 => DelegationStatus::Running,
                    155 => DelegationStatus::Requested,
                    157 => DelegationStatus::Completed,
                    _ => DelegationStatus::Interrupted,
                };
                let mut delegation = Delegation::new_requested(
                    NewDelegation {
                        kind: DelegationKind::Implement,
                        parent: DelegationParent {
                            session_uid: if task == 154 {
                                "fixture-other-chat"
                            } else {
                                FIXTURE_PARENT_UID
                            }
                            .into(),
                            chat_session_id: None,
                            workspace: "Fixture".into(),
                            cwd: workspace.clone(),
                        },
                        child: DelegationChild::TaskSession {
                            task_id: format!("fixture-{task}"),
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
                    now,
                );
                if status == DelegationStatus::Running {
                    delegation.status = status.clone();
                }
                let id = delegation.delegation_id.clone();
                store.insert_delegation(delegation).unwrap();
                match status {
                    DelegationStatus::Interrupted => {
                        store.set_delegation_status(&id, status, now).unwrap()
                    }
                    DelegationStatus::Completed => store
                        .complete_delegation(
                            &id,
                            DelegationResult {
                                handoff: Some(TaskHandoff {
                                    summary: "Fixture worker finished".into(),
                                    decisions: vec![],
                                    next_steps: vec![],
                                    blockers: vec![],
                                    updated_by_session_id: None,
                                    updated_at: now.into(),
                                }),
                                ..Default::default()
                            },
                            now,
                        )
                        .unwrap(),
                    _ => {}
                }
            }
            (store.tasks().to_vec(), store.delegations().to_vec())
        })
        .await;

    let commits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = commits.clone();
    owner
        .update_test_task_store(|store| {
            store.add_commit_observer(move |_, tasks, delegations| {
                observed
                    .lock()
                    .unwrap()
                    .push((tasks.len(), delegations.len()));
            });
        })
        .await;

    // The first entry cannot be promoted until recovery. The second has an
    // interrupted lifecycle but still has a deferred launch in the queue.
    owner.queue_test_task("fixture-151").await;
    owner.queue_test_task("fixture-156").await;
    let mut watch = service
        .watch_tasks(request(WatchTasksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let expected_revision = owner.update_test_task_store(|store| store.revision()).await;
    // Wait for the agent's worker snapshot to pick up the fixture writes.
    let seed = watch.next().await.unwrap().unwrap();
    assert_eq!(seed.store_revision, expected_revision);

    let request_action = |stopped_task_ids| HostActionRequest {
        action: Some(host_action_request::Action::ArchiveFinishedTasks(
            ArchiveFinishedTasksAction {
                workspace: None,
                stopped_task_ids,
            },
        )),
    };
    for ids in [
        vec![],
        vec!["fixture-0".into(), "unknown".into()],
        vec!["fixture-0".into(), "fixture-1002".into()],
        vec!["fixture-0".into(), "fixture-1003".into()],
        vec!["fixture-0".into(); 4097],
    ] {
        assert!(service
            .host_action(request(request_action(ids)))
            .await
            .is_err());
    }
    assert!(commits.lock().unwrap().is_empty());
    let action = request_action(
        (0..=157)
            .filter(|id| *id != 154)
            .chain(1000..=1001)
            .map(|id| format!("fixture-{id}"))
            .collect(),
    );
    let submit = |action| async {
        let reply = service
            .host_action(request(action))
            .await
            .unwrap()
            .into_inner();
        serde_json::from_str::<serde_json::Value>(&reply.result_json).unwrap()
    };
    let archived = submit(action.clone()).await;
    let expected_ids: Vec<_> = (0..150).map(|id| format!("fixture-{id}")).collect();
    assert_eq!(archived["archived"], serde_json::json!(expected_ids));
    assert!(archived["errors"][0]
        .as_str()
        .unwrap()
        .starts_with("7 workers"));
    assert_eq!(
        archived["errors"][1],
        "Some requested workers are no longer stopped."
    );
    let change = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = watch.next().await.unwrap().unwrap();
            if event.store_revision != seed.store_revision {
                break event;
            }
        }
    })
    .await
    .unwrap();
    let delta = change.durable_changes.unwrap();
    assert_eq!(delta.tasks.len(), 150);
    assert!(delta.delegations.is_empty());
    let actual = TaskStore::load_read_only(owner.task_store_path()).unwrap();
    assert_eq!(actual.delegations(), delegation_records);
    for old in before {
        let new = actual.get(&old.task_id).unwrap();
        if archived["archived"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == &old.task_id)
        {
            assert_eq!(new.lifecycle, TaskLifecycle::Archived);
            assert_eq!(new.worktree, old.worktree);
            assert_eq!(new.branch, old.branch);
            assert_eq!(new.sessions, old.sessions);
        } else {
            assert_eq!(new, &old);
        }
    }
    assert_eq!(
        actual.get("fixture-149").unwrap().attempts[0].state,
        AttemptState::Stopped
    );
    assert_eq!(
        std::fs::read_to_string(sentinel).unwrap(),
        "fixture history"
    );

    let repeat = submit(action).await;
    assert_eq!(repeat["archived"], serde_json::json!([]));
    assert!(repeat["errors"][0]
        .as_str()
        .unwrap()
        .starts_with("7 workers"));
    assert_eq!(
        owner.update_test_task_store(|store| store.revision()).await,
        change.store_revision
    );
    let restart = service
        .host_action(request(HostActionRequest {
            action: Some(host_action_request::Action::LaunchFromUi(
                LaunchFromUiAction {
                    task_id: "fixture-0".into(),
                    preset_name: None,
                },
            )),
        }))
        .await
        .unwrap_err();
    assert!(restart
        .message()
        .contains("Archived tasks cannot start workers"));
    assert_eq!(*commits.lock().unwrap(), [(150, 0)]);
    drop(watch);
    owner.shutdown().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn archive_old_workers_is_batched_global_and_retry_safe() {
    use super::super::task_panel::archive_tests::{end_worker_round, stopped_task};

    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let root = desktop.path().canonicalize().unwrap();
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(root.clone())
        .with_local_host(agent.path(), "owner-token".into())
        .unwrap()
        .with_task_host(agent.path())
        .unwrap();
    let owner = service.task_host().unwrap();
    let now = chrono::Utc::now();
    let boundary = (now - chrono::TimeDelta::hours(24)).to_rfc3339();
    let recent = (now - chrono::TimeDelta::hours(23)).to_rfc3339();
    let now = now.to_rfc3339();
    let old = "2026-01-02T00:00:00Z";
    let sentinel = root.join("fixture-history.txt");
    std::fs::write(&sentinel, "preserved").unwrap();
    let commits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = commits.clone();
    let (tasks, delegations, revision) = owner
        .update_test_task_store(|store| {
            for id in 0..9 {
                let mut task = stopped_task(id, &root);
                if matches!(id, 0 | 8) {
                    task.lifecycle = TaskLifecycle::Failed;
                }
                task.workspace_uid = Some(format!("10000000-0000-4000-8000-{id:012}"));
                task.updated_at = if id == 3 { old.into() } else { now.clone() };
                if id == 3 {
                    task.attempts.push(TaskExecutionAttempt {
                        attempt_id: "manual-attempt".into(),
                        executor: task.executor.clone(),
                        harness: None,
                        state: AttemptState::Stopped,
                        started_at: task.created_at.clone(),
                        ended_at: Some(old.into()),
                        session_ref: None,
                        failure: None,
                        extra: Default::default(),
                    });
                }
                if id == 7 {
                    task.created_by = Some(TaskCreator {
                        kind: TaskCreatorKind::Manual,
                        session_id: None,
                        harness_label: None,
                        created_at: task.created_at.clone(),
                    });
                }
                store.insert(task.clone()).unwrap();
                match id {
                    0 => end_worker_round(store, &task, &boundary),
                    2 | 3 => {} // Person-made tasks, including one stopped for days.
                    4 => {
                        end_worker_round(store, &task, old);
                        end_worker_round(store, &task, &now);
                    }
                    5 => {
                        end_worker_round(store, &task, old);
                        end_worker_round(store, &task, "malformed outcome");
                    }
                    6 => {
                        end_worker_round(store, &task, &now);
                        end_worker_round(store, &task, old);
                    }
                    8 => end_worker_round(store, &task, &recent),
                    _ => end_worker_round(store, &task, old),
                }
            }
            store.add_commit_observer(move |_, tasks, delegations| {
                observed
                    .lock()
                    .unwrap()
                    .push((tasks.len(), delegations.len()));
            });
            (
                store.tasks().to_vec(),
                store.delegations().to_vec(),
                store.revision(),
            )
        })
        .await;

    assert!(matches!(
        owner.archive_old_workers().await,
        Err(super::super::task_panel::AutomaticArchiveError::CatalogUnavailable(_))
    ));
    assert!(commits.lock().unwrap().is_empty());
    assert_eq!(
        owner.update_test_task_store(|store| store.revision()).await,
        revision
    );
    service
        .local
        .as_ref()
        .unwrap()
        .0
        .install_catalog_fixture(&root, agent.path());

    let mut watch = service
        .watch_tasks(request(WatchTasksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    tokio::time::timeout(Duration::from_secs(5), async {
        while watch.next().await.unwrap().unwrap().store_revision != revision {}
    })
    .await
    .unwrap();
    assert_eq!(owner.archive_old_workers().await.unwrap(), 3);
    let change = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = watch.next().await.unwrap().unwrap();
            if event.store_revision > revision {
                break event;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(change.durable_changes.unwrap().tasks.len(), 3);
    let actual = TaskStore::load_read_only(owner.task_store_path()).unwrap();
    assert_eq!(actual.delegations(), delegations);
    for (id, before) in tasks.iter().enumerate() {
        let after = actual.get(&before.task_id).unwrap();
        if matches!(id, 0 | 1 | 6) {
            assert_eq!(after.lifecycle, TaskLifecycle::Archived);
            assert_eq!(after.worktree, before.worktree);
            assert_eq!(after.branch, before.branch);
            assert_eq!(after.sessions, before.sessions);
        } else {
            assert_eq!(after, before);
        }
    }
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "preserved");
    assert_eq!(owner.archive_old_workers().await.unwrap(), 0);
    assert_eq!(
        owner.update_test_task_store(|store| store.revision()).await,
        change.store_revision
    );
    assert_eq!(*commits.lock().unwrap(), [(3, 0)]);
    owner.shutdown().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn archive_startup_waits_for_task_ownership() {
    use super::super::task_panel::archive_tests::{end_worker_round, stopped_task};

    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let root = desktop.path();
    let mut store = TaskStore::load(root.join("tasks.json")).unwrap();
    let task = stopped_task(0, root);
    store.insert(task.clone()).unwrap();
    end_worker_round(&mut store, &task, "2026-01-02T00:00:00Z");
    let held = StateLock::acquire_named(root, TASK_LOCK_FILE).unwrap();
    let service = service(root, agent.path());
    assert!(service.task_host().is_none());
    let stopping = tokio_util::sync::CancellationToken::new();
    let retry = tokio::spawn(
        service
            .clone()
            .retry_task_host(agent.path().into(), stopping),
    );
    drop(held);
    tokio::time::timeout(Duration::from_secs(8), retry)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let owner = service.task_host().unwrap();
    let actual = TaskStore::load_read_only(owner.task_store_path()).unwrap();
    assert_eq!(
        actual.get(&task.task_id).unwrap().lifecycle,
        TaskLifecycle::Archived
    );
    owner.shutdown().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test(start_paused = true)]
async fn archive_startup_retries_until_catalog_appears() {
    use super::super::task_panel::{
        archive_tests::{end_worker_round, stopped_task},
        AutomaticArchiveError,
    };

    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let root = desktop.path().canonicalize().unwrap();
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(root.clone())
        .with_local_host(agent.path(), "owner-token".into())
        .unwrap()
        .with_task_host(agent.path())
        .unwrap();
    let owner = service.task_host().unwrap();
    let task = stopped_task(0, &root);
    owner
        .update_test_task_store(|store| {
            store.insert(task.clone()).unwrap();
            end_worker_round(store, &task, "2026-01-02T00:00:00Z");
        })
        .await;

    let startup = service
        .clone()
        .retry_task_host(agent.path().into(), Default::default());
    tokio::pin!(startup);
    assert!(futures_util::poll!(&mut startup).is_pending());
    // This request follows the first startup pass on the same task loop.
    assert!(matches!(
        owner.archive_old_workers().await,
        Err(AutomaticArchiveError::CatalogUnavailable(_))
    ));
    assert!(futures_util::poll!(&mut startup).is_pending());
    service
        .local
        .as_ref()
        .unwrap()
        .0
        .install_catalog_fixture(&root, agent.path());
    tokio::time::timeout(Duration::from_secs(10), startup)
        .await
        .unwrap()
        .unwrap();
    let actual = TaskStore::load_read_only(owner.task_store_path()).unwrap();
    assert_eq!(
        actual.get(&task.task_id).unwrap().lifecycle,
        TaskLifecycle::Archived
    );
    owner.shutdown().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn archive_startup_releases_pre_boot_recovery_then_archives_once() {
    use super::super::task_panel::archive_tests::{stopped_task, worker_round};
    use std::{fs, os::unix::fs::MetadataExt};

    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let root = desktop.path().canonicalize().unwrap();
    let idle = root.join("idle");
    let occupied = root.join("occupied");
    fs::create_dir(&idle).unwrap();
    fs::create_dir(&occupied).unwrap();
    let mut process = tokio::process::Command::new("/bin/sleep")
        .arg("60")
        .current_dir(&occupied)
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut document = TaskStoreDocument::default();
    let old = "2000-01-01T00:00:00Z";
    for (id, checkout) in [&idle, &occupied].into_iter().enumerate() {
        let mut task = stopped_task(id, &root);
        task.lifecycle = TaskLifecycle::Failed;
        task.worktree.path = Some(checkout.clone());
        task.attempts.push(TaskExecutionAttempt {
            attempt_id: format!("attempt-{id}"),
            executor: ExecutorTarget::Local,
            harness: None,
            state: AttemptState::Failed,
            started_at: old.into(),
            ended_at: Some(old.into()),
            session_ref: None,
            failure: None,
            extra: Default::default(),
        });
        let mut delegation = worker_round(&task, old);
        delegation.status = DelegationStatus::Interrupted;
        delegation.worker_recovery_required = true;
        task.worker_recovery_fences.push(WorkerRecoveryFence {
            session_id: None,
            delegation_id: Some(delegation.delegation_id.clone()),
            reason: WorkerRecoveryReason::MissingSession,
        });
        document.tasks.push(task);
        document.delegations.push(delegation);
    }
    fs::write(
        root.join("tasks.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    let (archivable, busy) = (&document.tasks[0].task_id, &document.tasks[1].task_id);
    let task_service = service(&root, agent.path());
    let owner = task_service.task_host().unwrap();
    let store_path = owner.task_store_path().to_owned();
    let recovered = TaskStore::load_read_only(&store_path).unwrap();
    let holds = &recovered.get(archivable).unwrap().worker_recovery_fences;
    assert!(holds.is_empty(), "idle checkout still held: {holds:?}");
    let delegation = &recovered.delegations()[0];
    assert!(!delegation.worker_recovery_required);
    assert!(delegation.result.is_none());
    assert!(!delegation.has_result());
    assert_eq!(delegation.updated_at, document.delegations[0].updated_at);
    assert!(recovered.pending_agent_deliveries().is_empty());
    assert_eq!(
        recovered.get(archivable).unwrap().lifecycle,
        TaskLifecycle::Failed
    );
    assert!(matches!(
        recovered.get(busy).unwrap().worker_recovery_fences[0].reason,
        WorkerRecoveryReason::CheckoutInUse { pid, .. } if Some(pid) == process.id()
    ));
    task_service
        .clone()
        .retry_task_host(agent.path().into(), Default::default())
        .await
        .unwrap();
    let archived = TaskStore::load_read_only(&store_path).unwrap();
    assert_eq!(
        archived.get(archivable).unwrap().lifecycle,
        TaskLifecycle::Archived
    );
    assert_eq!(
        archived.get(archivable).unwrap().attempts[0]
            .ended_at
            .as_deref(),
        Some(old)
    );
    assert_eq!(&archived.delegations()[0], delegation);
    assert_eq!(archived.get(busy).unwrap().lifecycle, TaskLifecycle::Failed);
    owner.shutdown().await.unwrap();

    let saved = fs::metadata(&store_path).unwrap();
    let task_service = task_service.with_task_host(agent.path()).unwrap();
    let restarted = task_service.task_host().unwrap();
    assert!(!Arc::ptr_eq(&owner, &restarted));
    task_service
        .retry_task_host(agent.path().into(), Default::default())
        .await
        .unwrap();
    let after = fs::metadata(&store_path).unwrap();
    assert_eq!(after.ino(), saved.ino());
    assert_eq!(after.modified().unwrap(), saved.modified().unwrap());
    restarted.shutdown().await.unwrap();
    process.kill().await.unwrap();
}

#[tokio::test]
async fn cutover_needs_both_source_locks_and_the_destination_lease() {
    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let source = desktop.path().join("tasks.json");
    let bytes = serde_json::to_vec(&TaskStoreDocument::default()).unwrap();
    std::fs::write(&source, &bytes).unwrap();
    for (root, name) in [
        (desktop.path(), gitterm_core::state_lock::LOCK_FILE),
        (desktop.path(), TASK_LOCK_FILE),
        (agent.path(), TASK_LOCK_FILE),
    ] {
        let held = StateLock::acquire_named(root, name).unwrap();
        let refused = service(desktop.path(), agent.path());
        assert!(
            refused.task_host().is_none(),
            "started while {root:?}/{name} was held"
        );
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
        assert!(!agent.path().join("tasks.json").exists());
        drop(held);
    }

    let started = service(desktop.path(), agent.path());
    let owner = started.task_host().unwrap();
    assert!(!source.exists());
    let migrated = agent.path().join("tasks.json");
    let active = TaskStore::load_read_only(&migrated).unwrap();
    assert!(!active.needs_worker_recovery_migration());
    assert!(active.tasks().is_empty());
    let backups: Vec<_> = std::fs::read_dir(agent.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".task-store-before-worker-recovery-v1-")
        })
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read(&backups[0]).unwrap(), bytes);
    let migrated_bytes = std::fs::read(&migrated).unwrap();
    // The live first agent holds the workspace catalog, so a second agent on
    // this store cannot take it (in production it fails startup there). Build
    // this one without the catalog to check that the task host also refuses.
    let refused = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(desktop.path().into())
        .with_local_host(agent.path(), "owner-token".into())
        .unwrap()
        .with_task_host(agent.path())
        .unwrap();
    assert!(refused.task_host().is_none());
    assert_eq!(std::fs::read(&migrated).unwrap(), migrated_bytes);
    for root in [desktop.path(), agent.path()] {
        assert!(StateLock::try_acquire(root, TASK_LOCK_FILE)
            .unwrap()
            .is_none());
    }
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn takes_lock_archives_source_advertises_snapshot_and_shutdown_releases() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let bytes = serde_json::to_vec(&TaskStoreDocument::default()).unwrap();
    std::fs::write(root.path().join("tasks.json"), &bytes).unwrap();
    // A marker from a killed prior owner is detected and retained until clean shutdown.
    std::fs::write(agent.path().join(".task-host-running"), "prior").unwrap();
    let service = service(root.path(), agent.path());
    let owner = service.task_host().unwrap();
    assert!(StateLock::try_acquire(root.path(), TASK_LOCK_FILE)
        .unwrap()
        .is_none());
    let second_agent = tempfile::tempdir().unwrap();
    let second = self::service(root.path(), second_agent.path());
    assert!(second.task_host().is_none());
    assert!(!second_agent.path().join(".task-host-running").exists());
    assert!(!second_agent.path().join("mcp-tokens.json").exists());
    assert!(second.task_status.read().unwrap().error.contains("busy"));
    assert!(!root.path().join("tasks.json").exists());
    assert_eq!(
        std::fs::read(root.path().join("tasks.pre-agent.json")).unwrap(),
        bytes
    );
    let handshake = service
        .handshake(Request::new(HandshakeRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(handshake.owns_tasks);
    assert_eq!(handshake.task_activity, 0);
    assert!(handshake.capabilities.contains(&"task_host".into()));
    assert_eq!(
        service
            .task_control(Request::new(TaskControlRequest::default()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let local = &service.local.as_ref().unwrap().0;
    let (send, mut events) = tokio::sync::mpsc::unbounded_channel();
    let browser_link = local.register_link(hello(), send, true).unwrap();
    local.snapshot();
    let link_generation = loop {
        if let Some(task_host_event::Message::ReplayDone(replayed)) =
            events.recv().await.unwrap().unwrap().message
        {
            break replayed.link_generation;
        }
    };
    local.ready().unwrap();
    let browser_request = || BrowserUiRequest {
        request_json: serde_json::to_string(
            &gitterm_browser::browser_mcp::BrowserUiRequest::Snapshot {
                mode: gitterm_browser::browser_mcp::BrowserSnapshotMode::Display,
                labels: Default::default(),
                callers: vec![],
                link_generation: link_generation.clone(),
            },
        )
        .unwrap(),
    };
    // Browser MCP credentials cannot invoke operator controls/evidence.
    assert_eq!(
        service
            .browser_ui(Request::new(browser_request()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let mut mcp_request = request(browser_request());
    mcp_request.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", service.local.as_ref().unwrap().0.proxy.token)
            .parse()
            .unwrap(),
    );
    assert_eq!(
        service.browser_ui(mcp_request).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    for mode in [None, Some(serde_json::json!("full"))] {
        let mut browser = browser_request();
        let mut json: serde_json::Value = serde_json::from_str(&browser.request_json).unwrap();
        let fields = json["Snapshot"].as_object_mut().unwrap();
        fields.remove("mode");
        fields.insert("callers".into(), serde_json::json!(["planted"]));
        if let Some(mode) = mode {
            fields.insert("mode".into(), mode);
        }
        browser.request_json = json.to_string();
        let refused = service.browser_ui(request(browser)).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(!local.browser_terminal_caller("planted"));
    }
    let response = service
        .browser_ui(request(browser_request()))
        .await
        .unwrap()
        .into_inner();
    let response: gitterm_browser::browser_mcp::BrowserUiResponse =
        serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(
        response.status.unwrap().profile_dir,
        root.path().join("browser-profile")
    );
    drop(browser_link);
    assert_eq!(owner.recordings_dir(), root.path().join("recordings"));
    let mut watch = service
        .watch_tasks(request(WatchTasksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let snapshot = watch.next().await.unwrap().unwrap();
    assert!(snapshot.revision > 0);
    assert!(snapshot.workers.is_empty());
    owner.shutdown().await.unwrap();
    assert!(!owner.owns_tasks());
    assert!(!agent.path().join(".task-host-running").exists());
    assert!(StateLock::try_acquire(root.path(), TASK_LOCK_FILE)
        .unwrap()
        .is_some());
    let handshake = service
        .handshake(Request::new(HandshakeRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(!handshake.owns_tasks);
    assert_eq!(handshake.task_activity, 0);
    assert!(!handshake.capabilities.contains(&"task_host".into()));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn tru150_refuses_live_identity_without_mcp_warning_before_backup_or_restore() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let mut task = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: TaskRecord::fresh_id(),
            title: "live".into(),
            objective: "fixture".into(),
            workspace: WorkspaceIdentity {
                name: "fixture".into(),
                location: WorkspaceLocationIdentity::Local {
                    directory: root.path().into(),
                },
            },
            repository: RepositoryIdentity {
                common_dir: root.path().join(".git"),
                remote_url: None,
            },
            issue: None,
            base: GitBase {
                reference: "main".into(),
                commit: "a".repeat(40),
            },
            branch: "task/live".into(),
            executor: ExecutorTarget::Local,
            harness: None,
            stopping_boundary: StoppingBoundary::PlanOnly,
        },
        "2026-01-01T00:00:00Z",
    );
    task.sessions.push(TaskSessionRecord {
        task_session_id: uuid::Uuid::new_v4().to_string(),
        label: "live".into(),
        harness: None,
        conversation: None,
        objective_delivery: Default::default(),
        worker: None,
        extra: Default::default(),
        launch_identity: Some(
            gitterm_core::worker_process::capture_identity(std::process::id()).unwrap(),
        ),
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    });
    TaskStore::load(root.path().join("tasks.json"))
        .unwrap()
        .insert(task)
        .unwrap();
    let before = std::fs::read(root.path().join("tasks.json")).unwrap();
    // Refuse the live launch both with and without an app holding the lock.
    let mut lock = StateLock::try_acquire(root.path(), TASK_LOCK_FILE).unwrap();
    for busy in [true, false] {
        if !busy {
            drop(lock.take());
        }
        let service = service(root.path(), agent.path());
        assert!(service.task_host().is_none());
        let response = service
            .handshake(Request::new(HandshakeRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(!response.owns_tasks);
        assert!(response
            .task_host_error
            .contains(if busy { "busy" } else { "live launch" }));
        let local = &service.local.as_ref().unwrap().0;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _guard = local.register(hello(), tx).unwrap();
        local.snapshot();
        let event = rx.recv().await.unwrap().unwrap();
        let Some(task_host_event::Message::ReplayDone(replay)) = event.message else {
            panic!("expected refusal replay")
        };
        assert_eq!(
            replay.task_host_error,
            if busy {
                gitterm_core::remote::client::TASK_HANDOFF_WAITING_FOR_DESKTOP
            } else {
                ""
            }
        );
        assert_eq!(
            before,
            std::fs::read(root.path().join("tasks.json")).unwrap()
        );
        assert!(!agent.path().join(".task-host-running").exists());
        assert!(!agent.path().join("mcp-tokens.json").exists());
    }
    assert!(StateLock::try_acquire(root.path(), TASK_LOCK_FILE)
        .unwrap()
        .is_some());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn restart_reconciles_dead_workers_and_retains_recorded_reports() {
    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let root = desktop.path();
    let path = agent.path().join("tasks.json");
    let mut store = TaskStore::load(&path).unwrap();
    let time = "2026-01-01T00:00:00Z";
    let mut delegation_ids = Vec::new();
    for (name, identity) in [
        (
            "dead",
            Some(LaunchIdentity {
                pid: i32::MAX as u32,
                birth: "1".into(),
            }),
        ),
        (
            "unknown",
            Some(LaunchIdentity {
                pid: 42,
                birth: "unknown".into(),
            }),
        ),
        ("finished", None),
    ] {
        let task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: TaskRecord::fresh_id(),
                title: name.into(),
                objective: "fixture".into(),
                workspace: WorkspaceIdentity {
                    name: "fixture".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: root.into(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: root.join(".git"),
                    remote_url: None,
                },
                issue: None,
                base: GitBase {
                    reference: "main".into(),
                    commit: "a".repeat(40),
                },
                branch: format!("task/{name}"),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::PlanOnly,
            },
            time,
        );
        let task_id = task.task_id.clone();
        store.insert(task).unwrap();
        let delegation = Delegation::new_requested(
            NewDelegation {
                kind: DelegationKind::Implement,
                parent: DelegationParent {
                    session_uid: FIXTURE_PARENT_UID.into(),
                    chat_session_id: None,
                    workspace: "fixture".into(),
                    cwd: root.into(),
                },
                child: DelegationChild::TaskSession {
                    task_id: task_id.clone(),
                    task_session_id: None,
                    conversation: None,
                    preset_name: Some("Codex".into()),
                    model: None,
                    role: None,
                },
                brief: name.into(),
                target: None,
                previous: None,
                options: Default::default(),
            },
            time,
        );
        let id = delegation.delegation_id.clone();
        store.insert_delegation(delegation).unwrap();
        store
            .upsert_session(
                &task_id,
                TaskSessionRecord {
                    task_session_id: name.into(),
                    label: name.into(),
                    harness: None,
                    conversation: None,
                    objective_delivery: Default::default(),
                    worker: None,
                    extra: Default::default(),
                    launch_identity: identity,
                    created_at: time.into(),
                    updated_at: time.into(),
                },
                time,
            )
            .unwrap();
        store.attach_worker_session(&id, name, None, time).unwrap();
        if name == "finished" {
            gitterm_core::delegations::record_handoff(
                &mut store,
                &task_id,
                TaskHandoff {
                    summary: "Worker finished before restart".into(),
                    decisions: vec![],
                    next_steps: vec![],
                    blockers: vec![],
                    updated_by_session_id: Some(name.into()),
                    updated_at: time.into(),
                },
                HandoffStatus::Done,
                Some(name),
                time,
            )
            .unwrap();
        }
        delegation_ids.push(id);
    }
    std::fs::write(
        root.join("settings.json"),
        r#"{"delegations":{"auto_tell":true}}"#,
    )
    .unwrap();
    let [dead, unknown, finished] = delegation_ids.as_slice() else {
        unreachable!()
    };
    let mut transitioned_at = None;
    for _ in 0..2 {
        let service = service(root, agent.path());
        let owner = service.task_host().unwrap();
        let unknown_task = {
            let store = TaskStore::load(&path).unwrap();
            let dead = store.delegation(dead).unwrap();
            assert_eq!(dead.status, DelegationStatus::Interrupted);
            assert_eq!(
                transitioned_at.get_or_insert_with(|| dead.updated_at.clone()),
                &dead.updated_at
            );
            let unknown = store.delegation(unknown).unwrap();
            assert_eq!(unknown.status, DelegationStatus::Running);
            assert!(unknown.worker_recovery_required);
            assert_eq!(
                store.delegation(finished).unwrap().status,
                DelegationStatus::Completed
            );
            let task_id = match &unknown.child {
                DelegationChild::TaskSession { task_id, .. } => task_id.clone(),
                _ => unreachable!(),
            };
            assert_eq!(
                store.get(&task_id).unwrap().worker_recovery_fences[0].reason,
                WorkerRecoveryReason::InspectionUnavailable
            );
            task_id
        };
        let blocked = service
            .host_action(request(HostActionRequest {
                action: Some(host_action_request::Action::LaunchFromUi(
                    LaunchFromUiAction {
                        task_id: unknown_task,
                        preset_name: None,
                    },
                )),
            }))
            .await
            .unwrap_err();
        assert!(blocked.message().contains(
            "GitTerm could not confirm that an earlier worker in this folder has stopped"
        ));
        assert!(blocked.message().contains("Release folder"));

        let store = TaskStore::load(&path).unwrap();
        let finished = store.delegation(finished).unwrap();
        assert!(!finished.is_delivered());
        assert!(finished.result.is_some());
        owner.shutdown().await.unwrap();
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn rpc_create_read_persists_and_watch_revisions_advance() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "--initial-branch=main"]);
    git(
        repo.path(),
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
    let repo_path = repo.path().canonicalize().unwrap();
    let workspace_uid = uuid::Uuid::new_v4().to_string();
    std::fs::write(
        root.path().join("workspaces.json"),
        serde_json::to_vec(&serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{
                "workspace_uid": workspace_uid, "name": "fixture", "abbrev": "fx", "dir": repo_path,
                "color": "Blue", "active": true, "agent_enabled": true, "tabs": []
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let service = service(root.path(), agent.path());
    let host = &service.local.as_ref().unwrap().0;
    let uid = FIXTURE_PARENT_UID.to_owned();
    let start: RemoteClaudeChatStart = serde_json::from_value(serde_json::json!({
        "cwd": repo_path, "workspace": "fixture", "workspace_uid": workspace_uid,
        "session_uid": uid, "persist": true, "gitterm_tools": true,
        "permission_mode": "default", "chrome": false
    }))
    .unwrap();
    let _chat = host
        .open_durable(start, None, None, false, root.path(), true)
        .unwrap();
    let mut watch = service
        .watch_tasks(request(WatchTasksRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let revision = watch.next().await.unwrap().unwrap().revision;
    let create = TaskControlOperation::Create(CreateTaskRequest {
        title: "fixture task".into(),
        objective: "fixture objective".into(),
        repository_path: repo.path().into(),
        workspace_name: None,
        issue_key: Some("TRU-150".into()),
        base_reference: Some("main".into()),
        stopping_boundary: None,
    });
    let result = service
        .task_control(request(TaskControlRequest {
            caller: Some(uid.clone()),
            operation_json: serde_json::to_string(&create).unwrap(),
        }))
        .await
        .unwrap()
        .into_inner();
    let created: serde_json::Value = serde_json::from_str(&result.result_json).unwrap();
    let id = created["task_id"].as_str().unwrap().to_owned();
    let get = TaskControlOperation::Get(GetTaskRequest {
        task_id: id.clone(),
    });
    let result = service
        .task_control(request(TaskControlRequest {
            caller: Some(uid.clone()),
            operation_json: serde_json::to_string(&get).unwrap(),
        }))
        .await
        .unwrap()
        .into_inner();
    let read: serde_json::Value = serde_json::from_str(&result.result_json).unwrap();
    assert_eq!(read, created);
    let saved = TaskStore::load(agent.path().join("tasks.json")).unwrap();
    assert_eq!(saved.get(&id).unwrap().title, "fixture task");
    assert!(saved
        .get(&id)
        .unwrap()
        .worktree
        .path
        .as_ref()
        .unwrap()
        .is_dir());
    assert!(watch.next().await.unwrap().unwrap().revision > revision);
    let bad = service
        .host_action(request(HostActionRequest {
            action: Some(host_action_request::Action::DismissDelegation(
                DismissDelegationAction {
                    session_uid: "closed".into(),
                    delegation_id: "unknown".into(),
                },
            )),
        }))
        .await
        .unwrap_err();
    assert!(bad.message().contains("caller"));
    service.task_host().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn routing_pin_host_action_acknowledges_only_saved_changes() {
    use gitterm_core::plan_limits::{PlanLimitsFile, Provider, RoutingPin};
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let service = service(root.path(), agent.path());
    let path = PlanLimitsFile::path_in(root.path());
    let request_pin = |pin: Option<&RoutingPin>| HostActionRequest {
        action: Some(host_action_request::Action::SetRoutingPin(
            SetRoutingPinAction {
                pin_json: serde_json::to_string(&pin).unwrap(),
            },
        )),
    };
    let pin = RoutingPin {
        provider: Provider::Codex,
        until: chrono::Utc::now().timestamp() + 3600,
    };
    let set = service
        .host_action(request(request_pin(Some(&pin))))
        .await
        .unwrap();
    let result: PlanLimitsFile = serde_json::from_str(&set.into_inner().result_json).unwrap();
    assert_eq!(result.pin.as_ref(), Some(&pin));
    assert_eq!(PlanLimitsFile::load(&path).pin.as_ref(), Some(&pin));

    let backup = path.with_extension("saved");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap();
    let error = service
        .host_action(request(request_pin(None)))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("plan-limits.json"));
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&backup, &path).unwrap();

    let clear = service
        .host_action(request(request_pin(None)))
        .await
        .unwrap();
    let result: PlanLimitsFile = serde_json::from_str(&clear.into_inner().result_json).unwrap();
    assert!(result.pin.is_none());
    assert!(PlanLimitsFile::load(&path).pin.is_none());
    service.task_host().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn slow_pr_host_action_cannot_stall_handshake_watch_or_unrelated_actions() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let service = service(root.path(), agent.path());
    let path = gitterm_core::chat_facts::facts_path(
        &gitterm_core::chat_facts::facts_dir(root.path()),
        gitterm_core::chats::ChatBackend::Claude,
        "slow-chat",
    )
    .unwrap();
    let mutex = gitterm_core::chat_facts::runtime::facts_write_lock(&path);
    let (locked, ready) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _held = mutex.lock().unwrap();
        locked.send(()).unwrap();
        released.recv().unwrap();
    });
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    let slow = service.host_action(request(HostActionRequest {
        action: Some(host_action_request::Action::PrWatch(PrWatchAction {
            review_scope: None,
            command_json: serde_json::to_string(
                &gitterm_core::work::pr_watch::Command::FlushFacts {
                    chat: "slow-chat".into(),
                    pending: Box::default(),
                    children: vec![],
                    transcript: None,
                    home: None,
                    repos: vec![],
                },
            )
            .unwrap(),
        })),
    }));
    let was_slow = tokio::time::timeout(Duration::from_millis(50), slow)
        .await
        .is_err();
    let fast = tokio::time::timeout(Duration::from_millis(500), async {
        service
            .handshake(Request::new(HandshakeRequest::default()))
            .await
            .unwrap();
        let mut stream = service
            .watch_tasks(request(WatchTasksRequest::default()))
            .await
            .unwrap()
            .into_inner();
        stream.next().await.unwrap().unwrap();
        service
            .host_action(request(HostActionRequest {
                action: Some(host_action_request::Action::PrWatch(PrWatchAction {
                    review_scope: None,
                    command_json: serde_json::to_string(
                        &gitterm_core::work::pr_watch::Command::WindowFocused,
                    )
                    .unwrap(),
                })),
            }))
            .await
            .unwrap();
        let result = service
            .host_action(request(HostActionRequest {
                action: Some(host_action_request::Action::CloseWorker(
                    CloseWorkerAction {
                        task_id: "unknown".into(),
                        task_session_id: "unknown".into(),
                    },
                )),
            }))
            .await;
        assert!(result.unwrap_err().message().contains("no owned worker"));
    })
    .await;
    release.send(()).unwrap();
    holder.join().unwrap();
    service.task_host().unwrap().shutdown().await.unwrap();
    assert!(was_slow, "fixture did not hold the first action");
    fast.expect("unrelated calls waited behind the slow HostAction");
}

#[tokio::test]
async fn stage6_subsystem_bind_error_scoped() {
    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let task_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let browser_port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(
        agent.path().join("config.json"),
        serde_json::json!({
            "task_mcp_bind_addr": task_port.local_addr().unwrap().to_string(),
            "browser_mcp_bind_addr": browser_port.local_addr().unwrap().to_string(),
        })
        .to_string(),
    )
    .unwrap();
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(desktop.path().into())
        .with_local_host(agent.path(), "owner-token".into())
        .unwrap()
        .with_task_host(agent.path())
        .unwrap();
    let owner = service.task_host().unwrap();
    let shared = service
        .handshake(Request::new(HandshakeRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(shared.owns_tasks);
    assert!(shared.subsystems.is_empty());
    assert!(service
        .watch_prs(Request::new(WatchPrsRequest::default()))
        .await
        .is_err());
    assert!(service
        .get_plan_limits(Request::new(GetPlanLimitsRequest {}))
        .await
        .is_err());
    assert!(service
        .watch_prs(request(WatchPrsRequest::default()))
        .await
        .is_ok());
    assert!(service
        .get_plan_limits(request(GetPlanLimitsRequest {}))
        .await
        .is_ok());
    let local = service
        .handshake(request(HandshakeRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(local.subsystems.len(), 8);
    for name in ["tasks", "prs", "facts", "plan_limits", "browser"] {
        assert!(local
            .subsystems
            .iter()
            .any(|row| row.name == name && row.ready));
    }
    for name in ["task_mcp", "browser_mcp"] {
        assert!(local
            .subsystems
            .iter()
            .any(|row| row.name == name && row.reason == "port_in_use"));
    }
    let failure = service
        .host_action(request(HostActionRequest {
            action: Some(host_action_request::Action::LaunchFromUi(
                LaunchFromUiAction {
                    task_id: "unknown".into(),
                    preset_name: Some("fixture".into()),
                },
            )),
        }))
        .await
        .unwrap_err();
    assert!(failure.message().contains("requires the agent task MCP"));
    let mut stream = service
        .watch_tasks(request(WatchTasksRequest {
            pr_deltas: true,
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stream.next().await.unwrap().unwrap().subsystems.len(), 8);
    drop(browser_port);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if event
                .subsystems
                .iter()
                .any(|row| row.name == "browser_mcp" && row.ready)
            {
                assert!(event
                    .subsystems
                    .iter()
                    .any(|row| row.name == "task_mcp" && !row.ready));
                assert!(event.pr_watch_json.is_none());
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(task_port);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if event
                .subsystems
                .iter()
                .any(|row| row.name == "task_mcp" && row.ready)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn tru150_invalid_mcp_config_and_bad_credentials_do_not_stop_agent_or_reconcile() {
    for malformed_credentials in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let config = if malformed_credentials {
            serde_json::json!({})
        } else {
            serde_json::json!({"agent_owns_tasks":true,"browser_mcp_bind_addr":"0.0.0.0:8799"})
        };
        std::fs::write(
            agent.path().join("config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let path = agent.path().join("mcp-tokens.json");
        if malformed_credentials {
            std::fs::write(&path, "credential-sentinel").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into())
            .with_local_host(agent.path(), "owner-token".into())
            .unwrap()
            .with_task_host(agent.path())
            .unwrap();
        let hello = service
            .handshake(Request::new(HandshakeRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(!hello.owns_tasks);
        assert!(!hello.task_host_error.is_empty());
        assert!(!hello.task_host_error.contains("credential-sentinel"));
        assert!(!agent.path().join(".task-host-running").exists());
        assert!(!root.path().join("tasks.json").exists());
        if malformed_credentials {
            assert!(hello.task_host_error.contains(path.to_str().unwrap()));
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                "credential-sentinel"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pending_handoff_keeps_chat_link_and_retries_live_workers_without_mistaking_reused_pids() {
    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let root = desktop.path();
    let desktop_lock = StateLock::acquire(root).unwrap();
    let start_group = || {
        tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut live = start_group();
    let mut unrelated = start_group();
    let live_identity = gitterm_core::worker_process::capture_identity(live.id().unwrap()).unwrap();
    let current = gitterm_core::worker_process::capture_identity(unrelated.id().unwrap()).unwrap();
    let previous_birth = (current.birth.parse::<u64>().unwrap() - 1).to_string();
    let time = "2026-01-01T00:00:00Z";
    let task = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: TaskRecord::fresh_id(),
            title: "restored workspace worker".into(),
            objective: "fixture".into(),
            workspace: WorkspaceIdentity {
                name: "fixture".into(),
                location: WorkspaceLocationIdentity::Local {
                    directory: root.into(),
                },
            },
            repository: RepositoryIdentity {
                common_dir: root.join(".git"),
                remote_url: None,
            },
            issue: None,
            base: GitBase {
                reference: "main".into(),
                commit: "a".repeat(40),
            },
            branch: "task/reused-pids".into(),
            executor: ExecutorTarget::Local,
            harness: None,
            stopping_boundary: StoppingBoundary::PlanOnly,
        },
        time,
    );
    let path = root.join("tasks.json");
    let mut store = TaskStore::load(&path).unwrap();
    store.insert(task.clone()).unwrap();
    // Legacy tasks.json stores identities as numeric pid and string birth.
    for (id, identity) in [
        (
            "still-running",
            serde_json::json!({"pid":live_identity.pid,"birth":live_identity.birth}),
        ),
        (
            "old-pid",
            serde_json::json!({"pid":current.pid,"birth":previous_birth}),
        ),
    ] {
        let record = serde_json::from_value(serde_json::json!({
            "task_session_id": id, "label": id, "launch_identity": identity,
            "created_at": time, "updated_at": time,
        }))
        .unwrap();
        store.upsert_session(&task.task_id, record, time).unwrap();
    }
    let original = std::fs::read(path).unwrap();
    let service = service(root, agent.path());
    let local = &service.local.as_ref().unwrap().0;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _link = local.register(TaskHostHello::default(), tx).unwrap();
    local.snapshot();
    assert!(matches!(
        rx.recv().await.unwrap().unwrap().message,
        Some(task_host_event::Message::ReplayDone(_))
    ));
    local.ready().unwrap();
    assert!(service.task_host().is_none());
    let Err(status) = service
        .watch_tasks(request(WatchTasksRequest::default()))
        .await
    else {
        panic!("pending task ownership unexpectedly opened the task stream");
    };
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert!(status.message().contains("is busy"));
    let stopping = tokio_util::sync::CancellationToken::new();
    let retry = tokio::spawn(
        service
            .clone()
            .retry_task_host(agent.path().into(), stopping.clone()),
    );
    drop(desktop_lock);
    tokio::time::timeout(Duration::from_secs(8), async {
        while !service
            .task_status
            .read()
            .unwrap()
            .error
            .contains("live launch")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!agent.path().join(".task-store-handoff.json").exists());
    live.kill().await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), retry)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut status_changes = Vec::new();
    while let Ok(event) = rx.try_recv() {
        let Some(task_host_event::Message::TaskHostErrorChanged(error)) = event.unwrap().message
        else {
            panic!("ownership activation may publish status only");
        };
        status_changes.push(error);
    }
    assert_eq!(status_changes.last().map(String::as_str), Some(""));

    let owner = service.task_host().unwrap();
    assert!(owner.owns_tasks());
    assert!(unrelated.try_wait().unwrap().is_none());
    assert_eq!(
        std::fs::read(root.join("tasks.pre-agent.json")).unwrap(),
        original
    );
    assert!(std::fs::read_dir(agent.path()).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        path.file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".json.bak")
            && std::fs::read(path).unwrap() == original
    }));
    owner.shutdown().await.unwrap();
    unrelated.kill().await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn snapshot_ref_maintenance_runs_in_owner() {
    use gitterm_core::turn_snapshots::{save, snapshot, turns, SnapshotRoots};
    use snapshot_maintenance_action::Scope;

    let desktop = tempfile::tempdir().unwrap();
    let root = desktop.path().canonicalize().unwrap();
    let checkout = root.join("repo");
    std::fs::create_dir(&checkout).unwrap();
    git(&checkout, &["init", "-qb", "main"]);
    git(
        &checkout,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ],
    );
    std::fs::write(
        root.join("workspaces.json"),
        serde_json::json!({
            "active_workspace":0,
            "workspaces":[{"name":"Fixture","abbrev":"F","color":"blue","dir":checkout,
                "workspace_uid":"snapshot-fixture", "done_at": "2026-12-26T00:00:00Z",
                "chats":["done"], "tabs":[{"dir":checkout,"chat_session_id":"closed"}]}]
        })
        .to_string(),
    )
    .unwrap();
    let agent = tempfile::tempdir().unwrap();
    let svc = service(&root, agent.path());
    let roots = SnapshotRoots::new(root.join("turn-snapshots"), std::env::temp_dir()).unwrap();
    let oid = snapshot(&roots, &checkout).await.unwrap().unwrap();
    for id in ["closed", "done", "keep", "reopened"] {
        for phase in ["start", "end"] {
            save(&roots, &checkout, id, 1, phase, &oid).await.unwrap();
        }
    }
    let action = |scope| HostActionRequest {
        action: Some(host_action_request::Action::SnapshotMaintenance(
            SnapshotMaintenanceAction { scope: Some(scope) },
        )),
    };
    assert_eq!(
        svc.host_action(Request::new(action(Scope::ChatId("closed".into()))))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert!(svc
        .host_action(request(action(Scope::WorkspaceUid("missing".into()))))
        .await
        .is_err());
    svc.host_action(request(action(Scope::ChatId("closed".into()))))
        .await
        .unwrap();
    assert!(turns(&roots, &checkout, "closed").await.unwrap().is_empty());

    let registry = svc.claude_chats();
    registry
        .restore_registered(
            "fixture-reopened-chat".into(),
            crate::harness::claude::ClaudeSessionConfig {
                cwd: checkout.clone(),
                resume: Some("reopened".into()),
                snapshot_facts_dir: None,
                model: None,
                permission_mode: "default".into(),
                effort: None,
                wire_log_dir: None,
                mcp_servers: Vec::new(),
                chrome: false,
                guidelines_file: None,
                guidelines_content: None,
            },
            gitterm_core::remote::phone::claude_chats::ChatMetadata {
                session_uid: "fixture-reopened-tab".into(),
                workspace: "Fixture".into(),
                persist: true,
            },
            false,
            None,
        )
        .unwrap();
    let _reopened = registry
        .open_reserved("fixture-reopened-chat", None, false, false)
        .unwrap();
    let error = svc
        .host_action(request(action(Scope::ChatId("reopened".into()))))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("Chat must be closed"));
    assert_eq!(turns(&roots, &checkout, "reopened").await.unwrap().len(), 1);
    assert_eq!(turns(&roots, &checkout, "done").await.unwrap().len(), 1);
    svc.host_action(request(action(Scope::WorkspaceUid(
        "snapshot-fixture".into(),
    ))))
    .await
    .unwrap();
    assert!(turns(&roots, &checkout, "done").await.unwrap().is_empty());
    svc.host_action(request(action(Scope::Sweep(true))))
        .await
        .unwrap();
    assert_eq!(turns(&roots, &checkout, "keep").await.unwrap().len(), 1);
}
