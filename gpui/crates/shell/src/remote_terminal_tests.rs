fn golive19_start(
    fixture: &Fixture,
    cx: &mut TestAppContext,
) -> (Entity<TaskHostOwner>, TaskControlSender) {
    let (config, sender) = fixture.config();
    cx.update(|cx| cx.set_global(crate::content::client::FixtureFolders(fixture.iced.parent().unwrap().into())));
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = gitterm_core::desktop_store::DesktopStore::with_lock(lock.clone()).unwrap();
    let services = Arc::new(
        ServiceContext::production(&fixture.iced, std::process::id().to_string())
            .unwrap()
            .for_gpui_live(),
    );
    let owner = cx
        .update(|cx| {
            cx.set_global(crate::workspace_config::LiveWorkspaces(desktop));
            TaskHostOwner::start_live_for_test(config, lock, services, cx)
        })
        .unwrap();
    (owner, sender)
}

fn golive19_disk_tabs(
    fixture: &Fixture,
) -> Vec<gitterm_core::workspace_config::WorkspaceTabConfig> {
    serde_json::from_slice::<gitterm_core::workspace_config::WorkspacesFile>(
        &std::fs::read(fixture.iced.join("workspaces.json")).unwrap(),
    )
    .unwrap()
    .workspaces[0]
        .tabs
        .clone()
}

fn golive19_shell<'a>(
    fixture: &Fixture,
    host: &Entity<TaskHostOwner>,
    cx: &'a mut TestAppContext,
) -> (Entity<crate::Shell>, &'a mut gpui::VisualTestContext) {
    cx.update(|cx| {
        gpui_component::init(cx);
        cx.set_global(crate::task_host::GpuiTaskHost(host.clone()));
        // Reconstruct a new shell/host over saved bytes in the same test app.
        // The process-wide production policy is installed only once.
        if !crate::chat::policy::is_live(cx) {
            crate::chat::policy::install_live(host.read(cx).host().services().clone(), cx).unwrap();
        }
        // Stage 4: Live always runs on this Mac's agent (a fake here, kept
        // across the simulated restarts like the real agent).
        if cx.try_global::<crate::stage4_live::Stage4Live>().is_none() {
            let settings = std::fs::read(fixture.iced.join("settings.json"))
                .map(|bytes| serde_json::from_slice(&bytes).unwrap())
                .unwrap_or_default();
            crate::stage4_live::fake::install(&fixture.iced, &settings, cx);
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

// Named tests only; each Live case uses the existing synthetic HOME/V6 child.
fn golive19_capture(
    host: &Entity<TaskHostOwner>,
    cx: &mut TestAppContext,
) -> Rc<RefCell<Vec<gitterm_core::task_host::command::TerminalCommand>>> {
    let specs = Rc::new(RefCell::new(Vec::new()));
    let captured = specs.clone();
    host.update(cx, |host, _| {
        host.terminal_spec_hook = Some(Box::new(move |spec| {
            captured.borrow_mut().push(spec.clone());
            // Capture the actual application argv/env, but run only an inert
            // fake PTY bridge. Neither ssh nor an installed agent is executed.
            spec.program = "/bin/sh".into();
            spec.args = vec!["-c".into(), "exec /bin/cat".into()];
        }));
    });
    specs
}

fn golive19_stop(shell: &Entity<crate::Shell>, cx: &mut gpui::VisualTestContext) {
    shell.update_in(cx, |shell, _, cx| {
        let panes: Vec<_> = shell.active(cx).panes.values().cloned().collect();
        for pane in panes {
            if let Some(target) = pane.read(cx).session.clone() {
                pane.update(cx, |pane, cx| pane.stop_target(&target, cx));
            }
        }
    });
}

fn golive19_attached_terminals(
    state: &crate::WorkspaceDock,
    cx: &gpui::App,
) -> usize {
    state.panes.values().filter(|pane| {
        let pane = pane.read(cx);
        let crate::pane::PaneContent::Terminal(view) = &pane.content else { return false; };
        pane.startup_command.as_deref().is_some_and(|command| command.contains(" attach --endpoint "))
            && view.read(cx).backend().child_pid().is_none()
    }).count()
}

#[gpui::test]
fn legacy_ssh_routes_keep_saved_rows_and_require_a_configured_agent(cx: &mut TestAppContext) {
    if child("legacy_ssh_routes_keep_saved_rows_and_require_a_configured_agent") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let remote = json!({"label":"Placeholder","host_name":"Remote","ssh_target":"user@remote.example","identity_file":"/tmp/fixture key","tmux_path":"/opt/tmux bin/tmux","session_name":"fixture-session","remote_dir":"/srv/project","shell_command":"/bin/zsh -il","codex_command":"codex --model fixture","claude_command":"claude --model fixture"});
    use gitterm_core::remote::launch::{self, SessionKind};
    let definition = launch::RemoteSessionDefinition::from(
        &serde_json::from_value::<gitterm_core::workspace_config::RemoteSessionConfig>(remote.clone())
            .unwrap(),
    );
    let kinds = [(SessionKind::Shell, "Shell"), (SessionKind::Codex, "Codex"), (SessionKind::Claude, "Claude")];
    let tabs = kinds.iter().map(|(kind, title)| {
        let (name, command, _) = launch::session_command(&definition, *kind).unwrap();
        json!({"dir":"/srv/project","startup_command":launch::remote_attach_command(&definition, &name, &command),"session_uid":title,"unknown_metadata":title})
    }).collect::<Vec<_>>();
    let document = json!({"active_workspace":0,"workspaces":[{"name":"Remote:Placeholder","abbrev":"RP","dir":"/srv/project","color":"blue","remote_session":remote,"tabs":tabs}]});
    review19_write(&fixture, &document);
    std::fs::write(
        fixture.iced.join("settings.json"),
        br#"{"agent_presets":[{"name":"Fixture CLI","command":"printf fixture-cli"}]}"#,
    )
    .unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(vcx, |shell, window, cx| {
        for (kind, label) in kinds {
            shell.open_remote_session_terminal(kind, window, cx);
            let expected = if matches!(kind, SessionKind::Claude) {
                "Open remote Claude chat: This remote workspace has no configured agent for Claude chats".to_string()
            } else {
                format!("Configure a GitTerm agent for this host to open {label}")
            };
            assert_eq!(shell.owner.read(cx).error.as_deref(), Some(expected.as_str()));
        }
        let state = shell.active(cx);
        let id = state.active_session.unwrap();
        state.panes[&crate::session_pane_id(id)].update(cx, |pane, _| {
            pane.terminal_cwd = Some(fixture.iced.clone());
        });
        shell.launch_agent_preset(0, window, cx);
        assert_eq!(shell.owner.read(cx).error.as_deref(), Some("Configure a GitTerm agent for this host to open Fixture CLI"));
        let state = shell.active(cx);
        assert_eq!(state.sessions.len(), 3);
        let saved = shell.live_workspace_tabs(state.runtime_uid, cx);
        for (actual, original) in saved.iter().zip(&tabs) {
            assert_eq!(actual.startup_command.as_deref(), original["startup_command"].as_str());
            assert_eq!(actual.extra["unknown_metadata"], original["unknown_metadata"]);
        }
        let codex = state.panes[&crate::session_pane_id(state.sessions[1].id)].read(cx);
        assert!(matches!(&codex.content, crate::pane::PaneContent::Error(error)
            if error.contains("Configure a GitTerm agent for this host")));
    });
    assert!(specs.borrow().is_empty(), "the legacy route must not start a desktop SSH bridge");
    let disk = golive19_disk_tabs(&fixture);
    assert_eq!(disk.len(), 3);
    host.update(vcx, |host, cx| host.quit(cx));
}

#[derive(Default)]
struct Golive19Remote {
    histories: std::sync::Mutex<Vec<String>>,
    running: std::sync::Mutex<Option<String>>,
    running_error: std::sync::Mutex<Option<String>>,
    start_remotes: std::sync::Mutex<Vec<String>>,
    starts: std::sync::Mutex<Vec<(String, gitterm_core::remote::launch::AgentSessionLaunch)>>,
}
impl crate::remote_client::RemoteClient for Golive19Remote {
    fn chat_history(
        &self,
        _: &gitterm_core::remote::config::RemoteAgentConfig,
        id: &str,
    ) -> Result<Vec<gitterm_core::chat::state::AgentEvent>, String> {
        self.histories.lock().unwrap().push(id.into());
        Ok(vec![])
    }
    fn running_chats(
        &self,
        _: &gitterm_core::remote::config::RemoteAgentConfig,
    ) -> Result<Vec<(String, String)>, String> {
        if let Some(error) = self.running_error.lock().unwrap().clone() { return Err(error); }
        Ok(self.running.lock().unwrap().clone().map(|chat| ("00000000-0000-0000-0000-000000000001".into(), chat)).into_iter().collect())
    }
    fn start_session(
        &self,
        remote: &gitterm_core::remote::config::RemoteAgentConfig,
        workspace: String,
        launch: gitterm_core::remote::launch::AgentSessionLaunch,
    ) -> Result<String, String> {
        self.start_remotes.lock().unwrap().push(remote.id.clone());
        self.starts.lock().unwrap().push((workspace, launch));
        Ok("placeholder-session".into())
    }
    fn handshake(
        &self,
        r: &gitterm_core::remote::config::RemoteAgentConfig,
    ) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
        crate::remote_client::RemoteClient::handshake(&crate::remote_client::Offline, r)
    }
    fn list_dir(
        &self,
        r: &gitterm_core::remote::config::RemoteAgentConfig,
        d: String,
    ) -> gitterm_core::remote::source::SourceDirListing {
        crate::remote_client::RemoteClient::list_dir(&crate::remote_client::Offline, r, d)
    }
    fn list_sessions(
        &self,
        h: &gitterm_core::remote::ssh_sessions::RemoteHostConfig,
    ) -> gitterm_core::remote::ssh_sessions::RemoteSessionsSnapshot {
        crate::remote_client::RemoteClient::list_sessions(&crate::remote_client::Offline, h)
    }
    fn list_phones(
        &self,
        r: &gitterm_core::remote::config::RemoteAgentConfig,
    ) -> Result<Vec<gitterm_core::remote::phone_panel::PairedPhoneInfo>, String> {
        crate::remote_client::RemoteClient::list_phones(&crate::remote_client::Offline, r)
    }
}

#[gpui::test]
fn golive19_live_agent_preset_cwd_and_restart_only_attach(cx: &mut TestAppContext) {
    if child("golive19_live_agent_preset_cwd_and_restart_only_attach") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let document = json!({"active_workspace":0,"remote_agents":[{"id":"placeholder","name":"Placeholder Mac","endpoint":"http://remote.example:7777","auth":{"type":"token","token_ref":"env:PLACEHOLDER_TOKEN"},"shell_command":"/bin/bash -il","session_commands":{"claude code":"claude --model placeholder"}}],"workspaces":[{"name":"Placeholder","abbrev":"PH","dir":"/srv/root","color":"blue","location":{"kind":"remote_agent","remote_id":"placeholder","workspace_id":"placeholder-workspace","root":"/srv/root"},"tabs":[{"dir":"/srv/project's folder","session_uid":"placeholder-files"}]}]});
    std::fs::write(
        fixture.iced.join("workspaces.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    std::fs::write(
        fixture.iced.join("settings.json"),
        br#"{"agent_presets":[{"name":"Claude Code","command":"must-not-run-locally"}]}"#,
    )
    .unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    let remote = Arc::new(Golive19Remote::default());
    // Both RPCs start before either completion saves its tab.
    shell.update_in(vcx, |shell, window, cx| {
        shell.set_remote_client(remote.clone());
        shell.launch_agent_preset(0, window, cx);
        shell.new_terminal(window, cx);
    });
    wait_until(vcx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        shell.read_with(cx, |shell, cx| golive19_attached_terminals(shell.active(cx), cx) == 2
            && !shell.owner.read(cx).workspace_save_pending)
    });
    {
        let calls = remote.starts.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let preset = calls
            .iter()
            .find(|(_, launch)| launch.kind == "claude")
            .unwrap();
        assert_eq!(preset.0, "placeholder-workspace");
        assert_eq!(preset.1.cwd, "/srv/project's folder");
        assert_eq!(
            preset.1.command,
            ["/bin/sh", "-lc", "claude --no-chrome --model placeholder"]
        );
        assert!(preset.1.env.is_empty());
        assert!(
            calls
                .iter()
                .all(|(_, launch)| launch.cwd == "/srv/project's folder")
        );
    }
    shell.update_in(vcx, |shell, window, cx| shell.new_terminal(window, cx));
    wait_until(vcx, |cx| {
        shell.read_with(cx, |shell, cx| golive19_attached_terminals(shell.active(cx), cx) == 3
            && !shell.owner.read(cx).workspace_save_pending)
    });
    {
        let calls = remote.starts.lock().unwrap();
        assert_eq!(calls[2].1.cwd, "/srv/root", "attach tab's browser is local");
        assert_eq!(calls[2].1.command, ["/bin/sh", "-lc", "/bin/bash -il"]);
    }
    let saved = shell.read_with(vcx, |shell, cx| {
        shell.live_workspace_tabs(shell.active(cx).runtime_uid, cx)
    });
    assert_eq!(saved.len(), 4);
    assert!(saved[1].startup_command.as_ref().unwrap().contains(" attach --endpoint 'http://remote.example:7777' --token-ref 'env:PLACEHOLDER_TOKEN' --session 'placeholder-session'"));
    assert_eq!(
        serde_json::to_value(golive19_disk_tabs(&fixture)).unwrap(),
        serde_json::to_value(&saved).unwrap()
    );
    // Quit saves the selected tab even when no new terminal was launched.
    let (finished, completion) = std::sync::mpsc::channel();
    shell.update_in(vcx, |shell, window, cx| {
        let files = shell.active(cx).sessions[0].id;
        shell.select_session_id(files, window, cx);
        let save = shell.save_remote_tabs_on_quit(cx);
        cx.spawn(async move |_, _| {
            save.await;
            finished.send(()).unwrap();
        })
        .detach();
    });
    wait_until(vcx, |_| completion.try_recv().is_ok());
    let disk: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(disk.workspaces[0].active_tab, Some(0));
    golive19_stop(&shell, vcx);
    host.update(vcx, |host, cx| host.quit(cx));
    vcx.update(|_, cx| {
        cx.remove_global::<crate::workspace_config::LiveWorkspaces>();
    });
    let (restored_host, _) = golive19_start(&fixture, vcx);
    let restored_specs = golive19_capture(&restored_host, vcx);
    let (restored_shell, vcx) = golive19_shell(&fixture, &restored_host, vcx);
    restored_shell.update_in(vcx, |shell, _, _| shell.remote.client = remote.clone());
    assert_eq!(
        remote.starts.lock().unwrap().len(),
        3,
        "restart never calls start_session"
    );
    assert!(specs.borrow().is_empty() && restored_specs.borrow().is_empty());
    restored_shell.read_with(vcx, |shell, cx| {
        assert_eq!(golive19_attached_terminals(shell.active(cx), cx), 3);
        let home = dirs::home_dir().unwrap();
        for pane in shell.active(cx).panes.values() {
            let pane = pane.read(cx);
            if pane
                .startup_command
                .as_deref()
                .is_some_and(|command| command.contains(" attach --endpoint "))
            {
                assert_eq!(pane.terminal_cwd.as_deref(), Some(home.as_path()));
                let target = pane.session.as_ref().unwrap();
                let row = saved
                    .iter()
                    .find(|row| row.session_uid.as_deref() == Some(target.session_uid.as_str()))
                    .unwrap();
                assert_eq!(pane.terminal_saved_dir.as_deref(), Some(Path::new(&row.dir)));
            }
        }
    });
    let again = restored_shell.read_with(vcx, |shell, cx| {
        shell.live_workspace_tabs(shell.active(cx).runtime_uid, cx)
    });
    assert_eq!(
        serde_json::to_value(&again).unwrap(),
        serde_json::to_value(&saved).unwrap()
    );
    golive19_stop(&restored_shell, vcx);
    restored_host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn terminal_restore_has_no_desktop_git_discovery(cx: &mut TestAppContext) {
    if child("terminal_restore_has_no_desktop_git_discovery") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let nested = git.repo.join("nested");
    let with_repo = nested.join("with-repo");
    let missing = git.repo.join("missing");
    let plain = git.root.join("plain");
    std::fs::create_dir_all(&with_repo).unwrap();
    std::fs::create_dir(&plain).unwrap();
    let uid_nested = "pty-00000000-0000-4000-8000-000000000011";
    let uid_with_repo = "pty-00000000-0000-4000-8000-000000000012";
    let uid_plain = "pty-00000000-0000-4000-8000-000000000013";
    let uid_missing = "pty-00000000-0000-4000-8000-000000000014";
    review19_write(
        &fixture,
        &json!({
            "active_workspace": 0,
            "workspaces": [{
                "name": "Fixture legacy", "abbrev": "FX", "dir": git.repo, "color": "blue",
                "remote_session": {
                    "label": "Fixture", "host_name": "fixture.invalid",
                    "ssh_target": "fixture.invalid", "identity_file": "",
                    "session_name": "fixture", "remote_dir": "/fixture/remote"
                },
                "tabs": [
                    {"dir": nested, "session_uid": uid_nested},
                    {"dir": with_repo, "repo_dir": git.repo, "session_uid": uid_with_repo},
                    {"dir": plain, "session_uid": uid_plain},
                    {"dir": missing, "repo_dir": git.repo, "session_uid": uid_missing}
                ]
            }]
        }),
    );
    let (host, _) = golive19_start(&fixture, cx);
    cx.update(|cx| cx.set_global(crate::terminal_setup::ExerciseAgentShell));
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    wait_until(vcx, |cx| shell.read_with(cx, |shell, cx| {
        shell.active(cx).panes.values().any(|pane| {
            pane.read(cx).session.as_ref().is_some_and(|target| target.session_uid == uid_nested)
        })
    }));
    shell.read_with(vcx, |shell, cx| {
        let state = shell.active(cx);
        for (uid, dir) in [
            (uid_nested, nested.as_path()),
            (uid_with_repo, with_repo.as_path()),
            (uid_plain, plain.as_path()),
            (uid_missing, missing.as_path()),
        ] {
            let pane = state
                .panes
                .values()
                .map(|pane| pane.read(cx))
                .find(|pane| {
                    pane.session
                        .as_ref()
                        .is_some_and(|target| target.session_uid == uid)
                })
                .unwrap_or_else(|| panic!("restore lost session identity {uid}"));
            assert_eq!(pane.terminal_saved_dir.as_deref(), Some(dir), "{uid}");
            if uid == uid_missing {
                assert!(matches!(pane.content, crate::pane::PaneContent::Error(_)));
            } else {
                assert_eq!(pane.terminal_cwd.as_deref(), Some(dir), "{uid}");
                let crate::pane::PaneContent::Terminal(view) = &pane.content else {
                    panic!("expected terminal {uid}");
                };
                assert!(view.read(cx).backend().child_pid().is_none());
            }
        }
    });
    golive19_stop(&shell, vcx);
    host.update(vcx, |host, cx| host.quit(cx));
}

fn review19_document() -> serde_json::Value {
    json!({"active_workspace":0,"remote_agents":[{"id":"placeholder","name":"Placeholder Mac","endpoint":"http://remote.example:7777","auth":{"type":"token","token_ref":"env:PLACEHOLDER_TOKEN"}}],"workspaces":[{"name":"Placeholder","abbrev":"PH","dir":"/srv/root","color":"blue","location":{"kind":"remote_agent","remote_id":"placeholder","workspace_id":"placeholder-workspace","root":"/srv/root"},"tabs":[]}]})
}

fn review19_write(fixture: &Fixture, document: &serde_json::Value) {
    serde_json::from_value::<gitterm_core::workspace_config::WorkspacesFile>(document.clone())
        .unwrap();
    std::fs::write(
        fixture.iced.join("workspaces.json"),
        serde_json::to_vec(document).unwrap(),
    )
    .unwrap();
}

fn review19_wait_save(shell: &Entity<crate::Shell>, cx: &mut gpui::VisualTestContext) {
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        !shell.read_with(cx, |shell, cx| shell.owner.read(cx).workspace_save_pending)
    });
}

fn tru150_pick_session(
    shell: &Entity<crate::Shell>,
    cx: &mut gpui::VisualTestContext,
    rows: &[&'static str],
) {
    shell.update_in(cx, |shell, window, cx| {
        shell.open_session_picker(window, cx);
        assert!(shell.session_picker.is_some());
        assert!(shell.owner.read(cx).chats.is_empty());
    });
    for row in rows {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let bounds = cx.debug_bounds(row).expect("session picker row");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    }
    shell.read_with(cx, |shell, _| assert!(shell.session_picker.is_none()));
}

#[gpui::test]
fn tru150_remote_session_picker_matches_iced_and_routes_terminal_and_cli(cx: &mut TestAppContext) {
    if child("tru150_remote_session_picker_matches_iced_and_routes_terminal_and_cli") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let mut document = review19_document();
    let mut mirror = document["workspaces"][0].clone();
    mirror["name"] = json!("Mirrored");
    mirror["agent_workspace"] = json!("host-workspace");
    mirror["agent_enabled"] = json!(true);
    mirror["location"]["workspace_id"] = json!("host-workspace");
    let home = std::env::var("HOME").unwrap();
    document["workspaces"].as_array_mut().unwrap().extend([
        mirror,
        json!({"name":"Legacy","abbrev":"L","dir":home,"color":"blue","remote_session":{"label":"Placeholder","host_name":"Unconfigured","ssh_target":"user@remote.example","identity_file":"/tmp/placeholder-key","session_name":"placeholder-session","remote_dir":"/srv/root","shell_command":"/bin/sh"},"tabs":[]}),
        json!({"name":"Local","abbrev":"L","dir":home,"color":"blue","location":{"kind":"local","root":home},"tabs":[]}),
    ]);
    review19_write(&fixture, &document);
    std::fs::write(
        fixture.iced.join("settings.json"),
        br#"{"agent_presets":[{"name":"Codex","command":"must-not-run-locally"}]}"#,
    )
    .unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    let remote = Arc::new(Golive19Remote::default());
    shell.update_in(vcx, |shell, _, _| shell.set_remote_client(remote.clone()));
    for (index, name) in ["Placeholder", "Mirrored", "Legacy", "Local"]
        .iter()
        .enumerate()
    {
        let workspace = shell.read_with(vcx, |shell, _| {
            shell
                .workspaces
                .iter()
                .find(|state| state.workspace.name == *name)
                .unwrap()
                .workspace
                .id
        });
        shell.update_in(vcx, |shell, window, cx| {
            shell.select_workspace_id(workspace, window, cx);
        });
        review19_wait_save(&shell, vcx);
        shell.update_in(vcx, |shell, _, cx| {
            assert_eq!(shell.active_workspace(cx), Some(workspace));
            let inputs = shell.picker_inputs(None, cx);
            assert_eq!(inputs.local_workspace, index == 3, "workspace {name}");
            assert!(
                !inputs.acp_chats.is_empty(),
                "exercise ACP locality filtering"
            );
            let mut model = crate::session_picker::PickerModel::new(inputs);
            model.open();
            let labels: Vec<_> = model
                .entries()
                .into_iter()
                .filter_map(|entry| match entry {
                    crate::session_picker::PickerEntry::Row(row) => Some(row.label),
                    _ => None,
                })
                .collect();
            if index == 3 {
                assert_eq!(
                    labels,
                    [
                        "New chat",
                        "New Antigravity chat",
                        "New OpenCode chat",
                        "New Codex chat",
                        "CLI ›",
                        "Terminal"
                    ]
                );
            } else {
                assert_eq!(labels, ["New chat", "CLI ›", "Terminal"]);
            }
            model.activate(if index == 3 { 4 } else { 1 });
            assert!(model.entries().iter().any(|entry| matches!(entry,
                crate::session_picker::PickerEntry::Row(row) if row.label == "Codex"
            )));
        });
        if index >= 2 {
            continue;
        }
        for rows in [
            &["session-picker-row-2"][..],
            &["session-picker-row-1", "session-picker-row-1"][..],
        ] {
            let previous_specs = specs.borrow().len();
            let previous = shell.read_with(vcx, |shell, cx| golive19_attached_terminals(shell.active(cx), cx));
            tru150_pick_session(&shell, vcx, rows);
            let expected = index * 2 + if rows.len() == 1 { 1 } else { 2 };
            wait_until(vcx, |cx| {
                cx.executor().advance_clock(Duration::from_millis(20));
                shell.read_with(cx, |shell, cx| {
                    assert!(
                        shell.owner.read(cx).error.is_none(),
                        "workspace {name}: {:?}",
                        shell.owner.read(cx).error
                    );
                });
                shell.read_with(cx, |shell, cx| golive19_attached_terminals(shell.active(cx), cx) == previous + 1
                    && !shell.owner.read(cx).workspace_save_pending)
            });
            let calls = remote.starts.lock().unwrap();
            assert_eq!(calls.len(), expected);
            let (workspace, launch) = calls.last().unwrap();
            assert_eq!(
                workspace,
                if index == 0 {
                    "placeholder-workspace"
                } else {
                    "host-workspace"
                }
            );
            assert_eq!(launch.cwd, "/srv/root");
            assert_eq!(launch.kind, if rows.len() == 1 { "shell" } else { "codex" });
            assert_eq!(specs.borrow().len(), previous_specs);
            shell.read_with(vcx, |shell, cx| {
                assert!(shell.owner.read(cx).chats.is_empty());
                assert!(
                    shell.owner.read(cx).error.is_none(),
                    "{:?}",
                    shell.owner.read(cx).error
                );
            });
        }
        golive19_stop(&shell, vcx);
    }
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn review19_f1_legacy_close_keeps_unmounted_claude_fields(cx: &mut TestAppContext) {
    if child("review19_f1_legacy_close_keeps_unmounted_claude_fields") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let home = std::env::var("HOME").unwrap();
    let agent = json!({"dir":home,"tab_kind":"agent","agent_config":{"backend":"claude","model":"default"},"chat_session_id":"placeholder-chat"});
    let document = json!({"active_workspace":0,"workspaces":[{"name":"Legacy","abbrev":"L","dir":home,"color":"blue","remote_session":{"label":"Placeholder","host_name":"Unconfigured","ssh_target":"user@remote.example","identity_file":"/tmp/placeholder-key","session_name":"placeholder-session","remote_dir":"/srv/root","shell_command":"/bin/sh"},"tabs":[{"dir":home,"startup_command":"placeholder-attach"},agent]}]});
    review19_write(&fixture, &document);
    let (host, _) = golive19_start(&fixture, cx);
    let _specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(vcx, |shell, window, cx| {
        let state = shell.active(cx);
        assert!(
            state.panes[&crate::session_pane_id(state.sessions[1].id)]
                .read(cx)
                .session
                .is_none()
        );
        let target = state.panes[&crate::session_pane_id(state.sessions[0].id)]
            .read(cx)
            .session
            .clone()
            .unwrap();
        shell.close_target(&target, window, cx);
    });
    review19_wait_save(&shell, vcx);
    // Publishing the first save shifts the legacy index. A subsequent save
    // must still address the same unmounted native Claude DTO.
    shell.update_in(vcx, |shell, _, cx| {
        shell.persist_remote_tabs(shell.active(cx).workspace.id, cx)
    });
    review19_wait_save(&shell, vcx);
    let tabs = golive19_disk_tabs(&fixture);
    assert_eq!(tabs.len(), 1);
    assert_eq!(
        serde_json::to_value(&tabs[0]).unwrap()["agent_config"],
        agent["agent_config"]
    );
    assert_eq!(tabs[0].chat_session_id.as_deref(), Some("placeholder-chat"));
    assert_eq!(tabs[0].tab_kind.as_deref(), Some("agent"));
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn review19_f2_parked_running_keeps_inflight_completion(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    if child("review19_f2_parked_running_keeps_inflight_completion") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    // Hold the PTY transport at connection setup while the fake launch RPC
    // completes. A terminal error would wake the parked workspace.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let token = fixture.iced.join("parked-terminal-token");
    std::fs::write(&token, "fixture-parked-terminal").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let token_ref = format!("file:{}", token.display());
    let mut document = review19_document();
    document["remote_agents"][0]["endpoint"] = json!(endpoint);
    document["remote_agents"][0]["auth"]["token_ref"] = json!(token_ref);
    document["workspaces"][0]["workspace_uid"] = json!("fixture-parked-remote");
    document["workspaces"][0]["tabs"] = json!([{
        "dir":std::env::var("HOME").unwrap(),
        "startup_command":format!("gitterm-v6-agent attach --endpoint '{endpoint}' --token-ref '{token_ref}' --session 'placeholder-existing'"),
        "session_uid":"placeholder-existing"
    }]);
    document["workspaces"].as_array_mut().unwrap().push(json!({"name":"Other","abbrev":"O","dir":std::env::var("HOME").unwrap(),"color":"blue","location":{"kind":"remote_agent","remote_id":"placeholder","workspace_id":"other","root":"/srv/other"},"tabs":[]}));
    review19_write(&fixture, &document);
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    let remote = Arc::new(Golive19Remote::default());
    shell.update_in(vcx, |shell, window, cx| {
        shell.set_remote_client(remote.clone());
        shell.new_terminal(window, cx);
        // Hold completion at the same admission boundary as a park save.
        shell
            .owner
            .update(cx, |owner, _| owner.begin_workspace_save());
    });
    wait_until(vcx, |_| remote.starts.lock().unwrap().len() == 1);
    let store = vcx.update(|_, cx| {
        cx.global::<crate::workspace_config::LiveWorkspaces>()
            .0
            .clone()
    });
    // The base branch still rejects remote parking in its UI writer. Seed
    // the persisted Keep-running state here to isolate launch completion.
    store
        .edit_workspaces(|file| {
            file.workspaces[0] = gitterm_core::park::parked_config(
                file.workspaces[0].clone(),
                gitterm_core::workspace_config::ParkedInfo {
                    note: String::new(),
                    parked_at: "2026-01-01T00:00:00Z".into(),
                },
            );
        })
        .wait()
        .unwrap();
    let workspace = shell.update_in(vcx, |shell, _, cx| {
        let id = shell.active(cx).workspace.id;
        shell
            .workspaces
            .iter_mut()
            .find(|state| state.workspace.id == id)
            .unwrap()
            .parked = Some(crate::park::Parked {
            info: gitterm_core::park::Info::new("", "2026-01-01T00:00:00Z".into()),
            running: true,
            done: false,
        });
        shell
            .owner
            .update(cx, |owner, cx| owner.finish_workspace_save(cx));
        shell.select_bar_workspace(cx);
        id
    });
    review19_wait_save(&shell, vcx);
    shell.read_with(vcx, |shell, cx| {
        assert!(
            shell
                .workspace(workspace)
                .parked
                .as_ref()
                .is_some_and(|p| p.running),
            "park did not apply: {:?}",
            shell.owner.read(cx).error
        );
        assert_ne!(shell.active(cx).workspace.id, workspace);
    });
    wait_until(vcx, |cx| {
        shell.read_with(cx, |shell, cx| golive19_attached_terminals(shell.workspace(workspace), cx) == 2
            && !shell.owner.read(cx).workspace_save_pending)
    });
    let disk: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap())
            .unwrap();
    let saved = disk
        .workspaces
        .iter()
        .find(|w| w.name == "Placeholder")
        .unwrap();
    assert!(!saved.active);
    let tabs = &saved.tabs;
    assert_eq!(tabs.len(), 2);
    assert!(
        tabs[1]
            .startup_command
            .as_ref()
            .unwrap()
            .contains("--session 'placeholder-session'")
    );
    shell.update_in(vcx, |shell, window, cx| {
        assert!(shell.workspace(workspace).parked.as_ref().unwrap().running);
        assert_ne!(
            shell.active(cx).workspace.id,
            workspace,
            "completion must not steal focus"
        );
        let state = shell.workspace(workspace);
        let pane = &state.panes[&crate::session_pane_id(state.sessions.last().unwrap().id)];
        assert!(
            state
                .dock
                .read(cx)
                .panel(gpui_component::dock::PanelId::from(pane.entity_id()))
                .is_some()
        );
        let uid = shell.workspace(workspace).runtime_uid;
        shell.apply_park(
            gitterm_core::park::Effect::Return {
                uid,
                woke: None,
                activate: true,
            },
            window,
            cx,
        );
        shell.restore_live_workspace_sessions(workspace, window, cx);
    });
    assert_eq!(
        remote.starts.lock().unwrap().len(),
        1,
        "resume never starts a second agent"
    );
    assert!(specs.borrow().is_empty(), "resume must only attach to existing agent terminals");
    golive19_stop(&shell, vcx);
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn review19_f3_ambiguous_workspace_rejected_before_rpc(cx: &mut TestAppContext) {
    if child("review19_f3_ambiguous_workspace_rejected_before_rpc") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    review19_write(&fixture, &review19_document());
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    let store = vcx.update(|_, cx| {
        cx.global::<crate::workspace_config::LiveWorkspaces>()
            .0
            .clone()
    });
    store
        .edit_workspaces(|file| file.workspaces.push(file.workspaces[0].clone()))
        .wait()
        .unwrap();
    let bytes = std::fs::read(fixture.iced.join("workspaces.json")).unwrap();
    let remote = Arc::new(Golive19Remote::default());
    shell.update_in(vcx, |shell, window, cx| {
        shell.set_remote_client(remote.clone());
        shell.new_terminal(window, cx);
    });
    wait_until(vcx, |cx| {
        shell.read_with(cx, |s, cx| s.owner.read(cx).error.is_some())
    });
    assert!(remote.starts.lock().unwrap().is_empty());
    assert!(specs.borrow().is_empty());
    assert_eq!(
        std::fs::read(fixture.iced.join("workspaces.json")).unwrap(),
        bytes
    );
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn review19_f4_legacy_plain_tab_is_local(cx: &mut TestAppContext) {
    if child("review19_f4_legacy_plain_tab_is_local") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    review19_write(
        &fixture,
        &json!({"active_workspace":0,"workspaces":[{"name":"Legacy","abbrev":"L","dir":std::env::var("HOME").unwrap(),"color":"blue","remote_session":{"label":"Placeholder","host_name":"Unconfigured","ssh_target":"user@remote.example","identity_file":"/tmp/placeholder-key","session_name":"placeholder-session","remote_dir":"/srv/root","shell_command":"/bin/sh"},"tabs":[]}]}),
    );
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(vcx, |shell, window, cx| shell.new_terminal(window, cx));
    review19_wait_save(&shell, vcx);
    shell.read_with(vcx, |shell, cx| {
        assert_eq!(shell.active(cx).sessions.len(), 1);
        let pane = shell.active(cx).panes[&crate::session_pane_id(shell.active(cx).sessions[0].id)]
            .read(cx);
        assert!(pane.startup_command.is_none());
        assert!(pane.session.is_some());
    });
    assert_eq!(specs.borrow().len(), 1);
    assert!(
        !specs.borrow()[0].env.contains_key("GITTERM_STARTUP_CMD"),
        "plain tab does not open an SSH bridge"
    );
    assert!(golive19_disk_tabs(&fixture)[0].startup_command.is_none());
    golive19_stop(&shell, vcx);
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn review19_f5_legacy_agent_host_infers_launch_source(cx: &mut TestAppContext) {
    if child("review19_f5_legacy_agent_host_infers_launch_source") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let mut document = review19_document();
    document["workspaces"][0]
        .as_object_mut()
        .unwrap()
        .remove("location");
    document["workspaces"][0]["remote_session"] = json!({"label":"Placeholder","host_name":"placeholder","ssh_target":"user@remote.example","identity_file":"/tmp/placeholder-key","session_name":"legacy-workspace","remote_dir":"/srv/legacy","shell_command":"/bin/sh"});
    let mut by_name = document["workspaces"][0].clone();
    by_name["name"] = json!("By name");
    by_name["remote_session"]["host_name"] = json!("pLaCeHoLdEr MaC");
    by_name["remote_session"]["session_name"] = json!("legacy-by-name");
    document["workspaces"].as_array_mut().unwrap().push(by_name);
    review19_write(&fixture, &document);
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    let remote = Arc::new(Golive19Remote::default());
    for (index, workspace_id) in ["legacy-workspace", "legacy-by-name"].iter().enumerate() {
        shell.update_in(vcx, |shell, window, cx| {
            shell.set_remote_client(remote.clone());
            shell.select_workspace_id(crate::WorkspaceId::fixture(index as u64 + 1), window, cx);
            assert!(shell.launch_remote_agent_terminal(None, window, cx));
        });
        wait_until(vcx, |cx| {
            cx.executor().advance_clock(Duration::from_millis(20));
            shell.read_with(cx, |shell, cx| golive19_attached_terminals(shell.active(cx), cx) == 1
                && !shell.owner.read(cx).workspace_save_pending)
        });
        let calls = remote.starts.lock().unwrap();
        assert_eq!(calls[index].0, *workspace_id);
        assert_eq!(calls[index].1.cwd, "/srv/legacy");
    }
    assert!(specs.borrow().is_empty());
    let disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap())
            .unwrap();
    assert!(
        disk["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w.get("location").is_none())
    );
    for id in [crate::WorkspaceId::fixture(1), crate::WorkspaceId::fixture(2)] {
        shell.update_in(vcx, |shell, window, cx| {
            shell.select_workspace_id(id, window, cx)
        });
        golive19_stop(&shell, vcx);
    }
    host.update(vcx, |host, cx| host.quit(cx));
}


// The Find outcome runs against a fake agent and an inert PTY. Remote paths
// deliberately do not exist locally; ownership must be entirely lexical.
fn remote_resume_case(case: &str, cx: &mut TestAppContext) {
    use crate::find_sidebar::{FindOutcome, ResumeMode};
    use gitterm_core::chats::{ChatBackend, ChatEntryResume, ChatRef};
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let remote = json!({"id":"remote-mac","name":"remote-mac","endpoint":"http://remote.example:7777","auth":{"type":"token","token_ref":"env:PLACEHOLDER_TOKEN"},"session_commands":{"codex":"/opt/placeholder/bin/codex --model placeholder","claude":"/opt/placeholder/bin/claude --model placeholder"}});
    let local = json!({"name":"Local","abbrev":"LO","dir":git.repo,"color":"blue","tabs":[]});
    let owner = json!({"name":"project","abbrev":"PR","dir":"/srv/project","color":"green","active":!matches!(case, "reopen" | "same-machines"),"location":{"kind":"remote_agent","remote_id":"remote-mac","workspace_id":"00000000-0000-0000-0000-000000000002","root":"/srv/project"},"tabs":[],"env_overrides":{"PLACEHOLDER":"retained"},"chats":["placeholder-owner"]});
    let mut workspaces = vec![local];
    let mut remotes = vec![remote.clone()];
    if case == "same-machines" {
        let mut a = owner.clone();
        a["active"] = json!(true);
        a["location"]["remote_id"] = json!("remote-a");
        workspaces.push(a);
        let mut b = owner.clone();
        b["location"]["remote_id"] = json!("remote-b");
        workspaces.push(b);
        remotes = ["remote-a", "remote-b"].into_iter().map(|id| { let mut r = remote.clone(); r["id"] = json!(id); r }).collect();
    } else if case != "create" { workspaces.push(owner); }
    // An active broad root must not beat a deeper owner, even when selected.
    if case == "reuse" {
        workspaces.push(json!({"name":"Broad","abbrev":"BR","dir":"/srv","color":"peach","location":{"kind":"remote_agent","remote_id":"remote-mac","workspace_id":"placeholder-broad","root":"/srv"},"tabs":[]}));
    }
    std::fs::write(fixture.iced.join("workspaces.json"), serde_json::to_vec(&json!({"active_workspace":0,"remote_agents":remotes,"workspaces":workspaces})).unwrap()).unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    // The initial local workspace opens its own inert terminal.
    specs.borrow_mut().clear();
    let client = Arc::new(Golive19Remote::default());
    if matches!(case, "running" | "running-failure-known") { *client.running.lock().unwrap() = Some("placeholder-running".into()); }
    let backend = if matches!(case, "chat" | "claude-session" | "running" | "errors" | "running-failure-known" | "running-failure-unknown") { ChatBackend::Claude } else { ChatBackend::Pi };
    let machine = if case == "same-machines" { "remote-b" } else { "remote-mac" };
    let mut id = ChatRef::new(Some(machine), "00000000-0000-0000-0000-000000000001");
    let mut entry = sidebar_entry(&id.id, Path::new("/srv/worktrees/placeholder/nested"), backend);
    entry.repo_root = Some("/srv/project".into());
    entry.dead_cwd = false;
    let expected = entry.resume_command_with(match backend {
        ChatBackend::Codex => "/opt/placeholder/bin/codex --model placeholder",
        ChatBackend::Claude => "/opt/placeholder/bin/claude --model placeholder",
        ChatBackend::Pi => "pi",
    }).unwrap();
    if case == "injected" {
        id.id = "session; printf injected".into();
        entry.id = id.id.clone();
    }
    shell.update_in(vcx, |shell, window, cx| {
        shell.set_remote_client(client.clone());
        if case == "running-failure-known" {
            let remote = shell.configured_remotes().iter().find(|r| r.id == machine).unwrap();
            assert_eq!(shell.remote.running_chats.lookup(client.as_ref(), remote, &id.id).unwrap(), Some("placeholder-running".into()));
        }
        if matches!(case, "running-failure-known" | "running-failure-unknown") {
            *client.running_error.lock().unwrap() = Some("placeholder transient failure".into());
        }
        shell.remote.connections.insert("remote-mac".into(), crate::remote_shell::Connection::Connected { capabilities: vec!["claude_chat".into()] });
        if case == "errors" {
            let mut dead = entry.clone();
            dead.dead_cwd = true;
            let expected = format!("not resuming {}: recorded cwd {} is gone on remote-mac", id.id, dead.cwd.display());
            for mode in [ResumeMode::Session, ResumeMode::RecreateDirectory] {
                assert_eq!(shell.resume_indexed_chat(&id, Some(dead.clone()), mode, None, window, cx).unwrap_err().to_string(), expected);
            }
            shell.remote.connections.remove("remote-mac");
            let error = shell.resume_indexed_chat(&id, Some(entry.clone()), ResumeMode::Chat, None, window, cx).unwrap_err().to_string();
            assert!(error.contains("only a Claude chat whose directory exists, on this Mac or on an agent that runs Claude chats"), "{error}");
            let missing = ChatRef::new(Some("remote-missing"), &id.id);
            assert_eq!(shell.resume_indexed_chat(&missing, Some(entry.clone()), ResumeMode::Session, None, window, cx).unwrap_err().to_string(), format!("no config for remote remote-missing; cannot resume {}", id.id));
            return;
        }
        if case == "reuse" { shell.select_workspace_id(crate::WorkspaceId::fixture(3), window, cx); }
        if matches!(case, "open" | "injected") {
            use gitterm_core::find::state::{Intent, Effect};
            let mut state = shell.find_state.borrow_mut();
            let effects = state.reduce(Intent::LoadIndex { machine: id.remote_id.clone(), force: true, now: Instant::now() });
            let stamp = effects.into_iter().find_map(|e| if let Effect::LoadIndex(stamp) = e { Some(stamp) } else { None }).unwrap();
            state.reduce(Intent::IndexFinished { stamp, result: Ok(vec![entry.clone()]), now: Instant::now() });
            drop(state);
            let owner = shell.find_owner(cx);
            let outcome = if case == "injected" { FindOutcome::Resume { id: id.clone(), mode: ResumeMode::Session } } else { FindOutcome::Open { id: id.clone() } };
            shell.find_outcome(&owner, &outcome, window, cx);
        } else {
            shell.resume_indexed_chat(&id, Some(entry.clone()), if case == "chat" { ResumeMode::Chat } else { ResumeMode::Session }, None, window, cx).unwrap();
        }
        if case != "injected" { assert!(shell.owner.read(cx).error.is_none(), "{:?}", shell.owner.read(cx).error); }
    });
    if matches!(case, "injected" | "running-failure-unknown") {
        wait_until(vcx, |cx| shell.read_with(cx, |s, cx| s.owner.read(cx).error.is_some()));
        shell.read_with(vcx, |s, cx| {
            let error = s.owner.read(cx).error.as_deref().unwrap();
            assert!(error.contains(if case == "injected" { "Invalid conversation ID" } else { "placeholder transient failure" }), "{error}");
        });
        assert!(client.starts.lock().unwrap().is_empty());
        assert!(specs.borrow().is_empty());
        host.update(vcx, |host, cx| host.quit(cx));
        return;
    }
    if case == "errors" {
        assert!(client.starts.lock().unwrap().is_empty());
        assert!(specs.borrow().is_empty());
        host.update(vcx, |host, cx| host.quit(cx));
        return;
    }
    let native = matches!(case, "chat" | "running" | "running-failure-known");
    wait_until(vcx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        shell.read_with(cx, |s, cx| assert!(s.owner.read(cx).error.is_none(), "{:?}", s.owner.read(cx).error));
        (if native { !client.histories.lock().unwrap().is_empty() } else { shell.read_with(cx, |shell, cx| golive19_attached_terminals(shell.active(cx), cx) >= 1) })
            && !shell.read_with(cx, |s, cx| s.owner.read(cx).workspace_save_pending)
    });
    shell.update_in(vcx, |shell, window, cx| {
        assert!(shell.owner.read(cx).error.is_none(), "{:?}", shell.owner.read(cx).error);
        let workspace = shell.active(cx).workspace.id;
        let saved = shell.owner.read(cx).iced_workspace(workspace).unwrap();
        assert_eq!(saved.name, "project");
        assert_eq!(saved.dir, "/srv/project");
        assert_eq!(shell.workspaces.iter().filter(|s| s.workspace.name == "project").count(), if case == "same-machines" { 2 } else { 1 });
        assert!(matches!(&saved.location, Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { remote_id, .. }) if remote_id == machine));
        if case == "reopen" { assert_eq!(saved.env_overrides["PLACEHOLDER"], "retained"); assert_eq!(saved.chats, ["placeholder-owner"]); }
        let count = shell.active(cx).sessions.len();
        let session = shell.active(cx).active_session.unwrap();
        let pane = shell.active(cx).panes[&crate::session_pane_id(session)].read(cx);
        if native {
            let crate::pane::PaneContent::PreviewChat(chat) = &pane.content else { panic!("remote native Claude chat expected"); };
            assert!(chat.read(cx).is_remote());
            assert!(chat.read(cx).matches_chat(&id.id));
            assert_eq!(chat.read(cx).cwd(), entry.cwd);
        } else {
            assert_eq!(pane.chat_session_id.as_deref(), Some(id.id.as_str()));
        }
        // Registry focus takes precedence over the requested mode or index.
        shell.resume_indexed_chat(&id, None, ResumeMode::Chat, None, window, cx).unwrap();
        assert_eq!(shell.active(cx).sessions.len(), count);
        assert_eq!(shell.active(cx).active_session, Some(session));
    });
    let calls = client.starts.lock().unwrap();
    if native {
        assert!(calls.is_empty(), "native/running Claude must not start an agentd CLI");
        assert!(specs.borrow().is_empty());
    } else {
        assert_eq!(calls.len(), 1);
        assert_eq!(*client.start_remotes.lock().unwrap(), [machine]);
        assert_eq!(calls[0].0, if case == "create" { "/srv/project" } else { "00000000-0000-0000-0000-000000000002" });
        assert_eq!(calls[0].1.command, ["/bin/sh", "-lc", expected.as_str()]);
        assert_eq!(calls[0].1.cwd, entry.cwd.to_string_lossy());
        assert_eq!(calls[0].1.kind, backend.label());
        assert!(calls[0].1.env.is_empty());
        assert_eq!((calls[0].1.cols, calls[0].1.rows), (120, 32));
        let disk: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap()).unwrap();
        let owner = disk.workspaces.iter().find(|w| w.name == "project" && matches!(&w.location, Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { remote_id, .. }) if remote_id == machine)).unwrap();
        assert!(owner.tabs.iter().any(|t| t.chat_session_id.as_deref() == Some(&id.id)));
    }
    drop(calls);
    golive19_stop(&shell, vcx);
    host.update(vcx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn remote_resume_pi_session_creates_owning_workspace(cx: &mut TestAppContext) {
    if child("remote_resume_pi_session_creates_owning_workspace") { return; }
    remote_resume_case("create", cx);
}
#[gpui::test]
fn remote_resume_pi_session_reuses_deepest_open_workspace(cx: &mut TestAppContext) {
    if child("remote_resume_pi_session_reuses_deepest_open_workspace") { return; }
    remote_resume_case("reuse", cx);
}
#[gpui::test]
fn remote_resume_pi_session_reopens_closed_workspace(cx: &mut TestAppContext) {
    if child("remote_resume_pi_session_reopens_closed_workspace") { return; }
    remote_resume_case("reopen", cx);
}
#[gpui::test]
fn remote_resume_claude_chat_keeps_native_route(cx: &mut TestAppContext) {
    if child("remote_resume_claude_chat_keeps_native_route") { return; }
    remote_resume_case("chat", cx);
}
#[gpui::test]
fn remote_resume_claude_session_uses_agentd(cx: &mut TestAppContext) {
    if child("remote_resume_claude_session_uses_agentd") { return; }
    remote_resume_case("claude-session", cx);
}
#[gpui::test]
fn remote_resume_running_claude_joins_native_chat(cx: &mut TestAppContext) {
    if child("remote_resume_running_claude_joins_native_chat") { return; }
    remote_resume_case("running", cx);
}
#[gpui::test]
fn remote_resume_pi_session_uses_kind_fallback(cx: &mut TestAppContext) {
    if child("remote_resume_pi_session_uses_kind_fallback") { return; }
    remote_resume_case("pi", cx);
}
#[gpui::test]
fn find_remote_resume_codex_open_uses_session(cx: &mut TestAppContext) {
    if child("find_remote_resume_codex_open_uses_session") { return; }
    remote_resume_case("open", cx);
}

#[gpui::test]
fn remote_resume_errors_match_iced_without_starting_processes(cx: &mut TestAppContext) {
    if child("remote_resume_errors_match_iced_without_starting_processes") { return; }
    remote_resume_case("errors", cx);
}

#[gpui::test]
fn remote_resume_f1_injected_id_is_visible_error_and_never_starts(cx: &mut TestAppContext) {
    if child("remote_resume_f1_injected_id_is_visible_error_and_never_starts") { return; }
    remote_resume_case("injected", cx);
}
#[gpui::test]
fn remote_resume_f2_same_name_and_dir_reopens_machine_b_once(cx: &mut TestAppContext) {
    if child("remote_resume_f2_same_name_and_dir_reopens_machine_b_once") { return; }
    remote_resume_case("same-machines", cx);
}
#[gpui::test]
fn remote_resume_f3_failed_lookup_joins_previously_observed_chat(cx: &mut TestAppContext) {
    if child("remote_resume_f3_failed_lookup_joins_previously_observed_chat") { return; }
    remote_resume_case("running-failure-known", cx);
}
#[gpui::test]
fn remote_resume_f3_failed_lookup_without_observation_never_starts(cx: &mut TestAppContext) {
    if child("remote_resume_f3_failed_lookup_without_observation_never_starts") { return; }
    remote_resume_case("running-failure-unknown", cx);
}

#[test]
fn remote_resume_f3_running_observations_are_machine_scoped_and_replaced_on_success() {
    let observed = crate::remote_client::RunningChats::default();
    let client = Golive19Remote::default();
    let a: gitterm_core::remote::config::RemoteAgentConfig = serde_json::from_value(json!({
        "id":"remote-a", "name":"Placeholder", "endpoint":"http://remote.example:7777",
        "auth":{"type":"token","token_ref":"env:PLACEHOLDER_TOKEN"}
    })).unwrap();
    let mut b = a.clone();
    b.id = "remote-b".into();
    let id = "00000000-0000-0000-0000-000000000001";
    *client.running.lock().unwrap() = Some("placeholder-running".into());
    assert_eq!(observed.lookup(&client, &a, id).unwrap(), Some("placeholder-running".into()));
    *client.running_error.lock().unwrap() = Some("placeholder transient failure".into());
    assert_eq!(observed.lookup(&client, &a, id).unwrap(), Some("placeholder-running".into()));
    assert!(observed.lookup(&client, &b, id).is_err());
    *client.running_error.lock().unwrap() = None;
    *client.running.lock().unwrap() = None;
    assert_eq!(observed.lookup(&client, &a, id).unwrap(), None);
    *client.running_error.lock().unwrap() = Some("placeholder transient failure".into());
    assert_eq!(observed.lookup(&client, &a, id).unwrap(), None);
}

#[gpui::test]
fn tru274_review_f4_quit_persists_projected_legacy_remote_tab(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_review_f4_quit_persists_projected_legacy_remote_tab") { return; }
    cx.background_executor.allow_parking();
    let (fixture, _) = fixture();
    let mut document = review19_document();
    document["workspaces"][0]["tabs"] = json!([{"dir":"/srv/root/sub","tab_kind":"terminal","agent_config":{"backend":"claude","model":"default"},"worker_shutdown_refused":true,"startup_command":"placeholder-attach","chat_session_id":"placeholder-remote-terminal"}]);
    review19_write(&fixture, &document);
    let (host, _) = golive19_start(&fixture, cx);
    let _specs = golive19_capture(&host, cx);
    let (shell, vcx) = golive19_shell(&fixture, &host, cx);
    let projected = shell.read_with(vcx, |shell, cx| shell.live_workspace_tabs(shell.active(cx).runtime_uid, cx));
    assert!(projected[0].session_uid.is_some());
    let save = shell.read_with(vcx, |shell, cx| shell.save_remote_tabs_on_quit(cx));
    let (sent, received) = std::sync::mpsc::channel();
    vcx.background_executor.spawn(async move { save.await; sent.send(()).unwrap(); }).detach();
    wait_until(vcx, |_| received.try_recv().is_ok());
    assert_eq!(serde_json::to_value(golive19_disk_tabs(&fixture)).unwrap(), serde_json::to_value(&projected).unwrap());
    golive19_stop(&shell, vcx);
    host.update(vcx, |host, cx| host.quit(cx));
}
