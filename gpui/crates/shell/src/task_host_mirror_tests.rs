// Included in live_writes: synthetic HOME/config before GPUI or services start.
use crate::local_agent::{
    Command as MirrorCommand, Connection as MirrorConnection, Event as MirrorEvent,
    Hello as MirrorHello, LinkError as MirrorError, LocalAgentLink as MirrorLink,
    WorkerEvents as MirrorWorkers,
};
use gitterm_core::remote::client::{
    HostAction as MirrorAction, RemoteAgentHandshake as MirrorHandshake,
    TaskWorkerRow as MirrorWorker, WatchTasksEvent as MirrorSnapshot,
};
use std::{collections::VecDeque as MirrorQueue, sync::Mutex as MirrorMutex};

type MirrorPrEvent = Result<gitterm_core::remote::client::WatchPrsEvent, String>;
type MirrorPrSender = tokio::sync::mpsc::Sender<MirrorPrEvent>;
type MirrorPrReceiver = tokio::sync::mpsc::Receiver<MirrorPrEvent>;

#[derive(Default)]
struct MirrorFake {
    offline: bool,
    not_owner: bool,
    task_host_error: String,
    no_pr_watch: bool,
    reject: bool,
    reject_later: std::sync::atomic::AtomicBool,
    hellos: MirrorMutex<Vec<MirrorHello>>,
    connections: MirrorMutex<MirrorQueue<MirrorConnection>>,
    watch: MirrorMutex<Option<MirrorWorkers>>,
    pr_watches: MirrorMutex<MirrorQueue<MirrorPrReceiver>>,
    actions: MirrorMutex<Vec<MirrorAction>>,
    controls: MirrorMutex<Vec<gitterm_core::remote::client::TaskControlRequest>>,
    fail_action: std::sync::atomic::AtomicBool,
    action_reply: MirrorMutex<Option<serde_json::Value>>,
    inspection_reply: MirrorMutex<Option<serde_json::Value>>,
    facts: MirrorMutex<Vec<gitterm_core::remote::client::ChatFact>>,
    limits: MirrorMutex<gitterm_core::plan_limits::PlanLimitsFile>,
    resumed: MirrorMutex<Option<serde_json::Value>>,
}
impl MirrorLink for MirrorFake {
    fn handshake(&self) -> Result<MirrorHandshake, String> {
        if self.offline {
            return Err("fixture offline".into());
        }
        Ok(MirrorHandshake {
            owns_tasks: !self.not_owner && self.task_host_error.is_empty(),
            task_host_error: self.task_host_error.clone(),
            remote_id: "fixture".into(),
            endpoint: "http://127.0.0.1:1".into(),
            agent_name: "fixture".into(),
            agent_version: "fixture".into(),
            protocol_version: gitterm_core::remote::client::PROTOCOL_VERSION,
            capabilities: if self.no_pr_watch { vec!["local_host".into(), "task_host".into()] } else { vec!["local_host".into(), "task_host".into(), "pr_watch".into()] },
            home_dir: "/fixture".into(),
        })
    }
    fn connect(&self, hello: MirrorHello) -> Result<MirrorConnection, String> {
        self.hellos.lock().unwrap().push(hello);
        self.connections
            .lock()
            .unwrap()
            .pop_front()
            .ok_or("fixture disconnected".into())
    }
    fn connect_mirror(&self, hello: MirrorHello) -> Result<MirrorConnection, MirrorError> {
        if self.reject || self.reject_later.load(std::sync::atomic::Ordering::Relaxed) {
            self.hellos.lock().unwrap().push(hello);
            return Err(MirrorError::OwnershipChanged);
        }
        self.connect(hello).map_err(MirrorError::Other)
    }
    fn list_chat_facts(
        &self,
        ids: Vec<gitterm_core::remote::client::ChatFactId>,
    ) -> Result<Vec<gitterm_core::remote::client::ChatFact>, String> {
        Ok(self.facts.lock().unwrap().iter().filter(|fact| {
            fact.chat_id.as_ref().is_some_and(|id| ids.contains(id))
        }).cloned().collect())
    }
    fn plan_limits(&self) -> Result<gitterm_core::plan_limits::PlanLimitsFile, String> {
        Ok(self.limits.lock().unwrap().clone())
    }
    fn watch_prs(
        &self,
        _after: Option<gitterm_core::remote::client::PrRevision>,
    ) -> Result<MirrorPrReceiver, String> {
        self.pr_watches.lock().unwrap().pop_front().ok_or("fixture PR watch unavailable".into())
    }
    fn watch_tasks(&self) -> Result<MirrorWorkers, String> {
        self.watch
            .lock()
            .unwrap()
            .take()
            .ok_or("fixture watch unavailable".into())
    }
    fn host_action(&self, action: MirrorAction) -> Result<serde_json::Value, String> {
        if matches!(&action, MirrorAction::InspectTaskWorktree(_)) {
            return self.inspection_reply.lock().unwrap().take().ok_or("missing fixture inspection".into());
        }
        let resume = matches!(&action, MirrorAction::ResumeTaskWorker(_));
        let has_reply = matches!(
            &action,
            MirrorAction::SetRoutingPin(_)
                | MirrorAction::IndexOlderChats(_)
                | MirrorAction::ArchiveFinishedTasks(_)
        );
        self.actions.lock().unwrap().push(action);
        if self.fail_action.load(std::sync::atomic::Ordering::Relaxed) {
            Err("fixture action rejected".into())
        } else if resume {
            self.resumed.lock().unwrap().take().ok_or("missing fixture worker terminal".into())
        } else if has_reply {
            Ok(self.action_reply.lock().unwrap().take().unwrap_or(json!({})))
        } else {
            Ok(json!({}))
        }
    }
    fn task_control(
        &self,
        request: gitterm_core::remote::client::TaskControlRequest,
    ) -> Result<serde_json::Value, String> {
        self.controls.lock().unwrap().push(request);
        Ok(json!({"agent_result": true}))
    }
}
struct MirrorPeer {
    commands: tokio::sync::mpsc::UnboundedReceiver<MirrorCommand>,
    events: tokio::sync::mpsc::UnboundedSender<MirrorEvent>,
    workers: tokio::sync::mpsc::UnboundedSender<Result<MirrorSnapshot, String>>,
}
fn mirror_peer(fake: &MirrorFake, fixture: &Fixture) -> MirrorPeer {
    let (commands, output) = tokio::sync::mpsc::unbounded_channel();
    let (events, input) = tokio::sync::mpsc::unbounded_channel();
    let mut agent = crate::local_agent::agent_under(&fixture.iced).unwrap();
    agent.endpoint = "http://127.0.0.1:1".into();
    fake.connections
        .lock()
        .unwrap()
        .push_back(MirrorConnection {
            agent,
            client: Arc::new(crate::remote_client::Offline),
            commands,
            events: input,
        });
    let (workers, receiver) = tokio::sync::mpsc::unbounded_channel();
    *fake.watch.lock().unwrap() = Some(MirrorWorkers { receiver });
    MirrorPeer {
        commands: output,
        events,
        workers,
    }
}
fn start_mirror(
    fixture: &Fixture,
    fake: Arc<MirrorFake>,
    cx: &mut TestAppContext,
) -> (Entity<TaskHostOwner>, TaskControlSender) {
    let (config, sender) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let services = Arc::new(
        ServiceContext::production(&fixture.iced, "mirror-fixture")
            .unwrap()
            .for_gpui_live(),
    );
    let owner = cx
        .update(|cx| {
            TaskHostOwner::start_agent_tasks_for_test(config, lock, services, fake, cx)
        })
        .unwrap();
    (owner, sender)
}
fn mirror_wait(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "mirror timed out");
        cx.executor().advance_clock(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn mirror_command(peer: &mut MirrorPeer, cx: &mut TestAppContext) -> MirrorCommand {
    let mut command = None;
    mirror_wait(cx, |_| {
        command = peer.commands.try_recv().ok();
        command.is_some()
    });
    command.unwrap()
}
fn mirror_until(
    peer: &mut MirrorPeer,
    cx: &mut TestAppContext,
    wanted: impl Fn(&MirrorCommand) -> bool,
) -> MirrorCommand {
    for _ in 0..30 {
        let command = mirror_command(peer, cx);
        if wanted(&command) {
            return command;
        }
    }
    panic!("Expected mirror command did not arrive")
}

#[gpui::test]
fn tru150_s6_mirror_hello_tools_actions_watch_and_reseed(cx: &mut TestAppContext) {
    if child("tru150_s6_mirror_hello_tools_actions_watch_and_reseed") {
        return;
    }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, git) = fixture();
    fixture.write_iced(
        vec![task_at("worker", TaskLifecycle::Running, &git.worktree)],
        vec![],
    );
    let before = std::fs::read(fixture.source()).unwrap();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let task_lock =
        HostLock::acquire_named(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE).unwrap();
    let (owner, sender) = start_mirror(&fixture, fake.clone(), cx);
    owner.read_with(cx, |owner, _| {
        assert!(owner.mirrors_tasks());
        assert!(owner.host().is_read_only());
        assert_eq!(owner.claude_mcp_servers("pane").len(), 0);
        assert!(!owner.chat_mcp_ready());
        assert!(!owner.has_browser_listener());
    });
    owner.update(cx, |owner, cx| {
        use gitterm_core::task_commands::TaskMutationAction;
        let Err(error) = owner.execute_panel_action(TaskMutationAction::ArchiveTask { task_id: "worker".into() }, cx) else {
            panic!("offline task action was allowed");
        };
        assert_eq!(error, crate::task_host::RECONNECT_AGENT);
    });
    assert!(fake.actions.lock().unwrap().is_empty());
    let hello = fake.hellos.lock().unwrap()[0].clone();
    assert!(hello.task_mcp_url.is_empty() && hello.task_mcp_token.is_empty());
    assert!(hello.browser_mcp_url.is_empty() && hello.browser_mcp_token.is_empty());
    peer.events.send(MirrorEvent::ReplayDone {
        task_host_error: String::new(),
        link_generation: "first-link".into(),
    }).unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    owner.read_with(cx, |owner, _| {
        assert!(!owner.has_browser_listener());
        assert!(owner.claude_mcp_servers("pane").is_empty());
        assert!(owner.browser_host().is_none(), "an older Ready link cannot serve the browser");
    });
    peer.events.send(MirrorEvent::BrowserPushSupported).unwrap();
    mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| owner.browser_host().is_some()));
    owner.read_with(cx, |owner, _| {
        assert!(matches!(owner.browser_host(), Some(crate::browser::Host::Agent { link_generation, .. }) if link_generation == "first-link"));
    });
    peer.workers
        .send(Ok(MirrorSnapshot {
            pr_watch_json: None,
            revision: 1,
            workers: vec![MirrorWorker {
                task_id: "worker".into(),
                task_session_id: "child".into(),
                workspace: "FX".into(),
                live: true,
                needs_input: true,
                agent_session_id: "pty".into(),
            }],
            ..Default::default()
        }))
        .unwrap();
    mirror_wait(cx, |cx| {
        owner.read_with(cx, |owner, _| owner.needs_input("child"))
    });
    assert_eq!(
        owner.read_with(cx, |owner, cx| owner.worker_tab(
            "worker",
            Some("child"),
            cx
        )),
        Some(gitterm_core::delegations::WorkerTab::AwaitingInput)
    );
    owner.update(cx, |owner, cx| {
        owner
            .execute_panel_action(
                gitterm_core::task_commands::TaskMutationAction::StopTask {
                    task_id: "worker".into(),
                    targets: vec![],
                },
                cx,
            )
            .unwrap()
            .detach();
        owner.launch_from_ui("worker", None, cx).unwrap();
    });
    mirror_wait(cx, |_| fake.actions.lock().unwrap().len() == 2);
    let actions = fake.actions.lock().unwrap().clone();
    assert!(actions.contains(&MirrorAction::StopTask(
        gitterm_core::remote::client::StopTaskAction {
            task_id: "worker".into()
        }
    )));
    assert!(actions.contains(&MirrorAction::LaunchFromUi(
        gitterm_core::remote::client::LaunchFromUiAction {
            task_id: "worker".into(),
            preset_name: None
        }
    )));
    assert_eq!(
        fixture_control(
            cx,
            &sender,
            TaskControlOperation::List(ListTasksRequest {
                include_archived: false
            }),
            "caller",
        ).unwrap(),
        json!({"agent_result": true})
    );
    assert_eq!(fake.controls.lock().unwrap().len(), 1);
    let create = gitterm_core::task_commands::TaskCreate {
        title: "Remote create".into(),
        objective: "Create on agent".into(),
        repository_path: git.repo.clone(),
        workspace_name: Some("FX".into()),
        issue_key: Some("TRU-150".into()),
        base_reference: None,
        stopping_boundary: gitterm_core::tasks::StoppingBoundary::PlanOnly,
        origin: gitterm_core::task_commands::TaskCreateOrigin::Form,
    };
    let mut reply = owner.update(cx, |owner, cx| {
        owner
            .create_from_panel(create, cx)
            .unwrap()
    });
    mirror_wait(cx, |_| reply.try_recv().is_ok());
    let operation: TaskControlOperation =
        serde_json::from_str(&fake.controls.lock().unwrap()[1].operation_json).unwrap();
    assert!(
        matches!(operation, TaskControlOperation::Create(request) if request.title == "Remote create" && matches!(request.stopping_boundary, Some(gitterm_core::task_mcp::TaskStoppingBoundary::PlanOnly)))
    );
    owner.update(cx, |owner, cx| {
        use gitterm_core::task_commands::{TaskMutationAction as Action, TaskPublish};
        for action in [
            Action::ArchiveTask { task_id: "worker".into() },
            Action::CancelQueue { task_id: "worker".into() },
            Action::ClearWorktree { task_id: "worker".into() },
            Action::RemoveWorktree { task_id: "worker".into(), path: git.worktree.clone(), repository: git.repo.clone() },
            Action::Publish {
                task_id: "worker".into(), action: TaskPublish::PushBranch,
                path: git.worktree.clone(), branch: "task/fixture".into(),
                base: "main".into(), title: "fixture".into(), body: String::new(),
            },
            Action::Publish {
                task_id: "worker".into(), action: TaskPublish::OpenDraftPr,
                path: git.worktree.clone(), branch: "task/fixture".into(),
                base: "main".into(), title: "fixture".into(), body: String::new(),
            },
        ] {
            owner.execute_panel_action(action, cx).unwrap().detach();
        }
    });
    mirror_wait(cx, |_| fake.actions.lock().unwrap().len() == 8);
    {
        use gitterm_core::remote::client::publish_task_action::Kind;
        let actions = fake.actions.lock().unwrap();
        assert!(actions.iter().any(|action| matches!(action, MirrorAction::ArchiveTask(request) if request.task_id == "worker")));
        assert!(actions.iter().any(|action| matches!(action, MirrorAction::CancelTaskQueue(request) if request.task_id == "worker")));
        assert_eq!(actions.iter().filter(|action| matches!(action, MirrorAction::CleanupTaskWorktree(request) if request.task_id == "worker" && Path::new(&request.expected_worktree) == git.worktree)).count(), 2);
        for kind in [Kind::PushBranch, Kind::OpenDraftPr] {
            assert!(actions.iter().any(|action| matches!(action, MirrorAction::PublishTask(request) if request.task_id == "worker" && request.kind == i32::from(kind) && request.expected_branch == "task/fixture")));
        }
    }
    fake.fail_action
        .store(true, std::sync::atomic::Ordering::Relaxed);
    owner.update(cx, |owner, cx| {
        owner.launch_from_ui("worker", None, cx).unwrap();
    });
    mirror_wait(cx, |cx| {
        owner.read_with(cx, |owner, _| {
            owner.notice.as_deref() == Some("fixture action rejected")
        })
    });
    assert_eq!(
        std::fs::read(fixture.source()).unwrap(),
        before,
        "mirror never reconciles or saves task state"
    );
    fixture.write_iced(
        vec![task_at("updated", TaskLifecycle::Ready, &git.worktree)],
        vec![],
    );
    peer.workers.send(Ok(MirrorSnapshot {
        revision: 2,
        store_revision: 2,
        store_path: fixture.source().to_string_lossy().into_owned(),
        ..Default::default()
    })).unwrap();
    mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| {
        owner.host().store().as_ref().unwrap().get("updated").is_some()
    }));
    assert!(owner.read_with(cx, |owner, _| {
        owner
            .host()
            .store()
            .as_ref()
            .unwrap()
            .get("updated")
            .is_some()
    }));
    owner.update(cx, |owner, _| owner.shutdown());
    drop(task_lock);
}

#[gpui::test]
fn tru150_delivery_results_do_not_save_or_accumulate(cx: &mut TestAppContext) {
    if child("tru150_delivery_results_do_not_save_or_accumulate") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let before = std::fs::read(fixture.source()).unwrap();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake, cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
            link_generation: "fixture-link".into(),
        })
        .unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);

    let updates = std::rc::Rc::new(std::cell::Cell::new(0));
    let observer = cx.update(|cx| {
        let updates = updates.clone();
        cx.observe(&owner, move |_, _| updates.set(updates.get() + 1))
    });
    peer.events
        .send(MirrorEvent::DeliveryResult {
            id: "failed".into(),
            status: "failed".into(),
            detail: "fixture delivery failure".into(),
        })
        .unwrap();
    for index in 0..100 {
        peer.events
            .send(MirrorEvent::DeliveryResult {
                id: format!("delivery-{index}"),
                status: "delivered".into(),
                detail: String::new(),
            })
            .unwrap();
    }
    // The rejected registration fences the batch without a UI notification.
    peer.events
        .send(MirrorEvent::Registered {
            acp_binding: None,
            session_uid: "invalid".into(),
            agent_chat_id: String::new(),
            claude_session_id: None,
            workspace: String::new(),
            cwd: PathBuf::new(),
        })
        .unwrap();
    assert!(matches!(
        mirror_command(&mut peer, cx),
        MirrorCommand::Reject { .. }
    ));
    assert_eq!(updates.get(), 0);
    assert!(peer.commands.try_recv().is_err());
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    drop(observer);
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_s6_lock_busy_unreachable_and_rejected_hello_stay_read_only(cx: &mut TestAppContext) {
    if child("tru150_s6_lock_busy_unreachable_and_rejected_hello_stay_read_only") {
        return;
    }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let task_lock =
        HostLock::acquire_named(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE).unwrap();
    for (offline, reject) in [(true, false), (false, true)] {
        let fake = Arc::new(MirrorFake {
            offline,
            reject,
            ..Default::default()
        });
        let before = std::fs::read(fixture.source()).unwrap();
        let (owner, _) = start_mirror(&fixture, fake, cx);
        owner.read_with(cx, |owner, _| {
            assert!(!owner.mirrors_tasks());
        assert!(owner.host().is_read_only());
            assert!(owner.notice.as_ref().unwrap().contains("read-only"));
        });
        owner.update(cx, |owner, _| owner.shutdown());
        assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
        assert!(
            HostLock::try_acquire(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE)
                .unwrap()
                .is_none()
        );
    }
    drop(task_lock);
}


#[gpui::test]
fn tru150_s6_rejected_reconnect_keeps_tasks_read_only(cx: &mut TestAppContext) {
    if child("tru150_s6_rejected_reconnect_keeps_tasks_read_only") {
        return;
    }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    for busy in [true, false] {
        let task_lock = busy.then(|| {
            HostLock::acquire_named(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE)
                .unwrap()
        });
        let fake = Arc::new(MirrorFake::default());
        let mut peer = mirror_peer(&fake, &fixture);
        let (owner, _) = start_mirror(&fixture, fake.clone(), cx);
        peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new(), link_generation: String::new(),}).unwrap();
        assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
        fake.reject_later
            .store(true, std::sync::atomic::Ordering::Relaxed);
        drop(peer.events);
        mirror_wait(cx, |cx| {
            owner.read_with(cx, |owner, _| {
                owner.notice.as_ref().is_some_and(|notice| notice.contains("read-only"))
            })
        });
        owner.read_with(cx, |owner, _| {
            assert!(owner.mirrors_tasks());
        assert!(owner.host().is_read_only());
        });
        assert_eq!(
            HostLock::try_acquire(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE)
                .unwrap()
                .is_none(),
            busy,
        );
        owner.update(cx, |owner, _| owner.shutdown());
        drop(task_lock);
    }
}

#[gpui::test]
fn tru150_s7_worker_rows_attach_detach_and_reopen(cx: &mut TestAppContext) {
    if child("tru150_s7_worker_rows_attach_detach_and_reopen") {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, git) = fixture();
    let delegation = worker_delegation("row", "worker", "child");
    fixture.write_iced(
        vec![task_at("worker", TaskLifecycle::Running, &git.worktree)],
        vec![delegation.clone()],
    );
    let before = std::fs::read(fixture.source()).unwrap();
    // child() replaced HOME before GPUI/services initialized.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let binary = home.join(".local/bin/gitterm-v6-agent");
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    let trace = tempfile::tempdir().unwrap();
    let sentinel = trace.path().join("desktop-bridge-launched");
    let script = format!(
        "#!/bin/sh\ntouch {}\nexec /bin/cat\n",
        gitterm_core::workers::shell_word(sentinel.to_str().unwrap())
    );
    std::fs::write(&binary, script).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new(), link_generation: String::new(),}).unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    let (shell, vcx) = caller_shell(&fixture, &owner, cx);
    let workspace = shell.read_with(vcx, |shell, cx| shell.active(cx).workspace.name.clone());
    let worker_snapshot = |revision, needs_input| MirrorSnapshot {
        revision,
        workers: vec![MirrorWorker {
            task_id: "worker".into(),
            task_session_id: "child".into(),
            workspace: workspace.clone(),
            live: true,
            needs_input,
            agent_session_id: "worker pty's id".into(),
        }],
        ..Default::default()
    };
    peer.workers.send(Ok(worker_snapshot(1, false))).unwrap();
    mirror_wait(vcx, |cx| {
        owner.read_with(cx, |owner, _| owner.mirror_worker("child").is_some())
    });
    shell.update_in(vcx, |shell, window, cx| {
        shell.roster_facts = Some(std::sync::Arc::new(crate::data::RosterFacts {
            workers: vec![delegation.clone()],
            ..Default::default()
        }));
        assert_eq!(shell.open_worker_tab("row", window, cx), None);
    });
    let attached = |cx: &mut TestAppContext| {
        shell.read_with(cx, |shell, cx| {
            shell
                .workspaces
                .iter()
                .flat_map(|state| state.panes.values())
                .find(|pane| pane.read(cx).worker_attach)
                .unwrap()
                .clone()
        })
    };
    let pane = attached(vcx);
    let target = pane.read_with(vcx, |pane, _| pane.session.clone().unwrap());
    assert_eq!(target.task_id.as_deref(), Some("worker"));
    assert_eq!(target.task_session_id.as_deref(), Some("child"));
    let terminal = pane.read_with(vcx, |pane, _| match &pane.content {
        crate::pane::PaneContent::Terminal(view) => view.clone(),
        _ => panic!("worker is not a terminal"),
    });
    terminal.read_with(vcx, |view, _| assert!(view.backend().child_pid().is_none()));
    mirror_wait(vcx, |cx| terminal.read_with(cx, |view, _| {
        matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
    }));
    assert!(!sentinel.exists());
    for (revision, blocked) in [(2, true), (3, false)] {
        peer.workers.send(Ok(worker_snapshot(revision, blocked))).unwrap();
        mirror_wait(vcx, |cx| {
            owner.read_with(cx, |owner, _| owner.needs_input("child") == blocked)
        });
        pane.read_with(vcx, |pane, cx| {
            let plain = pane.tab_title();
            let expected = if blocked { format!("● {plain}") } else { plain };
            assert_eq!(pane.dock_title(cx), expected);
        });
        shell.read_with(vcx, |shell, cx| {
            let chip = shell.bar_input(cx).workspaces.into_iter()
                .find(|row| Some(row.id) == shell.active_workspace(cx))
                .expect("worker workspace on the bar");
            assert_eq!(
                chip.attention().map(|attention| (attention.count, attention.kind)),
                blocked.then_some((1, crate::workspace_bar::AttentionKind::NeedsYou))
            );
        });
    }
    shell.update_in(vcx, |shell, window, cx| {
        // Refresh the synthetic roster after the shell's background refresh.
        shell.roster_facts = Some(std::sync::Arc::new(crate::data::RosterFacts {
            workers: vec![delegation.clone()],
            ..Default::default()
        }));
        // Selecting the same row must not start another bridge.
        assert_eq!(shell.open_worker_tab("row", window, cx), None);
        shell.close_target(&target, window, cx);
    });
    mirror_wait(vcx, |cx| pane.read_with(cx, |pane, _| pane.session.is_none()));
    assert!(
        fake.actions.lock().unwrap().is_empty(),
        "tab close must only detach"
    );
    assert_eq!(
        owner.read_with(vcx, |owner, cx| owner.worker_tab(
            "worker",
            Some("child"),
            cx
        )),
        Some(gitterm_core::delegations::WorkerTab::Working)
    );
    // The task-session row shares the roster's opener.
    shell.update_in(vcx, |shell, window, cx| {
        shell.focus_task_session("child", window, cx)
    });
    let resumed_session = gitterm_core::tasks::TaskSessionRecord {
        task_session_id: "historical".into(),
        label: "Codex".into(),
        harness: None,
        conversation: Some(gitterm_core::tasks::HarnessConversationRef {
            backend: gitterm_core::tasks::HarnessConversationBackend::Codex,
            session_id: "conversation-1".into(),
        }),
        objective_delivery: Default::default(),
        worker: None,
        extra: Default::default(),
        launch_identity: None,
        created_at: "t1".into(),
        updated_at: "t1".into(),
    };
    let workspace = shell.read_with(vcx, |shell, cx| shell.active(cx).workspace.name.clone());
    *fake.resumed.lock().unwrap() = Some(json!({
        "task_id": "worker", "task_session_id": "historical", "conversation_id": "conversation-1",
        "agent_session_id": "resumed pty", "workspace": workspace, "worktree": git.worktree,
    }));
    owner.update(vcx, |owner, cx| {
        owner.execute_panel_action(gitterm_core::task_commands::TaskMutationAction::ResumeConversation {
            task_id: "worker".into(),
            session: Box::new(resumed_session),
        }, cx).unwrap().detach();
    });

    let historical_pane = |cx: &mut TestAppContext| shell.read_with(cx, |shell, cx| {
        shell.workspaces.iter().flat_map(|state| state.panes.values())
            .find(|pane| pane.read(cx).session.as_ref()
                .is_some_and(|target| target.task_session_id.as_deref() == Some("historical")))
            .cloned()
    });
    mirror_wait(vcx, |cx| historical_pane(cx).is_some());
    assert!(matches!(&fake.actions.lock().unwrap()[0], MirrorAction::ResumeTaskWorker(request)
        if request.task_id == "worker" && request.conversation_id == "conversation-1"));
    let historical = historical_pane(vcx).unwrap();
    let target = historical.read_with(vcx, |pane, cx| {
        assert!(pane.worker_attach);
        let crate::pane::PaneContent::Terminal(view) = &pane.content else {
            panic!("resumed worker is not a terminal");
        };
        assert!(view.read(cx).backend().child_pid().is_none());
        pane.session.clone().unwrap()
    });
    shell.update_in(vcx, |shell, window, cx| shell.close_target(&target, window, cx));
    mirror_wait(vcx, |cx| historical.read_with(cx, |pane, _| pane.session.is_none()));
    assert_eq!(fake.actions.lock().unwrap().len(), 1);
    assert!(!sentinel.exists());
    fake.actions.lock().unwrap().clear();
    let panel = shell.update_in(vcx, |shell, window, cx| shell.ensure_task_panel(window, cx));
    let inputs = vcx.read(|cx| shell.read(cx).task_inputs(cx));
    let pane2 = attached(vcx);
    let target2 = pane2.read_with(vcx, |pane, _| pane.session.clone().unwrap());
    panel.update(vcx, |panel, cx| {
        panel.write(crate::task_panel::Write::Stop("worker".into()), &inputs, cx);
        panel.open_stop_and_close(target2.clone(), cx);
        panel.write(crate::task_panel::Write::StopAndClose, &inputs, cx);
    });
    mirror_wait(vcx, |_| fake.actions.lock().unwrap().len() == 2);
    let actions = fake.actions.lock().unwrap().clone();
    assert!(actions.contains(&MirrorAction::StopTask(
        gitterm_core::remote::client::StopTaskAction {
            task_id: "worker".into()
        }
    )));
    assert!(actions.contains(&MirrorAction::CloseWorker(
        gitterm_core::remote::client::CloseWorkerAction {
            task_id: "worker".into(),
            task_session_id: "child".into()
        }
    )));
    assert!(pane2.read_with(vcx, |pane, _| pane.worker_attach));
    assert!(!sentinel.exists());
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    shell.update_in(vcx, |shell, window, cx| {
        shell.close_target(&target2, window, cx)
    });
    mirror_wait(vcx, |cx| pane2.read_with(cx, |pane, _| pane.session.is_none()));
    owner.update(vcx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_pr_watch_mirror_stream_and_controls_never_write_local_pr_files(cx: &mut TestAppContext) {
    if child("tru150_pr_watch_mirror_stream_and_controls_never_write_local_pr_files") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let _task_lock = HostLock::acquire_named(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE).unwrap();
    let (owner, _sender) = start_mirror(&fixture, fake.clone(), cx);
    let (pr_send, pr_receive) = tokio::sync::mpsc::channel(1);
    fake.pr_watches.lock().unwrap().push_back(pr_receive);
    cx.update(|cx| {
        let link = owner.read(cx).pr_watch_link();
        crate::pr_live::LivePrs::install(link, cx);
    });
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new(), link_generation: String::new(),}).unwrap();
    mirror_until(&mut peer, cx, |c| matches!(c, MirrorCommand::Ready));
    let key = gitterm_core::merge_plan::PrKey::new("owner/repo", 53);
    let live = cx.update(|cx| cx.global::<crate::pr_live::LivePrs>().clone());
    let control = gitterm_core::work::pr_actions::LocalControl::ClearHold { root: "root".into(), key: key.clone() };
    use gitterm_core::remote::protocol::v6::{PrChange, PrRevision, PrRow, pr_change::Change};
    let pr = gitterm_core::prs::WatchedPr::new(key.clone());
    let page = |seq| MirrorPrEvent::Ok(gitterm_core::remote::client::WatchPrsEvent {
        revision: Some(PrRevision { agent_epoch: "fixture".into(), seq }),
        changes: vec![PrChange { change: Some(Change::Pr(PrRow {
            repo: key.repo.clone(),
            id: key.id(),
            row_json: Some(serde_json::to_string(&pr).unwrap()),
        })) }],
        snapshot: true,
        reset: true,
        last_page: true,
    });
    pr_send.try_send(page(1)).unwrap();
    mirror_wait(cx, |_| !live.read(|snapshot| snapshot.offline));
    live.local_control(control.clone()).unwrap();
    assert!(matches!(cx.update(|cx| crate::data::TaskSource::resolve(&fixture.iced, cx)), crate::data::TaskSource::Mirror(_)));

    let actions = fake.actions.lock().unwrap();
    assert!(actions.iter().any(|action| matches!(action, MirrorAction::PrWatch(action) if matches!(serde_json::from_str::<gitterm_core::work::pr_watch::Command>(&action.command_json), Ok(gitterm_core::work::pr_watch::Command::Control(found)) if found == control))));
    assert!(!fixture.iced.join("pr-watch.json").exists());
    assert!(!fixture.iced.join("merge-plans").exists());
    assert!(!fixture.iced.join("chat-facts").exists());
    drop(actions);
    let (reconnected, receive) = tokio::sync::mpsc::channel(1);
    fake.pr_watches.lock().unwrap().push_back(receive);
    drop(pr_send);
    mirror_wait(cx, |_| live.read(|snapshot| snapshot.offline));
    assert_eq!(live.read(|snapshot| snapshot.watch.prs[&key.id()].clone()), pr);
    let sent = fake.actions.lock().unwrap().len();
    assert_eq!(live.local_control(control.clone()), Err(crate::task_host::RECONNECT_AGENT.into()));
    assert_eq!(fake.actions.lock().unwrap().len(), sent);
    reconnected.try_send(page(2)).unwrap();
    mirror_wait(cx, |_| !live.read(|snapshot| snapshot.offline));
    live.local_control(control).unwrap();
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_pr_watch_capability_missing_never_claims_local_writer(cx: &mut TestAppContext) {
    if child("tru150_pr_watch_capability_missing_never_claims_local_writer") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake { no_pr_watch: true, ..Default::default() });
    let (owner, _sender) = start_mirror(&fixture, fake, cx);
    assert!(owner.read_with(cx, |owner, _| owner.host().is_read_only()));
    assert!(!fixture.iced.join("pr-watch.json").exists());
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn round6_usage_pin_uses_agent_result(cx: &mut TestAppContext) {
    if child("round6_usage_pin_uses_agent_result") {
        return;
    }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(), link_generation: String::new(),
        })
        .unwrap();
    mirror_until(&mut peer, cx, |command| {
        matches!(command, MirrorCommand::Ready)
    });
    cx.update(|cx| crate::pr_live::LivePrs::install(host.read(cx).pr_watch_link(), cx));
    let observed = chrono::Utc::now().timestamp();
    fake.limits.lock().unwrap().absorb(gitterm_core::plan_limits::codex_limits(
        &json!({"limit_id":"codex","plan_type":"pro","primary":{
            "used_percent":42,"window_minutes":300,"resets_at": observed + 3600
        }}),
        observed,
    ).unwrap());
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    shell.update_in(vcx, |shell, window, cx| shell.toggle_usage(window, cx));
    wait_until(vcx, |cx| shell.read_with(cx, |shell, _| {
        shell.usage_input.plan_limits.codex.as_ref().is_some_and(|limits| {
            limits.windows[0].used_percent == Some(42.0)
        })
    }));
    let pin = gitterm_core::plan_limits::RoutingPin {
        provider: gitterm_core::plan_limits::Provider::Codex,
        until: chrono::Utc::now().timestamp() + 3600,
    };
    *fake.action_reply.lock().unwrap() = Some(json!({ "pin": pin }));
    shell.update(vcx, |shell, cx| {
        shell.usage_intent(crate::usage::UsageIntent::PinChanged(Some(pin.clone())), cx);
    });
    wait_until(vcx, |cx| {
        shell.read_with(cx, |shell, _| {
            shell.usage_input.plan_limits.pin.as_ref() == Some(&pin)
        })
    });
    assert!(fake.actions.lock().unwrap().iter().any(|action| matches!(
        action,
        MirrorAction::SetRoutingPin(action)
            if serde_json::from_str::<Option<gitterm_core::plan_limits::RoutingPin>>(&action.pin_json).unwrap().as_ref() == Some(&pin)
    )));
    shell.read_with(vcx, |shell, cx| {
        assert!(
            shell
                .usage_page
                .read(cx)
                .display_lines()
                .iter()
                .any(|line| line == "clear")
        )
    });

    fake.fail_action
        .store(true, std::sync::atomic::Ordering::Relaxed);
    shell.update(vcx, |shell, cx| {
        shell.usage_intent(crate::usage::UsageIntent::PinChanged(None), cx)
    });
    wait_until(vcx, |cx| {
        shell.read_with(cx, |shell, cx| {
            shell
                .usage_page
                .read(cx)
                .display_lines()
                .iter()
                .any(|line| line == "Could not save routing pin: fixture action rejected")
        })
    });
    assert_eq!(
        shell.read_with(vcx, |shell, _| shell.usage_input.plan_limits.pin.clone()),
        Some(pin)
    );

    fake.fail_action
        .store(false, std::sync::atomic::Ordering::Relaxed);
    *fake.action_reply.lock().unwrap() = Some(json!({}));
    shell.update(vcx, |shell, cx| {
        shell.usage_intent(crate::usage::UsageIntent::PinChanged(None), cx)
    });
    wait_until(vcx, |cx| {
        shell.read_with(cx, |shell, _| {
            !shell.usage_input.pin_saving && shell.usage_input.plan_limits.pin.is_none()
        })
    });
    drop(peer);
    mirror_wait(vcx, |cx| shell.read_with(cx, |shell, cx| {
        shell.usage_page.read(cx).display_lines().iter().any(|line| line == crate::task_host::RECONNECT_AGENT)
    }));
    let sent = fake.actions.lock().unwrap().len();
    let pin = vcx.debug_bounds("pin-Codex-1h").expect("routing pin control");
    vcx.simulate_click(pin.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(fake.actions.lock().unwrap().len(), sent);
    assert!(!gitterm_core::plan_limits::PlanLimitsFile::path_in(&fixture.iced).exists());
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru150_mirror_find_and_backfill_leave_pr_facts_to_agent(cx: &mut TestAppContext) {
    if child("tru150_mirror_find_and_backfill_leave_pr_facts_to_agent") { return; }
    cx.background_executor.allow_parking();
    let _fake = LiveFake::new();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let catalog_path = fixture.iced.join("workspaces.json");
    let mut catalog: serde_json::Value = serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
    catalog["workspaces"][0]["chats"] = json!(["mirror-find"]);
    std::fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    *fake.action_reply.lock().unwrap() =
        Some(json!(gitterm_core::chat_facts::runtime::BackfillReport {
            scanned: 1,
            ..Default::default()
        }));
    let (config, _) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = crate::workspace_config::live_desktop_store(lock.clone()).unwrap();
    let services = Arc::new(ServiceContext::production(&fixture.iced, "find-mirror-host").unwrap().for_gpui_live());
    let host = cx.update(|cx| {
        TaskHostOwner::start_agent_tasks_for_test(config, lock, services, fake.clone(), cx)
    }).unwrap();
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new(), link_generation: String::new(),}).unwrap();
    mirror_until(&mut peer, cx, |command| matches!(command, MirrorCommand::Ready));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    vcx.update(|_, cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(desktop));
        crate::pr_live::LivePrs::install(host.read(cx).pr_watch_link(), cx);
    });
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let projects = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&projects).unwrap();
    let transcript = [
        json!({"type":"user","cwd":git.repo,"timestamp":"2026-01-01T00:00:00Z","message":{"content":"Implement TRU-150 fixture"}}),
        json!({"type":"assistant","cwd":git.repo,"timestamp":"2026-01-01T00:00:00Z","message":{"content":[{"type":"tool_use","name":"Bash","id":"create","input":{"command":"gh pr create"}}]}}),
        json!({"type":"user","cwd":git.repo,"timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"create","content":"https://github.com/example/docs/pull/20"}]}}),
    ].into_iter().map(|line| line.to_string()+"\n").collect::<String>();
    std::fs::write(projects.join("mirror-find.jsonl"), transcript).unwrap();
    assert!(gitterm_core::find::build_local_index(&home).iter().any(|entry| entry.id == "mirror-find"));
    let (_runtime, _find) = crate::find_sidebar::tests::attach_find_fixture(
        vcx, &fixture.iced.parent().unwrap().join("find-agent"), &home,
        Default::default(), true,
    );
    shell.update_in(vcx, |shell, window, cx| {
        shell.open_find_sidebar(window, cx);
        let owner = shell.find_owner(cx);
        shell.find_outcome(&owner, &crate::find_sidebar::FindOutcome::SetScope(gitterm_core::chats::ChatScope::Machine), window, cx);
    });
    wait_until(vcx, |cx| shell.read_with(cx, |shell, _| shell.find_state.borrow().index(&None).is_some_and(|index| index.entries.iter().any(|e| e.id == "mirror-find"))));
    assert!(!fixture.iced.join("chat-meta/claude-mirror-find.json").exists());
    shell.update_in(vcx, |shell, window, cx| {
        shell.index_older_chats(window, cx);
        assert!(shell.chat_backfill_running, "{:?}", shell.owner.read(cx).error);
    });
    wait_until(vcx, |cx| shell.read_with(cx, |shell, _| {
        shell.chat_backfill_note.as_deref() == Some("Indexed 1 older chats")
    }));
    let actions = fake.actions.lock().unwrap();
    assert_eq!(
        actions.iter().filter(|action| matches!(action, MirrorAction::IndexOlderChats(_))).count(),
        1
    );
    drop(actions);
    assert!(!fixture.iced.join("chat-meta/claude-mirror-find.json").exists());

    fake.fail_action.store(true, std::sync::atomic::Ordering::Relaxed);
    shell.update_in(vcx, |shell, window, cx| shell.index_older_chats(window, cx));
    wait_until(vcx, |cx| shell.read_with(cx, |shell, _| {
        shell.chat_backfill_note.as_deref() == Some("Indexing failed: fixture action rejected")
    }));
    shell.update_in(vcx, |shell, window, cx| shell.open_find_sidebar(window, cx));
    drop(peer);
    mirror_wait(vcx, |cx| host.read_with(cx, |host, _| {
        host.notice.as_ref().is_some_and(|notice| notice.starts_with("Agent disconnected"))
    }));
    let backfill = vcx.debug_bounds("find-backfill").expect("backfill control");
    assert!(vcx.debug_bounds("find-backfill-note").is_some());
    let sent = fake.actions.lock().unwrap().len();
    vcx.simulate_click(backfill.center(), gpui::Modifiers::none());
    vcx.run_until_parked();
    shell.read_with(vcx, |shell, _| {
        assert_eq!(shell.chat_backfill_note.as_deref(), Some("Indexing failed: fixture action rejected"));
    });
    assert_eq!(fake.actions.lock().unwrap().len(), sent);
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn stage6_task_rail_keeps_last_agent_rows_and_marks_them_stale(cx: &mut TestAppContext) {
    if child("stage6_task_rail_keeps_last_agent_rows_and_marks_them_stale") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake, cx);
    peer.events.send(MirrorEvent::ReplayDone {
        task_host_error: String::new(),
        link_generation: String::new(),
    }).unwrap();
    mirror_until(&mut peer, cx, |command| matches!(command, MirrorCommand::Ready));
    let snapshot = fixture.iced.join("agent-projection.json");
    let mut saved = task_at("last-known-task", TaskLifecycle::Running, &git.worktree);
    saved.workspace.location = gitterm_core::tasks::WorkspaceLocationIdentity::Local {
        directory: git.repo.clone(),
    };
    let document = TaskStoreDocument {
        tasks: vec![saved],
        ..Default::default()
    };
    std::fs::write(&snapshot, serde_json::to_vec(&document).unwrap()).unwrap();
    peer.workers.send(Ok(MirrorSnapshot {
        revision: 1,
        store_path: snapshot.to_string_lossy().into_owned(),
        store_revision: 1,
        ..Default::default()
    })).unwrap();
    mirror_wait(cx, |cx| host.read_with(cx, |host, _| {
        host.host().store().as_ref().is_some_and(|store| store.get("last-known-task").is_some())
    }));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    shell.update(vcx, |shell, cx| shell.update_regions(|regions| {
        regions.sidebar_mode = crate::SidebarMode::Tasks;
        regions.sidebar_collapsed = false;
    }, cx));
    crate::h2_tests::draw(vcx);
    assert!(vcx.debug_bounds("task-rail").is_some());
    assert!(vcx.debug_bounds("task-row-last-known-task").is_some());
    assert!(vcx.debug_bounds("task-state-stale").is_none());
    drop(peer);
    mirror_wait(vcx, |cx| host.read_with(cx, |host, _| {
        host.notice.as_ref().is_some_and(|notice| notice.starts_with("Agent disconnected"))
    }));
    crate::h2_tests::draw(vcx);
    assert!(vcx.debug_bounds("task-state-stale").is_some());
    assert!(vcx.debug_bounds("task-row-last-known-task").is_some());
    assert!(host.read_with(vcx, |host, _| host.host().store().as_ref().unwrap().get("last-known-task").is_some()));
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru150_mirror_disconnect_logs_cause_once(cx: &mut TestAppContext) {
    if child("tru150_mirror_disconnect_logs_cause_once") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    for cause in [Some("event stream error (invalid argument): fixture rejection"), None] {
        let fake = Arc::new(MirrorFake::default());
        let peer = mirror_peer(&fake, &fixture);
        let (owner, _) = start_mirror(&fixture, fake, cx);
        drop(peer.commands);
        if let Some(cause) = cause {
            peer.events.send(MirrorEvent::Disconnected { reason: cause.into() }).unwrap();
        }
        drop(peer.events);
        mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| owner.notice.as_ref().is_some_and(|n| n.starts_with("Agent disconnected ("))));
        let expected = cause.unwrap_or("event stream closed without a terminal cause");
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.notice.as_deref(), Some(format!("Agent disconnected ({expected}). Task state is stale. Start or reconnect the GitTerm agent.").as_str()));
            assert!(!owner.chat_mcp_ready());
        });
        owner.update(cx, |owner, _| owner.shutdown());
    }
}

#[gpui::test]
fn tru150_mirror_readiness_timeout_logs_once(cx: &mut TestAppContext) {
    if child("tru150_mirror_readiness_timeout_logs_once") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake::default());
    // Keep both halves alive without ReplayDone: only the readiness deadline
    // may end this connection, rather than an EOF or a transport error.
    let _peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake, cx);
    let timed_out = |cx: &mut TestAppContext| {
        owner.read_with(cx, |owner, _| owner.notice.as_ref().is_some_and(|n| n.contains("not ready within 15 seconds")))
    };
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(14));
    cx.run_until_parked();
    assert!(!timed_out(cx));
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(timed_out(cx));
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn task_mirror_no_poll_sleep(cx: &mut TestAppContext) {
    if child("task_mirror_no_poll_sleep") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake, cx);
    peer.events.send(MirrorEvent::ReplayDone {
        task_host_error: String::new(),
        link_generation: "fixture-link".into(),
    }).unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    peer.workers.send(Ok(MirrorSnapshot {
        revision: 1,
        ..Default::default()
    })).unwrap();
    mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| owner.test_worker_revision() == Some(1)));
    let wakes = owner.read_with(cx, |owner, _| owner.test_mirror_ingress_wakes());
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert_eq!(owner.read_with(cx, |owner, _| owner.test_mirror_ingress_wakes()), wakes);
    peer.workers.send(Ok(MirrorSnapshot {
        revision: 2,
        ..Default::default()
    })).unwrap();
    cx.run_until_parked();
    assert_eq!(owner.read_with(cx, |owner, _| owner.test_worker_revision()), Some(2));
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_ownership_refusal_has_no_mcp_failure_warning(cx: &mut TestAppContext) {
    if child("tru150_ownership_refusal_has_no_mcp_failure_warning") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let task_lock = HostLock::try_acquire(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE).unwrap().unwrap();
    let fake = Arc::new(MirrorFake { not_owner: true, ..Default::default() });
    let (owner, _) = start_mirror(&fixture, fake, cx);
    owner.read_with(cx, |owner, _| {
        assert!(owner.agent_task_failure.is_none());
        let notice = owner.notice.as_ref().unwrap();
        assert!(notice.contains("read-only"));
        assert!(!notice.contains("need a restart"));
        assert!(!notice.contains("could not start"));
    });
    owner.update(cx, |owner, _| owner.shutdown());
    drop(task_lock);
}

#[gpui::test]
fn tru150_startup_failure_warning_survives_read_only_startup(cx: &mut TestAppContext) {
    if child("tru150_startup_failure_warning_survives_read_only_startup") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let cause = "bind agent task MCP 127.0.0.1:8798: address in use";
    let fake = Arc::new(MirrorFake { task_host_error: cause.into(), ..Default::default() });
    let _peer = mirror_peer(&fake, &fixture);
    let connection = fake.connections.lock().unwrap().pop_front().unwrap();
    let (owner, _) = start_mirror(&fixture, fake, cx);
    owner.read_with(cx, |owner, _| {
        assert!(!owner.mirrors_tasks());
        assert!(owner.host().is_read_only());
        assert!(owner.notice.as_ref().unwrap().contains(cause));
        assert!(owner.notice.as_ref().unwrap().contains("need a restart"));
        assert_eq!(owner.notice, owner.agent_task_failure);
    });
    // Replay after a reconnect must retain the warning.
    owner.update(cx, |owner, cx| {
        let (generation, _events) = owner.agent_connected(connection, cx);
        owner.agent_event(generation, MirrorEvent::ReplayDone { task_host_error: cause.into(), link_generation: String::new(),}, cx);
        assert!(owner.agent_task_failure.as_ref().unwrap().contains(cause));
        assert!(owner.notice.as_ref().unwrap().contains(cause));
    });
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn task_progress_snapshot_does_not_refresh_rosters(cx: &mut TestAppContext) {
    if child("task_progress_snapshot_does_not_refresh_rosters") {
        return;
    }
    use crate::{
        idle_redraw_tests::{SHELL_RENDERS, SIDEBAR_RENDERS},
        roster_sync_tests::{FACTS_READS, PROJECTIONS, SYNCS, WORKERS_VISITED, live_scale_fixture},
        task_panel::PROGRESS_RENDERS,
    };
    use gitterm_core::remote::client::{TaskProgressRow, TaskProgressUpdate};

    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake, cx);
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(owner.clone())));
    peer.events.send(MirrorEvent::ReplayDone {
        task_host_error: String::new(),
        link_generation: String::new(),
    }).unwrap();
    mirror_until(&mut peer, cx, |command| matches!(command, MirrorCommand::Ready));
    let (root, shell, _, cx) = live_scale_fixture(cx);
    let path = root.path().join("tasks.json");
    let task_id = "placeholder-task-0";
    let mut document = shell.read_with(cx, |shell, _| {
        let facts = shell.roster_facts.as_ref().unwrap();
        TaskStoreDocument {
            tasks: facts.tasks.clone(),
            delegations: facts.workers.iter().rev().cloned().collect(),
            ..Default::default()
        }
    });
    document.tasks[0] = task(task_id, TaskLifecycle::Running);
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    peer.workers.send(Ok(MirrorSnapshot {
        revision: 1,
        store_path: path.to_string_lossy().into_owned(),
        store_revision: 1,
        ..Default::default()
    })).unwrap();
    mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| {
        owner.test_worker_revision() == Some(1)
    }));
    cx.run_until_parked();

    let counts = || [SYNCS.get(), WORKERS_VISITED.get(), PROJECTIONS.get(), FACTS_READS.get()];
    let loads = owner.read_with(cx, |owner, _| owner.test_mirror_store_loads());
    let send = |cx: &mut gpui::VisualTestContext, task_id: &str, phase: &str| {
        peer.workers.send(Ok(MirrorSnapshot {
            task_progress: Some(TaskProgressUpdate {
                rows: vec![TaskProgressRow { task_id: task_id.into(), phase: Some(phase.into()), ..Default::default() }],
                ..Default::default()
            }),
            ..Default::default()
        })).unwrap();
        mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| {
            owner.live_task_progress(task_id).and_then(|row| row.phase.as_deref()) == Some(phase)
        }));
        cx.run_until_parked();
        assert_eq!(owner.read_with(cx, |owner, _| owner.test_mirror_store_loads()), loads);
    };

    let before = (counts(), SHELL_RENDERS.get(), PROGRESS_RENDERS.get());
    send(cx, task_id, "Thinking");
    assert_eq!((counts(), SHELL_RENDERS.get(), PROGRESS_RENDERS.get()), before,
        "a hidden detail must leave the window idle");

    shell.update_in(cx, |shell, window, cx| {
        shell.ensure_task_panel(window, cx);
        shell.selected_task = Some(task_id.into());
        cx.notify();
    });
    cx.run_until_parked();
    assert!(PROGRESS_RENDERS.get() > before.2, "the task detail must be mounted");
    let before = (counts(), SHELL_RENDERS.get(), SIDEBAR_RENDERS.get(), PROGRESS_RENDERS.get());
    send(cx, task_id, "Responding");
    assert_eq!(counts(), before.0, "task progress must leave unrelated views idle");
    // GPUI always renders the window root and marks ancestors of a dirty view.
    assert_eq!(
        [SHELL_RENDERS.get() - before.1, SIDEBAR_RENDERS.get() - before.2,
            PROGRESS_RENDERS.get() - before.3],
        [1, 0, 1],
        "visible progress redraws [shell, sidebar, detail]",
    );
    let before = (counts(), SHELL_RENDERS.get(), PROGRESS_RENDERS.get());
    send(cx, "placeholder-task-1", "Thinking");
    assert_eq!((counts(), SHELL_RENDERS.get(), PROGRESS_RENDERS.get()), before,
        "progress for a different task must leave the visible detail idle");

    shell.update(cx, |shell, cx| {
        shell.selected_task = None;
        cx.notify();
    });
    cx.run_until_parked();
    let before = (counts(), SHELL_RENDERS.get(), PROGRESS_RENDERS.get());
    send(cx, task_id, "Running Bash");
    assert_eq!((counts(), SHELL_RENDERS.get(), PROGRESS_RENDERS.get()), before);

    peer.workers.send(Ok(MirrorSnapshot {
        task_progress: Some(TaskProgressUpdate { replace: true, ..Default::default() }),
        ..Default::default()
    })).unwrap();
    mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| {
        owner.live_task_progress(task_id).is_none()
            && owner.live_task_progress("placeholder-task-1").is_none()
    }));
    assert_eq!((counts(), SHELL_RENDERS.get(), PROGRESS_RENDERS.get()), before);
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn roster_and_pr_snapshot_budgets_at_live_scale(cx: &mut TestAppContext) {
    if child("roster_and_pr_snapshot_budgets_at_live_scale") {
        return;
    }
    use crate::roster_sync_tests::{
        FACTS_READS, INPUT_CLONES, PR_PARSES, PROJECTIONS, SYNCS, WORKERS, WORKERS_VISITED,
        live_scale_fixture,
    };
    use gitterm_core::merge_plan::PrState;
    use gitterm_core::prs::{PullCore, WatchedPr};
    use gitterm_core::remote::protocol::v6::{
        PrChange, PrRevision, PrRootGroup, PrRow, PrWatchStatus, PrWorkspace, WatchPrsEvent,
        pr_change::Change,
    };
    use gitterm_gpui_chat::model::roster::WorkerState;

    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake.clone(), cx);
    let (pr_send, pr_receive) = tokio::sync::mpsc::channel(8);
    fake.pr_watches.lock().unwrap().push_back(pr_receive);
    cx.update(|cx| {
        let link = owner.read(cx).pr_watch_link();
        crate::pr_live::LivePrs::install(link, cx);
        cx.set_global(crate::task_host::GpuiTaskHost(owner.clone()));
    });
    let ready = |peer: &mut MirrorPeer, cx: &mut TestAppContext| {
        peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new(), link_generation: String::new() }).unwrap();
        mirror_until(peer, cx, |command| matches!(command, MirrorCommand::Ready));
    };
    ready(&mut peer, cx);
    let (root, shell, chat, cx) = live_scale_fixture(cx);
    let path = root.path().join("tasks.json");
    let mut document = shell.read_with(cx, |shell, _| {
        let facts = shell.roster_facts.as_ref().unwrap();
        gitterm_core::tasks::TaskStoreDocument {
            tasks: facts.tasks.clone(),
            delegations: facts.workers.iter().rev().cloned().collect(),
            ..Default::default()
        }
    });
    let write = |document: &gitterm_core::tasks::TaskStoreDocument| {
        std::fs::write(&path, serde_json::to_vec(document).unwrap()).unwrap();
    };
    write(&document);
    let live = cx.update(|_, cx| cx.global::<crate::pr_live::LivePrs>().clone());
    let mut row = MirrorWorker {
        task_id: "placeholder-task-0".into(),
        task_session_id: "placeholder-worker-session-0".into(),
        workspace: "Placeholder 0".into(),
        live: true,
        needs_input: false,
        agent_session_id: "placeholder-worker".into(),
    };
    let mut revision = 0;
    let mut send = |peer: &MirrorPeer, cx: &mut gpui::VisualTestContext, mut snapshot: MirrorSnapshot| {
        revision += 1;
        snapshot.revision = revision;
        peer.workers.send(Ok(snapshot)).unwrap();
        mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| {
            owner.test_worker_revision() == Some(revision)
        }));
    };
    let event = |row: Option<&MirrorWorker>, store_revision| MirrorSnapshot {
        workers: row.into_iter().cloned().collect(),
        store_path: path.to_string_lossy().into_owned(),
        store_revision,
        ..Default::default()
    };
    let assert_worker = |cx: &mut gpui::VisualTestContext, card_state, roster_state| {
        chat.read_with(cx, |chat, _| {
            let card = chat.test_cards().iter().find(|card| {
                card.delegation.delegation_id == "placeholder-worker-0"
            }).unwrap();
            assert_eq!(card.worker.as_ref().unwrap()["session_state"], card_state);
        });
        shell.read_with(cx, |shell, _| {
            let row = shell.roster_projections_seen[&chat.entity_id()].rows.iter().find(|row| {
                row.id == "dlg:placeholder-worker-0"
            }).unwrap();
            assert_eq!(row.state, roster_state);
        });
    };
    let counts = || [SYNCS.get(), WORKERS_VISITED.get(), INPUT_CLONES.get(), PROJECTIONS.get(), FACTS_READS.get()];
    let budget = |label, before: [usize; 5]| {
        let after = counts();
        let delta = std::array::from_fn::<_, 5, _>(|n| after[n] - before[n]);
        eprintln!("TRU-303 {label} (syncs, visits, inputs, projections, facts reads): {delta:?}");
        delta
    };
    send(&peer, cx, event(None, 1));
    assert_worker(cx, "exited", WorkerState::Failed);

    let before = counts();
    send(&peer, cx, event(Some(&row), 1));
    // Two parent chats own a delegation using this worker session.
    assert_eq!(budget("worker started", before), [1, WORKERS, 2, 2, 1]);
    assert_worker(cx, "running", WorkerState::Running);

    let before = counts();
    send(&peer, cx, event(Some(&row), 1));
    assert_eq!(budget("unchanged worker snapshot", before), [0; 5]);

    row.needs_input = true;
    send(&peer, cx, event(Some(&row), 1));
    assert_worker(cx, "waiting", WorkerState::Waiting);
    send(&peer, cx, event(None, 1));
    assert_worker(cx, "exited", WorkerState::Failed);

    send(&peer, cx, event(Some(&row), 1));
    owner.update(cx, |owner, _| owner.test_clear_worker_snapshot());
    let before = counts();
    send(&peer, cx, event(None, 1));
    assert_eq!(budget("clear followed by empty snapshot", before), [1, WORKERS, 2, 2, 1]);
    assert_worker(cx, "exited", WorkerState::Failed);

    let finished = document.delegations.last_mut().unwrap();
    finished.status = gitterm_core::tasks::DelegationStatus::Completed;
    finished.result = Some(serde_json::from_value(json!({
        "handoff": {"summary": "Placeholder result", "updated_at": "2026-01-01T00:00:00Z"}
    })).unwrap());
    write(&document);
    send(&peer, cx, event(None, 2));
    assert_worker(cx, "done", WorkerState::Done);

    let before = counts();
    const EVENTS: usize = 12;
    for _ in 0..EVENTS {
        owner.update(cx, |_, cx| cx.notify());
    }
    cx.run_until_parked();
    let noisy = budget("unchanged host notifications", before);
    assert_eq!(&noisy[..4], &[EVENTS, WORKERS * EVENTS, 0, 0]);
    assert!(noisy[4] <= 2);

    let before = counts();
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    cx.run_until_parked();
    assert_eq!(budget("unchanged saved facts", before), [0, 0, 0, 0, 1]);
    let before = counts();
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(shell.workspaces[1].workspace.id, window, cx);
    });
    crate::h2_tests::draw(cx);
    let switched = budget("workspace switch", before);
    assert!(switched[0] <= 1 && switched[1] <= WORKERS);
    assert!(switched[4] <= 2);

    let key = gitterm_core::merge_plan::PrKey::new("placeholder/repo", 1);
    let id = key.id();
    let pr_key_repo = key.repo.clone();
    let mut pr = WatchedPr::new(key);
    pr.snapshot.core = Some(PullCore { state: Some(PrState::Open), ..Default::default() });
    let pr_row = |json| Change::Pr(PrRow {
        repo: pr_key_repo.clone(),
        id: id.clone(),
        row_json: Some(json),
    });
    let workspace = Change::Workspace(PrWorkspace {
        layout_key: "placeholder".into(),
        groups: vec![PrRootGroup {
            root: "placeholder".into(),
            title: "Placeholder PR".into(),
            pr_ids: vec![id.clone()],
        }],
    });
    let status = Change::Status(PrWatchStatus::default());
    let mut seq = 0;
    let mut send_pr = |sender: &MirrorPrSender, cx: &mut gpui::VisualTestContext, reset, changes: Vec<Change>| {
        seq += 1;
        sender.try_send(Ok(WatchPrsEvent {
            revision: Some(PrRevision { agent_epoch: "fixture".into(), seq }),
            changes: changes.into_iter().map(|change| PrChange { change: Some(change) }).collect(),
            snapshot: reset,
            reset,
            last_page: reset,
        })).unwrap();
        cx.run_until_parked();
    };
    let before = counts();
    let parses = PR_PARSES.get();
    let refreshes = live.revision();
    let identical = serde_json::to_string(&pr).unwrap();
    send_pr(&pr_send, cx, true, vec![pr_row(identical.clone()), workspace.clone(), status.clone()]);
    // WatchPrs bypasses the task owner. A PR-only publication stays below
    // the former one roster pass and one saved-facts read budget.
    assert_eq!(budget("PR-only delta stream snapshot", before), [0; 5]);
    assert_eq!(PR_PARSES.get(), parses + 1);
    assert_eq!(live.revision(), refreshes + 1);
    let before = counts();
    send_pr(&pr_send, cx, false, vec![pr_row(identical)]);
    assert_eq!(budget("identical PR JSON", before), [0; 5]);
    assert_eq!(PR_PARSES.get(), parses + 1);
    assert_eq!(live.revision(), refreshes + 1);

    pr.checked_at = Some("2026-01-01T00:00:00Z".into());
    let before = counts();
    send_pr(&pr_send, cx, false, vec![pr_row(serde_json::to_string(&pr).unwrap())]);
    assert_eq!(budget("PR heartbeat within 60 seconds", before), [0; 5]);
    assert_eq!(live.revision(), refreshes + 1);
    assert_eq!(live.read(|snapshot| snapshot.watch.prs[&id].checked_at.clone()), pr.checked_at);
    assert_eq!(live.read(|snapshot| snapshot.groups["placeholder"][0].prs[0].checked_at.clone()), pr.checked_at);

    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    pr.checked_at = Some("2026-01-01T00:01:00Z".into());
    send_pr(&pr_send, cx, false, vec![pr_row(serde_json::to_string(&pr).unwrap())]);
    assert_eq!(live.revision(), refreshes + 2);
    pr.snapshot.core.as_mut().unwrap().state = Some(PrState::Merged);
    let merged = serde_json::to_string(&pr).unwrap();
    send_pr(&pr_send, cx, false, vec![pr_row(merged.clone())]);
    assert_eq!(live.revision(), refreshes + 3);
    assert_eq!(live.read(|snapshot| snapshot.watch.prs[&id].snapshot.core.as_ref().unwrap().state), Some(PrState::Merged));

    let mut stream = pr_send;
    for seconds in [1, 2] {
        let (next, receiver) = tokio::sync::mpsc::channel(8);
        fake.pr_watches.lock().unwrap().push_back(receiver);
        let parses = PR_PARSES.get();
        send_pr(&stream, cx, false, vec![pr_row("{".into())]);
        assert_eq!(PR_PARSES.get(), parses + 1, "failed parses never enter the deduplication state");
        assert!(live.read(|snapshot| snapshot.error.as_deref().is_some_and(|error| error.contains("Read PR row"))));
        cx.executor().advance_clock(Duration::from_secs(seconds));
        cx.run_until_parked();
        stream = next;
    }

    let (next, receiver) = tokio::sync::mpsc::channel(8);
    fake.pr_watches.lock().unwrap().push_back(receiver);
    drop(stream);
    cx.run_until_parked();
    assert!(live.read(|snapshot| snapshot.error.as_deref() == Some("Agent PR stream ended")));
    cx.executor().advance_clock(Duration::from_secs(4));
    cx.run_until_parked();

    let parses = PR_PARSES.get();
    let refreshes = live.revision();
    send_pr(&next, cx, true, vec![pr_row(merged), workspace, status]);
    assert_eq!(PR_PARSES.get(), parses + 1);
    assert_eq!(live.revision(), refreshes + 1);
    assert!(live.read(|snapshot| snapshot.error.is_none()));
    owner.update(cx, |owner, _| owner.shutdown());
}
