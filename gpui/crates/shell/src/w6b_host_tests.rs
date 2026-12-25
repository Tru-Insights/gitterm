// Included in the existing subprocess fixture: synthetic HOME before services start.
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
