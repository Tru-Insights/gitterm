use super::*;
use crate::{Shell, local_agent, task_host};
use gpui::{Entity, TestAppContext, VisualTestContext};
use std::path::Path;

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
    let project = tempfile::tempdir_in("/private/tmp").unwrap();
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        let mut tabs = vec![];
        if saved_tabs > 1 {
            tabs.push(serde_json::json!({"dir":project.path(), "session_uid":"terminal", "startup_command":"MUST NOT RUN"}));
        }
        tabs.extend((0..saved_tabs).map(|index| serde_json::json!({
            "dir":project.path(), "session_uid":format!("old-caller-{index}"),
            "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"opus"},
            "chat_session_id":uuid::Uuid::new_v4().to_string(), "agent_local":true, "future_tab":42
        })));
        file["workspaces"] = serde_json::json!([{
            "name":"Resume", "abbrev":"R", "color":"blue", "dir":project.path(),
            "guidelines_off":true, "run_chats_in_agent":enabled, "active_tab":0, "tabs":tabs
        }]);
    });
    let state = root.path().join("iced");
    let preview = shell.read_with(cx, |s, cx| s.owner.read(cx).preview().unwrap());
    let shutdown = shell.read_with(cx, |s, cx| s.owner.read(cx).chat_shutdown.clone());
    let workspace = shell.read_with(cx, |s, cx| {
        s.owner
            .read(cx)
            .iced_workspace(crate::WorkspaceId(1))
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
        running: Mutex::new(None),
        local_opens: Mutex::new(vec![]),
    });
    let binding = remote::Binding {
        agent_local: true,
        tools_workspace: None,
        detach_on_close: false,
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
        host.update(cx, |host, _| host.pause_live_worker_tick());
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
                host.agent_event(generation, local_agent::Event::ReplayDone, cx);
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
                .iced_workspace(crate::WorkspaceId(1))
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
    uuid::Uuid::parse_str(start["session_uid"].as_str().unwrap()).unwrap();
    assert!(!start["allowed_tools"].as_array().unwrap().is_empty());
    stream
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
    assert_eq!(tab["agent_local"], true);
    assert_eq!(tab["agent_chat_session_id"], "r3a-handle");
    assert_eq!(tab["chat_session_id"], "r3a-history");
    assert_eq!(tab["session_uid"], uid);
    opened(&stream, 0, false);
    pane.update(cx, |pane, cx| pane.close(cx));
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_flagged_restore_starts_with_fresh_caller(cx: &mut TestAppContext) {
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
        assert_ne!(pane.saved.uid, "old-caller-0");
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
fn tru150_r3a_ready_restores_background_chats_with_terminal_selected(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, mut link, cx) = fixture(cx, true, true, true, 2);
    let mut streams = vec![call(&f, cx), call(&f, cx)];
    let mut started: Vec<_> = streams
        .iter()
        .map(|stream| {
            let ClaudeChatOpen::Start { start_json } = &stream.open else {
                panic!("expected resume start")
            };
            let start: serde_json::Value = serde_json::from_str(start_json).unwrap();
            uuid::Uuid::parse_str(start["session_uid"].as_str().unwrap()).unwrap();
            start["resume"].as_str().unwrap().to_owned()
        })
        .collect();
    let mut expected: Vec<_> = f
        .workspace
        .tabs
        .iter()
        .filter_map(|tab| tab.chat_session_id.clone())
        .collect();
    started.sort();
    expected.sort();
    assert_eq!(started, expected);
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
    for stream in &streams {
        opened(stream, 0, false);
    }
    for pane in panes {
        pane.update(cx, |pane, cx| pane.close(cx));
    }
    streams.clear();
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_recent_open_and_reopen_reuses_agent_pane(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, true, 1);
    let id = f.workspace.tabs[0].chat_session_id.as_deref().unwrap();
    shell.update_in(cx, |shell, window, cx| {
        shell
            .open_saved_live_chat(crate::WorkspaceId(1), id, None, window, cx)
            .unwrap();
    });
    let pane = chat(&shell, cx);
    let stream = assert_start(&f, id, cx);
    shell.update_in(cx, |shell, window, cx| {
        shell
            .open_saved_live_chat(crate::WorkspaceId(1), id, None, window, cx)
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
fn tru150_r3a_app_host_claim_refuses_agent_reopen(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, true, 0);
    // An app-hosted resumed pane holds the same claim before its first send.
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
    app.read_with(cx, |pane, _| assert!(!pane.is_agent_local()));
    app.update(cx, |pane, cx| pane.close(cx));
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_r3a_off_history_reopen_stays_app_hosted(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, false, true, 0);
    reopen(&shell, "r3a-off", cx);
    assert!(!chat(&shell, cx).read_with(cx, |pane, _| pane.is_agent_local()));
    assert!(f.calls.try_recv().is_err());
}

#[gpui::test]
fn tru150_r3a_no_link_history_reopen_stays_app_hosted(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, shell, _link, cx) = fixture(cx, true, true, false, 0);
    reopen(&shell, "r3a-no-link", cx);
    assert!(!chat(&shell, cx).read_with(cx, |pane, _| pane.is_agent_local()));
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
