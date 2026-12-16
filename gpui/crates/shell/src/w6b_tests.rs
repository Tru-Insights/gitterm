//! Synthetic fixtures only: no user directories, providers, or app launches.
use super::*;
use gpui::{TestAppContext, VisualTestContext};

#[gpui::test]
fn w6b_review_f1_malformed_settings_load_fresh_chat_defaults(cx: &mut TestAppContext) {
    crate::work_background::tests::fixture_process(
        "w6b_tests::w6b_review_f1_malformed_settings_load_fresh_chat_defaults",
        |root| {
            let _cleanup = crate::test_app::Cleanup::new(cx);
            cx.background_executor.allow_parking();
            cx.update(gpui_component::init);
            let config = root.join("config");
            std::fs::create_dir_all(&config).unwrap();
            let malformed = b"{malformed placeholder settings";
            std::fs::write(config.join("settings.json"), malformed).unwrap();
            let desktop = gitterm_core::desktop_store::DesktopStore::open(&config).unwrap();
            let services = gitterm_core::preview::service::ServiceContext::production(
                &config,
                "placeholder-chat-defaults",
            )
            .unwrap();
            cx.update(|cx| {
                chat::policy::install_live(services, cx).unwrap();
                cx.set_global(workspace_config::LiveWorkspaces(desktop.clone()));
            });
            let store = preview::tests::guarded_store(&root.join("preview"));
            let preview = store.guard.as_ref().unwrap().preview().clone();
            let (pane, cx) = cx.add_window_view(|window, cx| {
                chat::ChatPane::new(
                    chat::RuntimeShutdown::new(),
                    preview,
                    root.into(),
                    window,
                    cx,
                )
            });
            let settings = pane.read_with(cx, |pane, cx| {
                pane.test_view().read(cx).launch_settings_handle()
            });
            cx.run_until_parked();
            assert_eq!(settings.borrow().model, "opus");
            assert_eq!(settings.borrow().effort, None);
            // Reach normal prompt validation without starting a provider process.
            let receipt = pane.update(cx, |pane, cx| pane.submit_prompt(String::new(), cx));
            assert_eq!(
                receipt.state,
                gitterm_gpui_chat::adapter::ReceiptState::Rejected("The prompt is empty".into())
            );
            assert!(
                desktop
                    .edit_settings(|s| s.theme = "light".into())
                    .wait()
                    .is_err()
            );
            assert_eq!(
                std::fs::read(config.join("settings.json")).unwrap(),
                malformed
            );
        },
    );
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}
#[gpui::test]
fn w6b_bg43_terminal_input_clears_only_needs_input(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h5_tests::fixture(cx);
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.new_terminal(window, cx)));
    let pane = cx.read(|cx| {
        let state = shell.read(cx).active(cx);
        state.panes[&session_pane_id(state.active_session.unwrap())].clone()
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    draw(cx);
    pane.update(cx, |pane, cx| {
        pane.terminal_title_changed("✳ Placeholder question", cx)
    });
    let terminal = cx.read(|cx| match &pane.read(cx).content {
        pane::PaneContent::Terminal(view) => view.clone(),
        _ => panic!("terminal"),
    });
    terminal.update(cx, |view, _| assert!(view.write_input_bytes(b"x")));
    draw(cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        let state = shell.active(cx);
        assert_eq!(
            shell
                .session_attention(state, state.active_session.unwrap(), cx)
                .reason,
            None
        );
    });
    pane.update(cx, |pane, cx| {
        pane.terminal_title_changed("✳ Another question", cx)
    });
    cx.read(|cx| {
        let shell = shell.read(cx);
        let state = shell.active(cx);
        assert_eq!(
            shell
                .session_attention(state, state.active_session.unwrap(), cx)
                .reason,
            Some(gitterm_core::attention::AttentionReason::HumanInputRequired)
        );
    });
}
#[gpui::test]
fn w6b_bg87_git_focus_is_git_mode_or_selected_file(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h5_tests::fixture(cx);
    shell.update(cx, |shell, cx| {
        let owner = shell.owner.clone();
        let workspace = shell.active_workspace(cx).unwrap();
        shell.update_regions(|regions| regions.sidebar_mode = SidebarMode::Files, cx);
        owner.update(cx, |owner, _| {
            owner.model.workspaces[0].status.last_poll =
                Instant::now() - std::time::Duration::from_secs(20)
        });
        shell.sync_git_visibility(false, cx);
        assert!(!owner.read(cx).test_git_visible());
        shell.selected_files.insert(
            workspace,
            FileOpen {
                workspace,
                path: "/placeholder/file.txt".into(),
                changed: None,
                from_files: true,
            },
        );
        shell.sync_git_visibility(false, cx);
        assert!(
            !owner.read(cx).test_git_visible(),
            "Iced ViewFile clears the selected git diff"
        );
        shell.selected_files.get_mut(&workspace).unwrap().changed = Some(data::ChangedFile {
            path: "placeholder.txt".into(),
            status: "M".into(),
            staged: false,
        });
        shell.sync_git_visibility(false, cx);
        assert!(owner.read(cx).test_git_visible());
    });
}
#[gpui::test]
fn w6b_bg105_opening_usage_reads_codex_limits_immediately(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h6_tests::sample(cx);
    let sessions = root.path().join(".codex/sessions/2026/11/29");
    std::fs::create_dir_all(&sessions).unwrap();
    let event = serde_json::json!({"timestamp":"2026-11-29T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":42,"window_minutes":300,"resets_at":4_000_000_000i64}}}});
    std::fs::write(
        sessions.join("rollout-placeholder.jsonl"),
        format!("{event}\n"),
    )
    .unwrap();
    shell.update(cx, |shell, _| shell.usage_home = Some(root.path().into()));
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.toggle_usage(window, cx)));
    draw(cx);
    cx.read(|cx| {
        assert_eq!(
            shell
                .read(cx)
                .usage_input
                .plan_limits
                .codex
                .as_ref()
                .unwrap()
                .windows[0]
                .used_percent,
            Some(42.)
        )
    });
}
#[gpui::test]
fn w6b_ev84_theme_rerenders_open_file_and_preserves_terminal(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h5_tests::fixture(cx);
    let file = root.path().join("work/file.txt");
    let (workspace, terminal) = cx.read(|cx| {
        let state = shell.read(cx).active(cx);
        (
            state.workspace.id,
            state.panes[&session_pane_id(state.active_session.unwrap())].clone(),
        )
    });
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.open_file_viewer(
                &FileOpen {
                    workspace,
                    path: file.clone(),
                    changed: None,
                    from_files: true,
                },
                window,
                cx,
            )
        })
    });
    draw(cx);
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(30));
    draw(cx);
    let (id, html) = cx.read(|cx| {
        let shell = shell.read(cx);
        let content = shell.content.read(cx);
        let id = content.selected.clone().unwrap();
        let html = content.document(&id).unwrap().html().to_string();
        (id, html)
    });
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.toggle_view_theme(window, cx)));
    draw(cx);
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(30));
    draw(cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        assert_ne!(shell.content.read(cx).document(&id).unwrap().html(), html);
        assert_eq!(shell.active(cx).panes[&terminal.read(cx).id], terminal);
    });
}
#[gpui::test]
fn w6b_st1_unindexed_chat_uses_repo_instead_of_chat_id(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, _shell, _cx) = h5_tests::fixture(cx);
    let workspace = serde_json::from_value(serde_json::json!({"name":"Placeholder","dir":"/placeholder/repo","abbrev":"P","color":"blue","tabs":[{"dir":"/placeholder/repo/subdir","repo_dir":"/placeholder/repo","tab_kind":"agent","chat_session_id":"placeholder-unindexed-id"}]})).unwrap();
    assert_eq!(data::iced_sessions(&workspace)[0].title, "repo");
}

#[test]
fn w6b_bg88_focus_gap_over_five_minutes_resets_poll() {
    let now = Instant::now();
    let mut history = FocusHistory::default();
    assert!(!history.focused(now));
    assert!(!history.focused(now + std::time::Duration::from_secs(300)));
    assert!(history.focused(now + std::time::Duration::from_secs(601)));
}
/// EV84, Stage 4: a view-preference save reaches the agent as the same
/// typed settings Iced's writer saves; `settings.json` is not written.
#[gpui::test]
fn w6b_ev84_settings_save_reaches_the_agent(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h5_tests::fixture(cx);
    let source = root.path().join("iced");
    let mut settings = gitterm_core::settings::DesktopSettings::default();
    gitterm_core::settings::save_to(&source, &settings).unwrap();
    let file = std::fs::read(source.join("settings.json")).unwrap();
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&source).unwrap();
    let live = cx.update(|_, cx| {
        cx.set_global(workspace_config::LiveWorkspaces(desktop));
        crate::stage4_live::fake::install(&source, &settings, cx).1
    });
    shell.update(cx, |shell, cx| {
        shell.save_view_preferences(|settings| settings.theme = "light".into(), cx)
    });
    draw(cx);
    settings.theme = "light".into();
    settings.font_size = None;
    let fonts = cx.read(theme::font_sizes);
    settings.ui_font_size = fonts.ui;
    settings.terminal_font_size = fonts.terminal;
    let expected = serde_json::to_value(&settings).unwrap();
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while serde_json::to_value(&*live.settings()).unwrap() != expected {
        assert!(
            Instant::now() < deadline,
            "settings did not reach the agent"
        );
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(source.join("settings.json")).unwrap(), file);
}

#[gpui::test]
fn w6b_bg42_actual_terminal_write_resets_git_poll(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h5_tests::fixture(cx);
    git2::Repository::init(root.path().join("work")).unwrap();
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.new_terminal(window, cx)));
    draw(cx);
    std::thread::sleep(std::time::Duration::from_millis(50));
    draw(cx);
    let owner = shell.read_with(cx, |shell, _| shell.owner.clone());
    for _ in 0..100 {
        if !owner.read_with(cx, |owner, _| {
            owner.model.workspaces[0].status.git_status_loading
        }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        draw(cx);
    }
    cx.read(|cx| {
        assert_eq!(
            owner
                .read(cx)
                .model
                .active_sessions
                .get(&shell.read(cx).active(cx).workspace.id),
            shell.read(cx).active(cx).active_session.as_ref()
        )
    });
    owner.update(cx, |owner, _| {
        owner.model.workspaces[0].status.git_poll_interval_ms = 30_000;
        owner.model.workspaces[0].status.git_unchanged_streak = 10;
    });
    let terminal = cx.read(|cx| {
        let state = shell.read(cx).active(cx);
        match &state.panes[&session_pane_id(state.active_session.unwrap())]
            .read(cx)
            .content
        {
            pane::PaneContent::Terminal(view) => view.clone(),
            _ => panic!("terminal"),
        }
    });
    terminal.update(cx, |view, _| assert!(view.write_input_bytes(b"x")));
    draw(cx);
    owner.read_with(cx, |owner, _| {
        assert_eq!(owner.model.workspaces[0].status.git_poll_interval_ms, 5000)
    });
}
#[gpui::test]
fn w6b_bg129_window_title_names_remote_machine(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h5_tests::fixture(cx);
    let remote: gitterm_core::remote::config::RemoteAgentConfig = serde_json::from_value(serde_json::json!({"id":"placeholder-mac", "name":"Fixture Mac", "endpoint":"http://127.0.0.1:9", "auth":{"type":"token","token_ref":"env:PLACEHOLDER_UNSET"}})).unwrap();
    std::fs::write(
        root.path().join("iced/remote-agents.json"),
        serde_json::json!({"remote_agents":[remote]}).to_string(),
    )
    .unwrap();
    shell.update(cx, |shell, cx| {
        let mut workspaces = shell
            .owner
            .read(cx)
            .iced_catalog()
            .unwrap()
            .workspaces()
            .to_vec();
        workspaces[0].location = Some(
            gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                remote_id: "placeholder-mac".into(),
                workspace_id: "placeholder-workspace".into(),
                root: "/placeholder/repo".into(),
            },
        );
        shell.owner.update(cx, |owner, _| {
            owner.set_iced_workspaces_for_test(workspaces, 0)
        });
        shell.reload_remotes(cx);
    });
    draw(cx);
    assert!(cx.window_title().unwrap().ends_with(" @ Fixture Mac"));
}
#[gpui::test]
fn w6b_pr17_ready_go_selects_work_sidebar(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h5_tests::fixture(cx);
    shell.update(cx, |shell, cx| {
        shell.update_regions(|regions| regions.sidebar_mode = SidebarMode::Files, cx)
    });
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.open_ready_list(window, cx)));
    let (sheet, workspace) = cx.read(|cx| {
        let shell = shell.read(cx);
        (
            shell.park_sheet.clone().unwrap(),
            shell.active_workspace(cx).unwrap(),
        )
    });
    sheet.update(cx, |_, cx| {
        cx.emit(park_sheet::Outcome::ReadyGo(park_sheet::ReadyHome::Open(
            workspace,
        )))
    });
    draw(cx);
    cx.read(|cx| {
        assert_eq!(
            shell.read(cx).active(cx).store.regions.sidebar_mode,
            SidebarMode::Work
        )
    });
}
