// Included in the existing subprocess fixture: synthetic HOME before services start.
#[gpui::test]
fn w6b_ev329_usage_refresh_saves_codex_reading_with_iced_bytes(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("w6b_ev329_usage_refresh_saves_codex_reading_with_iced_bytes") { return; }
    cx.background_executor.allow_parking();
    let (fixture, _git) = fixture();
    cx.update(gpui_component::init);
    let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
    let desktop = gitterm_core::desktop_store::DesktopStore::with_lock(lock.clone()).unwrap();
    let services = Arc::new(ServiceContext::production(&fixture.iced, "placeholder").unwrap().for_gpui_live());
    let (config, _) = fixture.config();
    let owner = cx.update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx)).unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone())));
    let sessions = gitterm_core::limits::local_codex_sessions().unwrap();
    std::fs::create_dir_all(&sessions).unwrap();
    let at = chrono::Utc::now().timestamp();
    let event = json!({"timestamp":chrono::DateTime::from_timestamp(at,0).unwrap().to_rfc3339(),"type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":42,"window_minutes":300,"resets_at":at+3600}}}});
    std::fs::write(sessions.join("rollout-placeholder.jsonl"), format!("{event}\n")).unwrap();
    let (shell, visual) = caller_shell(&fixture, &owner, cx);
    shell.update(visual, |shell, cx| shell.usage_intent(crate::usage::UsageIntent::Refresh, cx));
    let path = gitterm_core::plan_limits::PlanLimitsFile::path_in(&fixture.iced);
    for _ in 0..100 { visual.run_until_parked(); if path.is_file() { break; } std::thread::sleep(Duration::from_millis(10)); }
    assert!(path.is_file(), "Usage Refresh must save its observation");
    let actual = gitterm_core::plan_limits::PlanLimitsFile::load(&path);
    assert_eq!(actual.codex.as_ref().unwrap().windows[0].used_percent, Some(42.));
    let expected = fixture.iced.join("iced-limits.json");
    actual.save(&expected).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), std::fs::read(expected).unwrap());
    owner.update(visual, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn w6b_bg104_remote_turn_limits_do_not_replace_local_limits(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("w6b_bg104_remote_turn_limits_do_not_replace_local_limits") { return; }
    cx.background_executor.allow_parking();
    let (fixture, _git) = fixture();
    let (owner, _) = start(&fixture, cx);
    let (shell, visual) = caller_shell(&fixture, &owner, cx);
    let view = add_caller_chat(&shell, &owner, &fixture, visual);
    let mut saved: gitterm_core::workspace_config::WorkspaceConfig = serde_json::from_value(json!({"name":"Placeholder","dir":"/placeholder/repo","color":"blue","abbrev":"P","tabs":[]})).unwrap();
    // Use the typed location contract; no transport is attached or called.
    saved.location = Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { remote_id: "fixture-mac".into(), workspace_id: "placeholder-workspace".into(), root: "/placeholder/repo".into() });
    let source_owner = visual.update(|_, cx| {
        let mut store = crate::workspace_config::WorkspaceStore::new(&fixture.iced);
        let catalog = crate::workspace_config::IcedCatalog::from_document(&fixture.iced,
            gitterm_core::workspace_config::WorkspacesFile { workspaces: vec![saved.clone()], ..Default::default() });
        let model = crate::workspace_status::WorkspaceStatus::from_iced(&catalog);
        store.iced = Some(catalog);
        cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx))
    });
    let _subscription = visual.update(|_, cx| crate::task_host::forward_turn_ends(&view, cx));
    view.update(visual, |view, cx| view.bind_tab_context(crate::WorkspaceId::fixture(1), crate::SessionId::fixture(1), cx));
    let reading = gitterm_core::chat::types::RateLimitReading { observed_at: chrono::Utc::now().timestamp(), info: json!({"status":"allowed","rateLimitType":"five_hour","utilization":0.42,"resetsAt":4_000_000_000i64}) };
    view.update(visual, |_, cx| cx.emit(crate::chat::TurnEnded(Some(reading.clone()))));
    visual.run_until_parked();
    owner.read_with(visual, |owner, _| assert!(owner.chrome_plan_limits().unwrap().claude.is_none()));
    saved.location = None;
    source_owner.update(visual, |owner, _| owner.set_iced_workspaces_for_test(vec![saved], 0));
    view.update(visual, |_, cx| cx.emit(crate::chat::TurnEnded(Some(reading))));
    visual.run_until_parked();
    owner.read_with(visual, |owner, _| assert!(owner.chrome_plan_limits().unwrap().claude.is_some()));
    owner.update(visual, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn w6b_bg124_local_routes_follow_active_workspace_document_roots(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("w6b_bg124_local_routes_follow_active_workspace_document_roots") { return; }
    cx.background_executor.allow_parking();
    let (fixture, _git) = fixture();
    let (host, _) = start(&fixture, cx);
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(host.clone())));
    let (root, shell, visual) = crate::h5_tests::fixture(cx);
    shell.update(visual, |shell, cx| shell.sync_git_visibility(false, cx));
    let log = host.read_with(visual, |host, _| host.log_state().unwrap().clone());
    let roots = gitterm_core::workspace_config::document_roots(&root.path().join("work"));
    assert_eq!(*log.plans_dir.read().unwrap(), Some(roots.0));
    assert_eq!(*log.docs_dir.read().unwrap(), Some(roots.1));
    host.update(visual, |host, cx| host.quit(cx));
}
