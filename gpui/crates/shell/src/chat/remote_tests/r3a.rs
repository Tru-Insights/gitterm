use super::*;
use crate::{Shell, local_agent, task_host};
use gpui::{Entity, TestAppContext, VisualTestContext};
use std::path::Path;

const WORKSPACE_UID: &str = "40000000-0000-4000-8000-000000000001";

struct Link {
    _project: tempfile::TempDir,
    commands: channel::UnboundedReceiver<local_agent::Command>,
    _keep_commands: channel::UnboundedSender<local_agent::Command>,
    _events: channel::UnboundedSender<local_agent::Event>,
    generation: u64,
}

fn fixture(
    cx: &mut TestAppContext,
    live: bool,
    enabled: bool,
    linked: bool,
    saved_tabs: usize,
) -> (Fixture, Entity<Shell>, Link, &mut VisualTestContext) {
    fixture_before_lease(cx, live, enabled, linked, saved_tabs, |_| {})
}

fn fixture_before_lease(
    cx: &mut TestAppContext,
    live: bool,
    enabled: bool,
    linked: bool,
    saved_tabs: usize,
    before_lease: impl FnOnce(&std::path::Path),
) -> (Fixture, Entity<Shell>, Link, &mut VisualTestContext) {
    let project = tempfile::tempdir_in("/private/tmp").unwrap();
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        let mut tabs = vec![];
        if saved_tabs > 1 {
            tabs.push(serde_json::json!({"dir":project.path(), "session_uid":"terminal", "startup_command":"MUST NOT RUN"}));
        }
        tabs.extend((0..saved_tabs).map(|index| serde_json::json!({
            "dir":project.path(), "session_uid":format!("gpui-101-{}", index + 1),
            "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"opus"},
            "chat_session_id":uuid::Uuid::new_v4().to_string(), "agent_local":true, "future_tab":42
        })));
        file["workspaces"] = serde_json::json!([{
            "name":"Resume", "abbrev":"R", "color":"blue", "dir":project.path(),
            "workspace_uid": WORKSPACE_UID,
            "guidelines_off":true, "run_chats_in_agent":enabled, "active_tab":0, "tabs":tabs
        }]);
    });
    before_lease(root.path());
    let state = root.path().join("iced");
    let preview = shell.read_with(cx, |s, cx| s.owner.read(cx).preview().unwrap());
    let shutdown = shell.read_with(cx, |s, cx| s.owner.read(cx).chat_shutdown.clone());
    let workspace = shell.read_with(cx, |s, cx| {
        s.owner
            .read(cx)
            .iced_workspace(crate::WorkspaceId::fixture(1))
            .unwrap()
            .clone()
    });
    let agent = local_agent::agent_under(root.path()).unwrap();
    let (calls, received) = mpsc::channel();
    let fake = Arc::new(Fake {
        config: agent.clone().into(),
        persistent: true,
        calls,
        history: Mutex::new(vec![]),
        history_replay: Mutex::new(None),
        attach_error: Mutex::new(None),
        running: Mutex::new(None),
        local_opens: Mutex::new(vec![]),
    });
    let binding = remote::Binding {
        agent_local: true,
        tools_workspace: None,
        agent: agent.clone(),
        client: Arc::new(Client(fake.clone())),
        running_chats: Default::default(),
    };
    let (commands, mut output) = channel::unbounded_channel();
    let keep_commands = commands.clone();
    let (events, input) = channel::unbounded_channel();
    let lock = Arc::new(task_host::HostLock::acquire(&state).unwrap());
    let store = gitterm_core::desktop_store::DesktopStore::with_lock(lock.clone()).unwrap();
    let generation = cx.update(|_, cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(store.clone()));
        if !live {
            // Even an accidentally available access must not widen Preview.
            cx.set_global(local_agent::Access::linked(binding, &commands));
            return 0;
        }
        let services = Arc::new(
            gitterm_core::preview::service::ServiceContext::production(&state, "r3a-fixture")
                .unwrap()
                .for_gpui_live(),
        );
        let (sender, receiver) = gitterm_core::task_commands::runtime::command_channel();
        let host = task_host::TaskHostOwner::start_live_for_test(
            task_host::HostConfig {
                roots: preview.clone(),
                iced_config: state,
                ingress: task_host::Ingress::Channel(sender, receiver),
            },
            lock,
            services.clone(),
            cx,
        )
        .unwrap();

        cx.set_global(task_host::GpuiTaskHost(host.clone()));
        policy::install_live((*services).clone(), cx).unwrap();
        if linked {
            host.update(cx, |host, cx| {
                let generation = host
                    .agent_connected(
                        local_agent::Connection {
                            agent: binding.agent,
                            client: binding.client,
                            commands,
                            events: input,
                        },
                        cx,
                    )
                    .0;
                host.agent_event(
                    generation,
                    local_agent::Event::ReplayDone {
                        task_host_error: String::new(),
                        link_generation: String::new(),
                    },
                    cx,
                );
                assert_eq!(output.try_recv().unwrap(), local_agent::Command::Ready);
                generation
            })
        } else {
            0
        }
    });
    (
        Fixture {
            _root: root,
            preview,
            workspace,
            agent,
            fake,
            calls: received,
            shutdown,
            store,
        },
        shell,
        Link {
            _project: project,
            commands: output,
            _keep_commands: keep_commands,
            _events: events,
            generation,
        },
        cx,
    )
}

fn reopen(shell: &Entity<Shell>, id: &str, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        let saved = SavedChat {
            uid: "old-history-caller".into(),
            cwd: shell
                .owner
                .read(cx)
                .iced_workspace(crate::WorkspaceId::fixture(1))
                .unwrap()
                .dir
                .clone()
                .into(),
            provider: shell.owner.read(cx).preview().unwrap().provider(),
            session_id: Some(id.into()),
            records: vec![],
        };
        shell.new_claude_chat(Some(saved), window, cx);
    });
}

fn chat(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Entity<ChatPane> {
    shell.read_with(cx, |shell, cx| {
        assert!(
            shell.owner.read(cx).error.is_none(),
            "{:?}",
            shell.owner.read(cx).error
        );
        shell.owner.read(cx).chats.values().next().unwrap().clone()
    })
}

fn assert_start(f: &Fixture, id: &str, cx: &mut VisualTestContext) -> Call {
    let stream = call(f, cx);
    let ClaudeChatOpen::Start { start_json } = &stream.open else {
        panic!("expected start-with-resume");
    };
    let start: serde_json::Value = serde_json::from_str(start_json).unwrap();
    assert_eq!(start["resume"], id);
    assert_eq!(start["gitterm_tools"], true);
    assert_eq!(start["persist"], true);
    assert_eq!(start["workspace_uid"], WORKSPACE_UID);
    assert!(!start["session_uid"].as_str().unwrap().is_empty());
    stream
}

#[gpui::test]
fn fresh_local_agent_start_uses_the_queued_desktop_settings(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, true, 0);
    let (release, pending) = mpsc::channel();
    let write = f.store.edit_settings(move |settings| {
        pending.recv().expect("release the settings update");
        settings.chat.remember_model("default");
        settings.chat.remember_effort(Some("high"));
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.new_claude_chat(None, window, cx)
    });
    release.send(()).unwrap();
    write.wait().unwrap();
    let pane = chat(&shell, cx);
    send(&pane, cx);
    let mut stream = call(&f, cx);
    let ClaudeChatOpen::Start { start_json } = &stream.open else {
        panic!("start")
    };
    let config: serde_json::Value = serde_json::from_str(start_json).unwrap();
    assert_eq!(config.get("model"), Some(&serde_json::Value::Null));
    assert_eq!(config["effort"], "high");
    assert_eq!(config["permission_mode"], "default");
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(f.store.root().join("workspaces.json")).unwrap())
            .unwrap();
    let tab = &saved["workspaces"][0]["tabs"][0];
    assert_eq!(tab["agent_config"]["model"], "default");
    assert_eq!(tab["agent_config"]["effort"], "high");
    opened(&stream, 0, false);
    receive_command(&mut stream, cx);
    detach(&pane, stream, &f, cx);
}

#[gpui::test]
fn tru150_r3a_history_reopen_starts_and_registration_persists(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, mut link, cx) = fixture(cx, true, true, true, 0);
    reopen(&shell, "r3a-history", cx);
    let pane = chat(&shell, cx);
    let stream = assert_start(&f, "r3a-history", cx);
    let uid = pane.read_with(cx, |pane, _| {
        assert!(pane.is_agent_local());
        assert_ne!(pane.saved.uid, "old-history-caller");
        pane.saved.uid.clone()
    });
    cx.update(|_, cx| {
        let host = cx.global::<task_host::GpuiTaskHost>().0.clone();
        host.update(cx, |host, cx| {
            host.agent_event(
                link.generation,
                local_agent::Event::Registered {
                    acp_binding: None,
                    session_uid: uid.clone(),
                    agent_chat_id: "r3a-handle".into(),
                    claude_session_id: Some("r3a-history".into()),
                    workspace: "Resume".into(),
                    cwd: f.workspace.dir.clone().into(),
                },
                cx,
            )
        });
    });
    assert_eq!(
        link.commands.try_recv().unwrap(),
        local_agent::Command::Ack {
            session_uid: uid.clone()
        }
    );
    f.store.drain().wait().unwrap();
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(f._root.path().join("iced/workspaces.json")).unwrap(),
    )
    .unwrap();
    let tab = &saved["workspaces"][0]["tabs"][0];
    assert!(tab.get("agent_local").is_none());
    assert_eq!(tab["agent_chat_session_id"], "r3a-handle");
    assert_eq!(tab["chat_session_id"], "r3a-history");
    assert_eq!(tab["session_uid"], uid);
    opened(&stream, 0, false);
    pane.update(cx, |pane, cx| pane.close(cx));
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_restore_keeps_the_saved_caller(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, true, 1);
    // Shell existed before the fake link became Ready, as at app startup.
    let stream = assert_start(
        &f,
        f.workspace.tabs[0].chat_session_id.as_deref().unwrap(),
        cx,
    );
    let pane = chat(&shell, cx);
    pane.update(cx, |pane, cx| {
        assert_eq!(pane.saved.uid, "gpui-101-1");
        pane.agent_registered("restored-handle", cx);
    });
    f.store.drain().wait().unwrap();
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(f._root.path().join("iced/workspaces.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["workspaces"][0]["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(
        saved["workspaces"][0]["tabs"][0]["agent_chat_session_id"],
        "restored-handle"
    );
    assert_eq!(saved["workspaces"][0]["tabs"][0]["future_tab"], 42);
    opened(&stream, 0, false);
    pane.update(cx, |pane, cx| pane.close(cx));
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_ready_mounts_background_chats_without_opening_them(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, mut link, cx) = fixture(cx, true, true, true, 2);
    cx.run_until_parked();
    assert!(f.calls.try_recv().is_err());
    let panes: Vec<_> = shell.read_with(cx, |shell, cx| {
        assert_eq!(
            shell.workspaces[0].active_session,
            Some(shell.workspaces[0].sessions[0].id)
        );
        shell.owner.read(cx).chats.values().cloned().collect()
    });
    assert_eq!(panes.len(), 2);
    for pane in &panes {
        let (uid, id) = pane.read_with(cx, |pane, _| {
            (pane.saved.uid.clone(), pane.saved.session_id.clone())
        });
        cx.update(|_, cx| {
            let host = cx.global::<task_host::GpuiTaskHost>().0.clone();
            host.update(cx, |host, cx| {
                host.agent_event(
                    link.generation,
                    local_agent::Event::Registered {
                        acp_binding: None,
                        session_uid: uid.clone(),
                        agent_chat_id: format!("handle-{uid}"),
                        claude_session_id: id,
                        workspace: f.workspace.name.clone(),
                        cwd: f.workspace.dir.clone().into(),
                    },
                    cx,
                )
            });
        });
        assert_eq!(
            link.commands.try_recv().unwrap(),
            local_agent::Command::Ack { session_uid: uid }
        );
    }
    f.store.drain().wait().unwrap();
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(f._root.path().join("iced/workspaces.json")).unwrap(),
    )
    .unwrap();
    let tabs = saved["workspaces"][0]["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 3);
    assert_eq!(tabs[0]["session_uid"], "terminal");
    assert!(
        tabs[1..]
            .iter()
            .all(|tab| tab["agent_chat_session_id"].as_str().is_some())
    );
    for pane in panes {
        pane.update(cx, |pane, cx| pane.quit_runtime(cx));
    }
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_recent_open_and_reopen_reuses_agent_pane(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, true, 1);
    let id = f.workspace.tabs[0].chat_session_id.as_deref().unwrap();
    shell.update_in(cx, |shell, window, cx| {
        shell
            .open_saved_live_chat(crate::WorkspaceId::fixture(1), id, None, window, cx)
            .unwrap();
    });
    let pane = chat(&shell, cx);
    let stream = assert_start(&f, id, cx);
    shell.update_in(cx, |shell, window, cx| {
        shell
            .open_saved_live_chat(crate::WorkspaceId::fixture(1), id, None, window, cx)
            .unwrap();
        assert_eq!(shell.owner.read(cx).chats.len(), 1);
    });
    assert!(f.calls.try_recv().is_err());
    opened(&stream, 0, false);
    pane.update(cx, |pane, cx| pane.close(cx));
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_missing_both_identities_keeps_restore_error(cx: &mut TestAppContext) {
    let f = Fixture::new(cx, true);
    let mut tab = resume::tab(Path::new(&f.workspace.dir), "no-identities".into(), None);
    tab.extra.insert(local_agent::TAB_FLAG.into(), true.into());
    let (pane, cx) = cx.add_window_view(|window, cx| f.saved_pane(tab, window, cx));
    pane.update(cx, |pane, cx| {
        pane.attach_running_remote(cx);
        assert_eq!(
            pane.resume_error.as_deref(),
            Some("Saved agent chat has no attach identity")
        );
        pane.close(cx);
    });
    assert!(f.calls.try_recv().is_err());
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_existing_local_claim_refuses_duplicate_view(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, true, 0);
    // An already-mounted pane holds the same view claim before its first send.
    let app = cx.update(|window, cx| {
        cx.new(|cx| {
            ChatPane::resume(
                f.shutdown.clone(),
                f.preview.clone(),
                f.workspace.clone(),
                resume::tab(
                    Path::new(&f.workspace.dir),
                    "app-caller".into(),
                    Some("r3a-conflict".into()),
                ),
                None,
                window,
                cx,
            )
            .unwrap()
        })
    });
    reopen(&shell, "r3a-conflict", cx);
    shell.read_with(cx, |shell, cx| {
        assert!(
            shell
                .owner
                .read(cx)
                .error
                .as_ref()
                .unwrap()
                .contains("Conversation is already open")
        );
        assert!(shell.owner.read(cx).chats.is_empty());
    });
    assert!(f.calls.try_recv().is_err());
    app.read_with(cx, |pane, _| assert!(pane.is_agent_local()));
    app.update(cx, |pane, cx| pane.close(cx));
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn live_claude_ignores_the_old_flag_and_saves_its_uid_before_opening(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, false, true, 0);
    shell.update_in(cx, |shell, window, cx| {
        shell.new_claude_chat(None, window, cx)
    });
    let pane = chat(&shell, cx);
    pane.read_with(cx, |pane, _| assert!(pane.is_agent_local()));
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| pane.durable_open_saved)
    });
    let uid = pane.read_with(cx, |pane, _| pane.target().session_uid);
    let bytes = std::fs::read(f.store.root().join("workspaces.json")).unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        saved.workspaces[0].tabs[0].session_uid.as_deref(),
        Some(uid.as_str())
    );
    assert!(f.calls.try_recv().is_err(), "an unsent tab stays a draft");
    send(&pane, cx);
    let mut stream = call(&f, cx);
    let ClaudeChatOpen::Start { start_json } = &stream.open else {
        panic!("expected a registered open");
    };
    let start: remote_chat::RemoteClaudeChatStart = serde_json::from_str(start_json).unwrap();
    assert_eq!(start.workspace_uid.as_deref(), Some(WORKSPACE_UID));
    assert_eq!(start.session_uid, uid);
    opened(&stream, 0, false);
    receive_command(&mut stream, cx);
    detach(&pane, stream, &f, cx);
}

#[gpui::test]
fn tru150_r3a_off_history_reopen_still_uses_the_agent(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, false, true, 0);
    reopen(&shell, "r3a-off", cx);
    let pane = chat(&shell, cx);
    assert!(pane.read_with(cx, |pane, _| pane.is_agent_local()));
    let stream = assert_start(&f, "r3a-off", cx);
    opened(&stream, 0, false);
    detach(&pane, stream, &f, cx);
}

#[gpui::test]
fn tru150_r3a_no_link_keeps_the_chat_without_launching(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, false, 0);
    reopen(&shell, "r3a-no-link", cx);
    let pane = chat(&shell, cx);
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| pane.durable_open_saved)
    });
    let receipt = pane.update(cx, |pane, cx| pane.submit_prompt("draft".into(), cx));
    assert!(
        matches!(receipt.state, ReceiptState::Rejected(error) if error == "GitTerm agent unavailable on this Mac")
    );
    assert!(pane.read_with(cx, |pane, _| pane.controller.runtime.is_none()));
    assert!(f.calls.try_recv().is_err());
}

#[gpui::test]
fn tru150_r3a_preview_history_reopen_stays_app_hosted(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, false, true, true, 0);
    reopen(&shell, "r3a-preview", cx);
    assert!(!chat(&shell, cx).read_with(cx, |pane, _| pane.is_agent_local()));
    assert!(f.calls.try_recv().is_err());
}

/// A GPUI start or reopen mounts saved agent chats before they attach; the
/// agent's Registered replay for them is accepted, never rejected as an app
/// pane collision (which would disable the chat's GitTerm tools).
#[gpui::test]
fn tru150_restored_agent_chats_accept_registered_replay_before_attaching(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, mut link, cx) = fixture(cx, true, true, true, 0);
    let backends = [
        resume::default_config(),
        gitterm_core::chat::types::AgentBackendConfig::Acp {
            agent: gitterm_core::chat::types::AcpAgent::Antigravity,
            model: "recorded".into(),
            mode: None,
            effort: None,
        },
    ];
    let mut restored = vec![];
    for config in backends {
        let uid = uuid::Uuid::new_v4().to_string();
        let id = uuid::Uuid::new_v4().to_string();
        let mut tab = resume::tab(Path::new(&f.workspace.dir), uid.clone(), Some(id.clone()));
        tab.agent_config = Some(config);
        shell
            .update_in(cx, |shell, window, cx| {
                shell.mount_live_chat(crate::WorkspaceId::fixture(1), tab, None, false, window, cx)
            })
            .unwrap();
        restored.push((uid, id));
    }
    let panes: Vec<_> = shell.read_with(cx, |shell, cx| {
        shell.owner.read(cx).chats.values().cloned().collect()
    });
    assert_eq!(panes.len(), 2);
    for pane in &panes {
        assert!(
            pane.read_with(cx, |pane, _| pane.controller.runtime.is_none()),
            "the restored chat has not attached"
        );
    }
    for (uid, id) in restored {
        cx.update(|_, cx| {
            let host = cx.global::<task_host::GpuiTaskHost>().0.clone();
            host.update(cx, |host, cx| {
                host.agent_event(
                    link.generation,
                    local_agent::Event::Registered {
                        acp_binding: None,
                        session_uid: uid.clone(),
                        agent_chat_id: format!("handle-{uid}"),
                        claude_session_id: Some(id),
                        workspace: f.workspace.name.clone(),
                        cwd: f.workspace.dir.clone().into(),
                    },
                    cx,
                )
            });
        });
        assert_eq!(
            link.commands.try_recv().unwrap(),
            local_agent::Command::Ack { session_uid: uid }
        );
    }
    assert!(link.commands.try_recv().is_err(), "no Reject was sent");
    for pane in panes {
        pane.update(cx, |pane, cx| pane.quit_runtime(cx));
    }
    f.shutdown.drain().unwrap();
}

fn close_wait(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    wait(cx, |cx| {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(20));
        done(cx)
    });
}

fn close_event(
    shell: &Entity<Shell>,
    link: &Link,
    event: local_agent::Event,
    cx: &mut VisualTestContext,
) {
    cx.update(|_, cx| {
        let host = cx.global::<task_host::GpuiTaskHost>().0.clone();
        host.update(cx, |host, cx| host.agent_event(link.generation, event, cx));
    });
    // Let the DesktopStore receipt publish before inspecting the shell.
    close_wait(cx, |cx| {
        shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
    });
}

fn close_case(cx: &mut TestAppContext, busy: bool, worker: bool, app_hosted: bool) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, link, cx) = fixture(cx, true, true, true, 1);
    let mut stream = call(&f, cx);
    let pane = chat(&shell, cx);
    opened(&stream, 0, false);
    let history_id = f.workspace.tabs[0].chat_session_id.clone();
    event(
        &stream,
        HarnessEvent::Ready {
            session_id: history_id.clone(),
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        },
        1,
        false,
    );
    close_wait(cx, |cx| pane.read_with(cx, |p, _| p.controller.ready));
    let target = pane.read_with(cx, |p, _| p.target());
    pane.update(cx, |p, cx| p.agent_registered("close-handle", cx));
    f.store.drain().wait().unwrap();
    let remote_binding = pane.read_with(cx, |p, _| p.remote.clone());
    if app_hosted {
        pane.update(cx, |p, cx| p.bind_remote(None, cx));
    }
    if busy {
        event(
            &stream,
            HarnessEvent::TurnStarted {
                session_id: history_id.clone(),
                model: None,
            },
            2,
            false,
        );
        close_wait(cx, |cx| pane.read_with(cx, |p, cx| p.is_working(cx)));
    }
    if worker {
        use gitterm_core::tasks::*;
        cx.update(|_, cx| {
            let host = cx.global::<task_host::GpuiTaskHost>().0.clone();
            host.update(cx, |host, _| {
                let delegation = Delegation::new_requested(
                    NewDelegation {
                        kind: DelegationKind::Consult,
                        parent: DelegationParent {
                            session_uid: target.session_uid.clone(),
                            chat_session_id: None,
                            workspace: "Resume".into(),
                            cwd: f.workspace.dir.clone().into(),
                        },
                        child: DelegationChild::CodexConsult {
                            thread_id: None,
                            model: None,
                        },
                        brief: "Fixture".into(),
                        target: None,
                        previous: None,
                        options: DelegationRunOptions::default(),
                    },
                    "2026-12-07T00:00:00Z",
                );
                let path = TaskStore::path_for_config_root(host.host().services().state_root());
                let mut store = TaskStore::load(&path).unwrap();
                store.insert_delegation(delegation).unwrap();
                host.host_mut()
                    .replace_store(Some(TaskStore::load_read_only(&path).unwrap()));
            });
        });
    }
    shell.update_in(cx, |s, w, cx| s.close_target(&target, w, cx));
    if busy || worker {
        assert!(cx.has_pending_prompt());
        assert_eq!(cx.pending_prompt().unwrap().0, "Stop and close?");
        assert!(stream.commands.try_recv().is_err());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(stream.commands.try_recv().is_err());
        assert!(shell.read_with(cx, |s, cx| {
            s.owner.read(cx).chats.contains_key(&target.session_uid)
        }));
        shell.update_in(cx, |s, w, cx| s.close_target(&target, w, cx));
        if app_hosted {
            pane.update(cx, |p, cx| p.bind_remote(remote_binding, cx));
        }
        cx.simulate_prompt_answer("Stop and close");
    } else {
        assert!(!cx.has_pending_prompt());
    }
    close_wait(cx, |cx| {
        shell.read_with(cx, |s, cx| {
            !s.owner.read(cx).workspace_save_pending
                && !s.owner.read(cx).chats.contains_key(&target.session_uid)
        })
    });
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    f.store.drain().wait().unwrap();
    let file: serde_json::Value = serde_json::from_slice(
        &std::fs::read(f._root.path().join("iced/workspaces.json")).unwrap(),
    )
    .unwrap();
    assert!(file["workspaces"][0]["tabs"].as_array().unwrap().is_empty());
    assert!(
        stream.commands.try_recv().is_err(),
        "close sends one Shutdown"
    );
    drop(stream);
    f.shutdown.drain().unwrap();
    if !busy && !worker && !app_hosted {
        // History retains the provider conversation, while resume mints a new
        // caller so old close notifications cannot remove the reopened tab.
        let id = history_id.unwrap();
        reopen(&shell, &id, cx);
        let reopened = chat(&shell, cx);
        let mut resumed = assert_start(&f, &id, cx);
        assert_ne!(
            reopened.read_with(cx, |p, _| p.target().session_uid),
            target.session_uid
        );
        opened(&resumed, 0, false);
        reopened.update(cx, |p, cx| p.close(cx));
        assert_eq!(
            receive_command(&mut resumed, cx),
            serde_json::to_value(HarnessCommand::CloseTab).unwrap()
        );
        drop(resumed);
        f.shutdown.drain().unwrap();
    }
    drop(link);
}

#[gpui::test]
fn tru150_idle_local_agent_tab_close_stops_and_persists(cx: &mut TestAppContext) {
    close_case(cx, false, false, false);
}
#[gpui::test]
fn tru150_busy_local_agent_tab_close_cancel_and_confirm(cx: &mut TestAppContext) {
    close_case(cx, true, false, false);
}
#[gpui::test]
fn tru150_local_agent_parent_with_worker_warns(cx: &mut TestAppContext) {
    close_case(cx, false, true, false);
}
#[gpui::test]
fn tru150_busy_app_hosted_tab_close_warns(cx: &mut TestAppContext) {
    close_case(cx, true, false, true);
}

#[gpui::test]
fn tru150_adopted_tab_removes_only_on_requested_close(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, link, cx) = fixture(cx, true, true, true, 0);
    let uid = "10000000-0000-4000-8000-000000000001";
    let registered = || local_agent::Event::Registered {
        acp_binding: None,
        session_uid: uid.into(),
        agent_chat_id: "adopted-handle".into(),
        claude_session_id: Some("adopted-conversation".into()),
        workspace: "Resume".into(),
        cwd: f.workspace.dir.clone().into(),
    };
    close_event(&shell, &link, registered(), cx);
    close_wait(cx, |cx| {
        shell.read_with(cx, |s, cx| s.owner.read(cx).chats.contains_key(uid))
    });
    close_event(
        &shell,
        &link,
        local_agent::Event::Unregistered {
            session_uid: uid.into(),
        },
        cx,
    );
    assert!(shell.read_with(cx, |s, cx| s.owner.read(cx).chats.contains_key(uid)));
    close_event(
        &shell,
        &link,
        local_agent::Event::Closed {
            session_uid: uid.into(),
        },
        cx,
    );
    close_wait(cx, |cx| {
        shell.read_with(cx, |s, cx| !s.owner.read(cx).chats.contains_key(uid))
    });
    f.store.drain().wait().unwrap();
    let file: serde_json::Value = serde_json::from_slice(
        &std::fs::read(f._root.path().join("iced/workspaces.json")).unwrap(),
    )
    .unwrap();
    assert!(file["workspaces"][0]["tabs"].as_array().unwrap().is_empty());
    assert!(
        f.calls.try_recv().is_err(),
        "removing a closed background tab must not attach or stop it again"
    );
    f.shutdown.drain().unwrap();
}

fn stop_retains_host_tab_after_unregister(cx: &mut TestAppContext, workspace_stop: bool) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, link, cx) = fixture(cx, true, true, true, 1);
    let pane = chat(&shell, cx);
    let mut stream = call(&f, cx);
    opened(&stream, 0, false);
    event(
        &stream,
        HarnessEvent::Ready {
            session_id: f.workspace.tabs[0].chat_session_id.clone(),
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        },
        1,
        false,
    );
    close_wait(cx, |cx| pane.read_with(cx, |p, _| p.controller.ready));
    pane.update(cx, |p, cx| p.agent_registered("stop-handle", cx));
    f.store.drain().wait().unwrap();
    let uid = pane.read_with(cx, |p, _| p.target().session_uid);
    if workspace_stop {
        shell.update_in(cx, |shell, window, cx| {
            let target = shell.active(cx).park_target(cx);
            shell.apply_park(
                gitterm_core::park::Effect::Park {
                    target,
                    mode: gitterm_core::park::Mode::Stop,
                    info: gitterm_core::park::Info::new("", "2026-12-07T00:00:00Z".into()),
                },
                window,
                cx,
            );
        });
    } else {
        pane.update(cx, |p, cx| assert!(p.stop_runtime(cx)));
    }
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::Shutdown).unwrap()
    );
    cx.update(|_, cx| {
        let host = cx.global::<task_host::GpuiTaskHost>().0.clone();
        host.update(cx, |host, cx| {
            host.agent_event(
                link.generation,
                local_agent::Event::Unregistered {
                    session_uid: uid.clone(),
                },
                cx,
            )
        });
    });
    cx.run_until_parked();
    f.store.drain().wait().unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(f.store.root().join("workspaces.json")).unwrap())
            .unwrap();
    assert!(
        saved.workspaces[0]
            .tabs
            .iter()
            .any(|tab| tab.session_uid.as_deref() == Some(&uid))
    );
    if !workspace_stop {
        assert!(shell.read_with(cx, |s, cx| s.owner.read(cx).chats.contains_key(&uid)));
    }
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_stop_chat_retains_host_tab_after_unregister(cx: &mut TestAppContext) {
    stop_retains_host_tab_after_unregister(cx, false);
}
#[gpui::test]
fn tru150_workspace_stop_retains_host_tab_after_unregister(cx: &mut TestAppContext) {
    stop_retains_host_tab_after_unregister(cx, true);
}

#[gpui::test]
fn live_claude_first_send_launches_once_under_the_pinned_service(cx: &mut TestAppContext) {
    use crate::remote_client::AgentClient;
    use std::{fs, os::unix::fs::PermissionsExt};

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut desktop = None;
    let (fixture, shell, _link, cx) = fixture_before_lease(cx, true, false, false, 0, |root| {
        let home = root.join("fixture-home");
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        let program = bin.join("claude");
        fs::write(&program, "#!/bin/sh\nprintf '%s\\n' \"$PPID\" >> \"$HOME/fixture-ancestry\"\nwhile IFS= read -r line; do :; done\ntouch \"$HOME/fixture-reaped\"\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        desktop = Some(crate::chat::agent_fixture::AgentFixture::start(
            &home,
            &root.join("iced"),
            root,
        ));
    });
    let root = fixture._root.path();
    let home = root.join("fixture-home");
    let desktop = desktop.unwrap();
    let service = &desktop.state_dir;
    let agent = desktop.config.clone();
    let agent_pid = fs::read_to_string(service.join("test-server.pid")).unwrap();
    let trace_path = home.join("fixture-ancestry");
    shell.update_in(cx, |s, window, cx| s.new_claude_chat(None, window, cx));
    let pane = chat(&shell, cx);
    fixture.store.drain().wait().unwrap();
    close_wait(cx, |cx| {
        pane.read_with(cx, |pane, _| pane.durable_open_saved)
    });
    let rejected = pane.update(cx, |pane, cx| {
        pane.submit_prompt("no agent link".into(), cx)
    });
    assert!(matches!(
        rejected.state,
        gitterm_gpui_chat::adapter::ReceiptState::Rejected(message)
            if message.contains("agent unavailable")
    ));
    assert!(pane.read_with(cx, |pane, _| pane.controller.runtime.is_none()));
    assert!(!trace_path.exists());
    let (commands, _host_commands) = channel::unbounded_channel();
    let (_event_tx, events) = channel::unbounded_channel();
    cx.update(|_, cx| {
        let host = cx.global::<task_host::GpuiTaskHost>().0.clone();
        host.update(cx, |host, cx| {
            let generation = host
                .agent_connected(
                    local_agent::Connection {
                        agent,
                        client: Arc::new(AgentClient::default()),
                        commands,
                        events,
                    },
                    cx,
                )
                .0;
            host.agent_event(
                generation,
                local_agent::Event::ReplayDone {
                    task_host_error: String::new(),
                    link_generation: String::new(),
                },
                cx,
            );
        });
    });
    cx.run_until_parked();
    assert!(!trace_path.exists(), "empty draft cannot launch Claude");
    let receipt = pane.update(cx, |pane, cx| {
        pane.submit_prompt("one authorized test turn".into(), cx)
    });
    assert_eq!(
        receipt.state,
        gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
    );
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let trace = loop {
        if let Ok(trace) = fs::read_to_string(&trace_path)
            && trace.ends_with('\n')
        {
            break trace;
        }
        assert!(
            std::time::Instant::now() < until,
            "the fixture Claude did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        cx.run_until_parked();
    };
    assert_eq!(trace.lines().collect::<Vec<_>>(), [agent_pid.trim()]);
    let rows: serde_json::Value =
        serde_json::from_slice(&fs::read(service.join("chats.json")).unwrap()).unwrap();
    let uid = pane.read_with(cx, |pane, _| pane.saved.uid.clone());
    assert_eq!(rows[0]["start"]["session_uid"], uid);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !pane.read_with(cx, |pane, _| pane.agent_chat_id().is_some()) {
        assert!(
            std::time::Instant::now() < until,
            "the pane did not retain its registration"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        cx.run_until_parked();
    }
    pane.update(cx, |pane, cx| pane.close(cx));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !home.join("fixture-reaped").exists() || !service.join("closed-chats.json").exists() {
        assert!(
            std::time::Instant::now() < until,
            "the agent did not close the fixture chat"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        cx.run_until_parked();
    }
    assert_eq!(fs::read_to_string(&trace_path).unwrap(), trace);
}
