//! Startup ordering and receiver ownership against the synthetic local agent.
use super::*;
use crate::{Shell, local_agent, task_host};
use gpui::{Entity, TestAppContext};

fn startup(cx: &mut TestAppContext, ready_before_shell: bool) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let state = root.path().join("state");
    let project = root.path().join("project");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let tabs: Vec<_> = (0..3)
        .map(|index| {
            serde_json::json!({
                "dir":project, "session_uid":format!("gpui-102-{}", index + 1),
                "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"default"},
                "chat_session_id":uuid::Uuid::new_v4().to_string(), "agent_local":true
            })
        })
        .collect();
    let workspace: WorkspaceConfig = serde_json::from_value(serde_json::json!({
        "name":"Startup", "abbrev":"S", "color":"blue", "dir":project,
        "workspace_uid":"40000000-0000-4000-8000-000000000002",
        "guidelines_off":true, "run_chats_in_agent":true, "active_tab":0, "tabs":tabs
    }))
    .unwrap();
    std::fs::write(
        state.join("workspaces.json"),
        serde_json::to_vec(&serde_json::json!({"active_workspace":0, "workspaces":[workspace]}))
            .unwrap(),
    )
    .unwrap();
    let mut saved = crate::preview::tests::guarded_store(&root.path().join("preview"));
    let model = crate::workspace_config::load_iced_workspaces_from(&mut saved, &state);
    let preview = saved.guard.as_ref().unwrap().preview().clone();
    let layout = preview.layout();
    let agent = local_agent::agent_under(root.path()).unwrap();
    let (calls, received) = mpsc::channel();
    let fake = Arc::new(Fake {
        config: agent.clone().into(),
        persistent: true,
        calls,
        history: Mutex::new(vec![]),
        history_replay: Mutex::new(None),
        running: Mutex::new(None),
        local_opens: Mutex::new(vec![]),
    });
    let lock = Arc::new(task_host::HostLock::acquire(&state).unwrap());
    let store = gitterm_core::desktop_store::DesktopStore::with_lock(lock.clone()).unwrap();
    let services = Arc::new(
        gitterm_core::preview::service::ServiceContext::production(&state, "startup-fixture")
            .unwrap()
            .for_gpui_live(),
    );
    let (commands, mut output) = channel::unbounded_channel();
    let (_events, input) = channel::unbounded_channel();
    let (host, generation) = cx.update(|cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(store.clone()));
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
        let generation = host.update(cx, |host, cx| {
            host.agent_connected(
                local_agent::Connection {
                    agent: agent.clone(),
                    client: Arc::new(Client(fake.clone())),
                    commands,
                    events: input,
                },
                cx,
            )
            .0
        });
        if ready_before_shell {
            host.update(cx, |host, cx| {
                host.agent_event(
                    generation,
                    local_agent::Event::ReplayDone {
                        task_host_error: String::new(),
                        link_generation: String::new(),
                    },
                    cx,
                )
            });
            assert_eq!(output.try_recv().unwrap(), local_agent::Command::Ready);
        }
        (host, generation)
    });
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(saved), cx));
        Shell::with_owner(
            std::rc::Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            window,
            cx,
        )
        .unwrap()
    });
    if !ready_before_shell {
        assert!(fake.local_opens.lock().unwrap().is_empty());
        host.update(cx, |host, cx| {
            host.agent_event(
                generation,
                local_agent::Event::ReplayDone {
                    task_host_error: String::new(),
                    link_generation: String::new(),
                },
                cx,
            )
        });
        assert_eq!(output.try_recv().unwrap(), local_agent::Command::Ready);
    }
    let shutdown = shell.read_with(cx, |s, cx| s.owner.read(cx).chat_shutdown.clone());
    let f = Fixture {
        _root: root,
        preview,
        workspace,
        agent,
        fake,
        calls: received,
        shutdown,
        store,
    };
    let mut streams = vec![call(&f, cx)];
    assert!(
        f.calls.try_recv().is_err(),
        "background tabs do not open runtimes"
    );
    let background = shell.read_with(cx, |shell, cx| {
        shell
            .active(cx)
            .sessions
            .iter()
            .skip(1)
            .map(|session| session.id)
            .collect::<Vec<_>>()
    });
    for id in background {
        shell.update_in(cx, |shell, window, cx| {
            shell.select_session_id(id, window, cx);
        });
        streams.push(call(&f, cx));
    }

    let mut starts: Vec<_> = streams
        .iter()
        .map(|stream| {
            let ClaudeChatOpen::Start { start_json } = &stream.open else {
                panic!("saved tab must start with resume");
            };
            serde_json::from_str::<serde_json::Value>(start_json).unwrap()["resume"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let mut expected: Vec<_> = f
        .workspace
        .tabs
        .iter()
        .map(|t| t.chat_session_id.clone().unwrap())
        .collect();
    starts.sort();
    expected.sort();
    assert_eq!(starts, expected);
    let panes: Vec<Entity<ChatPane>> = shell.read_with(cx, |s, cx| {
        assert!(
            s.owner.read(cx).error.is_none(),
            "{:?}",
            s.owner.read(cx).error
        );
        s.owner.read(cx).chats.values().cloned().collect()
    });
    assert_eq!(panes.len(), 3);
    // Ready notifications and tab selection can repeat while the first stream
    // is opening. They must preserve its receiver, even before registration.
    let sources: Vec<_> = panes
        .iter()
        .map(|p| p.read_with(cx, |p, _| p.controller.source.clone()))
        .collect();
    let (commands, mut reconnected_output) = channel::unbounded_channel();
    let (_reconnected_events, events) = channel::unbounded_channel();
    host.update(cx, |host, cx| {
        let generation = host
            .agent_connected(
                local_agent::Connection {
                    agent: f.agent.clone(),
                    client: Arc::new(Client(f.fake.clone())),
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
    assert_eq!(
        reconnected_output.try_recv().unwrap(),
        local_agent::Command::Ready
    );
    shell.update_in(cx, |s, window, cx| s.load_active_iced_history(window, cx));
    cx.run_until_parked();
    assert_eq!(*f.fake.local_opens.lock().unwrap(), vec![None; 3]);
    for (pane, source) in panes.iter().zip(sources) {
        pane.read_with(cx, |p, _| assert_eq!(p.controller.source, source));
    }
    for stream in &streams {
        opened(stream, 0, false);
    }
    // An ordinary stream loss is still core's reattach, not another resume start.
    let lost = streams.remove(0);
    drop(lost);
    let reattached = call(&f, cx);
    assert!(matches!(reattached.open, ClaudeChatOpen::Chat { .. }));
    opened(&reattached, 0, false);
    streams.push(reattached);
    assert_eq!(f.fake.local_opens.lock().unwrap().len(), 3);
    for pane in panes {
        pane.update(cx, |p, cx| p.close(cx));
    }
    drop(streams);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_startup_ready_before_shell_starts_once_per_selected_tab(cx: &mut TestAppContext) {
    startup(cx, true);
}

#[gpui::test]
fn tru150_startup_ready_after_shell_starts_once_per_selected_tab(cx: &mut TestAppContext) {
    startup(cx, false);
}

#[gpui::test]
fn tru150_startup_history_and_selection_keep_one_receiver(cx: &mut TestAppContext) {
    let f = Fixture::new(cx, true);
    let mut tab = resume::tab(
        std::path::Path::new(&f.workspace.dir),
        "startup-overlap".into(),
        Some(uuid::Uuid::new_v4().to_string()),
    );
    tab.extra.insert(local_agent::TAB_FLAG.into(), true.into());
    tab.extra
        .insert(local_agent::CHAT_ID.into(), "startup-handle".into());
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = f.saved_pane(tab, window, cx);
        assert!(pane.history_loading);
        // The Ready/selection pass runs before history completes.
        pane.load_saved_history(cx);
        pane
    });
    let stream = call(&f, cx);
    wait(cx, |cx| !pane.read_with(cx, |p, _| p.history_loading));
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-handle".into())]
    );
    opened(&stream, 0, false);
    event(
        &stream,
        HarnessEvent::TextDelta("original receiver".into()),
        1,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |p, _| {
            p.project_records().iter().any(|r| matches!(
        &r.entry, Entry::Harness(HarnessEvent::TextDelta(text)) if text == "original receiver"
    ))
        })
    });
    // Agent restart/not-found ends the runtime. A later restore is allowed to
    // acquire a new receiver; ownership is not a permanent attached flag.
    event(
        &stream,
        HarnessEvent::ProcessExited { code: None },
        2,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |p, _| p.controller.runtime.is_none())
    });
    drop(stream);
    pane.update(cx, |p, cx| p.load_saved_history(cx));
    let stream = call(&f, cx);
    assert_eq!(f.fake.local_opens.lock().unwrap().len(), 2);
    assert!(matches!(stream.open, ClaudeChatOpen::Chat { .. }));
    opened(&stream, 0, false);
    pane.update(cx, |p, cx| p.close(cx));
    drop(stream);
    f.shutdown.drain().unwrap();
}
