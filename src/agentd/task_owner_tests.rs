//! S5 acceptance: all roots and repositories are disposable fixtures.
use super::super::protocol::v6::*;
use super::*;
use gitterm_core::{
    state_lock::{StateLock, TASK_LOCK_FILE},
    task_host::exec::{DeliveryRequest, DeliverySink, DeliveryStatus},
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

fn service(root: &Path, agent: &Path, enabled: bool) -> GitTermAgentService {
    std::fs::write(
        agent.join("config.json"),
        serde_json::to_vec(&serde_json::json!({"agent_owns_tasks": enabled})).unwrap(),
    )
    .unwrap();
    GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(root.into())
        .with_local_host(agent, "owner-token".into())
        .unwrap()
        .with_task_host(agent)
        .unwrap()
}
fn hello() -> TaskHostHello {
    TaskHostHello {
        task_mcp_url: "http://127.0.0.1:1/mcp".into(),
        task_mcp_token: "tasks".into(),
        browser_mcp_url: "http://127.0.0.1:2/mcp".into(),
        browser_mcp_token: "browser".into(),
        ..Default::default()
    }
}
fn pane(root: &Path) -> PaneChat {
    PaneChat {
        session_uid: "10000000-0000-4000-8000-000000000001".into(),
        workspace: "fixture".into(),
        cwd: root.to_string_lossy().into_owned(),
        home: root.to_string_lossy().into_owned(),
        repos: vec![root.to_string_lossy().into_owned()],
        target: Some(PaneChatTarget {
            tab_id: 1,
            workspace_uid: 9,
            ..Default::default()
        }),
        ..Default::default()
    }
}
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

#[tokio::test]
async fn off_preserves_handshake_and_does_not_touch_tasks() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("tasks.json"),
        "malformed; never read while off",
    )
    .unwrap();
    let plain = GitTermAgentService::new("fixture".into())
        .with_local_host(agent.path(), "owner-token".into())
        .unwrap();
    let before = plain
        .handshake(Request::new(HandshakeRequest::default()))
        .await
        .unwrap()
        .into_inner();
    drop(plain);
    let off = service(root.path(), agent.path(), false);
    assert!(off.tasks.is_none());
    assert_eq!(
        before,
        off.handshake(Request::new(HandshakeRequest::default()))
            .await
            .unwrap()
            .into_inner()
    );
    assert!(!root.path().join(TASK_LOCK_FILE).exists());
    assert!(!agent.path().join(".task-host-running").exists());
    assert!(!agent.path().join("mcp-tokens.json").exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join("tasks.json")).unwrap(),
        "malformed; never read while off"
    );
}

#[tokio::test]
async fn takes_lock_backs_up_advertises_snapshot_and_shutdown_releases() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let bytes = serde_json::to_vec(&TaskStoreDocument::default()).unwrap();
    std::fs::write(root.path().join("tasks.json"), &bytes).unwrap();
    // A marker from a killed prior owner is detected and retained until clean shutdown.
    std::fs::write(agent.path().join(".task-host-running"), "prior").unwrap();
    let service = service(root.path(), agent.path(), true);
    let owner = service.tasks.as_ref().unwrap();
    assert!(StateLock::try_acquire(root.path(), TASK_LOCK_FILE)
        .unwrap()
        .is_none());
    let second_agent = tempfile::tempdir().unwrap();
    let second = self::service(root.path(), second_agent.path(), true);
    assert!(second.tasks.is_none());
    assert!(!second_agent.path().join(".task-host-running").exists());
    assert!(!second_agent.path().join("mcp-tokens.json").exists());
    assert!(second.task_host_error.is_empty());
    let backups: Vec<_> = std::fs::read_dir(agent.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "bak"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read(&backups[0]).unwrap(), bytes);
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
    let browser_request = || BrowserUiRequest {
        request_json: serde_json::to_string(
            &gitterm_browser::browser_mcp::BrowserUiRequest::Snapshot {
                labels: Default::default(),
                callers: vec![],
                link_generation: String::new(),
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
    assert_eq!(owner.recordings_dir(), root.path().join("recordings"));
    let mut watch = service
        .watch_tasks(request(WatchTasksRequest {}))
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
        let service = service(root.path(), agent.path(), true);
        assert!(service.tasks.is_none());
        let response = service
            .handshake(Request::new(HandshakeRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(!response.owns_tasks);
        assert!(response.task_host_error.is_empty());
        let local = &service.local.as_ref().unwrap().0;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _guard = local.register(hello(), tx).unwrap();
        local.snapshot();
        let event = rx.recv().await.unwrap().unwrap();
        let Some(task_host_event::Message::ReplayDone(replay)) = event.message else {
            panic!("expected refusal replay")
        };
        assert!(replay.task_host_error.is_empty());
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
async fn restart_reconciles_dead_workers_and_delivers_recorded_reports() {
    let desktop = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let root = desktop.path();
    let path = root.join("tasks.json");
    let mut store = TaskStore::load(&path).unwrap();
    let parent = pane(root);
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
                    session_uid: parent.session_uid.clone(),
                    chat_session_id: None,
                    workspace: parent.workspace.clone(),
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
    let (mut transitioned_at, mut delivery_id): (Option<String>, Option<String>) = (None, None);
    for _ in 0..2 {
        let service = service(root, agent.path(), true);
        let owner = service.tasks.as_ref().unwrap();
        let local = &service.local.as_ref().unwrap().0;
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
            match &unknown.child {
                DelegationChild::TaskSession { task_id, .. } => task_id.clone(),
                _ => unreachable!(),
            }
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
        assert!(blocked.message().contains("Worker recovery required"));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _guard = local.register(hello(), tx).unwrap();
        local.snapshot();
        local.ready().unwrap();
        local
            .set_pane_chats(PaneChats {
                chats: vec![parent.clone()],
            })
            .unwrap();
        let observed = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let event = rx.recv().await.unwrap().unwrap();
                if let Some(task_host_event::Message::DeliverToPane(delivery)) = event.message {
                    break delivery;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(observed.session_uid, parent.session_uid);
        assert!(observed.prompt.contains("Worker finished before restart"));
        if let Some(first_id) = delivery_id.as_deref() {
            assert_eq!(observed.id, first_id);
            local
                .pane_delivery_result(PaneDeliveryResult {
                    id: observed.id,
                    status: "delivered".into(),
                    detail: String::new(),
                })
                .unwrap();
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let stored = TaskStore::load(&path).unwrap();
                    if stored.delegation(finished).unwrap().is_delivered() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            owner.shutdown().await.unwrap();
            return;
        }
        delivery_id = Some(observed.id);
        owner.shutdown().await.unwrap();
    }
}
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
    let service = service(root.path(), agent.path(), true);
    let host = &service.local.as_ref().unwrap().0;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let guard = host.register(hello(), tx).unwrap();
    host.snapshot();
    host.ready().unwrap();
    let pane = pane(repo.path());
    let uid = pane.session_uid.clone();
    host.set_pane_chats(PaneChats { chats: vec![pane] })
        .unwrap();
    let mut watch = service
        .watch_tasks(request(WatchTasksRequest {}))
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
    let saved = TaskStore::load(root.path().join("tasks.json")).unwrap();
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
    drop(guard);
    assert!(service
        .task_control(request(TaskControlRequest {
            caller: Some(uid),
            operation_json: serde_json::to_string(&get).unwrap()
        }))
        .await
        .is_err());
    service.tasks.as_ref().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn pane_delivery_held_without_app_retries_same_id_and_persists_receipt() {
    use super::super::task_host::AgentDeliverySink;
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let service = service(root.path(), agent.path(), true);
    let host = &service.local.as_ref().unwrap().0;
    let sink = AgentDeliverySink(Arc::downgrade(host));
    let pane = pane(root.path());
    let delivery = DeliveryRequest {
        id: uuid::Uuid::new_v4().to_string(),
        session_uid: pane.session_uid.clone(),
        prompt: "result".into(),
    };
    assert_eq!(
        sink.deliver(delivery.clone()).await.unwrap(),
        DeliveryStatus::Held
    );
    assert!(sink.chat_state(&pane.session_uid).unwrap().is_none());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let guard = host.register(hello(), tx).unwrap();
    assert!(host
        .set_pane_chats(PaneChats {
            chats: vec![pane.clone()]
        })
        .is_err());
    host.snapshot();
    host.ready().unwrap();
    host.set_pane_chats(PaneChats {
        chats: vec![pane.clone()],
    })
    .unwrap();
    assert_eq!(
        sink.deliver(delivery.clone()).await.unwrap(),
        DeliveryStatus::Held
    );
    while let Some(event) = rx.recv().await {
        if let Some(task_host_event::Message::DeliverToPane(observed)) = event.unwrap().message {
            assert_eq!(observed.id, delivery.id);
            break;
        }
    }
    drop(guard);
    assert!(sink.chat_state(&pane.session_uid).unwrap().is_none());
    assert!(sink.receipt(&delivery.id).unwrap().is_none());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _guard = host.register(hello(), tx).unwrap();
    host.snapshot();
    host.ready().unwrap();
    host.set_pane_chats(PaneChats { chats: vec![pane] })
        .unwrap();
    assert_eq!(
        sink.deliver(delivery.clone()).await.unwrap(),
        DeliveryStatus::Held
    );
    while let Some(event) = rx.recv().await {
        if let Some(task_host_event::Message::DeliverToPane(observed)) = event.unwrap().message {
            assert_eq!(observed.id, delivery.id);
            break;
        }
    }
    host.pane_delivery_result(PaneDeliveryResult {
        id: delivery.id.clone(),
        status: "delivered".into(),
        detail: String::new(),
    })
    .unwrap();
    assert_eq!(
        sink.deliver(delivery.clone()).await.unwrap(),
        DeliveryStatus::Delivered
    );
    let mut changed = delivery.clone();
    changed.prompt.push('!');
    assert!(sink.deliver(changed).await.is_err());
    let log: serde_json::Value =
        serde_json::from_slice(&std::fs::read(agent.path().join("deliveries.json")).unwrap())
            .unwrap();
    assert_eq!(log[0]["id"], delivery.id);
    assert_eq!(log[0]["status"], "delivered");
    service.tasks.as_ref().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn open_sessions_list_task_panes_with_app_label_and_active() {
    use gitterm_core::task_host::exec::CallerFacts;
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let service = service(root.path(), agent.path(), true);
    let host = &service.local.as_ref().unwrap().0;
    let facts = super::super::task_host::AgentCallerFacts::new(
        std::sync::Arc::downgrade(host),
        root.path().into(),
    );
    assert!(facts.open_sessions().is_empty());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let _guard = host.register(hello(), tx).unwrap();
    host.snapshot();
    host.ready().unwrap();
    let mut task_pane = pane(root.path());
    task_pane.label = "repo-folder".into();
    task_pane.active = true;
    task_pane.target.as_mut().unwrap().task_id = Some("task".into());
    task_pane.target.as_mut().unwrap().task_session_id = Some("task-session".into());
    let mut chat_pane = pane(root.path());
    chat_pane.session_uid = "10000000-0000-4000-8000-000000000002".into();
    chat_pane.label = "plain chat".into();
    host.set_pane_chats(PaneChats {
        chats: vec![task_pane, chat_pane],
    })
    .unwrap();
    assert_eq!(
        facts.open_sessions(),
        vec![gitterm_core::task_host::OpenSession {
            session_id: Some("task-session".into()),
            label: "repo-folder".into(),
            workspace: "fixture".into(),
            is_active: true,
        }]
    );
}

#[tokio::test]
async fn slow_pr_host_action_cannot_stall_handshake_watch_or_unrelated_actions() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let service = service(root.path(), agent.path(), true);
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
            .watch_tasks(request(WatchTasksRequest {}))
            .await
            .unwrap()
            .into_inner();
        stream.next().await.unwrap().unwrap();
        service
            .host_action(request(HostActionRequest {
                action: Some(host_action_request::Action::PrWatch(PrWatchAction {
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
    service.tasks.as_ref().unwrap().shutdown().await.unwrap();
    assert!(was_slow, "fixture did not hold the first action");
    fast.expect("unrelated calls waited behind the slow HostAction");
}

#[tokio::test]
async fn tru150_startup_failure_is_in_handshake_and_replay_while_agent_stays_up() {
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = busy.local_addr().unwrap();
    std::fs::write(
        agent.path().join("config.json"),
        serde_json::to_vec(&serde_json::json!({
            "agent_owns_tasks":true, "task_mcp_bind_addr":address.to_string()
        }))
        .unwrap(),
    )
    .unwrap();
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(root.path().into())
        .with_local_host(agent.path(), "owner-token".into())
        .unwrap()
        .with_task_host(agent.path())
        .unwrap();
    assert!(service.tasks.is_none());
    let response = service
        .handshake(Request::new(HandshakeRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(!response.owns_tasks);
    assert!(response.task_host_error.contains(&address.to_string()));
    assert!(response.capabilities.contains(&"local_host".into()));
    let local = &service.local.as_ref().unwrap().0;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _guard = local.register(hello(), tx).unwrap();
    local.snapshot();
    let event = rx.recv().await.unwrap().unwrap();
    let Some(task_host_event::Message::ReplayDone(replay)) = event.message else {
        panic!("expected failure replay")
    };
    assert_eq!(replay.task_host_error, response.task_host_error);
    assert!(!root.path().join("tasks.json").exists());
}

#[tokio::test]
async fn tru150_invalid_mcp_config_and_bad_credentials_do_not_stop_agent_or_reconcile() {
    for malformed_credentials in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let config = if malformed_credentials {
            serde_json::json!({"agent_owns_tasks":true})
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
