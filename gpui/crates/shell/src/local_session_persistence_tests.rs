// Included in live_writes: the child harness supplies synthetic HOME and V6 roots.
fn tru274_document(
    fixture: &Fixture,
    repo: &Path,
) -> gitterm_core::workspace_config::WorkspacesFile {
    let workspace = |name: &str, active: bool| {
        json!({
            "name":name,"workspace_uid":format!("fixture-{name}"),"abbrev":"FX","dir":repo,"color":"blue","active":active,
            "future_workspace":{"keep":true},"active_tab":0,"guidelines_off":true,
            "tabs":[{"dir":repo,"repo_dir":repo,"session_uid":format!("{name}-first"),"future_tab":7},
                    {"dir":repo,"repo_dir":repo,"session_uid":format!("{name}-second")}],
            "bottom_terminals":[{"dir":repo}]
        })
    };
    let mut file: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_value(json!({"future_root":42,"active_workspace":0,
        "workspaces":[workspace("First", true), workspace("Closed", false), workspace("Second", true)]})).unwrap();
    file.normalize_repos();
    std::fs::write(
        fixture.iced.join("workspaces.json"),
        serde_json::to_vec_pretty(&file).unwrap(),
    )
    .unwrap();
    file
}

fn tru274_wait(shell: &Entity<crate::Shell>, cx: &mut TestAppContext) {
    let desktop = cx.read(|cx| {
        cx.global::<crate::workspace_config::LiveWorkspaces>()
            .0
            .clone()
    });
    desktop.drain().wait().unwrap();
    wait_until(cx, |cx| {
        !shell.read_with(cx, |s, cx| s.owner.read(cx).workspace_save_pending)
    });
    shell.read_with(cx, |s, cx| {
        assert!(
            s.owner.read(cx).error.is_none(),
            "{:?}",
            s.owner.read(cx).error
        )
    });
}

fn tru274_assert_iced_bytes(
    fixture: &Fixture,
    expected: &gitterm_core::workspace_config::WorkspacesFile,
) {
    // The shared records use Iced's field order and omission rules, checked
    // against its actual wrapper in settings_facade. No real path is consulted.
    assert_eq!(
        std::fs::read(fixture.iced.join("workspaces.json")).unwrap(),
        serde_json::to_vec_pretty(expected).unwrap()
    );
}

fn tru274_isolate_processes() {
    // These tests never resolve a locally installed harness or host shell rc.
    unsafe {
        std::env::set_var("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        std::env::set_var("SHELL", "/bin/sh");
    }
}

fn tru274_new_bottom_uid(
    shell: &Entity<crate::Shell>,
    cx: &gpui::VisualTestContext,
) -> String {
    shell.read_with(cx, |shell, cx| {
        let state = shell.active(cx);
        let id = state.sessions.last().unwrap().id;
        state.panes[&crate::session_pane_id(id)]
            .read(cx)
            .session
            .as_ref()
            .unwrap()
            .session_uid
            .clone()
    })
}

#[gpui::test]
fn tru274_live_new_local_shell_cli_and_bottom_match_iced(cx: &mut TestAppContext) {
    if child("tru274_live_new_local_shell_cli_and_bottom_match_iced") {
        return;
    }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut expected = tru274_document(&fixture, &git.repo);
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(cx, |shell, window, cx| shell.new_terminal(window, cx));
    tru274_wait(&shell, cx);
    let (new_id, uid) = shell.read_with(cx, |s, cx| {
        let id = s.active(cx).active_session.unwrap();
        let pane = s.active(cx).panes[&crate::session_pane_id(id)].read(cx);
        (id, pane.session.as_ref().unwrap().session_uid.clone())
    });
    // Iced launch_session_tab -> add_tab_with_command -> workspace_config.
    expected.workspaces[0].tabs.push(
        serde_json::from_value(json!({
            "dir":git.repo,"repo_dir":git.repo,"session_uid":uid
        }))
        .unwrap(),
    );
    expected.workspaces[0].active_tab = Some(2);
    tru274_assert_iced_bytes(&fixture, &expected);

    shell.update_in(cx, |shell, window, cx| {
        shell.new_terminal_in(crate::DockPlacement::Bottom, window, cx)
    });
    tru274_wait(&shell, cx);
    expected.workspaces[0].bottom_terminals.push(
        gitterm_core::workspace_config::BottomTerminalConfig {
            extra: serde_json::Map::from_iter([("session_uid".into(), json!(tru274_new_bottom_uid(&shell, cx)))]),
            dir: git.repo.to_string_lossy().into_owned(),
        },
    );
    assert_eq!(
        shell.read_with(cx, |s, cx| s.active(cx).active_session),
        Some(new_id)
    );
    tru274_assert_iced_bytes(&fixture, &expected);
    let settings: gitterm_core::settings::DesktopSettings =
        serde_json::from_slice(&std::fs::read(fixture.iced.join("settings.json")).unwrap())
            .unwrap();
    assert!(settings.console_expanded);

    let before_cli = specs.borrow().len();
    shell.update_in(cx, |s, window, cx| {
        s.agent_presets = vec![gitterm_core::settings::AgentPreset {
            name: "Placeholder CLI".into(),
            command: "placeholder-cli --example".into(),
            resume_command: Some("placeholder-cli --resume".into()),
            icon: "terminal".into(),
            color: gitterm_core::settings::WorkspaceColor::Blue,
        }];
        s.launch_agent_preset(0, window, cx);
    });
    tru274_wait(&shell, cx);
    let uid = shell.read_with(cx, |s, cx| {
        let id = s.active(cx).active_session.unwrap();
        s.active(cx).panes[&crate::session_pane_id(id)]
            .read(cx)
            .session
            .as_ref()
            .unwrap()
            .session_uid
            .clone()
    });
    assert_eq!(
        specs.borrow().len(),
        before_cli + 1,
        "the CLI adopts exactly one host terminal"
    );
    expected.workspaces[0].tabs.push(serde_json::from_value(json!({
        "dir":git.repo,"repo_dir":git.repo,"session_uid":uid,"startup_command":"placeholder-cli --example"
    })).unwrap());
    expected.workspaces[0].active_tab = Some(3);
    tru274_assert_iced_bytes(&fixture, &expected);
    shell.read_with(cx, |s, cx| assert_eq!(s.active(cx).sessions.len(), 6));
    golive19_stop(&shell, cx);
    let (restored, cx) = golive19_shell(&fixture, &host, cx);
    restored.read_with(cx, |s, cx| {
        assert_eq!(
            s.active(cx).sessions.len(),
            6,
            "layout copies must not duplicate shared tabs"
        );
        let id = s.active(cx).active_session.unwrap();
        assert_eq!(
            s.active(cx).panes[&crate::session_pane_id(id)]
                .read(cx)
                .startup_command
                .as_deref(),
            Some("placeholder-cli --example")
        );
    });
    tru274_assert_iced_bytes(&fixture, &expected);
    golive19_stop(&restored, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_live_selection_matches_iced_and_restart_restores(cx: &mut TestAppContext) {
    if child("tru274_live_selection_matches_iced_and_restart_restores") {
        return;
    }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut expected = tru274_document(&fixture, &git.repo);
    let (host, _) = golive19_start(&fixture, cx);
    golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(cx, |s, window, cx| {
        s.select_workspace_id(crate::WorkspaceId::fixture(2), window, cx)
    });
    tru274_wait(&shell, cx);
    expected.active_workspace = 1; // Iced selection Persist: open ordinal.
    tru274_assert_iced_bytes(&fixture, &expected);
    shell.update_in(cx, |s, window, cx| {
        let id = s.active(cx).sessions[1].id;
        s.select_session_id(id, window, cx);
        s.select_workspace_id(crate::WorkspaceId::fixture(1), window, cx);
        s.select_workspace_id(crate::WorkspaceId::fixture(2), window, cx);
        let first = s.active(cx).sessions[0].id;
        s.select_session_id(first, window, cx);
        s.select_session_id(id, window, cx);
    });
    tru274_wait(&shell, cx);
    expected.workspaces[2].active_tab = Some(1);
    tru274_assert_iced_bytes(&fixture, &expected);
    golive19_stop(&shell, cx);
    // Rebuild through the startup loader and a fresh owner/dock. Its only
    // selection input is V6; GPUI layout files contain no workspace selection.
    let (restored, cx) = golive19_shell(&fixture, &host, cx);
    restored.read_with(cx, |s, cx| {
        assert_eq!(s.active_workspace(cx), Some(crate::WorkspaceId::fixture(2)));
        let state = s.active(cx);
        assert_eq!(state.active_session, Some(state.sessions[1].id));
        assert!(crate::pane_id_visible(
            state,
            &crate::session_pane_id(state.sessions[1].id),
            cx
        ));
        assert_eq!(state.sessions.len(), 3);
    });
    tru274_assert_iced_bytes(&fixture, &expected);
    golive19_stop(&restored, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_preview_local_tabs_and_selection_never_write_v6(cx: &mut TestAppContext) {
    if child("tru274_preview_local_tabs_and_selection_never_write_v6") {
        return;
    }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let expected = tru274_document(&fixture, &git.repo);
    cx.update(gpui_component::init);
    let mut store = crate::preview::tests::guarded_store(fixture.roots.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, &fixture.iced);
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        crate::Shell::with_owner(
            std::rc::Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            fixture.roots.root(),
            true,
            window,
            cx,
        )
        .unwrap()
    });
    shell.update_in(cx, |s, window, cx| {
        s.select_workspace_id(crate::WorkspaceId::fixture(2), window, cx);
        let id = s.active(cx).sessions[1].id;
        s.select_session_id(id, window, cx);
        s.new_terminal(window, cx);
        s.new_terminal_in(crate::DockPlacement::Bottom, window, cx);
        s.launch_agent_preset(0, window, cx);
    });
    cx.run_until_parked();
    tru274_assert_iced_bytes(&fixture, &expected);
    assert!(!fixture.iced.join("settings.json").exists());
    golive19_stop(&shell, cx);
}

#[gpui::test]
fn tru274_live_empty_inventory_keeps_iced_default_shell(cx: &mut TestAppContext) {
    if child("tru274_live_empty_inventory_keeps_iced_default_shell") {
        return;
    }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut expected = tru274_document(&fixture, &git.repo);
    expected.workspaces.truncate(1);
    expected.workspaces[0].tabs.clear();
    expected.workspaces[0].bottom_terminals.clear();
    std::fs::write(
        fixture.iced.join("workspaces.json"),
        serde_json::to_vec_pretty(&expected).unwrap(),
    )
    .unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    let uid = shell.read_with(cx, |s, cx| {
        let state = s.active(cx);
        state.panes[&crate::session_pane_id(state.sessions[0].id)]
            .read(cx)
            .session
            .as_ref()
            .unwrap()
            .session_uid
            .clone()
    });
    // Restore itself is read-only, even when it creates Iced's default shell.
    tru274_assert_iced_bytes(&fixture, &expected);
    shell.update_in(cx, |s, window, cx| {
        s.new_terminal_in(crate::DockPlacement::Bottom, window, cx)
    });
    tru274_wait(&shell, cx);
    expected.workspaces[0].tabs.push(
        serde_json::from_value(json!({"dir":git.repo,"repo_dir":git.repo,"session_uid":uid}))
            .unwrap(),
    );
    expected.workspaces[0].bottom_terminals.push(
        gitterm_core::workspace_config::BottomTerminalConfig {
            extra: serde_json::Map::from_iter([("session_uid".into(), json!(tru274_new_bottom_uid(&shell, cx)))]),
            dir: git.repo.to_string_lossy().into_owned(),
        },
    );
    tru274_assert_iced_bytes(&fixture, &expected);
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_f1_open_unmounted_worktree_reuses_persisted_identity(cx: &mut TestAppContext) {
    if child("tru274_f1_open_unmounted_worktree_reuses_persisted_identity") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut iced = tru274_document(&fixture, &git.repo);
    super::git(&git.repo, &["worktree", "add", "-q", "-b", "placeholder-worktree", git.worktree.to_str().unwrap()]);
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    let before = specs.borrow().len();
    let sub = git.repo.join("placeholder-subdir");
    std::fs::create_dir(&sub).unwrap();
    iced.workspaces[0].tabs[0].dir = sub.to_string_lossy().into_owned();
    shell.update_in(cx, |s, window, cx| {
        let workspace = s.active(cx).workspace.id;
        let id = s.active(cx).active_session.unwrap();
        let pane = s.active(cx).panes[&crate::session_pane_id(id)].clone();
        pane.update(cx, |pane, cx| {
            pane.terminal_cwd = Some(sub.clone());
            pane.terminal_saved_dir = None;
            pane.git = Some(cx.new(|cx| crate::pane::git_view::GitView::new(workspace, s.data.clone(), cx)));
        });
        s.live_worktree_action(workspace, &crate::pane::git_view::GitAction::OpenWorktree(git.worktree.clone()), window, cx);
    });
    wait_until(cx, |cx| shell.read_with(cx, |s, cx| {
        s.active(cx).active_session.and_then(|id| s.active(cx).panes.get(&crate::session_pane_id(id)))
            .and_then(|pane| pane.read(cx).task_folder(cx)).as_deref() == Some(git.worktree.as_path())
    }));
    tru274_wait(&shell, cx);
    let uid = shell.read_with(cx, |s, cx| {
        let id = s.active(cx).active_session.unwrap();
        s.active(cx).panes[&crate::session_pane_id(id)].read(cx).session.as_ref().unwrap().session_uid.clone()
    });
    // Iced WorktreeOpen -> add_tab_with_command -> workspace_config: one tab.
    iced.workspaces[0].tabs.push(serde_json::from_value(json!({"dir":git.worktree,"repo_dir":git.worktree,"session_uid":uid})).unwrap());
    iced.workspaces[0].active_tab = Some(2);
    tru274_assert_iced_bytes(&fixture, &iced);
    assert_eq!(specs.borrow().len(), before + 1);
    golive19_stop(&shell, cx);
    let (restored, cx) = golive19_shell(&fixture, &host, cx);
    restored.read_with(cx, |s, cx| assert_eq!(s.active(cx).sessions.len(), 4));
    tru274_assert_iced_bytes(&fixture, &iced);
    golive19_stop(&restored, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_f2_close_bottom_removes_descriptor_and_does_not_restore(cx: &mut TestAppContext) {
    if child("tru274_f2_close_bottom_removes_descriptor_and_does_not_restore") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut iced = tru274_document(&fixture, &git.repo);
    iced.workspaces[0].bottom_terminals[0].extra.insert("future_bottom".into(), json!("original"));
    std::fs::write(fixture.iced.join("workspaces.json"), serde_json::to_vec_pretty(&iced).unwrap()).unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(cx, |s, window, cx| s.new_terminal_in(crate::DockPlacement::Bottom, window, cx));
    tru274_wait(&shell, cx);
    // Close the just-added shell, then the original restored shell. Iced
    // BottomTerminalClose removes the descriptor at exactly that ordinal.
    for _ in 0..2 {
        shell.update_in(cx, |s, window, cx| {
            let state = s.active(cx);
            let terminal = state.store.terminals.as_ref().unwrap().iter().rev().find(|t| t.bottom).unwrap();
            let target = state.panes[&crate::session_pane_id(state.store.session_names[&terminal.id])].read(cx).session.clone().unwrap();
            s.close_target_with(&target, true, window, cx);
        });
        tru274_wait(&shell, cx);
        tru274_assert_iced_bytes(&fixture, &iced);
        iced.workspaces[0].bottom_terminals.clear();
    }
    // Orderly restart waits for the independent GPUI layout queue too.
    let layout = shell.read_with(cx, |s, cx| s.active(cx).store.path.clone());
    wait_until(cx, |_| {
        std::fs::read(&layout).ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|value| value["terminal_sessions"].as_array().is_some_and(Vec::is_empty))
    });
    golive19_stop(&shell, cx);
    let (restored, cx) = golive19_shell(&fixture, &host, cx);
    restored.read_with(cx, |s, cx| assert!(crate::bottom_pane_ids(s.active(cx), cx).is_empty()));
    tru274_assert_iced_bytes(&fixture, &iced);
    golive19_stop(&restored, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_f3_new_tab_projects_mounted_cwd_command_and_legacy_uid(cx: &mut TestAppContext) {
    if child("tru274_f3_new_tab_projects_mounted_cwd_command_and_legacy_uid") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut iced = tru274_document(&fixture, &git.repo);
    iced.workspaces[0].tabs[0].session_uid = None;
    iced.workspaces[0].tabs[0].repo_dir = None;
    iced.workspaces[0].tabs[0].tab_kind = Some("terminal".into());
    iced.workspaces[0].tabs[1].startup_command = Some("placeholder-cli --old".into());
    std::fs::write(fixture.iced.join("workspaces.json"), serde_json::to_vec_pretty(&iced).unwrap()).unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    let sub = git.repo.join("placeholder-subdir");
    std::fs::create_dir(&sub).unwrap();
    let uid = shell.update_in(cx, |s, window, cx| {
        let state = s.active(cx);
        let first = state.panes[&crate::session_pane_id(state.sessions[0].id)].clone();
        let second = state.panes[&crate::session_pane_id(state.sessions[1].id)].clone();
        first.update(cx, |pane, _| { pane.terminal_cwd = Some(sub.clone()); pane.terminal_saved_dir = None; });
        second.update(cx, |pane, _| { pane.startup_command = Some("placeholder-cli --resume synthetic".into()); });
        let uid = first.read(cx).session.as_ref().unwrap().session_uid.clone();
        s.new_terminal_at(crate::DockPlacement::Center, Some(git.repo.clone()), window, cx);
        uid
    });
    tru274_wait(&shell, cx);
    iced.workspaces[0].tabs[0].dir = sub.to_string_lossy().into_owned();
    iced.workspaces[0].tabs[0].repo_dir = Some(git.repo.to_string_lossy().into_owned());
    iced.workspaces[0].tabs[0].tab_kind = None;
    iced.workspaces[0].tabs[0].session_uid = Some(uid);
    iced.workspaces[0].tabs[1].startup_command = Some("placeholder-cli --resume synthetic".into());
    let new_uid = shell.read_with(cx, |s, cx| {
        let state = s.active(cx);
        state.panes[&crate::session_pane_id(state.active_session.unwrap())].read(cx).session.as_ref().unwrap().session_uid.clone()
    });
    iced.workspaces[0].tabs.push(serde_json::from_value(json!({"dir":git.repo,"repo_dir":git.repo,"session_uid":new_uid})).unwrap());
    iced.workspaces[0].active_tab = Some(2);
    tru274_assert_iced_bytes(&fixture, &iced);
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_f6_explicit_local_location_saves_main_and_bottom(cx: &mut TestAppContext) {
    if child("tru274_f6_explicit_local_location_saves_main_and_bottom") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut iced = tru274_document(&fixture, &git.repo);
    iced.workspaces[0].location = Some(gitterm_core::remote::config::WorkspaceLocationConfig::Local { root: git.repo.to_string_lossy().into_owned() });
    std::fs::write(fixture.iced.join("workspaces.json"), serde_json::to_vec_pretty(&iced).unwrap()).unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(cx, |s, window, cx| s.new_terminal(window, cx));
    tru274_wait(&shell, cx);
    let uid = shell.read_with(cx, |s, cx| {
        let state = s.active(cx);
        state.panes[&crate::session_pane_id(state.active_session.unwrap())].read(cx).session.as_ref().unwrap().session_uid.clone()
    });
    iced.workspaces[0].tabs.push(serde_json::from_value(json!({"dir":git.repo,"repo_dir":git.repo,"session_uid":uid})).unwrap());
    iced.workspaces[0].active_tab = Some(2);
    shell.update_in(cx, |s, window, cx| s.new_terminal_in(crate::DockPlacement::Bottom, window, cx));
    tru274_wait(&shell, cx);
    let uid = tru274_new_bottom_uid(&shell, cx);
    iced.workspaces[0].bottom_terminals.push(serde_json::from_value(json!({"dir":git.repo,"session_uid":uid})).unwrap());
    tru274_assert_iced_bytes(&fixture, &iced);
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_f7_failed_inventory_save_is_retried_by_drain(cx: &mut TestAppContext) {
    if child("tru274_f7_failed_inventory_save_is_retried_by_drain") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut iced = tru274_document(&fixture, &git.repo);
    let (host, _) = golive19_start(&fixture, cx);
    golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    let path = fixture.iced.join("workspaces.json");
    let original = std::fs::read(&path).unwrap();
    let desktop = cx.read(|cx| cx.global::<crate::workspace_config::LiveWorkspaces>().0.clone());
    let (entered, ready) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let hold = desktop.try_edit_workspaces(move |_| {
        entered.send(()).unwrap();
        blocked.recv().unwrap();
        Ok(())
    });
    ready.recv().unwrap();
    // The host still reads valid launch metadata. Block replacement only
    // after the terminal exists and its inventory edit has been queued.
    shell.update_in(cx, |s, window, cx| s.new_terminal(window, cx));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    release.send(()).unwrap();
    hold.wait().unwrap();
    wait_until(cx, |cx| shell.read_with(cx, |s, cx| {
        !s.owner.read(cx).workspace_save_pending && s.owner.read(cx).error.is_some()
    }));
    let desktop = cx.read(|cx| cx.global::<crate::workspace_config::LiveWorkspaces>().0.clone());
    assert!(desktop.snapshot().wait().unwrap().workspaces.dirty);
    let uid = shell.read_with(cx, |s, cx| {
        let state = s.active(cx);
        state.panes[&crate::session_pane_id(state.active_session.unwrap())].read(cx).session.as_ref().unwrap().session_uid.clone()
    });
    iced.workspaces[0].tabs.push(serde_json::from_value(json!({"dir":git.repo,"repo_dir":git.repo,"session_uid":uid})).unwrap());
    iced.workspaces[0].active_tab = Some(2);
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, original).unwrap();
    desktop.drain().wait().unwrap();
    assert!(!desktop.snapshot().wait().unwrap().workspaces.dirty);
    tru274_assert_iced_bytes(&fixture, &iced);
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

fn tru274_open_folder_case(name: &str, picker: bool, cx: &mut TestAppContext) {
    if child(name) { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut expected = tru274_document(&fixture, &git.repo);
    let folder = git.repo.join("chosen folder");
    std::fs::create_dir(&folder).unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let _specs = golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    if picker {
        shell.update_in(cx, |s, window, cx| s.open_folder_picker(crate::workspace_sheet::FolderPickerPurpose::OpenFolder, None, window, cx));
        let view = shell.read_with(cx, |s, _| s.folder_picker().unwrap().clone());
        view.update_in(cx, |p, window, cx| p.navigate(gitterm_core::remote::source::SourcePath::Local(folder.clone()), window, cx));
        wait_until(cx, |cx| view.read_with(cx, |p, _| !p.files().loading && p.files().error.is_none()));
        view.update(cx, |p, cx| p.confirm(cx));
    } else {
        // The native-dialog result handler, with a synthetic chosen path.
        shell.update_in(cx, |s, window, cx| s.finish_folder_pick(Ok(Some(folder.clone())), None, window, cx));
    }
    wait_until(cx, |cx| shell.read_with(cx, |s, cx| {
        let owner = s.owner.read(cx);
        assert!(owner.error.is_none(), "{:?}", owner.error);
        owner.iced_workspace(crate::WorkspaceId::fixture(1)).unwrap().tabs.len() == 3
    }));
    tru274_wait(&shell, cx);
    let tab = shell.read_with(cx, |s, cx| s.owner.read(cx).iced_workspace(crate::WorkspaceId::fixture(1)).unwrap().tabs[2].clone());
    assert_eq!(tab.dir, folder.to_string_lossy());
    assert_eq!(tab.startup_command, None);
    assert_eq!(tab.repo_dir.as_deref(), Some(folder.to_str().unwrap()));
    expected.workspaces.sort_by_key(|w| !w.active);
    expected.workspaces[0].tabs.push(tab);
    expected.workspaces[0].active_tab = Some(2);
    tru274_assert_iced_bytes(&fixture, &expected);
    assert_eq!(shell.read_with(cx, |s, _| s.workspaces.len()), 2);
    golive19_stop(&shell, cx);
    host.update(cx, |host, _| host.shutdown());
}

#[gpui::test]
fn tru274_ev12_local_folder_matches_iced_saved_bytes(cx: &mut TestAppContext) {
    tru274_open_folder_case("tru274_ev12_local_folder_matches_iced_saved_bytes", false, cx);
}
#[gpui::test]
fn tru274_ev136_confirm_opens_local_terminal(cx: &mut TestAppContext) {
    tru274_open_folder_case("tru274_ev136_confirm_opens_local_terminal", true, cx);
}
#[gpui::test]
fn tru274_ev139_native_chosen_opens_local_terminal(cx: &mut TestAppContext) {
    tru274_open_folder_case("tru274_ev139_native_chosen_opens_local_terminal", false, cx);
}

#[gpui::test]
fn tru274_ev128_workspace_created_restores_folder_settings_and_claude(cx: &mut TestAppContext) {
    if child("tru274_ev128_workspace_created_restores_folder_settings_and_claude") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut expected = tru274_document(&fixture, &git.repo);
    // A closed folder owns no chats. Creating from it restores settings but
    // starts one fresh claude terminal, as WorkspaceCreated does in Iced.
    let mut restored = expected.workspaces.remove(1);
    restored.tabs.clear();
    restored.bottom_terminals.clear();
    restored.active = true;
    restored.active_tab = Some(0);
    restored.location = Some(gitterm_core::remote::config::WorkspaceLocationConfig::Local { root: restored.dir.clone() });
    // Live keeps unknown DTO fields while applying Iced's known settings.
    let (host, _) = golive19_start(&fixture, cx);
    let specs = golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(cx, |s, window, cx| s.open_folder_picker(crate::workspace_sheet::FolderPickerPurpose::NewWorkspace, None, window, cx));
    let picker = shell.read_with(cx, |s, _| s.folder_picker().unwrap().clone());
    picker.update_in(cx, |p, window, cx| p.navigate(gitterm_core::remote::source::SourcePath::Local(git.repo.clone()), window, cx));
    wait_until(cx, |cx| picker.read_with(cx, |p, _| !p.files().loading && p.files().error.is_none()));
    picker.update(cx, |p, cx| p.confirm(cx));
    wait_until(cx, |cx| shell.read_with(cx, |s, cx| {
        let owner = s.owner.read(cx);
        assert!(owner.error.is_none(), "{:?}", owner.error);
        owner.iced_catalog().unwrap().workspaces().len() == 3
    }));
    tru274_wait(&shell, cx);
    let saved = shell.read_with(cx, |s, cx| s.owner.read(cx).iced_workspace(crate::WorkspaceId::fixture(3)).unwrap().clone());
    assert_eq!(saved.name, "Closed");
    assert_eq!(saved.tabs.len(), 1);
    assert_eq!(saved.tabs[0].startup_command.as_deref(), Some("claude"));
    assert!(saved.chats.is_empty());
    assert!(specs.borrow().iter().any(|spec| spec.env.get("GITTERM_STARTUP_CMD").is_some_and(|command| command.contains("claude"))));
    restored.tabs = saved.tabs.clone();
    expected.workspaces.push(restored);
    expected.active_workspace = 2;
    expected.normalize_repos();
    tru274_assert_iced_bytes(&fixture, &expected);
    // Iced allows another folder workspace at the same path/name. Its fresh
    // tab must select the new record rather than the older matching folder.
    let duplicate = git.repo.join("duplicate");
    std::fs::create_dir(&duplicate).unwrap();
    for count in [4, 5] {
        shell.update_in(cx, |s, window, cx| s.open_folder_picker(crate::workspace_sheet::FolderPickerPurpose::NewWorkspace, None, window, cx));
        let picker = shell.read_with(cx, |s, _| s.folder_picker().unwrap().clone());
        picker.update_in(cx, |p, window, cx| p.navigate(gitterm_core::remote::source::SourcePath::Local(duplicate.clone()), window, cx));
        wait_until(cx, |cx| picker.read_with(cx, |p, _| !p.files().loading && p.files().error.is_none()));
        picker.update(cx, |p, cx| p.confirm(cx));
        wait_until(cx, |cx| shell.read_with(cx, |s, cx| s.owner.read(cx).iced_catalog().unwrap().workspaces().len() == count));
        tru274_wait(&shell, cx);
        assert_eq!(shell.read_with(cx, |s, cx| s.active_workspace(cx)), Some(crate::WorkspaceId::fixture(count as u64)));
    }
    golive19_stop(&shell, cx);
    host.update(cx, |host, _| host.shutdown());
}

fn tru274_terminal_title(
    terminal: &Entity<gitterm_terminal::TerminalView>,
    title: &str,
    cx: &mut gpui::VisualTestContext,
) {
    terminal.read_with(cx, |v, _| assert!(v.write_input_bytes(format!("\x1b]2;{title}\x07\n").as_bytes())));
    // An inert cat PTY echoes OSC bytes. Drain the real terminal event adapter.
    for _ in 0..20 {
        cx.run_until_parked();
        cx.update(|window, cx| terminal.update(cx, |v, cx| v.process_events(window, cx)));
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.run_until_parked();
}

#[gpui::test]
fn tru274_row41_terminal_cd_moves_files_git_and_resets_polling(cx: &mut TestAppContext) {
    if child("tru274_row41_terminal_cd_moves_files_git_and_resets_polling") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    tru274_document(&fixture, &git.repo);
    let other = fixture.iced.parent().unwrap().join("other-repo");
    git2::Repository::init(&other).unwrap();
    let cwd = other.join("nested");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("visible.txt"), "fixture").unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let _specs = golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    let (owner, session, terminal) = shell.read_with(cx, |s, cx| {
        let session = s.active(cx).active_session.unwrap();
        let pane = s.active(cx).panes[&crate::session_pane_id(session)].read(cx);
        let crate::pane::PaneContent::Terminal(terminal) = &pane.content else { panic!("terminal mounted") };
        (s.owner.clone(), session, terminal.clone())
    });
    tru274_terminal_title(&terminal, &format!("{} (shell)", cwd.display()), cx);
    wait_until(cx, |cx| owner.read_with(cx, |o, _| o.model.session_contexts[&session].cwd == cwd && o.model.workspaces[0].checked));
    owner.read_with(cx, |o, _| {
        assert_eq!(o.model.session_contexts[&session].terminal_dir.as_ref(), Some(&cwd));
        assert_eq!(o.model.workspaces[0].root, other);
        assert!(o.model.workspaces[0].status.is_git_repo);
        assert_eq!(o.files[&crate::WorkspaceId::fixture(1)].root, cwd);
    });
    // A duplicate title must not reset an already completed poll.
    tru274_terminal_title(&terminal, &cwd.to_string_lossy(), cx);
    assert!(owner.read_with(cx, |o, _| o.model.workspaces[0].checked));
    let nested = git.repo.join("nested");
    std::fs::create_dir(&nested).unwrap();
    for destination in [&git.repo, &nested, &cwd] {
        tru274_terminal_title(&terminal, &destination.to_string_lossy(), cx);
        wait_until(cx, |cx| owner.read_with(cx, |o, _| {
            o.model.workspaces[0].checked && o.model.session_contexts[&session].cwd == *destination
        }));
        owner.read_with(cx, |o, _| {
            let expected = if destination.starts_with(&git.repo) { &git.repo } else { &other };
            assert_eq!(&o.model.workspaces[0].root, expected);
            assert_eq!(&o.files[&crate::WorkspaceId::fixture(1)].root, destination);
        });
    }
    golive19_stop(&shell, cx);
    host.update(cx, |host, _| host.shutdown());
}

#[gpui::test]
fn tru274_ev5_worker_change_title_records_progress_line(cx: &mut TestAppContext) {
    if child("tru274_ev5_worker_change_title_records_progress_line") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (host, sender) = start(&fixture, cx);
    host.update(cx, |host, _| {
        host.pause_live_worker_tick();
        host.terminal_spec_hook = Some(Box::new(|spec| {
            spec.program = "/bin/sh".into();
            spec.args = vec!["-c".into(), "exec /bin/cat".into()];
        }));
    });
    let created = create(cx, &sender, &git.repo);
    let task_id = created["task_id"].as_str().unwrap();
    let launched = launch_live(cx, &sender, task_id, "Codex").unwrap();
    let session = launched["session_id"].as_str().unwrap();
    let terminal = host.update(cx, |host, _| host.take_terminal(session)).unwrap();
    let (_, cx) = cx.add_window_view(|window, cx| gpui_component::Root::new(terminal.clone(), window, cx));
    let title = format!("◑ {}", "é".repeat(130));
    tru274_terminal_title(&terminal, &title, cx);
    // Iced persists title progress on its five-second Tick.
    host.update(cx, |host, cx| host.test_flush_progress(cx));
    let line = host.read_with(cx, |h, _| h.host().store().as_ref().unwrap().get(task_id).unwrap().progress.as_ref().and_then(|p| p.last_update_line.clone()));
    assert_eq!(line.as_deref(), Some(format!("{}…", "é".repeat(120)).as_str()));
    tru274_terminal_title(&terminal, "/tmp/placeholder-shell", cx);
    let after = host.read_with(cx, |h, _| h.host().store().as_ref().unwrap().get(task_id).unwrap().progress.as_ref().and_then(|p| p.last_update_line.clone()));
    assert_eq!(after, line, "a shell cwd is not worker progress");
    host.update(cx, |h, _| h.shutdown());
}

#[gpui::test]
fn tru274_review_f3_open_folder_targets_second_identical_workspace(cx: &mut TestAppContext) {
    if child("tru274_review_f3_open_folder_targets_second_identical_workspace") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut expected = tru274_document(&fixture, &git.repo);
    expected.workspaces.retain(|w| w.active);
    expected.workspaces[1].name = expected.workspaces[0].name.clone();
    expected.active_workspace = 1;
    std::fs::write(fixture.iced.join("workspaces.json"), serde_json::to_vec_pretty(&expected).unwrap()).unwrap();
    let folder = git.repo.join("chosen");
    std::fs::create_dir(&folder).unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let _specs = golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    // Both duplicates have live panes before publication; preserve the first one's entities.
    shell.update_in(cx, |s, window, cx| {
        s.select_workspace_id(crate::WorkspaceId::fixture(1), window, cx);
        s.restore_live_workspace_sessions(crate::WorkspaceId::fixture(1), window, cx);
        s.select_workspace_id(crate::WorkspaceId::fixture(2), window, cx);
        s.restore_live_workspace_sessions(crate::WorkspaceId::fixture(2), window, cx);
    });
    let first_live = shell.read_with(cx, |s, cx| {
        let state = s.workspace(crate::WorkspaceId::fixture(1));
        assert!(!state.panes.is_empty());
        (state.sessions.iter().map(|session| session.id).collect::<Vec<_>>(),
         state.panes.iter().map(|(id, pane)| (id.clone(), pane.entity_id(), pane.read(cx).session.clone(), pane.read(cx).terminal_alive())).collect::<Vec<_>>(),
         state.active_session)
    });
    shell.update_in(cx, |s, window, cx| s.use_local_folder(crate::workspace_sheet::FolderPickerPurpose::OpenFolder, folder.clone(), window, cx));
    tru274_wait(&shell, cx);
    let saved: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap()).unwrap();
    assert_eq!(saved.workspaces[0].tabs.len(), 2, "the first duplicate must remain untouched");
    assert_eq!(saved.workspaces[1].tabs.len(), 3);
    assert_eq!(saved.active_workspace, 1);
    shell.read_with(cx, |s, cx| {
        assert_eq!(s.active_workspace(cx), Some(crate::WorkspaceId::fixture(2)));
        let state = s.workspace(crate::WorkspaceId::fixture(1));
        assert_eq!(state.sessions.iter().map(|session| session.id).collect::<Vec<_>>(), first_live.0);
        assert_eq!(state.panes.iter().map(|(id, pane)| (id.clone(), pane.entity_id(), pane.read(cx).session.clone(), pane.read(cx).terminal_alive())).collect::<Vec<_>>(), first_live.1);
        assert_eq!(state.active_session, first_live.2);
        let catalog = s.owner.read(cx).iced_catalog().unwrap();
        assert_eq!(catalog.active, catalog.open().nth(saved.active_workspace).map(|(id, _)| id));
        assert_eq!(serde_json::to_value(catalog.workspaces()).unwrap(), serde_json::to_value(&saved.workspaces).unwrap());
        assert_eq!(serde_json::to_value(catalog.closed()).unwrap(), serde_json::json!([]));
        assert_eq!(serde_json::to_value(&catalog.repos).unwrap(), serde_json::to_value(&saved.repos).unwrap());
    });
    expected.workspaces[1].tabs.push(saved.workspaces[1].tabs[2].clone());
    expected.workspaces[1].active_tab = Some(2);
    tru274_assert_iced_bytes(&fixture, &expected);
    golive19_stop(&shell, cx);
    host.update(cx, |host, _| host.shutdown());
}

#[gpui::test]
fn tru274_review_f4_new_workspace_shares_repo_settings_iced_bytes(cx: &mut TestAppContext) {
    if child("tru274_review_f4_new_workspace_shares_repo_settings_iced_bytes") { return; }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut expected = tru274_document(&fixture, &git.repo);
    expected.workspaces.retain(|w| w.active);
    let env = std::collections::HashMap::from([("PLACEHOLDER".to_string(), "fixture".to_string())]);
    for workspace in &mut expected.workspaces {
        workspace.env = env.clone();
        workspace.run_command = Some("fixture-run --custom".into());
    }
    expected.repos[0].env = env.clone();
    expected.repos[0].run_command = Some("fixture-run --custom".into());
    // Exercise the legacy input too: Iced normalizes it before opening repos.
    let mut input = expected.clone();
    input.repos.clear();
    for workspace in &mut input.workspaces {
        workspace.repos.clear();
        workspace.home = None;
    }
    std::fs::write(fixture.iced.join("workspaces.json"), serde_json::to_vec_pretty(&input).unwrap()).unwrap();
    let (host, _) = golive19_start(&fixture, cx);
    let _specs = golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    shell.update_in(cx, |s, window, cx| s.use_local_folder(crate::workspace_sheet::FolderPickerPurpose::NewWorkspace, git.repo.clone(), window, cx));
    tru274_wait(&shell, cx);
    let saved: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap()).unwrap();
    // WorkspaceCreated -> RepoRegistry::attach keeps the existing home repo;
    // workspace_config writes the effective env and shared run command.
    let mut created = gitterm_core::workspace_config::new_work_config(git.repo.file_name().unwrap().to_str().unwrap(), &git.repo, gitterm_core::settings::WorkspaceColor::Lavender, Default::default());
    created.env = env;
    created.run_command = Some("fixture-run --custom".into());
    created.tabs = saved.workspaces[2].tabs.clone();
    let uid = saved.workspaces[2].workspace_uid.as_deref().unwrap();
    assert_eq!(uuid::Uuid::parse_str(uid).unwrap().get_version(), Some(uuid::Version::Random));
    created.workspace_uid = Some(uid.into());
    expected.workspaces.push(created);
    expected.active_workspace = 2;
    expected.normalize_repos();
    tru274_assert_iced_bytes(&fixture, &expected);
    golive19_stop(&shell, cx);
    host.update(cx, |host, _| host.shutdown());
}

/// The real final-worker event closes only the worker after its live save;
/// a coordinator chat in the same workspace keeps its tab and context.
#[gpui::test]
fn tru274_final_worker_close_keeps_active_chat_after_live_save(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru274_final_worker_close_keeps_active_chat_after_live_save") {
        return;
    }
    tru274_isolate_processes();
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    fixture.write_iced(
        vec![task_at(
            "placeholder-task",
            TaskLifecycle::Completed,
            &git.repo,
        )],
        vec![],
    );
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([
            {"dir":git.repo,"session_uid":"placeholder-general"},
            {"dir":git.repo,"session_uid":"placeholder-worker","task_id":"placeholder-task","task_session_id":"placeholder-worker-session"}
        ]),
        json!([]),
    );
    let (host, _) = golive19_start(&fixture, cx);
    golive19_capture(&host, cx);
    let (shell, cx) = golive19_shell(&fixture, &host, cx);
    let chat = add_caller_chat(&shell, &host, &fixture, cx);
    let chat_id = crate::SessionId::fixture(chat.read_with(cx, |chat, _| chat.target().tab_id as u64));
    let target = shell.update_in(cx, |shell, window, cx| {
        shell.activate_session_id(chat_id, window, cx).unwrap();
        let state = shell.active(cx);
        state.panes[&crate::session_pane_id(state.sessions[1].id)]
            .read(cx)
            .session
            .clone()
            .unwrap()
    });
    crate::h2_tests::draw(cx);
    shell.read_with(cx, |shell, cx| {
        assert_eq!(shell.active(cx).active_session, Some(chat_id));
        assert_eq!(shell.selected_task, None);
        assert!(
            shell
                .strip_input(cx)
                .sessions
                .iter()
                .any(|s| s.id == chat_id)
        );
    });
    // Emitted by close_live_final_workers after the finished worker stops.
    host.update(cx, |_, cx| {
        cx.emit(crate::task_host::FinalWorkerClose {
            target: target.clone(),
        })
    });
    tru274_wait(&shell, cx);
    wait_until(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            !shell
                .active(cx)
                .panes
                .values()
                .any(|pane| pane.read(cx).session.as_ref() == Some(&target))
        })
    });
    crate::h2_tests::draw(cx);
    shell.read_with(cx, |shell, cx| {
        assert_eq!(
            shell.active(cx).active_session,
            Some(chat_id),
            "worker completion took the coordinator tab"
        );
        assert_eq!(
            shell.selected_task, None,
            "worker completion selected its task overview"
        );
        let strip = shell.strip_input(cx);
        assert_eq!(strip.sessions.len(), 2, "General tabs remain in the strip");
        assert!(strip.sessions.iter().any(|s| s.id == chat_id));
        let pane = shell
            .active_chat_pane(cx)
            .expect("coordinator chat is visible");
        let crate::pane::PaneContent::PreviewChat(view) = &pane.read(cx).content else {
            panic!("coordinator chat")
        };
        assert_eq!(view, &chat);
    });
    assert!(
        cx.debug_bounds(Box::leak(
            format!("pstrip-session-{}", chat_id.token()).into_boxed_str()
        ))
        .is_some()
    );
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}
