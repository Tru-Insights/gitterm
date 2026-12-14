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
            let shell = crate::Shell::with_owner_settings(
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
        shell.load_active_iced_history(window, cx);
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

/// Exercise the host events and real shell adoption, including deferred saves
/// and terminal output, while the coordinator's composer owns keyboard focus.
#[gpui::test]
fn tru274_chat_launches_preserve_composer_and_ui_launch_selects_worker(cx: &mut TestAppContext) {
    use gpui::Focusable as _;
    if child("tru274_chat_launches_preserve_composer_and_ui_launch_selects_worker") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"tab_kind":"agent","session_uid":"gpui-274-1",
            "agent_config":{"backend":"claude","model":"default"}}]),
        json!([]),
    );
    let (host, sender) = golive19_start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    vcx.run_until_parked();
    fake.prepare_recorder(&host, vcx);
    host.update(vcx, |h, _| {
        let record = h.terminal_spec_hook.take().unwrap();
        h.terminal_spec_hook = Some(Box::new(move |spec| {
            if spec.env.contains_key("GITTERM_STARTUP_CMD") {
                record(spec);
            }
        }));
    });
    let (workspace, selected, composer, caller, dock) = shell.update_in(vcx, |s, window, cx| {
        assert!(s.focus_active_chat_composer(window, cx));
        let state = s.active(cx);
        let pane = s.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("expected coordinator chat");
        };
        (
            state.workspace.id,
            state.active_session.unwrap(),
            chat.read(cx).test_view().read(cx).composer_focus_handle(cx),
            pane.read(cx).session.as_ref().unwrap().session_uid.clone(),
            serde_json::to_value(state.dock.read(cx).dump(cx)).unwrap(),
        )
    });
    let _agent = register_fixture_claude(&host, &fixture, &caller, &git.repo, vcx);
    let servers = host.read_with(vcx, |h, _| h.claude_mcp_servers(&caller));
    let assert_background = |vcx: &mut gpui::VisualTestContext, count| {
        wait_until(vcx, |cx| {
            shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        vcx.run_until_parked();
        shell.update_in(vcx, |s, window, cx| {
            let state = s.active(cx);
            assert_eq!(state.workspace.id, workspace);
            assert_eq!(state.active_session, Some(selected));
            assert_eq!(state.sessions.len(), count);
            assert_eq!(
                serde_json::to_value(state.dock.read(cx).dump(cx)).unwrap(),
                dock
            );
            assert!(composer.is_focused(window), "worker stole composer focus");
        });
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.iced.join("workspaces.json")).unwrap())
                .unwrap();
        assert_eq!(saved["workspaces"][0]["active_tab"], 0);
    };

    let task_number = std::cell::Cell::new(0);
    let create_task = |vcx: &mut gpui::VisualTestContext| {
        task_number.set(task_number.get() + 1);
        dispatch_as(vcx, &sender, TaskControlOperation::Create(req(json!({
            "title":format!("Placeholder task {}", task_number.get()),
            "objective":"Placeholder objective", "repository_path":git.repo, "issue_key":"TRU-274"
        }))), Some(&caller)).unwrap()
    };

    // task_launch_session, including a plain terminal rather than a preset.
    let task = create_task(vcx);
    dispatch_as(
        vcx,
        &sender,
        TaskControlOperation::LaunchSession(req(json!({
            "task_id":task["task_id"]
        }))),
        Some(&caller),
    )
    .unwrap();
    assert_background(vcx, 2);

    // delegate_task uses its own shared-launch caller after worktree preparation.
    let delegated = dispatch_as(
        vcx,
        &sender,
        TaskControlOperation::DelegateTask(req(json!({
            "title":"Placeholder worker","objective":"Placeholder objective","repo":git.repo,
            "preset_name":"Codex","issue_key":"TRU-274"
        }))),
        Some(&caller),
    )
    .unwrap();
    assert_eq!(delegated["queued"], false, "{delegated}");
    wait_until(vcx, |_| fake.file("ready", 1).exists());
    assert_background(vcx, 3);

    // task_create_batch itself creates no tab; its subsequent launches use MCP.
    let env = |key: &str| {
        servers[0]
            .env
            .iter()
            .find(|(name, _)| name == key)
            .unwrap()
            .1
            .clone()
    };
    let endpoint = env(gitterm_core::task_mcp::TASK_MCP_URL_ENV);
    let token = env(gitterm_core::task_mcp::TASK_MCP_TOKEN_ENV);
    let repo = git.repo.clone();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let client = McpClient::connect(&endpoint, &token);
        send.send(client.call("task_create_batch", json!({"tasks":[{
            "title":"Placeholder batch","objective":"Placeholder objective","repository_path":repo
        }]}))).unwrap();
    });
    let batch = pump_until(vcx, &receive);
    let row = &batch["structuredContent"]["results"][0];
    assert_eq!(row["ok"], true, "{batch}");
    assert_background(vcx, 3);
    dispatch_as(
        vcx,
        &sender,
        TaskControlOperation::LaunchSession(req(json!({
            "task_id":row["task"]["task_id"]
        }))),
        Some(&caller),
    )
    .unwrap();
    assert_background(vcx, 4);

    // A queue promotion stays behind the coordinator too.
    let queued = create_task(vcx);
    fresh_limits(&fixture, true);
    host.update(vcx, |h, _| h.test_reset_plan_limits(&fixture.iced));
    assert_eq!(
        dispatch_as(
            vcx,
            &sender,
            TaskControlOperation::LaunchSession(req(
                json!({"task_id":queued["task_id"],"preset_name":"Claude"})
            )),
            Some(&caller)
        )
        .unwrap()["queued"],
        true
    );
    assert_background(vcx, 4);
    fresh_limits(&fixture, false);
    host.update(vcx, |h, cx| {
        h.test_reset_plan_limits(&fixture.iced);
        h.live_worker_tick(cx);
    });
    wait_until(vcx, |_| fake.file("ready", 2).exists());
    assert_background(vcx, 5);

    // review_request and consult_request are headless and emit no terminal tabs.
    for operation in [
        TaskControlOperation::RequestReview(req(
            json!({"target":"uncommitted","checkout":git.repo,"model":"placeholder"}),
        )),
        TaskControlOperation::RequestConsult(req(
            json!({"brief":"Placeholder advice","checkout":git.repo,"model":"placeholder"}),
        )),
    ] {
        let result = dispatch_as(vcx, &sender, operation, Some(&caller)).unwrap();
        let id = result["delegation_id"].as_str().unwrap();
        wait_until(vcx, |cx| {
            host.read_with(cx, |h, _| {
                h.host()
                    .store()
                    .as_ref()
                    .unwrap()
                    .delegation(id)
                    .unwrap()
                    .status
                    .is_final()
            })
        });
        assert_background(vcx, 5);
    }

    // The UI entry point still selects the new worker and gives it keyboard focus.
    let ui = create_task(vcx);
    host.update(vcx, |h, cx| {
        h.launch_from_ui(ui["task_id"].as_str().unwrap(), None, cx)
    })
    .unwrap();
    wait_until(vcx, |cx| {
        shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
    });
    vcx.run_until_parked();
    shell.update_in(vcx, |s, window, cx| {
        let state = s.active(cx);
        assert_eq!(state.sessions.len(), 6);
        let active = state.active_session.unwrap();
        assert_ne!(active, selected);
        let pane = &state.panes[&crate::session_pane_id(active)];
        assert_eq!(
            pane.read(cx).session.as_ref().unwrap().task_id.as_deref(),
            ui["task_id"].as_str()
        );
        assert!(pane.read(cx).focus_handle(cx).is_focused(window));
        assert!(!composer.is_focused(window));
    });
    host.update(vcx, |h, cx| h.quit(cx));
}
