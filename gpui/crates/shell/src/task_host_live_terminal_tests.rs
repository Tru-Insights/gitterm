// Production routes, isolated by live_writes' synthetic HOME/V6 subprocess.
fn golive10_shell<'a>(
    fixture: &Fixture,
    host: &Entity<TaskHostOwner>,
    cx: &'a mut TestAppContext,
) -> (Entity<crate::Shell>, &'a mut gpui::VisualTestContext) {
    cx.update(|cx| {
        gpui_component::init(cx);
        cx.set_global(crate::task_host::GpuiTaskHost(host.clone()));
        if !crate::chat::policy::is_live(cx) {
            crate::chat::policy::install_live(host.read(cx).host().services().clone(), cx).unwrap();
        }
    });
    let mut store = crate::preview::tests::guarded_store(fixture.roots.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, &fixture.iced);
    let settings = crate::workspace_config::load_iced_settings_from(&fixture.iced);
    cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        crate::Shell::with_owner_settings(
            std::rc::Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            fixture.roots.root(),
            true,
            &settings,
            window,
            cx,
        )
        .unwrap()
    })
}

fn golive10_workspace(
    fixture: &Fixture,
    repo: &Path,
    tabs: serde_json::Value,
    bottom: serde_json::Value,
) {
    std::fs::write(fixture.iced.join("workspaces.json"), serde_json::to_vec(&json!({
        "active_workspace":0,"workspaces":[{"name":"Placeholder","abbrev":"FX","dir":repo,
        "color":"blue","guidelines_off":true,"env_overrides":{"PLACEHOLDER_ENV":"workspace"},
        "tabs":tabs,"bottom_terminals":bottom}],"repos":[{"dir":repo,"env":{"PLACEHOLDER_ENV":"repo","PLACEHOLDER_REPO":"yes"},"run_command":"printf placeholder"}]
    })).unwrap()).unwrap();
}

#[gpui::test]
fn saved_codex_session_requests_its_recorded_conversation_on_the_agent(cx: &mut TestAppContext) {
    if child("saved_codex_session_requests_its_recorded_conversation_on_the_agent") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (host, _) = start(&fixture, cx);
    let saved = crate::layout::TerminalSession {
        id: 17,
        cwd: git.repo,
        startup_command: Some("codex -m placeholder".into()),
        task_id: None,
        task_session_id: None,
        session_uid: Some("placeholder-layout-caller".into()),
        chat_session_id: Some("fixture-conversation".into()),
        bottom: false,
    };
    let view = host.update(cx, |host, cx| {
        let launched = host.restore_terminal("Placeholder", &saved, cx).unwrap();
        assert_eq!(launched.startup_command.as_deref(), Some("codex -m placeholder resume fixture-conversation"));
        assert_eq!(launched.chat_session_id.as_deref(), Some("fixture-conversation"));
        host.take_terminal(&launched.session_id).unwrap()
    });
    assert!(view.read_with(cx, |view, _| view.backend().child_pid().is_none()));
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn fresh_codex_terminal_does_not_fall_back_to_a_desktop_child(cx: &mut TestAppContext) {
    if child("fresh_codex_terminal_does_not_fall_back_to_a_desktop_child") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    let (host, _) = start(&fixture, cx);
    let tab = req(json!({"dir":git.repo,"startup_command":"codex -m placeholder"}));
    let view = host.update(cx, |host, cx| {
        let launched = host.open_live_terminal("Placeholder", &tab, false, cx).unwrap();
        host.take_terminal(&launched.session_id).unwrap()
    });
    assert!(view.read_with(cx, |view, _| view.backend().child_pid().is_none()));
    wait_until(cx, |cx| view.read_with(cx, |view, _| {
        matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
    }));
    assert!(!fake.file("ready", 1).exists());
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn live_run_terminal_does_not_fall_back_to_the_desktop(cx: &mut TestAppContext) {
    if child("live_run_terminal_does_not_fall_back_to_the_desktop") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let terminal = shell.update_in(vcx, |shell, window, cx| {
        shell.run_repo(gitterm_core::workspace_config::RepoKey::Local(git.repo.clone()), window, cx);
        let id = shell.run_tabs.keys().next().unwrap();
        let crate::pane::PaneContent::Terminal(view) = &shell.active(cx).panes[id].read(cx).content else {
            panic!("expected a run terminal pane");
        };
        view.clone()
    });
    assert!(terminal.read_with(vcx, |view, _| view.backend().child_pid().is_none()));
    wait_until(vcx, |cx| terminal.read_with(cx, |view, _| {
        matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
    }));
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn pi_preset_does_not_fall_back_to_a_desktop_child(cx: &mut TestAppContext) {
    if child("pi_preset_does_not_fall_back_to_a_desktop_child") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (host, _) = start(&fixture, cx);
    let tab = req(json!({"dir":git.repo,"startup_command":"pi --no-tools"}));
    let view = host.update(cx, |host, cx| {
        let launched = host.open_live_terminal("Placeholder", &tab, false, cx).unwrap();
        host.take_terminal(&launched.session_id).unwrap()
    });
    assert!(view.read_with(cx, |view, _| view.backend().child_pid().is_none()));
    wait_until(cx, |cx| view.read_with(cx, |view, _| {
        matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
    }));
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn plain_main_terminal_does_not_fall_back_to_the_desktop(cx: &mut TestAppContext) {
    if child("plain_main_terminal_does_not_fall_back_to_the_desktop") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let terminal = shell.update_in(vcx, |shell, window, cx| {
        cx.set_global(crate::terminal_setup::ExerciseAgentShell);
        shell.new_terminal_at(
            gpui_component::dock::DockPlacement::Center,
            Some(git.repo.clone()), window, cx,
        );
        let state = shell.active(cx);
        let id = state.active_session.unwrap();
        let crate::pane::PaneContent::Terminal(view) = &state.panes[&crate::session_pane_id(id)].read(cx).content else {
            panic!("expected a main terminal pane");
        };
        view.clone()
    });
    assert!(terminal.read_with(vcx, |view, _| view.backend().child_pid().is_none()));
    wait_until(vcx, |cx| terminal.read_with(cx, |view, _| {
        matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
    }));
    let saved = req(json!({"dir":git.repo,"session_uid":"legacy-main-shell"}));
    let restored = host.update(vcx, |host, cx| {
        let launched = host.open_live_terminal("Placeholder", &saved, true, cx).unwrap();
        assert_eq!(launched.session_id, "legacy-main-shell");
        host.take_terminal(&launched.session_id).unwrap()
    });
    assert!(restored.read_with(vcx, |view, _| view.backend().child_pid().is_none()));
    wait_until(vcx, |cx| restored.read_with(cx, |view, _| {
        matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
    }));
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn plain_bottom_terminals_cannot_spawn_desktop_children(cx: &mut TestAppContext) {
    if child("plain_bottom_terminals_cannot_spawn_desktop_children") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([]),
        json!([{"dir":git.repo,"session_uid":"fixture-bottom","custom_metadata":"saved"}]),
    );
    let (host, _) = start(&fixture, cx);
    cx.update(|cx| cx.set_global(crate::terminal_setup::ExerciseAgentShell));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let terminals = shell.update_in(vcx, |shell, window, cx| {
        shell.new_terminal_at(
            gpui_component::dock::DockPlacement::Bottom,
            Some(git.repo.clone()),
            window,
            cx,
        );
        let state = shell.active(cx);
        let bottom = crate::bottom_pane_ids(state, cx);
        assert_eq!(bottom.len(), 2);
        bottom
            .iter()
            .map(|id| {
                let crate::pane::PaneContent::Terminal(view) = &state.panes[id].read(cx).content else {
                    panic!("expected a bottom terminal pane");
                };
                view.clone()
            })
            .collect::<Vec<_>>()
    });
    for terminal in terminals {
        assert!(terminal.read_with(vcx, |view, _| view.backend().child_pid().is_none()));
        wait_until(vcx, |cx| terminal.read_with(cx, |view, _| {
            matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
        }));
    }
    shell.read_with(vcx, |shell, cx| {
        let state = shell.active(cx);
        let bottom = shell.live_workspace_bottom_terminals(state.runtime_uid, cx);
        assert_eq!(bottom[0].extra["session_uid"], "fixture-bottom");
        assert_eq!(bottom[0].extra["custom_metadata"], "saved");
        assert_ne!(bottom[1].extra["session_uid"], "fixture-bottom");
        assert!(bottom[1].extra["session_uid"].is_string());
    });
    host.update(vcx, |host, cx| host.quit(cx));
}

fn terminal_agent_fixture(
    fixture: &Fixture,
    agent_desktop: &Path,
    cx: &mut TestAppContext,
) -> (
    crate::chat::agent_fixture::AgentFixture,
    Entity<TaskHostOwner>,
    tokio::sync::mpsc::UnboundedSender<crate::local_agent::Command>,
) {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let agent = crate::chat::agent_fixture::AgentFixture::start(
        &home, agent_desktop, fixture.iced.parent().unwrap(),
    );
    let (config, _) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = crate::workspace_config::live_desktop_store(lock.clone()).unwrap();
    let services = Arc::new(
        ServiceContext::production(&fixture.iced, std::process::id().to_string())
            .unwrap()
            .for_gpui_live(),
    );
    cx.update(gpui_component::init);
    let host = cx.update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx)).unwrap();
    let (commands, _commands_rx) = tokio::sync::mpsc::unbounded_channel();
    cx.update(|cx| {
        cx.set_global(crate::terminal_setup::ExerciseAgentShell);
        cx.set_global(crate::workspace_config::LiveWorkspaces(desktop));
        cx.set_global(crate::local_agent::Access::linked(
            crate::chat::remote::Binding {
                agent: agent.config.clone(),
                agent_local: true,
                tools_workspace: None,
                client: std::sync::Arc::new(crate::remote_client::AgentClient),
                running_chats: Default::default(),
            },
            &commands,
        ));
    });
    (agent, host, commands)
}

#[gpui::test]
fn resume_saved_codex_and_pi_tabs_keeps_their_conversations(cx: &mut TestAppContext) {
    if child("resume_saved_codex_and_pi_tabs_keeps_their_conversations") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let codex_uid = "pty-00000000-0000-4000-8000-000000000011";
    let pi_uid = "pty-00000000-0000-4000-8000-000000000012";
    golive10_workspace(&fixture, &git.repo, json!([
        {"dir":git.repo,"session_uid":codex_uid,
         "startup_command":"codex -m placeholder","chat_session_id":"recorded-codex"},
        {"dir":git.repo,"session_uid":pi_uid,
         "startup_command":"pi --resume","chat_session_id":"recorded-pi"}
    ]), json!([]));

    // The test process holds our workspace file's lock, with a different name
    // from the shipping GPUI app. Use a separate isolated root for Iced probes.
    let agent_desktop = fixture.iced.with_file_name("terminal-agent-desktop");
    std::fs::create_dir(&agent_desktop).unwrap();
    std::fs::copy(
        fixture.iced.join("workspaces.json"),
        agent_desktop.join("workspaces.json"),
    )
    .unwrap();
    let (_agent, host, _commands) = terminal_agent_fixture(&fixture, &agent_desktop, cx);
    let captured = Rc::new(RefCell::new(Vec::new()));
    let specs = captured.clone();
    host.update(cx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            let command = spec.env["GITTERM_STARTUP_CMD"].clone();
            specs.borrow_mut().push(command.clone());
            spec.program = "/bin/echo".into();
            spec.args = vec![command];
        }));
    });
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let mut uids = Vec::new();
    for (old_uid, command, conversation) in [
        (codex_uid, "codex -m placeholder resume recorded-codex", "recorded-codex"),
        (pi_uid, "pi --session recorded-pi", "recorded-pi"),
    ] {
        let (pane, terminal) = shell.read_with(vcx, |shell, cx| {
            let pane = shell.active(cx).panes.values().find(|pane| {
                pane.read(cx).session.as_ref().is_some_and(|target| target.session_uid == old_uid)
            }).unwrap();
            let crate::pane::PaneContent::Terminal(terminal) = &pane.read(cx).content else {
                panic!("expected the restored terminal");
            };
            (pane.clone(), terminal.clone())
        });
        wait_until(vcx, |cx| terminal.read_with(cx, |terminal, _| {
            terminal.backend().state() == gitterm_terminal::SessionState::TerminalEnded
        }));
        vcx.update(|window, cx| terminal.update(cx, |view, cx| view.process_events(window, cx)));
        wait_until(vcx, |cx| shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending));
        pane.update(vcx, |pane, cx| {
            assert!(pane.exited);
            cx.emit(crate::sessions::PaneAction::Resume);
        });
        let (uid, replacement) = pane.read_with(vcx, |pane, _| {
            assert_eq!(pane.startup_command.as_deref(), Some(command));
            assert_eq!(pane.chat_session_id.as_deref(), Some(conversation));
            let crate::pane::PaneContent::Terminal(view) = &pane.content else {
                panic!("Resume should mount a terminal");
            };
            (pane.session.as_ref().unwrap().session_uid.clone(), view.clone())
        });
        assert_ne!(uid, old_uid);
        assert!(captured.borrow().iter().any(|runtime| runtime.contains(conversation)));
        wait_until(vcx, |cx| replacement.read_with(cx, |terminal, _| {
            terminal.backend().get_all_text().is_some_and(|output| output.contains(conversation))
        }));
        uids.push(uid);
    }
    wait_until(vcx, |_| {
        let document: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_slice(
            &std::fs::read(fixture.iced.join("workspaces.json")).unwrap(),
        ).unwrap();
        document.workspaces[0].tabs.iter().zip(&uids).all(|(tab, uid)| {
            tab.session_uid.as_ref() == Some(uid)
                && tab.startup_command.as_ref().is_some_and(|command| {
                    tab.chat_session_id.as_ref().is_some_and(|id| command.ends_with(id))
                })
        }) && document.workspaces[0].tabs.len() == 2
    });
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn quitting_gpui_closes_agent_run_tabs(cx: &mut TestAppContext) {
    if child("quitting_gpui_closes_agent_run_tabs") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let path = fixture.iced.join("workspaces.json");
    let mut document: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    document["repos"][0]["run_command"] = json!("exec /bin/sleep 30");
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let (agent, host, _commands) = terminal_agent_fixture(&fixture, &fixture.iced, cx);
    let lifetime = crate::lifetime::Lifetime::acquire(&fixture.roots).unwrap();
    cx.update(|cx| cx.set_global(lifetime.barrier.clone()));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let uid = shell.update_in(vcx, |shell, window, cx| {
        shell.run_repo(gitterm_core::workspace_config::RepoKey::Local(git.repo), window, cx);
        let id = shell.run_tabs.keys().next().unwrap();
        let pane = shell.active(cx).panes[id].read(cx);
        assert!(pane.transient_terminal);
        pane.session.as_ref().unwrap().session_uid.clone()
    });
    let id = gitterm_core::remote::launch::managed_terminal_id(&uid).unwrap();
    let backend = crate::remote_client::PreviewSourceHost::backend_local(agent.config.clone());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let list = || runtime.block_on(backend.list_sessions("Placeholder".into())).unwrap();
    wait_until(vcx, |_| list().iter().any(|session| session.session_id == id && session.running));
    cx.quit();
    lifetime.finish().unwrap();
    assert!(list().iter().all(|session| session.session_id != id));
}

#[gpui::test]
fn bottom_resume_replaces_the_exited_agent_pty_and_saves_its_uid(cx: &mut TestAppContext) {
    if child("bottom_resume_replaces_the_exited_agent_pty_and_saves_its_uid") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let (agent, host, _commands) = terminal_agent_fixture(&fixture, &fixture.iced, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let (pane, view, old_uid) = shell.update_in(vcx, |shell, window, cx| {
        shell.new_terminal_at(
            gpui_component::dock::DockPlacement::Bottom, Some(git.repo.clone()), window, cx,
        );
        let state = shell.active(cx);
        let bottom = crate::bottom_pane_ids(state, cx);
        let pane = state.panes[&bottom[0]].clone();
        let model = pane.read(cx);
        let crate::pane::PaneContent::Terminal(view) = &model.content else {
            panic!("expected an agent terminal");
        };
        (pane.clone(), view.clone(), model.session.as_ref().unwrap().session_uid.clone())
    });
    assert!(view.read_with(vcx, |view, _| view.backend().child_pid().is_none()));
    wait_until(vcx, |cx| view.read_with(cx, |view, _| {
        view.backend().get_all_text().is_some_and(|text| !text.trim().is_empty())
    }));
    let backend = crate::remote_client::PreviewSourceHost::backend_local(agent.config.clone());
    let session = gitterm_core::remote::launch::managed_terminal_id(&old_uid).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    assert!(runtime.block_on(backend.stop_session(session)).unwrap());
    wait_until(vcx, |cx| view.read_with(cx, |view, _| {
        matches!(view.backend().state(), gitterm_terminal::SessionState::Exited(Some(code)) if code != 0)
    }));
    vcx.update(|window, cx| view.update(cx, |view, cx| view.process_events(window, cx)));
    wait_until(vcx, |cx| shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending));
    pane.update(vcx, |pane, cx| {
        assert!(pane.exited);
        let stopped = pane.session.clone().unwrap();
        pane.stop_target(&stopped, cx);
        assert!(pane.session.is_none());
        cx.emit(crate::sessions::PaneAction::Resume);
    });
    let new_uid = pane.read_with(vcx, |pane, _| pane.session.as_ref().unwrap().session_uid.clone());
    assert_ne!(new_uid, old_uid);
    let new_view = pane.read_with(vcx, |pane, _| {
        let crate::pane::PaneContent::Terminal(view) = &pane.content else {
            panic!("expected a new agent terminal");
        };
        view.clone()
    });
    wait_until(vcx, |cx| new_view.read_with(cx, |view, _| {
        view.backend().get_all_text().is_some_and(|text| !text.trim().is_empty())
    }));
    wait_until(vcx, |_| {
        let document: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_slice(
            &std::fs::read(fixture.iced.join("workspaces.json")).unwrap(),
        ).unwrap();
        document.workspaces[0].bottom_terminals.first().is_some_and(|terminal| {
            terminal.extra["session_uid"].as_str() == Some(new_uid.as_str())
        })
    });
    pane.update(vcx, |pane, cx| pane.close_terminal(cx));
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn configured_terminal_wrappers_cannot_spawn_desktop_children(cx: &mut TestAppContext) {
    if child("configured_terminal_wrappers_cannot_spawn_desktop_children") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (host, _) = start(&fixture, cx);
    cx.update(|cx| cx.set_global(crate::terminal_setup::ExerciseAgentShell));
    for restore in [false, true] {
        let tab = req(json!({
            "dir":git.repo,
            "startup_command":"/bin/sh -c 'printf wrapper-ready'",
        }));
        let view = host.update(cx, |host, cx| {
            let launched = host.open_live_terminal("Placeholder", &tab, restore, cx).unwrap();
            host.take_terminal(&launched.session_id).unwrap()
        });
        assert!(view.read_with(cx, |view, _| view.backend().child_pid().is_none()));
        wait_until(cx, |cx| view.read_with(cx, |view, _| {
            matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
        }));
    }
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_review_f1_restore_eligibility_precedes_spawn(cx: &mut TestAppContext) {
    if child("golive10_review_f1_restore_eligibility_precedes_spawn") {
        return;
    }
    cx.background_executor.allow_parking();
    let _fake = LiveFake::new();
    let (fixture, git) = fixture();
    let (host, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let task_id = created["task_id"].as_str().unwrap();
    let task = host.read_with(cx, |host, _| {
        host.host()
            .store()
            .as_ref()
            .unwrap()
            .get(task_id)
            .unwrap()
            .clone()
    });
    host.update(cx, |host, cx| host.quit(cx));
    drop(host);
    let delegations = [false, true]
        .into_iter()
        .map(|failed| {
            let mut d = delegation(
                if failed {
                    "placeholder-failed"
                } else {
                    "placeholder-completed"
                },
                "completed",
            );
            if let gitterm_core::tasks::DelegationChild::TaskSession {
                task_id: id,
                task_session_id,
                ..
            } = &mut d.child
            {
                *id = task_id.into();
                *task_session_id = Some(
                    if failed {
                        "placeholder-failed-session"
                    } else {
                        "placeholder-completed-session"
                    }
                    .into(),
                );
            }
            if failed {
                d.status = gitterm_core::tasks::DelegationStatus::Failed {
                    message: "Placeholder failure".into(),
                };
            } else {
                d.result = Some(req(json!({"handoff": {
                    "summary":"Placeholder result","decisions":[],"next_steps":[],"blockers":[],
                    "updated_at":"2026-11-20T12:02:00Z"
                }})));
            }
            d
        })
        .collect();
    fixture.write_iced(vec![task.clone()], delegations);
    let (host, _) = start(&fixture, cx);
    let spawns = Rc::new(RefCell::new(0));
    let count = spawns.clone();
    host.update(cx, |host, _| {
        host.pause_live_worker_tick();
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            *count.borrow_mut() += 1;
            spec.program = "/usr/bin/true".into();
            spec.args.clear();
        }));
    });
    let mut tab: gitterm_core::workspace_config::WorkspaceTabConfig = req(json!({
        "dir":git.repo,"task_id":task_id,"task_session_id":"placeholder-completed-session",
        "startup_command":"codex resume placeholder-final","session_uid":"placeholder-final-caller"
    }));
    for session in [
        "placeholder-completed-session",
        "placeholder-failed-session",
    ] {
        tab.task_session_id = Some(session.into());
        assert!(
            host.update(cx, |host, cx| host.open_live_terminal(
                "Placeholder",
                &tab,
                true,
                cx
            ))
            .unwrap_err()
            .contains("completed or failed")
        );
    }
    assert_eq!(*spawns.borrow(), 0);
    // Iced permits a refused shutdown and a user-owned sibling session.
    tab.startup_command = None;
    tab.worker_shutdown_refused = true;
    assert!(
        host.update(cx, |host, cx| host.open_live_terminal(
            "Placeholder",
            &tab,
            true,
            cx
        ))
        .is_ok()
    );
    tab.worker_shutdown_refused = false;
    tab.task_session_id = Some("placeholder-user-session".into());
    assert!(
        host.update(cx, |host, cx| host.open_live_terminal(
            "Placeholder",
            &tab,
            true,
            cx
        ))
        .is_ok()
    );
    tab.repo_dir = Some(
        git.repo
            .join("placeholder-missing-launch")
            .to_string_lossy()
            .into_owned(),
    );
    assert!(
        host.update(cx, |host, cx| host.open_live_terminal(
            "Placeholder",
            &tab,
            true,
            cx
        ))
        .unwrap_err()
        .contains("worktree is missing")
    );
    tab.repo_dir = None;
    host.update(cx, |host, _| {
        let mut task = task.clone();
        task.worktree.path = Some(git.repo.join("placeholder-missing-worktree"));
        host.host_mut()
            .store_mut()
            .as_mut()
            .unwrap()
            .replace(task)
            .unwrap();
    });
    assert!(
        host.update(cx, |host, cx| host.open_live_terminal(
            "Placeholder",
            &tab,
            true,
            cx
        ))
        .unwrap_err()
        .contains("worktree is missing")
    );
    assert_eq!(*spawns.borrow(), 2);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_review_f2_pending_save_refuses_preset_before_spawn(cx: &mut TestAppContext) {
    if child("golive10_review_f2_pending_save_refuses_preset_before_spawn") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"session_uid":"placeholder-existing"}]),
        json!([]),
    );
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    let spawns = Rc::new(RefCell::new(0));
    let count = spawns.clone();
    host.update(vcx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |_| *count.borrow_mut() += 1))
    });
    shell.update_in(vcx, |shell, window, cx| {
        shell.agent_presets[0].command = "claude --session-id placeholder-new".into();
        let pane = shell
            .active(cx)
            .panes
            .values()
            .find(|p| p.read(cx).session.is_some())
            .unwrap()
            .clone();
        pane.update(cx, |pane, _| {
            pane.title = "Placeholder title".into();
            pane.startup_command = Some("placeholder-existing-command".into());
            pane.chat_session_id = Some("placeholder-existing-chat".into());
        });
        shell
            .owner
            .update(cx, |owner, _| owner.workspace_save_pending = true);
        shell.launch_agent_preset(0, window, cx);
        assert_eq!(*spawns.borrow(), 0, "no child before save admission");
        assert_eq!(shell.active(cx).sessions.len(), 1);
        assert_eq!(pane.read(cx).title, "Placeholder title");
        assert_eq!(
            pane.read(cx).startup_command.as_deref(),
            Some("placeholder-existing-command")
        );
        assert_eq!(
            pane.read(cx).chat_session_id.as_deref(),
            Some("placeholder-existing-chat")
        );
        shell
            .owner
            .update(cx, |owner, _| owner.workspace_save_pending = false);
        shell.launch_agent_preset(0, window, cx);
        assert_eq!(shell.active(cx).sessions.len(), 2);
        assert_eq!(pane.read(cx).title, "Placeholder title");
        let new = shell.active(cx).panes[&crate::session_pane_id(shell.active(cx).sessions[1].id)]
            .read(cx);
        assert_eq!(
            new.startup_command.as_deref(),
            Some("claude --session-id placeholder-new")
        );
        assert_eq!(new.chat_session_id.as_deref(), Some("placeholder-new"));
    });
    wait_until(vcx, |_| fake.file("ready", 1).exists());
    assert_eq!(*spawns.borrow(), 1);
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_review_f3_closed_imported_cli_stays_closed(cx: &mut TestAppContext) {
    if child("golive10_review_f3_closed_imported_cli_stays_closed") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([
            {"dir":git.repo,"session_uid":"placeholder-shell"},
            {"dir":git.repo,"startup_command":"claude --session-id placeholder-close","session_uid":"placeholder-cli"}
        ]),
        json!([]),
    );
    let (config, _) = fixture.config();
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = crate::workspace_config::live_desktop_store(lock.clone()).unwrap();
    let services = Arc::new(
        ServiceContext::production(&fixture.iced, std::process::id().to_string())
            .unwrap()
            .for_gpui_live(),
    );
    let host = cx
        .update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx))
        .unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone())));
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    wait_until(vcx, |_| fake.file("ready", 1).exists());
    let target = shell.read_with(vcx, |shell, cx| {
        shell
            .active(cx)
            .panes
            .values()
            .find_map(|p| {
                p.read(cx)
                    .session
                    .as_ref()
                    .filter(|t| t.session_uid == "placeholder-cli")
                    .cloned()
            })
            .unwrap()
    });
    let before = std::fs::read(fixture.iced.join("workspaces.json")).unwrap();
    live_set_mode(&fixture.iced, 0o500);
    shell.update_in(vcx, |shell, window, cx| {
        shell.close_target(&target, window, cx)
    });
    wait_until(vcx, |cx| {
        shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending)
    });
    live_set_mode(&fixture.iced, 0o700);
    shell.read_with(vcx, |shell, cx| {
        assert_eq!(
            shell.active(cx).sessions.len(),
            2,
            "failed save keeps the pane"
        );
        assert!(
            shell
                .owner
                .read(cx)
                .error
                .as_deref()
                .unwrap()
                .contains("Close terminal")
        );
    });
    assert!(
        !desktop.snapshot().wait().unwrap().workspaces.dirty,
        "failed-close refocus must not enqueue a dirty selection retry"
    );
    assert_eq!(
        std::fs::read(fixture.iced.join("workspaces.json")).unwrap(),
        before
    );
    shell.update_in(vcx, |shell, window, cx| {
        shell.close_target(&target, window, cx)
    });
    wait_until(vcx, |cx| {
        shell.read_with(cx, |shell, cx| shell.active(cx).sessions.len() == 1)
    });
    let bytes = std::fs::read(fixture.iced.join("workspaces.json")).unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(saved.workspaces[0].tabs.len(), 1);
    assert_eq!(
        saved.workspaces[0].tabs[0].session_uid.as_deref(),
        Some("placeholder-shell")
    );
    shell.read_with(vcx, |shell, cx| {
        assert_eq!(
            shell
                .owner
                .read(cx)
                .iced_workspace(shell.active(cx).workspace.id)
                .unwrap()
                .tabs
                .len(),
            1
        )
    });
    let spawns = Rc::new(RefCell::new(0));
    let count = spawns.clone();
    host.update(vcx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            if spec.env.contains_key("GITTERM_STARTUP_CMD") {
                *count.borrow_mut() += 1;
            }
        }))
    });
    // Reconstruct from the persisted document, as at the next startup.
    let (_restarted, vcx) = golive10_shell(&fixture, &host, vcx);
    vcx.run_until_parked();
    assert_eq!(*spawns.borrow(), 0, "closed conversation must not relaunch");
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_review_f4_duplicate_restore_starts_conversation_once(cx: &mut TestAppContext) {
    if child("golive10_review_f4_duplicate_restore_starts_conversation_once") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([
            {"dir":git.repo,"startup_command":"claude --session-id placeholder-shared","session_uid":"placeholder-first"},
            {"dir":git.repo,"startup_command":"claude --model placeholder --session-id 'placeholder-shared'","session_uid":"placeholder-second"}
        ]),
        json!([]),
    );
    let (host, _) = start(&fixture, cx);
    let spawns = Rc::new(RefCell::new(0));
    let count = spawns.clone();
    host.update(cx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |_| *count.borrow_mut() += 1))
    });
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    wait_until(vcx, |_| fake.file("ready", 1).exists());
    assert_eq!(*spawns.borrow(), 1);
    shell.read_with(vcx, |shell, cx| {
        let state = shell.active(cx);
        for (uid, stopped) in [("placeholder-first", false), ("placeholder-second", true)] {
            let pane = state.panes.values().find(|p| p.read(cx).session.as_ref().is_some_and(|t| t.session_uid == uid)).unwrap().read(cx);
            assert_eq!(pane.exited, stopped);
            if stopped {
                assert!(matches!(&pane.content, crate::pane::PaneContent::Error(e) if e.contains("already open")));
                assert!(pane.startup_command.as_deref().unwrap().contains("placeholder-shared"));
            }
        }
    });
    shell.update_in(vcx, |shell, window, cx| {
        shell.load_active_iced_history(window, cx)
    });
    assert_eq!(
        *spawns.borrow(),
        1,
        "stopped duplicate is not retried on selection"
    );
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_review_f5_refused_layout_restore_keeps_task_metadata(cx: &mut TestAppContext) {
    if child("golive10_review_f5_refused_layout_restore_keeps_task_metadata") {
        return;
    }
    cx.background_executor.allow_parking();
    let _fake = LiveFake::new();
    let (fixture, git) = fixture();
    let (host, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let task_id = created["task_id"].as_str().unwrap();
    let cwd = PathBuf::from(created["worktree"]["path"].as_str().unwrap());
    golive10_workspace(&fixture, &git.repo, json!([]), json!([]));
    let file = fixture.iced.join("workspaces.json");
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    value["workspaces"][0]["env_overrides"]["CODEX_HOME"] =
        json!(git.repo.join("placeholder-alternate-config"));
    std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
    let workspace =
        req::<gitterm_core::workspace_config::WorkspaceConfig>(value["workspaces"][0].clone());
    let path = crate::layout::workspace_layout_path(
        fixture.roots.root(),
        &crate::workspace_config::iced_layout_key(&workspace),
    );
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let saved = crate::layout::TerminalSession {
        id: 17,
        cwd: cwd.clone(),
        startup_command: Some("codex resume placeholder-refused".into()),
        task_id: Some(task_id.into()),
        task_session_id: Some("placeholder-task-session".into()),
        session_uid: Some("placeholder-layout-caller".into()),
        chat_session_id: Some("placeholder-refused".into()),
        bottom: false,
    };
    let layout = gpui_component::dock::DockAreaState {
        version: Some(1),
        center: gpui_component::dock::PanelState {
            panel_name: "StackPanel".into(),
            children: vec![],
            info: gpui_component::dock::PanelInfo::stack(vec![], gpui::Axis::Horizontal),
        },
        ..Default::default()
    };
    let mut layout = serde_json::to_value(layout).unwrap();
    layout["terminal_sessions"] = json!([saved]);
    std::fs::write(&path, serde_json::to_vec(&layout).unwrap()).unwrap();
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    shell.read_with(vcx, |shell, cx| {
        let state = shell.active(cx);
        let id = state.store.session_names[&17];
        let pane = state.panes[&crate::session_pane_id(id)].read(cx);
        assert!(
            matches!(&pane.content, crate::pane::PaneContent::Error(e) if e.contains("CODEX_HOME")),
            "restore refusal must stay visible"
        );
        assert!(pane.exited);
        let target = pane.session.as_ref().unwrap();
        assert_eq!(target.session_uid, "placeholder-layout-caller");
        assert_eq!(target.task_id.as_deref(), Some(task_id));
        assert_eq!(
            target.task_session_id.as_deref(),
            Some("placeholder-task-session")
        );
        assert_eq!(pane.startup_command, saved.startup_command);
        assert_eq!(pane.chat_session_id, saved.chat_session_id);
        let parked = shell.live_workspace_tabs(state.runtime_uid, cx);
        let tab = parked
            .iter()
            .find(|t| t.session_uid == saved.session_uid)
            .unwrap();
        assert_eq!(tab.task_id, saved.task_id);
        assert_eq!(tab.task_session_id, saved.task_session_id);
        assert_eq!(tab.startup_command, saved.startup_command);
        assert_eq!(tab.chat_session_id, saved.chat_session_id);
        state.store.save(&state.dock.read(cx).dump(cx)).unwrap();
        let mut persisted = crate::layout::LayoutStore::new(path.clone());
        assert_eq!(
            persisted.load_terminals().unwrap().unwrap(),
            vec![saved.clone()]
        );
        assert!(
            host.read(cx).host_terminals().is_empty(),
            "no PTY for a refused restore"
        );
    });
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_cli_presets_shortcuts_and_plain_callers(cx: &mut TestAppContext) {
    if child("golive10_cli_presets_shortcuts_and_plain_callers") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin");
    for name in ["pi", "placeholder"] {
        std::fs::copy(bin.join("codex"), bin.join(name)).unwrap();
    }
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"session_uid":"plain-placeholder"}]),
        json!([]),
    );
    let commands = [
        "codex -m placeholder",
        "claude --model placeholder",
        "pi --no-tools",
        "placeholder --route four",
        "placeholder --route five",
        "placeholder --route six",
        "placeholder --route seven",
        "placeholder --route eight",
        "placeholder --route nine",
    ];
    std::fs::write(fixture.iced.join("settings.json"), serde_json::to_vec(&json!({"agent_presets":commands.iter().enumerate().map(|(i,c)|json!({"name":format!("Preset {i}"),"command":c})).collect::<Vec<_>>()})).unwrap()).unwrap();
    let (host, sender) = start(&fixture, cx);
    let specs = Rc::new(RefCell::new(Vec::new()));
    let captured = specs.clone();
    host.update(cx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            captured.borrow_mut().push(spec.clone())
        }))
    });
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    vcx.run_until_parked();
    shell.update_in(vcx, |shell, _, cx| shell.sync_task_panes(cx));
    host.read_with(vcx, |host, _| {
        let caller = host
            .terminal_callers
            .iter()
            .find(|c| c.target.session_uid == "plain-placeholder")
            .expect("plain terminal caller");
        assert_eq!(caller.tab.cwd, git.repo);
        assert!(
            host.host()
                .require_issued_caller(Some("forged-placeholder"), "Terminal")
                .is_err()
        );
    });
    let plain = specs.borrow()[0].clone();
    assert!(plain.env["GITTERM_V6_TASK_MCP_URL"].ends_with("?caller=plain-placeholder"));
    assert_eq!(plain.env["PLACEHOLDER_ENV"], "workspace");
    assert_eq!(plain.env["PLACEHOLDER_REPO"], "yes");
    let mut desktop_run = 0;
    for (index, command) in commands.iter().enumerate() {
        shell.update_in(vcx, |shell, window, cx| {
            shell.focus.focus(window, cx);
            window.dispatch_action(Box::new(crate::app_menus::LaunchAgentPreset { index }), cx);
        });
        let agent_terminal = matches!(index, 0 | 2);
        if agent_terminal {
            let view = shell.read_with(vcx, |shell, cx| {
                let state = shell.active(cx);
                let pane = state.panes[&crate::session_pane_id(state.active_session.unwrap())].read(cx);
                let crate::pane::PaneContent::Terminal(view) = &pane.content else {
                    panic!("expected an agent terminal pane");
                };
                assert!(view.read(cx).backend().child_pid().is_none());
                view.clone()
            });
            wait_until(vcx, |cx| {
                view.read_with(cx, |view, _| {
                    matches!(view.backend().state(), gitterm_terminal::SessionState::Error(_))
                })
            });
            assert!(!fake.file("ready", desktop_run + 1).exists());
        } else {
            // The fixture has no local agent. Its other presets still use
            // the desktop PTY until their individual cutover.
            desktop_run += 1;
            wait_until(vcx, |_| fake.file("ready", desktop_run).exists());
        }
        let spec = specs.borrow().last().unwrap().clone();
        let saved = shell.read_with(vcx, |shell, cx| {
            shell
                .active(cx)
                .store
                .terminals
                .as_ref()
                .unwrap()
                .last()
                .unwrap()
                .clone()
        });
        let expected = host.read_with(vcx, |host, cx| {
            let mut command = saved.startup_command.clone().unwrap();
            if gitterm_core::guidelines::starts_a_harness(&command)
                && let Some(g) = host.launch_instructions(
                    &git.repo,
                    gitterm_core::guidelines::instruction_file_for_command(&command),
                    "Placeholder",
                    true,
                    cx,
                )
            {
                command = gitterm_core::guidelines::configure_terminal_command(&command, &g);
            }
            command = gitterm_core::harness::claude::configure_terminal_chrome(&command, false);
            let caller = saved.session_uid.as_deref().unwrap();
            assert_eq!(
                spec.env["GITTERM_V6_TASK_MCP_URL"],
                format!("{}?caller={caller}", host.task_endpoint().unwrap())
            );
            assert_eq!(
                spec.env["GITTERM_V6_BROWSER_MCP_URL"],
                format!("{}?caller={caller}", host.browser_endpoint().unwrap())
            );
            let mut env = std::collections::BTreeMap::from([
                ("PLACEHOLDER_ENV".to_string(), "workspace".to_string()),
                ("PLACEHOLDER_REPO".to_string(), "yes".to_string()),
            ]);
            for key in [
                "GITTERM_V6_TASK_MCP_URL",
                "GITTERM_V6_TASK_MCP_TOKEN",
                "GITTERM_V6_BROWSER_MCP_URL",
                "GITTERM_V6_BROWSER_MCP_TOKEN",
            ] {
                env.insert(key.to_string(), spec.env[key].clone());
            }
            let refs: Vec<_> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            gitterm_core::task_host::command::terminal_command(
                &git.repo,
                Some(&command),
                &refs,
                &fixture.iced,
                gitterm_browser::browser_mcp::configure_browser_command,
            )
        });
        assert_eq!(spec, expected, "Iced terminal command for preset {index}");
        if !agent_terminal {
            let startup = &spec.env["GITTERM_STARTUP_CMD"];
            let words = shell_words::split(startup).unwrap();
            assert_eq!(fake.text("args", desktop_run), format!("{}\n", words[1..].join("\n")));
            let env = fake.text("env", desktop_run);
            for key in [
                "PLACEHOLDER_ENV",
                "PLACEHOLDER_REPO",
                "GITTERM_V6_TASK_MCP_URL",
                "GITTERM_V6_TASK_MCP_TOKEN",
            ] {
                assert!(
                    env.lines()
                        .any(|line| line == format!("{key}={}", spec.env[key])),
                    "missing {key}"
                );
            }
            assert_eq!(
                PathBuf::from(fake.text("pwd", desktop_run).trim()),
                git.repo.canonicalize().unwrap()
            );
        }
        let saved = shell.read_with(vcx, |shell, cx| {
            shell
                .active(cx)
                .store
                .terminals
                .as_ref()
                .unwrap()
                .last()
                .unwrap()
                .startup_command
                .clone()
                .unwrap()
        });
        if index != 1 {
            assert_eq!(&saved, command);
        } else {
            assert!(saved.starts_with(command));
            assert!(saved.contains("--session-id "));
        }
    }
    let created = dispatch_as(
        vcx,
        &sender,
        create_in(&git.repo),
        Some("plain-placeholder"),
    )
    .unwrap();
    assert_eq!(created["created_by"]["session_id"], "plain-placeholder");
    // Closing a terminal revokes its issued caller before another operation.
    shell.update_in(vcx, |shell, _, cx| {
        let state = shell.active(cx);
        let id = shell.owner.read(cx).iced_sessions(state.workspace.id)[0].id;
        state.panes[&crate::session_pane_id(id)].update(cx, |pane, cx| pane.close_terminal(cx));
    });
    assert!(
        dispatch_as(
            vcx,
            &sender,
            create_in(&git.repo),
            Some("plain-placeholder")
        )
        .is_err()
    );
    assert!(
        dispatch_as(
            vcx,
            &sender,
            create_in(&git.repo),
            Some("foreign-placeholder")
        )
        .is_err()
    );
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_task_terminal_restart_resumes_without_objective(cx: &mut TestAppContext) {
    if child("golive10_task_terminal_restart_resumes_without_objective") {
        return;
    }
    cx.update(gpui_component::init);
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (host, sender) = start(&fixture, cx);
    fake.prepare_recorder(&host, cx);
    let created = create(cx, &sender, &git.repo);
    let task_id = created["task_id"].as_str().unwrap();
    let result = launch_live(cx, &sender, task_id, "Codex").unwrap();
    let session = result["session_id"].as_str().unwrap().to_string();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    let cwd = PathBuf::from(created["worktree"]["path"].as_str().unwrap());
    let mut task = host.read_with(cx, |host, _| {
        host.host()
            .store()
            .as_ref()
            .unwrap()
            .get(task_id)
            .unwrap()
            .clone()
    });
    task.sessions[0].conversation = Some(gitterm_core::tasks::HarnessConversationRef {
        backend: gitterm_core::tasks::HarnessConversationBackend::Codex,
        session_id: "placeholder-recorded".into(),
    });
    let delivery = task.sessions[0].objective_delivery;
    host.update(cx, |host, cx| host.quit(cx));
    drop(host);
    fixture.write_iced(vec![task], vec![]);
    let (restored, restored_sender) = start(&fixture, cx);
    fake.prepare_recorder(&restored, cx);
    let saved = crate::layout::TerminalSession {
        id: 1,
        cwd: cwd.clone(),
        startup_command: Some("codex -m placeholder".into()),
        task_id: Some(task_id.into()),
        task_session_id: Some(session.clone()),
        session_uid: Some(session.clone()),
        chat_session_id: None,
        bottom: false,
    };
    let terminal = restored
        .update(cx, |host, cx| {
            host.restore_terminal("Placeholder", &saved, cx)
        })
        .expect("production task restore");
    assert_eq!(
        terminal.target.task_session_id.as_deref(),
        Some(session.as_str())
    );
    wait_until(cx, |_| fake.file("ready", 2).exists());
    let spec = fake.spec.borrow().clone().unwrap();
    let command = spec.env["GITTERM_STARTUP_CMD"]
        .split_once("&& {\n")
        .unwrap()
        .1
        .strip_suffix("\n} )")
        .unwrap();
    let words = shell_words::split(command).unwrap();
    assert_eq!(fake.text("args", 2), format!("{}\n", words[1..].join("\n")));
    let env = fake.text("env", 2);
    for key in [
        "HOME",
        "GITTERM_V6_TASK_MCP_URL",
        "GITTERM_V6_TASK_MCP_TOKEN",
        gitterm_core::worker_process::PID_FILE_ENV,
    ] {
        assert!(
            env.lines()
                .any(|line| line == format!("{key}={}", spec.env[key])),
            "missing {key}"
        );
    }
    assert!(spec.env["GITTERM_V6_TASK_MCP_URL"].ends_with(&format!("?caller={session}")));
    let args = fake.text("args", 2);
    assert!(
        args.lines()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|a| a == ["resume", "placeholder-recorded"]),
        "{args}"
    );
    assert!(!args.contains("Placeholder objective"));
    assert!(!args.contains("task-briefs"));
    assert_eq!(
        restored.read_with(cx, |host, _| host
            .host()
            .store()
            .as_ref()
            .unwrap()
            .get(task_id)
            .unwrap()
            .sessions[0]
            .objective_delivery),
        delivery
    );
    let event = |task: &str, session: &str| {
        TaskControlOperation::SessionEvent(req(
            json!({"task_id":task,"session_id":session,"event_type":"agent-turn-complete"}),
        ))
    };
    assert!(dispatch(cx, &restored_sender, event(task_id, "foreign-placeholder")).is_err());
    assert!(dispatch(cx, &restored_sender, event("foreign-task", &session)).is_err());
    assert_eq!(
        dispatch(cx, &restored_sender, event(task_id, &session)).unwrap()["waiting_for_input"],
        true
    );
    restored.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn golive10_startup_bottom_terminals_and_cli_restore(cx: &mut TestAppContext) {
    if child("golive10_startup_bottom_terminals_and_cli_restore") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    let nested = git.repo.join("placeholder-nested");
    std::fs::create_dir(&nested).unwrap();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":nested,"startup_command":"claude --session-id placeholder-saved","session_uid":"saved-cli"}]),
        json!([{"dir":git.repo},{"dir":git.outside}]),
    );
    let (host, _) = start(&fixture, cx);
    let specs = Rc::new(RefCell::new(Vec::new()));
    let captured = specs.clone();
    host.update(cx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            captured.borrow_mut().push(spec.clone())
        }))
    });
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    wait_until(vcx, |_| fake.file("ready", 1).exists());
    assert!(
        fake.text("args", 1)
            .lines()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|a| a == ["--session-id", "placeholder-saved"])
    );
    shell.read_with(vcx, |shell, cx| {
        let state = shell.active(cx);
        let cli = state
            .panes
            .values()
            .find(|pane| {
                pane.read(cx)
                    .session
                    .as_ref()
                    .is_some_and(|t| t.session_uid == "saved-cli")
            })
            .unwrap();
        assert_eq!(cli.read(cx).terminal_cwd.as_deref(), Some(nested.as_path()));
        assert_eq!(crate::bottom_pane_ids(state, cx).len(), 2);
        assert!(shell.run_tabs.is_empty());
        assert_eq!(
            shell
                .live_workspace_bottom_terminals(state.runtime_uid, cx)
                .iter()
                .map(|t| t.dir.as_str())
                .collect::<Vec<_>>(),
            [git.repo.to_str().unwrap(), git.outside.to_str().unwrap()]
        );
    });
    for spec in specs
        .borrow()
        .iter()
        .filter(|s| !s.env.contains_key("GITTERM_STARTUP_CMD"))
    {
        assert!(!spec.env["GITTERM_V6_TASK_MCP_URL"].contains("caller="));
        assert!(spec.env["GITTERM_V6_BROWSER_MCP_URL"].contains("caller="));
    }
    let before = specs.borrow().len();
    shell.update_in(vcx, |shell, window, cx| {
        shell.load_active_iced_history(window, cx)
    });
    assert_eq!(
        specs.borrow().len(),
        before,
        "mount once, including bottom panes"
    );
    shell.update_in(vcx, |shell, window, cx| {
        shell.run_repo(
            gitterm_core::workspace_config::RepoKey::Local(git.repo.clone()),
            window,
            cx,
        );
        let state = shell.active(cx);
        assert_eq!(shell.run_tabs.len(), 1);
        assert_eq!(crate::bottom_pane_ids(state, cx).len(), 3);
        assert_eq!(
            shell
                .live_workspace_bottom_terminals(state.runtime_uid, cx)
                .len(),
            2
        );
        let run = shell.run_tabs.keys().next().unwrap();
        assert!(
            !state
                .store
                .terminals
                .as_ref()
                .unwrap()
                .iter()
                .any(|t| crate::session_pane_id(crate::data::SessionId::fixture(t.id)) == *run)
        );
        state.store.save(&state.dock.read(cx).dump(cx)).unwrap();
        let mut persisted = crate::layout::LayoutStore::new(state.store.path.clone());
        let terminals = persisted.load_terminals().unwrap().unwrap();
        assert_eq!(terminals.len(), 2);
        assert!(terminals.iter().all(|t| t.bottom));
    });
    let layout_cli = crate::layout::TerminalSession {
        id: 17,
        cwd: git.repo.clone(),
        startup_command: Some("claude --session-id placeholder-layout".into()),
        task_id: None,
        task_session_id: None,
        session_uid: Some("layout-caller".into()),
        chat_session_id: Some("placeholder-layout".into()),
        bottom: false,
    };
    let layout_restored = host
        .update(vcx, |host, cx| {
            host.restore_terminal("Placeholder", &layout_cli, cx)
        })
        .expect("non-task layout CLI restore");
    assert_eq!(layout_restored.target.session_uid, "layout-caller");
    wait_until(vcx, |_| fake.file("ready", 2).exists());
    assert!(
        fake.text("args", 2)
            .lines()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|a| a == ["--session-id", "placeholder-layout"])
    );
    host.update(vcx, |host, cx| host.quit(cx));
}
