use super::*;
use gitterm_core::{desktop_store::DesktopStore, settings::DesktopSettings};
use gpui::{TestAppContext, VisualTestContext};
use std::sync::Arc;

const UNKNOWN: &str = "\"future\" : { \"keep\" : [3, 2, 1] }";

struct FixtureData(std::path::PathBuf);
impl ShellData for FixtureData {
    fn workspaces(&self, cx: &App) -> Vec<Workspace> {
        data::SampleData.workspaces(cx)
    }
    fn sessions(&self, id: WorkspaceId, cx: &App) -> Vec<Session> {
        data::SampleData.sessions(id, cx)
    }
    fn status(&self, id: WorkspaceId, cx: &App) -> data::GitStatus {
        data::SampleData.status(id, cx)
    }
    fn files(&self, id: WorkspaceId, cx: &App) -> Vec<data::FileNode> {
        data::SampleData.files(id, cx)
    }
    fn terminal_cwd(&self, _: WorkspaceId, _: &App) -> Option<std::path::PathBuf> {
        Some(self.0.clone())
    }
}

fn fixture<'a>(
    cx: &'a mut TestAppContext,
    live: bool,
    settings: &DesktopSettings,
) -> (
    tempfile::TempDir,
    Option<DesktopStore>,
    Entity<Shell>,
    &'a mut VisualTestContext,
) {
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let v6 = root.path().join("v6");
    std::fs::create_dir(&v6).unwrap();
    let mut bytes = serde_json::to_string_pretty(settings).unwrap();
    let end = bytes.rfind('}').unwrap();
    bytes.insert_str(end, &format!(",\n  {UNKNOWN}\n"));
    std::fs::write(v6.join("settings.json"), bytes).unwrap();
    let desktop = live.then(|| DesktopStore::open(&v6).unwrap());
    let iced = workspace_config::load_iced_settings_from(&v6);
    cx.update(|cx| {
        if let Some(store) = &desktop {
            cx.set_global(workspace_config::LiveWorkspaces(store.clone()));
            // Stage 4: Live saves its settings to the agent (here a fake).
            crate::stage4_live::fake::install(&v6, settings, cx);
        }
        theme::apply_settings(&iced, None, cx);
        cx.bind_keys(app_menus::key_bindings());
    });
    let mut shell = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| build(root.path(), &iced, window, cx));
        shell = Some(view.clone());
        Root::new(view, window, cx)
    });
    let shell = shell.unwrap();
    shell.update_in(cx, |shell, window, cx| shell.focus.focus(window, cx));
    h2_tests::draw(cx);
    (root, desktop, shell, cx)
}

fn build(
    root: &Path,
    settings: &workspace_config::IcedSettings,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Shell {
    let model = WorkspaceStatus::sample(data::SampleData.workspaces(cx).into_iter().map(|w| w.id));
    let owner = cx.new(|cx| WorkspaceOwner::new(model, None, cx));
    Shell::with_owner_settings(
        Rc::new(FixtureData(root.to_path_buf())),
        owner,
        &root.join("layouts"),
        false,
        settings,
        window,
        cx,
    )
    .unwrap()
}

/// Stage 4: Live's saved settings are the agent's (host groups plus the
/// device's `global` shard); `settings.json` is never written.
fn saved(root: &Path, cx: &mut VisualTestContext, expected: &DesktopSettings) {
    let before = std::fs::read(root.join("v6/settings.json")).unwrap();
    let live = cx.read(|cx| cx.global::<crate::stage4_live::Stage4Live>().clone());
    let expected = serde_json::to_value(expected).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        let actual = serde_json::to_value(&*live.settings()).unwrap();
        if actual == expected {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent settings {actual} != {expected}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        before
            .windows(UNKNOWN.len())
            .any(|w| w == UNKNOWN.as_bytes())
    );
    assert_eq!(
        std::fs::read(root.join("v6/settings.json")).unwrap(),
        before
    );
}

#[gpui::test]
fn gap1_theme_menu_and_shortcut_save_iced_theme(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut expected = DesktopSettings::default();
    let (root, _store, shell, cx) = fixture(cx, true, &expected);
    cx.update(|window, cx| window.dispatch_action(Box::new(app_menus::ToggleTheme), cx));
    h2_tests::draw(cx);
    expected.theme = "light".into();
    saved(root.path(), cx, &expected);
    cx.read(|cx| assert_eq!(Palette::current(cx), Palette::for_mode(false)));
    cx.simulate_keystrokes("cmd-shift-t");
    h2_tests::draw(cx);
    expected.theme = "dark".into();
    saved(root.path(), cx, &expected);
    cx.read(|cx| assert!(shell.read(cx).owner.read(cx).error.is_none()));
}

#[gpui::test]
fn gap2_fonts_and_chat_width_are_global_v6_preferences(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut expected = DesktopSettings {
        font_size: Some(18.),
        ..Default::default()
    };
    let (root, _store, shell, cx) = fixture(cx, true, &expected);
    shell.update(cx, |shell, cx| {
        shell.resize_font(true, 1., cx);
        shell.resize_font(false, -1., cx);
        shell.resize_chat_font(1., cx);
        shell.set_chat_width(gitterm_core::settings::ChatWidth::Wide, cx);
    });
    cx.update(|window, cx| {
        window.dispatch_action(
            Box::new(app_menus::SetSelectionColor {
                color: gitterm_core::settings::SelectionColor::Teal,
            }),
            cx,
        )
    });
    h2_tests::draw(cx);
    shell.update(cx, |shell, cx| {
        assert_eq!(
            theme::selection_color(cx),
            gitterm_core::settings::SelectionColor::Teal
        );
        assert!(
            shell
                .workspaces
                .iter()
                .all(|state| state.store.regions.fonts.is_none()
                    && state.store.regions.chat_font_size.is_none()
                    && state.store.regions.chat_width.is_none())
        );
    });
    expected.font_size = None;
    expected.ui_font_size = 18.;
    expected.terminal_font_size = 17.;
    expected.chat_font_size = 16.;
    expected.chat_width = gitterm_core::settings::ChatWidth::Wide;
    expected.selection_color = gitterm_core::settings::SelectionColor::Teal;
    saved(root.path(), cx, &expected);
    let iced = workspace_config::load_iced_settings_from(&root.path().join("v6"));
    cx.update(|window, cx| {
        theme::set_selection_color(Default::default(), cx);
        theme::apply_settings(&iced, Some(window), cx);
        assert_eq!(
            gpui_component::Theme::global(cx).selection,
            rgb(theme::selection_rgb(
                gitterm_core::settings::SelectionColor::Teal,
                gpui_component::Theme::global(cx).mode.is_dark()
            ))
            .into()
        );
        assert_eq!(
            theme::font_sizes(cx),
            theme::FontSizes {
                ui: 18.,
                terminal: 17.
            }
        );
        assert_eq!(theme::chat_appearance(cx).font_size, 16.);
        assert_eq!(
            theme::chat_width(cx),
            gitterm_core::settings::ChatWidth::Wide
        );
    });
}

#[gpui::test]
fn gap3_sidebar_divider_restart_uses_iced_settings_over_stale_layout(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut expected = DesktopSettings::default();
    let (root, _store, shell, cx) = fixture(cx, true, &expected);
    let divider = cx.debug_bounds("sidebar-divider").unwrap().center();
    cx.simulate_mouse_down(divider, gpui::MouseButton::Left, gpui::Modifiers::none());
    let target = divider + gpui::point(px(115.), px(0.));
    cx.simulate_mouse_move(target, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_up(target, gpui::MouseButton::Left, gpui::Modifiers::none());
    shell.update(cx, |shell, cx| {
        for state in &mut shell.workspaces {
            state.store.regions.resize_sidebar(210.);
            state.store.regions.fonts = Some(theme::FontSizes {
                ui: 23.,
                terminal: 23.,
            });
            state.store.save(&state.dock.read(cx).dump(cx)).unwrap();
        }
    });
    expected.sidebar_width = 475.;
    saved(root.path(), cx, &expected);
    let iced = workspace_config::load_iced_settings_from(&root.path().join("v6"));
    let restored = cx.update(|window, cx| cx.new(|cx| build(root.path(), &iced, window, cx)));
    cx.read(|cx| {
        assert_eq!(restored.read(cx).sidebar_width, 475.);
        assert!(
            restored
                .read(cx)
                .workspaces
                .iter()
                .all(|w| w.store.regions.sidebar_width == 475.)
        );
        assert_eq!(
            theme::font_sizes(cx).ui,
            13.,
            "stale layout fonts overrode V6"
        );
    });
}

#[gpui::test]
fn gap4_bottom_expansion_and_height_follow_iced_globally(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut expected = DesktopSettings::default();
    let (root, _store, shell, cx) = fixture(cx, true, &expected);
    shell.update_in(cx, |shell, window, cx| {
        shell.update_regions(
            |r| {
                r.bottom_visible = false;
                r.bottom_height = 280.;
            },
            cx,
        );
        shell.select_workspace(1, window, cx);
        shell.refresh_bottom_panel(window, cx);
        assert!(!shell.bottom.read(cx).input.expanded);
        assert_eq!(shell.bottom.read(cx).input.height, 280.);
        assert!(
            shell
                .workspaces
                .iter()
                .all(|w| !w.store.regions.bottom_visible && w.store.regions.bottom_height == 280.)
        );
    });
    expected.console_expanded = false;
    expected.console_height = 280.;
    saved(root.path(), cx, &expected);
    let iced = workspace_config::load_iced_settings_from(&root.path().join("v6"));
    let restored = cx.update(|window, cx| cx.new(|cx| build(root.path(), &iced, window, cx)));
    cx.read(|cx| {
        assert!(
            restored
                .read(cx)
                .workspaces
                .iter()
                .all(|w| !w.store.regions.bottom_visible && w.store.regions.bottom_height == 280.)
        )
    });
}

#[gpui::test]
fn gap5_mirroring_menu_and_bottom_use_the_same_iced_setting(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut expected = DesktopSettings::default();
    let (root, _store, shell, cx) = fixture(cx, true, &expected);
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(app_menus::ToggleTerminalLogMirroring), cx)
    });
    h2_tests::draw(cx);
    expected.terminal_log_mirroring_enabled = true;
    saved(root.path(), cx, &expected);
    cx.read(|cx| assert!(shell.read(cx).bottom.read(cx).input.mirroring));
    shell.update_in(cx, |shell, window, cx| {
        shell.bottom_outcome(bottom_panel::Outcome::ToggleMirroring, window, cx)
    });
    expected.terminal_log_mirroring_enabled = false;
    saved(root.path(), cx, &expected);
    cx.read(|cx| assert!(!shell.read(cx).bottom.read(cx).input.mirroring));
}

fn log_host(root: &Path, cx: &mut VisualTestContext) -> gitterm_core::log_server::ServerState {
    use crate::task_host::{GpuiTaskHost, HostConfig, Ingress, TaskHostOwner};
    use gitterm_core::preview::{Preview, ProtectedRoots};
    let root = root.canonicalize().unwrap();
    let iced_config = root.join("v6");
    let roots = Arc::new(
        Preview::validate(
            &root.join("preview"),
            ProtectedRoots::new(&root.join("fixture-home"), [iced_config.clone()]).unwrap(),
        )
        .unwrap(),
    );
    let (sender, receiver) = gitterm_core::task_commands::runtime::command_channel();
    cx.update(|_, cx| {
        let host = TaskHostOwner::start(
            HostConfig {
                roots,
                iced_config,
                ingress: Ingress::Channel(sender, receiver),
            },
            cx,
        )
        .unwrap();
        let log = host.read(cx).log_state().unwrap().clone();
        cx.set_global(GpuiTaskHost(host));
        log
    })
}

fn wait_for_logs(cx: &mut VisualTestContext, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "terminal mirror did not settle");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(25));
        h2_tests::draw(cx);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[gpui::test]
fn terminal_log_mirroring_opt_in_publishes_opt_out_clears(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, _store, shell, cx) = fixture(cx, true, &Default::default());
    let log = log_host(root.path(), cx);
    let main = shell.update_in(cx, |shell, window, cx| {
        shell.select_session(1, window, cx);
        let main = shell.active_main_terminal(cx).unwrap();
        shell.local = true;
        let active = shell.active_workspace(cx);
        shell
            .workspaces
            .iter_mut()
            .find(|state| Some(state.workspace.id) == active)
            .unwrap()
            .store
            .terminals = Some(Vec::new());
        shell.new_terminal_at(DockPlacement::Bottom, None, window, cx);
        main
    });
    let expected_ids: HashSet<_> = cx.read(|cx| {
        shell
            .read(cx)
            .workspaces
            .iter()
            .flat_map(|workspace| {
                let bottom = bottom_pane_ids(workspace, cx);
                workspace.sessions.iter().filter_map(move |session| {
                    let id = session_pane_id(session.id);
                    let pane = workspace.panes.get(&id)?.read(cx);
                    (matches!(pane.content, pane::PaneContent::Terminal(_))
                        && !bottom.contains(&id))
                    .then(|| pane.session.as_ref().unwrap().tab_id)
                })
            })
            .collect()
    });
    assert!(expected_ids.len() > 1, "include hidden workspace terminals");
    main.update(cx, |view, _| {
        view.backend_mut().handle(gitterm_terminal::Command::Write(
            b"printf 'mirror-fixture-first\\n'\n".to_vec(),
        ));
    });
    assert!(log.terminals.try_read().unwrap().is_empty());
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(app_menus::ToggleTerminalLogMirroring), cx)
    });
    wait_for_logs(cx, || {
        log.terminals.try_read().is_ok_and(|logs| {
            logs.values()
                .any(|s| s.content.contains("mirror-fixture-first"))
        })
    });
    let tab_id = *log.terminals.try_read().unwrap().keys().next().unwrap();
    {
        let logs = log.terminals.try_read().unwrap();
        assert_eq!(logs.keys().copied().collect::<HashSet<_>>(), expected_ids);
        for (id, snapshot) in logs.iter() {
            assert_eq!(*id, snapshot.tab_id);
            assert!(!snapshot.tab_name.is_empty());
        }
    }
    main.update(cx, |view, _| {
        view.backend_mut().handle(gitterm_terminal::Command::Write(
            b"printf 'mirror-fixture-updated\\n'\n".to_vec(),
        ));
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(15));
    wait_for_logs(cx, || {
        log.terminals.try_read().is_ok_and(|logs| {
            logs.values()
                .any(|s| s.content.contains("mirror-fixture-updated"))
        })
    });
    log.files.try_write().unwrap().insert(
        tab_id,
        gitterm_core::log_server::FileSnapshot {
            file_path: "fixture.md".into(),
            content: "fixture document".into(),
        },
    );
    // Force a publication to wait on the server lock, then opt out.
    let held = log.terminals.try_read().unwrap();
    shell.update(cx, |shell, cx| shell.sync_log_mirroring(cx));
    wait_for_logs(cx, || log.terminals.try_read().is_err());
    shell.update_in(cx, |shell, window, cx| {
        shell.bottom_outcome(bottom_panel::Outcome::ToggleMirroring, window, cx)
    });
    drop(held);
    wait_for_logs(cx, || {
        log.terminals.try_read().is_ok_and(|logs| logs.is_empty())
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(30));
    h2_tests::draw(cx);
    assert!(log.terminals.try_read().unwrap().is_empty());
    assert_eq!(
        log.files.try_read().unwrap()[&tab_id].content,
        "fixture document"
    );
    saved(root.path(), cx, &Default::default());
    // A saved opt-in restarts publication without another toggle.
    let save = cx.update(|_, cx| {
        crate::stage4_live::save_settings(cx, |settings| {
            settings.terminal_log_mirroring_enabled = true;
        })
        .unwrap()
    });
    save().unwrap();
    let settings = workspace_config::load_iced_settings_from(&root.path().join("v6"));
    let _restored = cx.update(|window, cx| cx.new(|cx| build(root.path(), &settings, window, cx)));
    wait_for_logs(cx, || {
        log.terminals.try_read().is_ok_and(|logs| !logs.is_empty())
    });
}

#[gpui::test]
fn terminal_log_mirroring_preview_publishes_nothing_to_iced(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let settings = DesktopSettings {
        terminal_log_mirroring_enabled: true,
        ..Default::default()
    };
    let (root, _, shell, cx) = fixture(cx, false, &settings);
    let path = root.path().join("v6/settings.json");
    let before = std::fs::read(&path).unwrap();
    let log = log_host(root.path(), cx);
    log.terminals.try_write().unwrap().insert(
        usize::MAX,
        gitterm_core::log_server::TerminalSnapshot {
            tab_id: usize::MAX,
            tab_name: "Iced fixture".into(),
            content: "existing fixture snapshot".into(),
        },
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.select_session(1, window, cx);
        assert!(shell.active_main_terminal(cx).is_some());
        shell.sync_log_mirroring(cx);
        shell.toggle_log_mirroring(cx);
        shell.bottom_outcome(bottom_panel::Outcome::ToggleMirroring, window, cx);
        assert!(shell.terminal_mirror.is_none());
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(30));
    h2_tests::draw(cx);
    let logs = log.terminals.try_read().unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[&usize::MAX].content, "existing fixture snapshot");
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[gpui::test]
fn preview_view_preferences_never_write_v6_settings(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, _, shell, cx) = fixture(cx, false, &Default::default());
    let path = root.path().join("v6/settings.json");
    let original = std::fs::read(&path).unwrap();
    shell.update_in(cx, |shell, window, cx| {
        shell.toggle_view_theme(window, cx);
        shell.resize_font(true, 1., cx);
        shell.resize_font(false, 1., cx);
        shell.resize_chat_font(1., cx);
        shell.set_chat_width(gitterm_core::settings::ChatWidth::Full, cx);
        shell.update_regions(
            |r| {
                r.bottom_height = 250.;
                r.bottom_visible = false;
            },
            cx,
        );
        shell.sidebar_width = 420.;
        shell.resize = Some((false, 0., 360.));
        shell.finish_preference_resize(cx);
        shell.resize = None;
        shell.bottom_outcome(bottom_panel::Outcome::ToggleMirroring, window, cx);
        assert!(!shell.bottom.read(cx).input.mirroring);
        assert!(
            shell
                .workspaces
                .iter()
                .all(|w| w.store.regions.fonts.is_some())
        );
    });
    h2_tests::draw(cx);
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[gpui::test]
fn gap6_terminal_search_targets_main_tab_with_bottom_terminal_focused(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, _, shell, cx) = fixture(cx, false, &Default::default());
    let (main, bottom) = shell.update_in(cx, |shell, window, cx| {
        shell.select_session(1, window, cx);
        let main = shell.active_main_terminal(cx).unwrap();
        shell.local = true;
        let active = shell.active_workspace(cx);
        shell
            .workspaces
            .iter_mut()
            .find(|state| Some(state.workspace.id) == active)
            .unwrap()
            .store
            .terminals = Some(Vec::new());
        shell.new_terminal_at(DockPlacement::Bottom, None, window, cx);
        let state = shell.active(cx);
        let id = bottom_pane_ids(state, cx).into_iter().next().unwrap();
        let pane::PaneContent::Terminal(bottom) = &state.panes[&id].read(cx).content else {
            panic!("bottom terminal")
        };
        (main, bottom.clone())
    });
    // Use a shell without rc files in a temp directory; all text is fixture data.
    main.update(cx, |view, _| {
        view.backend_mut().handle(gitterm_terminal::Command::Write(
            b"printf 'gap6-match\\ngap6-match\\n'\n".to_vec(),
        ))
    });
    bottom.update_in(cx, |view, window, cx| view.focus_handle().focus(window, cx));
    h2_tests::draw(cx);
    cx.simulate_keystrokes("cmd-f");
    h2_tests::draw(cx);
    cx.read(|cx| {
        assert!(main.read(cx).is_find_open());
        assert!(!bottom.read(cx).is_find_open());
    });
    assert!(
        cx.debug_bounds("terminal-find").is_some(),
        "main terminal search was not rendered"
    );
    main.update(cx, |view, cx| view.set_find_query("gap6-match".into(), cx));
    h2_tests::draw(cx);
    cx.simulate_keystrokes("enter");
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(120));
        // The headless platform only redraws invalidated views while the
        // terminal service finishes its background search.
        main.update(cx, |_, cx| cx.notify());
        h2_tests::draw(cx);
        if cx.read(|cx| {
            main.read(cx)
                .backend()
                .renderable_content()
                .find_match
                .is_some()
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "fixture search did not finish");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let first = cx.read(|cx| {
        main.read(cx)
            .backend()
            .renderable_content()
            .find_match
            .as_ref()
            .unwrap()
            .start
    });
    bottom.update_in(cx, |view, window, cx| view.focus_handle().focus(window, cx));
    h2_tests::draw(cx);
    cx.simulate_keystrokes("cmd-g");
    let next = cx.read(|cx| {
        main.read(cx)
            .backend()
            .renderable_content()
            .find_match
            .as_ref()
            .unwrap()
            .start
    });
    assert_ne!(next, first);
    cx.update(|window, cx| window.dispatch_action(Box::new(SearchPrev), cx));
    cx.read(|cx| {
        assert_eq!(
            main.read(cx)
                .backend()
                .renderable_content()
                .find_match
                .as_ref()
                .unwrap()
                .start,
            first
        );
        assert!(!bottom.read(cx).is_find_open());
    });
    cx.simulate_keystrokes("cmd-f");
    cx.read(|cx| assert!(!main.read(cx).is_find_open()));
}

#[gpui::test]
fn gap4_restored_and_resized_height_uses_iced_clamps(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let expected = DesktopSettings {
        console_height: 950.,
        ..Default::default()
    };
    let (root, store, shell, cx) = fixture(cx, true, &expected);
    let path = root.path().join("v6/settings.json");
    let before = std::fs::read(&path).unwrap();
    shell.update(cx, |shell, cx| {
        let restored = bottom_panel::clamp_height(600., shell.bottom.read(cx).input.window_height);
        assert!(
            shell
                .workspaces
                .iter()
                .all(|state| state.store.regions.bottom_height == restored)
        );
        shell.refresh_global_geometry(400., cx);
        assert!(
            shell
                .workspaces
                .iter()
                .all(|state| state.store.regions.bottom_height == 260.)
        );
    });
    store.unwrap().drain().wait().unwrap();
    assert_eq!(
        std::fs::read(path).unwrap(),
        before,
        "window resize alone saved settings"
    );
}

#[gpui::test]
fn gap3_preview_divider_restart_retains_latest_local_width_without_v6_writes(
    cx: &mut TestAppContext,
) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, _, shell, cx) = fixture(cx, false, &Default::default());
    let path = root.path().join("v6/settings.json");
    let before = std::fs::read(&path).unwrap();
    shell.update(cx, |shell, cx| {
        // Only the dragged workspace's layout is saved on release.
        let state = &mut shell.workspaces[1];
        state.store.regions.resize_sidebar(440.);
        state.store.save(&state.dock.read(cx).dump(cx)).unwrap();
    });
    let iced = workspace_config::load_iced_settings_from(&root.path().join("v6"));
    let restored = cx.update(|window, cx| cx.new(|cx| build(root.path(), &iced, window, cx)));
    cx.read(|cx| {
        assert!(
            restored
                .read(cx)
                .workspaces
                .iter()
                .all(|state| state.store.regions.sidebar_width == 440.)
        )
    });
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[gpui::test]
fn gap3_sidebar_release_outside_window_saves_iced_width(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut expected = DesktopSettings::default();
    let (root, _store, _shell, cx) = fixture(cx, true, &expected);
    let divider = cx.debug_bounds("sidebar-divider").unwrap().center();
    cx.simulate_mouse_down(divider, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(
        divider + gpui::point(px(40.), px(0.)),
        gpui::MouseButton::Left,
        gpui::Modifiers::none(),
    );
    let outside =
        cx.update(|window, _| gpui::point(window.viewport_size().width + px(20.), px(20.)));
    cx.simulate_mouse_up(outside, gpui::MouseButton::Left, gpui::Modifiers::none());
    expected.sidebar_width = 400.;
    saved(root.path(), cx, &expected);
}

/// Iced `view_bottom_panel` needs only console_expanded, even with no terminals.
#[gpui::test]
fn tru274_item6_live_empty_bottom_panel_follows_shared_settings(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let settings = DesktopSettings {
        console_expanded: true,
        console_height: 200.,
        ..Default::default()
    };
    let (root, _store, shell, cx) = fixture(cx, true, &settings);
    assert!(
        cx.debug_bounds("standalone-bottom-panel").is_some(),
        "fresh Live panel"
    );
    shell.update(cx, |shell, cx| {
        for state in &mut shell.workspaces {
            state.store.regions.bottom_opened = false;
            state.store.regions.bottom_visible = false;
            state.store.regions.bottom_height = 380.;
            state.store.save(&state.dock.read(cx).dump(cx)).unwrap();
        }
    });
    let iced = workspace_config::load_iced_settings_from(&root.path().join("v6"));
    let restored = cx.update(|window, cx| cx.new(|cx| build(root.path(), &iced, window, cx)));
    restored.update_in(cx, |shell, window, cx| {
        for index in 0..shell.workspaces.len() {
            shell.select_workspace(index, window, cx);
            shell.refresh_bottom_panel(window, cx);
            let input = &shell.bottom.read(cx).input;
            assert!(
                input.visible(),
                "shared expanded overrides stale bottom_opened"
            );
            assert_eq!(input.panel_height(), 200.);
            assert!(
                input.tabs.is_empty(),
                "empty panel must not create a terminal"
            );
            assert_eq!(
                input
                    .controls(false)
                    .iter()
                    .map(|c| c.label.as_str())
                    .collect::<Vec<_>>(),
                ["▼", "+", "", "Mirror:off"]
            );
        }
        shell.open_bottom_terminal(window, cx);
        shell.refresh_bottom_panel(window, cx);
        assert!(!shell.bottom.read(cx).input.visible());
    });
    let mut collapsed = settings;
    collapsed.console_expanded = false;
    saved(root.path(), cx, &collapsed);
    assert_eq!(
        bottom_panel::EMPTY_MESSAGE,
        "Press + for a terminal, or ▶ to run a repo's command"
    );
}
