// Included in live_writes so HOME, provider history and V6 state are temporary.
#[gpui::test]
fn golive_shell_startup_with_root_focuses_restored_chat_composer(cx: &mut TestAppContext) {
    use gpui::Focusable as _;
    if child("golive_shell_startup_with_root_focuses_restored_chat_composer") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let projects =
        PathBuf::from(std::env::var_os("HOME").unwrap()).join(".claude/projects/placeholder");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(
        projects.join("placeholder-focus-chat.jsonl"),
        json!({"type":"user", "cwd":git.repo, "timestamp":"2026-01-01T00:00:00Z",
            "message":{"content":"Placeholder focus fixture"}})
        .to_string()
            + "\n",
    )
    .unwrap();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{
            "dir":git.repo, "tab_kind":"agent", "session_uid":"placeholder-focus",
            "chat_session_id":"placeholder-focus-chat",
            "agent_config":{"backend":"claude","model":"default"}
        }]),
        json!([]),
    );
    let (host, _) = golive19_start(&fixture, cx);
    cx.update(|cx| {
        gpui_component::init(cx);
        cx.set_global(crate::task_host::GpuiTaskHost(host.clone()));
        crate::chat::policy::install_live(host.read(cx).host().services().clone(), cx).unwrap();
    });
    let mut store = crate::preview::tests::guarded_store(fixture.roots.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, &fixture.iced);
    let settings = crate::workspace_config::load_iced_settings_from(&fixture.iced);
    let (root, cx) = cx.add_window_view(|window, cx| {
        // Match run: restore LocalData in Live mode, apply startup focus, then wrap in Root.
        let shell = cx.new(|cx| {
            let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
            let mut shell = crate::Shell::with_owner_settings(
                std::rc::Rc::new(crate::data::LocalData(owner.clone())),
                owner,
                fixture.roots.root(),
                true,
                &settings,
                window,
                cx,
            )
            .unwrap();
            shell.sync_git_visibility(false, cx);
            shell
        });
        shell.update(cx, |shell, cx| {
            if !shell.focus_active_chat_composer(window, cx) {
                shell.focus_handle(cx).focus(window, cx);
            }
        });
        gpui_component::Root::new(shell, window, cx)
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
    let shell = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<crate::Shell>().unwrap()
    });
    let view = shell.update_in(cx, |shell, window, cx| {
        assert!(shell.live_chat_enabled(cx));
        assert!(
            shell.owner.read(cx).error.is_none(),
            "{:?}",
            shell.owner.read(cx).error
        );
        let pane = shell.active_chat_pane(cx).expect("restored active chat");
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("Live must restore the hosted chat, not the SampleData ChatView");
        };
        let view = chat.read(cx).test_view();
        assert!(
            view.read(cx).composer_focus_handle(cx).is_focused(window),
            "restored Live composer must retain focus after Root and deferred startup work"
        );
        view
    });

    // Restore reuses the mounted view; subsequent history refresh preserves user focus.
    shell.update_in(cx, |shell, window, cx| {
        let workspace = shell.active(cx).workspace.id;
        shell.restore_live_workspace(workspace, true, window, cx);
        shell.focus.focus(window, cx);
        shell.load_active_iced_history(false, window, cx);
    });
    cx.run_until_parked();
    shell.update_in(cx, |shell, window, cx| {
        assert!(shell.focus.is_focused(window));
        let pane = shell.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            unreachable!();
        };
        assert_eq!(chat.read(cx).test_view(), view);
        let session = shell.active(cx).active_session.unwrap();
        shell.select_session_id(session, window, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(view.read(cx).composer_focus_handle(cx).is_focused(window));
    });
    wait_until(cx, |cx| {
        shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending)
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.focus.focus(window, cx);
        shell.select_workspace_id(shell.active(cx).workspace.id, window, cx);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert!(view.read(cx).composer_focus_handle(cx).is_focused(window));
    });
    host.update(cx, |host, cx| host.quit(cx));
}
