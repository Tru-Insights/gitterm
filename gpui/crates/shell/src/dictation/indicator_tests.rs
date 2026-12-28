use super::*;
use gpui_component::WindowExt as _;

fn fixture_app(root: &Path, dark: bool, cx: &mut App) {
    cx.set_global(safe_mode::SafeMode(true));
    gpui_component::init(cx);
    crate::theme::apply(dark, None, cx);
    install_app_menus(cx);
    let services = gitterm_core::preview::service::ServiceContext::production(
        &root.join("live"),
        "dictation-placement-fixture",
    )
    .unwrap();
    chat::policy::install_live(services, cx).unwrap();
}

fn fixture_window(root: &Path, window: &mut Window, cx: &mut Context<Root>) -> Root {
    let source = root.join("iced");
    let work = root.join("repairs");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("workspaces.json"),
        serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{
                "name": "GitTerm",
                "workspace_uid": "dictation-workspace",
                "abbrev": "GT",
                "color": "peach",
                "dir": work,
                "repos": [work],
                "tabs": []
            }]
        })
        .to_string(),
    )
    .unwrap();
    let settings = workspace_config::load_iced_settings_from(&source);
    let mut store = preview::tests::guarded_store(&root.join("preview"));
    let model = workspace_config::load_iced_workspaces_from(&mut store, &source);
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
    let shell = cx.new(|cx| {
        let mut shell = Shell::with_owner_settings(
            Rc::new(data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            &settings,
            window,
            cx,
        )
        .unwrap();
        shell.usage_home = Some(root.to_path_buf());
        shell
    });
    let view = crate::dictation::mount(shell, cx);
    Root::new(view, window, cx)
}

fn settings(shell: &Entity<Shell>, window: &mut Window, cx: &mut App) {
    shell.update(cx, |shell, cx| {
        let id = shell.active_workspace(cx).unwrap();
        shell.open_settings_sheet(id, window, cx);
        assert!(shell.settings_sheet.is_some());
    });
}

#[gpui::test]
fn dictation_indicator_clears_for_sheets_menus_dialogs_and_covers(cx: &mut TestAppContext) {
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let root = tempfile::tempdir().unwrap();
    cx.update(|cx| fixture_app(root.path(), true, cx));
    let (view, cx) = cx.add_window_view(|window, cx| fixture_window(root.path(), window, cx));
    let shell = view.read_with(cx, |view, cx| {
        crate::dictation::shell_from_root(view.view(), cx)
    });
    cx.simulate_resize(size(px(1400.), px(860.)));
    let fixture = Fixture::attach(&shell, cx);
    let position = shell.read_with(cx, |shell, _| shell.dictation.position());
    // Use a real clickable install state to detect stray indicator hitboxes.
    fixture
        .agent
        .set_status(DictationState::ModelMissing, |status| {
            status.install_bytes = 148_000_000;
        });
    settle(cx, |cx| {
        matches!(notice(&shell, cx), Notice::InstallModel { .. })
    });
    let draw = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    };
    draw(cx);
    let click_point = cx.debug_bounds("pstrip-mic").unwrap().center();
    assert!(position.visible());
    cx.update(|window, cx| settings(&shell, window, cx));
    draw(cx);
    assert!(cx.debug_bounds("settings-card").is_some());
    assert!(cx.debug_bounds("pstrip-mic").is_none());
    assert!(!position.visible());
    cx.simulate_click(click_point, gpui::Modifiers::none());
    assert!(!fixture.agent.saw("install"));
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(position.visible());

    let menu = cx.debug_bounds("pstrip-more").unwrap();
    cx.simulate_click(menu.center(), gpui::Modifiers::none());
    draw(cx);
    assert!(cx.debug_bounds("pstrip-more-list").is_some());
    assert!(cx.debug_bounds("pstrip-mic").is_none());
    assert!(!position.visible());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(position.visible());

    cx.update(|window, cx| {
        window.open_dialog(cx, |dialog, _, _| dialog.title("Dictation fixture"))
    });
    draw(cx);
    assert!(!position.visible());
    cx.update(|window, cx| window.close_dialog(cx));
    draw(cx);
    assert!(position.visible());

    shell.update_in(cx, |shell, window, cx| shell.open_task_switcher(window, cx));
    draw(cx);
    assert!(!position.visible());
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(position.visible());
    assert!(!fixture.agent.saw("install"));
}

#[::core::prelude::v1::test]
#[ignore = "exports full GitTerm windows through the offscreen Metal renderer"]
fn render_dictation_in_shell_offscreen() {
    let output = PathBuf::from(std::env::var_os("GITTERM_STAGE9_DICTATION_RENDER_DIR").unwrap());
    for (theme, dark) in [("light", false), ("dark", true)] {
        let root = tempfile::tempdir().unwrap();
        let mut cx = gpui::HeadlessAppContext::with_platform(
            Arc::new(gpui_apple::AppleTextSystem::new()),
            Arc::new(()),
            || {
                Ok(Some(Box::new(
                    gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
                )))
            },
        );
        cx.update(|cx| fixture_app(root.path(), dark, cx));
        let window = cx
            .open_window(size(px(1440.), px(900.)), |window, cx| {
                cx.new(|cx| fixture_window(root.path(), window, cx))
            })
            .unwrap();
        // Kept-take failures from record_and_deliver, including replay admission,
        // terminal delivery, and every typed failure returned by the agent.
        let retries = [
            ("retry-off", Notice::Off),
            ("retry-no-model", Notice::ModelMissing),
            ("retry-model-error", Notice::ModelIncompatible),
            ("retry-model-setup", Notice::Preparing),
            ("retry-mic-busy", Notice::Busy),
            ("retry-mic-timeout", Notice::MicTimeout),
            ("retry-stalled", Notice::Stalled),
            ("retry-audio-error", Notice::InvalidAudio),
            ("retry-time-limit", Notice::TooLong),
            ("retry-updating", Notice::Updating),
            ("retry-recognition", Notice::Recognition),
            ("retry-agent-timeout", Notice::AgentTimeout),
            ("retry-update-agent", Notice::UpdateAgent),
            ("retry-interrupted", Notice::Interrupted),
            ("retry-result-timeout", Notice::ResultTimeout),
            ("retry-terminal-write", Notice::TerminalWrite),
        ]
        .map(|(name, reason)| (name, Notice::Retry(Box::new(reason))));
        let states = [
            ("plain", Notice::Idle),
            ("recording", Notice::Recording(true)),
        ]
        .into_iter()
        .chain(retries)
        .chain([("settings", Notice::Recording(true))]);
        for (state, notice) in states {
            let anchor = cx
                .update_window(window.into(), |view, window, cx| {
                    let root = view.downcast::<Root>().ok().unwrap();
                    let shell = crate::dictation::shell_from_root(root.read(cx).view(), cx);
                    let anchor = shell.read(cx).dictation.position();
                    shell.update(cx, |shell, cx| {
                        if matches!(notice, Notice::Retry(_)) {
                            *shell.dictation.control.lock().unwrap() = Some(rpc::Control::new());
                        }
                        shell.dictation.show(notice, cx);
                    });
                    if state == "settings" {
                        settings(&shell, window, cx);
                    }
                    anchor
                })
                .unwrap();
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            assert_eq!(anchor.visible(), state != "settings");
            cx.capture_screenshot(window.into())
                .unwrap()
                .save(output.join(format!("{theme}-{state}.png")))
                .unwrap();
        }
    }
}
