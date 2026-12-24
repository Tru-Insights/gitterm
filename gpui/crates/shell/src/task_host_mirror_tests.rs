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
    actions: MirrorMutex<Vec<MirrorAction>>,
    controls: MirrorMutex<Vec<gitterm_core::remote::client::TaskControlRequest>>,
    fail_action: std::sync::atomic::AtomicBool,
    action_reply: MirrorMutex<Option<serde_json::Value>>,
    resumed: MirrorMutex<Option<serde_json::Value>>,
    handshakes: std::sync::atomic::AtomicUsize,
}
impl MirrorLink for MirrorFake {
    fn handshake(&self) -> Result<MirrorHandshake, String> {
        self.handshakes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
    fn watch_tasks(&self) -> Result<MirrorWorkers, String> {
        self.watch
            .lock()
            .unwrap()
            .take()
            .ok_or("fixture watch unavailable".into())
    }
    fn host_action(&self, action: MirrorAction) -> Result<serde_json::Value, String> {
        let resume = matches!(&action, MirrorAction::ResumeTaskWorker(_));
        let has_reply = matches!(&action, MirrorAction::SetRoutingPin(_) | MirrorAction::IndexOlderChats(_));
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
    workers: std::sync::mpsc::Sender<Result<MirrorSnapshot, String>>,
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
    let (workers, receiver) = std::sync::mpsc::channel();
    *fake.watch.lock().unwrap() = Some(MirrorWorkers {
        receiver,
        alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    MirrorPeer {
        commands: output,
        events,
        workers,
    }
}
fn start_mirror(
    fixture: &Fixture,
    fake: Arc<MirrorFake>,
    enabled: bool,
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
            TaskHostOwner::start_agent_tasks_for_test(config, lock, services, enabled, fake, cx)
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
fn mirror_dispatch(
    cx: &mut TestAppContext,
    sender: &TaskControlSender,
    operation: TaskControlOperation,
) -> serde_json::Value {
    let pending = sender.enqueue(operation, Some("caller".into())).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        send.send(runtime.block_on(pending)).unwrap();
    });
    let mut result = None;
    mirror_wait(cx, |_| {
        result = receive.try_recv().ok();
        result.is_some()
    });
    result.unwrap().unwrap()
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
    let (owner, sender) = start_mirror(&fixture, fake.clone(), true, cx);
    owner.read_with(cx, |owner, _| {
        assert_eq!(owner.test_mirror_state(), (true, true, false, false));
        assert!(owner.task_endpoint().is_none());
        assert_eq!(owner.claude_mcp_servers("pane").len(), 0);
        assert!(!owner.chat_mcp_ready());
        assert!(!owner.has_browser_listener());
    });
    owner.update(cx, |owner, cx| {
        use gitterm_core::task_commands::TaskMutationAction;
        let Err(error) = owner.execute_panel_action(TaskMutationAction::ArchiveTask { task_id: "worker".into() }, cx) else {
            panic!("offline task action was allowed");
        };
        assert_eq!(error, "Agent task connection is unavailable");
    });
    assert!(fake.actions.lock().unwrap().is_empty());
    let hello = fake.hellos.lock().unwrap()[0].clone();
    assert!(hello.task_mcp_url.is_empty() && hello.task_mcp_token.is_empty());
    assert!(hello.browser_mcp_url.is_empty() && hello.browser_mcp_token.is_empty());
    peer.events
        .send(MirrorEvent::TaskMcp {
            browser_url: "http://127.0.0.1:23458/mcp".into(),
            browser_token: "browser-bearer".into(),
            link_generation: "first-link".into(),
            url: "http://127.0.0.1:23456/mcp".into(),
            token: "fixture-agent-bearer".into(),
        })
        .unwrap();
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    assert_eq!(
        mirror_command(&mut peer, cx),
        MirrorCommand::PaneChats(gitterm_core::remote::task_host_link::PaneChats { chats: vec![] })
    );
    mirror_wait(cx, |cx| {
        owner.read_with(cx, |owner, _| owner.claude_mcp_servers("pane").len() == 2)
    });
    owner.read_with(cx, |owner, _| {
        let descriptor = &owner.claude_mcp_servers("pane")[0];
        assert_eq!(
            descriptor.config["mcpServers"]["gitterm_tasks"]["url"],
            "http://127.0.0.1:23456/mcp?caller=pane"
        );
        assert!(descriptor.env.contains(&(
            gitterm_core::task_mcp::TASK_MCP_TOKEN_ENV.into(),
            "fixture-agent-bearer".into()
        )));
        assert!(!owner.has_browser_listener());
        assert!(owner.chat_mcp_ready());
        assert!(matches!(owner.browser_host(), Some(crate::browser::Host::Agent { link_generation, .. }) if link_generation == "first-link"));
        assert_eq!(owner.browser_environment("pane"), vec![
            (gitterm_browser::browser_mcp::BROWSER_MCP_URL_ENV.into(), "http://127.0.0.1:23458/mcp?caller=pane".into()),
            (gitterm_browser::browser_mcp::BROWSER_MCP_TOKEN_ENV.into(), "browser-bearer".into()),
        ]);
        assert_eq!(owner.claude_mcp_servers("pane")[1].config["mcpServers"]["gitterm_browser"]["url"], "http://127.0.0.1:23458/mcp?caller=pane");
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
        mirror_dispatch(
            cx,
            &sender,
            TaskControlOperation::List(ListTasksRequest {
                include_archived: false
            })
        ),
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
            .create_from_panel(create, "form-id".into(), cx)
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
    owner.update(cx, |owner, cx| {
        assert_eq!(owner.refresh_seed(cx), Reseed::Reseeded);
    });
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
        let (owner, _) = start_mirror(&fixture, fake, true, cx);
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.test_mirror_state(), (false, true, false, false));
            assert!(owner.task_endpoint().is_none());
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
fn tru150_s6_switch_off_does_not_handshake_and_rejected_hello_can_host_with_lock(
    cx: &mut TestAppContext,
) {
    if child("tru150_s6_switch_off_does_not_handshake_and_rejected_hello_can_host_with_lock") {
        return;
    }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    for enabled in [false, true] {
        let fake = Arc::new(MirrorFake {
            reject: true,
            ..Default::default()
        });
        let (owner, _) = start_mirror(&fixture, fake.clone(), enabled, cx);
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.test_mirror_state(), (false, false, true, true));
            assert!(owner.task_endpoint().is_some());
            assert!(owner.has_browser_listener());
        });
        assert_eq!(
            fake.handshakes.load(std::sync::atomic::Ordering::Relaxed),
            usize::from(enabled)
        );
        if enabled {
            assert!(
                HostLock::try_acquire(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE)
                    .unwrap()
                    .is_none()
            );
        }
        owner.update(cx, |owner, _| owner.shutdown());
    }
}

#[gpui::test]
fn tru150_s6_full_panes_close_delivery_once_busy_held_and_reconnect(cx: &mut TestAppContext) {
    if child("tru150_s6_full_panes_close_delivery_once_busy_held_and_reconnect") {
        return;
    }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, git) = fixture();
    let chats = Chats::new(&fixture, cx);
    let workspace: gitterm_core::workspace_config::WorkspaceConfig = serde_json::from_value(json!({"name":"FX", "dir":git.repo, "repos":[git.outside], "abbrev":"FX", "color":"blue", "tabs":[]})).unwrap();
    chats.set_workspaces(vec![workspace], cx);
    let saved = crate::chat::SavedChat {
        uid: "fixture".into(),
        cwd: git.outside.clone(),
        provider: fixture.roots.provider(),
        session_id: None,
        records: vec![],
    };
    let (pane, window) = cx.add_window_view(|window, cx| {
        crate::chat::ChatPane::history(crate::chat::RuntimeShutdown::new(), saved, window, cx)
    });
    let program = super::delivery_tests::fake_claude(fixture.iced.parent().unwrap());
    let preview = fixture.roots.clone();
    pane.update_in(window, |pane, window, cx| {
        pane.bind_tab_context(crate::WorkspaceId::fixture(1), crate::data::SessionId::fixture(17), cx);
        pane.bind_task_session("task", "session");
        pane.start_fake_runtime(preview, &program, window, cx)
    })
    .unwrap();
    let target = pane.read_with(cx, |pane, _| pane.target());
    chats.owner.update(cx, |owner, _| {
        owner.chats.insert(target.session_uid.clone(), pane.clone());
    });
    mirror_wait(cx, |cx| pane.read_with(cx, |pane, _| pane.runtime_ready()));
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake.clone(), true, cx);
    owner.update(cx, |owner, cx| {
        owner.set_pane_chat_metadata(
            vec![(target.session_uid.clone(), "Pane label".into(), true)],
            cx,
        )
    });
    peer.events
        .send(MirrorEvent::TaskMcp {
            browser_url: "http://127.0.0.1:23458/mcp".into(),
            browser_token: "browser-bearer".into(),
            link_generation: "first-link".into(),
            url: "http://127.0.0.1:23456/mcp".into(),
            token: "first-bearer".into(),
        })
        .unwrap();
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    let MirrorCommand::PaneChats(snapshot) = mirror_command(&mut peer, cx) else {
        panic!("missing pane snapshot")
    };
    assert_eq!(
        snapshot.chats,
        vec![gitterm_core::remote::task_host_link::PaneChat {
            session_uid: target.session_uid.clone(),
            busy: false,
            chat_session_id: None,
            workspace: "FX".into(),
            cwd: git.outside.clone(),
            home: git.repo.clone(),
            repos: vec![git.outside.clone()],
            remote: false,
            target: Some(target.clone()),
            workspace_uid: crate::layout::stable_path_hash(&git.repo),
            label: "Pane label".into(),
            active: true
        }]
    );
    owner.update(cx, |owner, cx| {
        use gitterm_gpui_chat::interactions::{DismissRequest, TranscriptAction};
        owner.card_action(
            target.tab_id,
            TranscriptAction::SendDelegation {
                id: "card".into(),
                finding_ids: vec!["finding".into()],
            },
            cx,
        );
        owner.card_action(
            target.tab_id,
            TranscriptAction::Dismiss(DismissRequest {
                id: "card".into(),
                label: "Dismiss".into(),
                active: false,
            }),
            cx,
        );
        owner
            .execute_panel_action(
                gitterm_core::task_commands::TaskMutationAction::Session(
                    gitterm_core::session::Effect::Close(target.clone()),
                ),
                cx,
            )
            .unwrap()
            .detach();
    });
    mirror_wait(cx, |_| fake.actions.lock().unwrap().len() == 3);
    let actions = fake.actions.lock().unwrap().clone();
    assert!(actions.contains(&MirrorAction::SendDelegation(
        gitterm_core::remote::client::SendDelegationAction {
            session_uid: target.session_uid.clone(),
            delegation_id: "card".into(),
            finding_ids: vec!["finding".into()]
        }
    )));
    assert!(actions.contains(&MirrorAction::DismissDelegation(
        gitterm_core::remote::client::DismissDelegationAction {
            session_uid: target.session_uid.clone(),
            delegation_id: "card".into()
        }
    )));
    assert!(actions.contains(&MirrorAction::CloseWorker(
        gitterm_core::remote::client::CloseWorkerAction {
            task_id: "task".into(),
            task_session_id: "session".into()
        }
    )));
    let delivery = gitterm_core::remote::task_host_link::DeliverToPane {
        id: uuid::Uuid::new_v4().to_string(),
        session_uid: target.session_uid.clone(),
        prompt: "Delivered result".into(),
    };
    peer.events
        .send(MirrorEvent::DeliverToPane(delivery.clone()))
        .unwrap();
    let receipt = mirror_until(&mut peer, cx, |command| {
        matches!(command, MirrorCommand::PaneDeliveryResult(_))
    });
    assert!(
        matches!(&receipt, MirrorCommand::PaneDeliveryResult(result) if result.status == "delivered")
    );
    // Simulate app restart: discard all recipient memory, retaining only its config.
    // A delivered UUID must still return its receipt and never enter the pane again.
    assert!(fixture.iced.join("pane-deliveries.json").is_file());
    owner.update(cx, |owner, _| {
        owner.test_restart_pane_recipient();
    });
    peer.events
        .send(MirrorEvent::DeliverToPane(delivery.clone()))
        .unwrap();
    assert_eq!(
        mirror_until(&mut peer, cx, |command| matches!(
            command,
            MirrorCommand::PaneDeliveryResult(_)
        )),
        receipt
    );
    mirror_wait(cx, |_| {
        std::fs::read_to_string(git.outside.join("prompts.jsonl")).is_ok()
    });
    assert_eq!(
        std::fs::read_to_string(git.outside.join("prompts.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    // A pending foreground send is busy before the provider's next event.
    mirror_wait(cx, |cx| !pane.read_with(cx, |pane, _| pane.is_working()));
    pane.update(cx, |pane, cx| {
        pane.submit_prompt("Human turn".into(), cx);
    });
    assert!(pane.read_with(cx, |pane, _| pane.is_working()));
    let held = gitterm_core::remote::task_host_link::DeliverToPane {
        id: uuid::Uuid::new_v4().to_string(),
        session_uid: target.session_uid.clone(),
        prompt: "Held result".into(),
    };
    // Feed on the foreground before pumping the fake provider's completion.
    owner.update(cx, |owner, cx| {
        owner.test_mirror_event(MirrorEvent::DeliverToPane(held), cx)
    });
    assert!(
        matches!(mirror_until(&mut peer, cx, |command| matches!(command, MirrorCommand::PaneDeliveryResult(_))), MirrorCommand::PaneDeliveryResult(result) if result.status == "held")
    );
    pane.update(cx, |pane, cx| pane.close(cx));
    let closing = gitterm_core::remote::task_host_link::DeliverToPane {
        id: uuid::Uuid::new_v4().to_string(),
        session_uid: target.session_uid.clone(),
        prompt: "Closing result".into(),
    };
    owner.update(cx, |owner, cx| {
        owner.test_mirror_event(MirrorEvent::DeliverToPane(closing), cx)
    });
    assert!(
        matches!(mirror_until(&mut peer, cx, |command| matches!(command, MirrorCommand::PaneDeliveryResult(_))), MirrorCommand::PaneDeliveryResult(result) if result.status == "held")
    );
    assert!(matches!(
        mirror_until(
            &mut peer,
            cx,
            |command| matches!(command, MirrorCommand::PaneChats(snapshot) if snapshot.chats.is_empty())
        ),
        MirrorCommand::PaneChats(_)
    ));
    chats.owner.update(cx, |owner, _| {
        owner.chats.clear();
    });
    // Lost replies are retried with the same UUID and must not submit twice.
    let mut next = mirror_peer(&fake, &fixture);
    drop(peer.events);
    next.events
        .send(MirrorEvent::TaskMcp {
            browser_url: "http://127.0.0.1:23459/mcp".into(),
            browser_token: "browser-bearer-2".into(),
            link_generation: "second-link".into(),
            url: "http://127.0.0.1:23457/mcp".into(),
            token: "second-bearer".into(),
        })
        .unwrap();
    next.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
    assert_eq!(mirror_command(&mut next, cx), MirrorCommand::Ready);
    assert!(
        matches!(mirror_command(&mut next, cx), MirrorCommand::PaneChats(snapshot) if snapshot.chats.is_empty())
    );
    next.events
        .send(MirrorEvent::DeliverToPane(delivery))
        .unwrap();
    assert_eq!(
        mirror_until(&mut next, cx, |command| matches!(
            command,
            MirrorCommand::PaneDeliveryResult(_)
        )),
        receipt
    );
    assert!(owner.read_with(cx, |owner, _| {
        owner.claude_mcp_servers("pane")[0].env.contains(&(
            gitterm_core::task_mcp::TASK_MCP_TOKEN_ENV.into(),
            "second-bearer".into(),
        ))
    }));
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_s6_rejected_reconnect_rechecks_task_lock(cx: &mut TestAppContext) {
    if child("tru150_s6_rejected_reconnect_rechecks_task_lock") {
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
        let (owner, _) = start_mirror(&fixture, fake.clone(), true, cx);
        peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
        assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
        fake.reject_later
            .store(true, std::sync::atomic::Ordering::Relaxed);
        drop(peer.events);
        mirror_wait(cx, |cx| {
            owner.read_with(cx, |owner, _| !owner.test_mirror_state().0)
        });
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.test_mirror_state(), (false, busy, !busy, !busy));
            assert_eq!(owner.task_endpoint().is_none(), busy);
            if busy {
                assert!(owner.notice.as_ref().unwrap().contains("task lock"));
            }
        });
        assert!(
            HostLock::try_acquire(&fixture.iced, gitterm_core::state_lock::TASK_LOCK_FILE)
                .unwrap()
                .is_none()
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
    let (owner, _) = start_mirror(&fixture, fake.clone(), true, cx);
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    let (shell, vcx) = caller_shell(&fixture, &owner, cx);
    let workspace = shell.read_with(vcx, |shell, cx| shell.active(cx).workspace.name.clone());
    peer.workers
        .send(Ok(MirrorSnapshot {
            pr_watch_json: None,
            revision: 1,
            workers: vec![MirrorWorker {
                task_id: "worker".into(),
                task_session_id: "child".into(),
                workspace,
                live: true,
                needs_input: false,
                agent_session_id: "worker pty's id".into(),
            }],
            ..Default::default()
        }))
        .unwrap();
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
    let (owner, _sender) = start_mirror(&fixture, fake.clone(), true, cx);
    let services = Arc::new(ServiceContext::production(&fixture.iced, "pr-mirror-fixture").unwrap().for_gpui_live());
    cx.update(|cx| {
        let link = owner.read(cx).pr_watch_link();
        crate::pr_live::LivePrs::install(services, true, link, cx);
    });
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
    mirror_until(&mut peer, cx, |c| matches!(c, MirrorCommand::Ready));
    let mut snapshot = gitterm_core::work::pr_watch::Snapshot::default();
    let key = gitterm_core::merge_plan::PrKey::new("owner/repo", 53);
    snapshot.watch.prs.insert(key.id(), gitterm_core::prs::WatchedPr::new(key.clone()));
    snapshot.groups.insert("workspace".into(), vec![gitterm_core::work::pr_watch::PullRequestGroup { root: "root".into(), title: "Example".into(), prs: vec![snapshot.watch.prs[&key.id()].clone()] }]);
    peer.workers.send(Ok(MirrorSnapshot { revision: 1, workers: vec![], pr_watch_json: Some(serde_json::to_string(&snapshot).unwrap()), ..Default::default() })).unwrap();
    mirror_wait(cx, |cx| cx.update(|cx| cx.global::<crate::pr_live::LivePrs>().read(|s| s.groups.contains_key("workspace"))));
    let live = cx.update(|cx| cx.global::<crate::pr_live::LivePrs>().clone());
    assert!(live.is_mirror());
    // No default test client exists; a local loop would fail and overwrite the
    // streamed error state. Calling its scan explicitly must also be read-only.
    live.poll_worker_jobs().unwrap();
    assert!(live.read(|s| s.error.is_none()));
    let control = gitterm_core::work::pr_actions::LocalControl::ClearHold { root: "root".into(), key };
    let other = tempfile::tempdir().unwrap();
    let desktop = gitterm_core::desktop_store::DesktopStore::with_lock(Arc::new(HostLock::acquire(other.path()).unwrap())).unwrap();
    live.local_control(&desktop, control.clone()).unwrap();
    live.note_live_prs("root", &[]).unwrap();
    live.facts_job(gitterm_core::work::pr_watch::Command::FlushFacts { chat: "root".into(), pending: Default::default(), children: vec![], transcript: None, home: None, repos: vec![] })().unwrap();
    assert!(matches!(cx.update(|cx| crate::data::TaskSource::resolve(&fixture.iced, cx)), crate::data::TaskSource::Mirror(_)));

    let actions = fake.actions.lock().unwrap();
    assert!(actions.iter().any(|action| matches!(action, MirrorAction::PrWatch(action) if matches!(serde_json::from_str::<gitterm_core::work::pr_watch::Command>(&action.command_json), Ok(gitterm_core::work::pr_watch::Command::Control(found)) if found == control))));
    assert!(!fixture.iced.join("pr-watch.json").exists());
    assert!(!fixture.iced.join("merge-plans").exists());
    assert!(!fixture.iced.join("chat-facts").exists());
    drop(actions);
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_pr_watch_capability_missing_never_claims_local_writer(cx: &mut TestAppContext) {
    if child("tru150_pr_watch_capability_missing_never_claims_local_writer") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake { no_pr_watch: true, ..Default::default() });
    let (owner, _sender) = start_mirror(&fixture, fake, true, cx);
    assert!(owner.read_with(cx, |owner, _| owner.tasks_read_only()));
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
    let (host, _) = start_mirror(&fixture, fake.clone(), true, cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
        })
        .unwrap();
    mirror_until(&mut peer, cx, |command| {
        matches!(command, MirrorCommand::Ready)
    });
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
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
        TaskHostOwner::start_agent_tasks_for_test(config, lock, services, true, fake.clone(), cx)
    }).unwrap();
    peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
    mirror_until(&mut peer, cx, |command| matches!(command, MirrorCommand::Ready));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    vcx.update(|_, cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(desktop));
        let services = Arc::new(ServiceContext::production(&fixture.iced, "find-mirror-test").unwrap().for_gpui_live());
        crate::pr_live::LivePrs::install(services, true, host.read(cx).pr_watch_link(), cx);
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
    shell.update_in(vcx, |shell, window, cx| {
        shell.find_home = Some(home);
        shell.reduce_find(gitterm_core::find::state::Intent::LoadIndex { machine: None, now: std::time::Instant::now(), force: true }, window, cx);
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
        let (owner, _) = start_mirror(&fixture, fake, true, cx);
        drop(peer.commands);
        if let Some(cause) = cause {
            peer.events.send(MirrorEvent::Disconnected { reason: cause.into() }).unwrap();
        }
        drop(peer.events);
        mirror_wait(cx, |cx| owner.read_with(cx, |owner, _| owner.notice.as_ref().is_some_and(|n| n.starts_with("Agent disconnected ("))));
        let expected = cause.unwrap_or("event stream closed without a terminal cause");
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.notice.as_deref(), Some(format!("Agent disconnected ({expected}); tasks are read-only until it reconnects").as_str()));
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
    let (owner, _) = start_mirror(&fixture, fake, true, cx);
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        if owner.read_with(cx, |owner, _| owner.notice.as_ref().is_some_and(|n| n.contains("not ready within 15 seconds"))) { break; }
        assert!(start.elapsed() < Duration::from_secs(20));
        cx.executor().advance_clock(Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(start.elapsed() >= Duration::from_secs(15));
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
    let (owner, _) = start_mirror(&fixture, fake, true, cx);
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
fn tru150_startup_failure_warning_survives_app_fallback(cx: &mut TestAppContext) {
    if child("tru150_startup_failure_warning_survives_app_fallback") { return; }
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let cause = "bind agent task MCP 127.0.0.1:8798: address in use";
    let fake = Arc::new(MirrorFake { task_host_error: cause.into(), ..Default::default() });
    let _peer = mirror_peer(&fake, &fixture);
    let connection = fake.connections.lock().unwrap().pop_front().unwrap();
    let (owner, _) = start_mirror(&fixture, fake, true, cx);
    owner.read_with(cx, |owner, _| {
        assert_eq!(owner.test_mirror_state(), (false, false, true, true));
        assert!(owner.task_endpoint().is_some());
        assert!(owner.notice.as_ref().unwrap().contains(cause));
        assert!(owner.notice.as_ref().unwrap().contains("need a restart"));
        assert_eq!(owner.notice, owner.agent_task_failure);
    });
    // Replay after a reconnect must retain the warning despite successful app tools.
    owner.update(cx, |owner, cx| {
        let (generation, _events) = owner.agent_connected(connection, cx);
        owner.agent_event(generation, MirrorEvent::ReplayDone { task_host_error: cause.into() }, cx);
        assert!(owner.agent_task_failure.as_ref().unwrap().contains(cause));
        assert!(owner.notice.as_ref().unwrap().contains(cause));
    });
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn roster_and_pr_snapshot_budgets_at_live_scale(cx: &mut TestAppContext) {
    if child("roster_and_pr_snapshot_budgets_at_live_scale") {
        return;
    }
    use crate::roster_sync_tests::{
        FACTS_READS, INPUT_CLONES, PR_PARSES, PR_REFRESHES, PROJECTIONS, SYNCS, WORKERS, WORKERS_VISITED,
        live_scale_fixture,
    };
    use gitterm_core::merge_plan::PrState;
    use gitterm_core::prs::{PullCore, WatchedPr};
    use gitterm_core::work::pr_watch::{PullRequestGroup, Snapshot};
    use gitterm_gpui_chat::model::roster::WorkerState;

    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (fixture, _git) = fixture();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (owner, _) = start_mirror(&fixture, fake.clone(), true, cx);
    cx.update(|cx| {
        let link = owner.read(cx).pr_watch_link();
        let services = Arc::new(owner.read(cx).host().services().clone());
        crate::pr_live::LivePrs::install(services, true, link, cx);
        cx.set_global(crate::task_host::GpuiTaskHost(owner.clone()));
    });
    let ready = |peer: &mut MirrorPeer, cx: &mut TestAppContext| {
        peer.events.send(MirrorEvent::ReplayDone { task_host_error: String::new() }).unwrap();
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
    let event = |row: Option<&MirrorWorker>, store_revision, pr_watch_json| MirrorSnapshot {
        workers: row.into_iter().cloned().collect(),
        store_path: path.to_string_lossy().into_owned(),
        store_revision,
        pr_watch_json,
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
    send(&peer, cx, event(None, 1, None));
    assert_worker(cx, "exited", WorkerState::Failed);

    let before = counts();
    send(&peer, cx, event(Some(&row), 1, None));
    // Two parent chats own a delegation using this worker session.
    assert_eq!(budget("worker started", before), [1, WORKERS, 2, 2, 1]);
    assert_worker(cx, "running", WorkerState::Running);

    let before = counts();
    send(&peer, cx, event(Some(&row), 1, None));
    assert_eq!(budget("unchanged worker snapshot", before), [0; 5]);

    row.needs_input = true;
    send(&peer, cx, event(Some(&row), 1, None));
    assert_worker(cx, "waiting", WorkerState::Waiting);
    send(&peer, cx, event(None, 1, None));
    assert_worker(cx, "exited", WorkerState::Failed);

    send(&peer, cx, event(Some(&row), 1, None));
    owner.update(cx, |owner, _| owner.test_clear_worker_snapshot());
    let before = counts();
    send(&peer, cx, event(None, 1, None));
    assert_eq!(budget("clear followed by empty snapshot", before), [1, WORKERS, 2, 2, 1]);
    assert_worker(cx, "exited", WorkerState::Failed);

    let finished = document.delegations.last_mut().unwrap();
    finished.status = gitterm_core::tasks::DelegationStatus::Completed;
    finished.result = Some(serde_json::from_value(json!({
        "handoff": {"summary": "Placeholder result", "updated_at": "2026-01-01T00:00:00Z"}
    })).unwrap());
    write(&document);
    send(&peer, cx, event(None, 2, None));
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
    let mut pr = WatchedPr::new(key);
    pr.snapshot.core = Some(PullCore { state: Some(PrState::Open), ..Default::default() });
    let mut snapshot = Snapshot::default();
    let mut pr_json = |pr: &WatchedPr| {
        snapshot.watch.prs.insert(id.clone(), pr.clone());
        snapshot.groups.insert("placeholder".into(), vec![PullRequestGroup {
            root: "placeholder".into(), title: "Placeholder PR".into(), prs: vec![pr.clone()],
        }]);
        serde_json::to_string(&snapshot).unwrap()
    };
    let before = counts();
    let parses = PR_PARSES.get();
    let refreshes = PR_REFRESHES.get();
    let identical = pr_json(&pr);
    send(&peer, cx, event(None, 2, Some(identical.clone())));
    assert_eq!(budget("PR-only snapshot", before), [1, WORKERS, 0, 0, 1]);
    assert_eq!(PR_PARSES.get(), parses + 1);
    assert_eq!(PR_REFRESHES.get(), refreshes + 1);
    let before = counts();
    send(&peer, cx, event(None, 2, Some(identical)));
    assert_eq!(budget("identical PR JSON", before), [0; 5]);
    assert_eq!(PR_PARSES.get(), parses + 1);
    assert_eq!(PR_REFRESHES.get(), refreshes + 1);

    pr.checked_at = Some("2026-01-01T00:00:00Z".into());
    let before = counts();
    send(&peer, cx, event(None, 2, Some(pr_json(&pr))));
    assert_eq!(budget("PR heartbeat within 60 seconds", before), [0; 5]);
    assert_eq!(PR_REFRESHES.get(), refreshes + 1);
    assert_eq!(live.read(|snapshot| snapshot.watch.prs[&id].checked_at.clone()), pr.checked_at);
    assert_eq!(live.read(|snapshot| snapshot.groups["placeholder"][0].prs[0].checked_at.clone()), pr.checked_at);

    owner.update(cx, |owner, _| {
        owner.test_expire_pr_refresh();
    });
    pr.checked_at = Some("2026-01-01T00:01:00Z".into());
    send(&peer, cx, event(None, 2, Some(pr_json(&pr))));
    assert_eq!(PR_REFRESHES.get(), refreshes + 2);
    pr.snapshot.core.as_mut().unwrap().state = Some(PrState::Merged);
    let merged = pr_json(&pr);
    send(&peer, cx, event(None, 2, Some(merged.clone())));
    assert_eq!(PR_REFRESHES.get(), refreshes + 3);
    assert_eq!(live.read(|snapshot| snapshot.watch.prs[&id].snapshot.core.as_ref().unwrap().state), Some(PrState::Merged));

    for _ in 0..2 {
        let parses = PR_PARSES.get();
        owner.update(cx, |owner, _| owner.notice = None);
        send(&peer, cx, event(None, 2, Some("{".into())));
        assert_eq!(PR_PARSES.get(), parses + 1, "failed parses never enter the deduplication state");
        owner.read_with(cx, |owner, _| {
            assert!(owner.notice.as_ref().unwrap().contains("Read agent PR snapshot"));
        });
    }

    let mut next = mirror_peer(&fake, &fixture);
    peer.events.send(MirrorEvent::Disconnected { reason: "Placeholder disconnect".into() }).unwrap();
    ready(&mut next, cx);
    assert!(live.read(|snapshot| snapshot.error.is_some()));
    let parses = PR_PARSES.get();
    let refreshes = PR_REFRESHES.get();
    send(&next, cx, event(None, 2, Some(merged)));
    assert_eq!(PR_PARSES.get(), parses + 1);
    assert_eq!(PR_REFRESHES.get(), refreshes + 1);
    assert!(live.read(|snapshot| snapshot.error.is_none()));
    owner.update(cx, |owner, _| owner.shutdown());
}
