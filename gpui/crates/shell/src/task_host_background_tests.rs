// Included with the agent mirror fixture.
#[gpui::test]
fn work_index_keeps_the_agent_conversation_links(cx: &mut TestAppContext) {
    if child("work_index_keeps_the_agent_conversation_links") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (_chats, _) = open_live_caller(&fixture, &git, cx);
    let mut task = task_at("linked", TaskLifecycle::Ready, &git.worktree);
    task.sessions.push(req(json!({
        "task_session_id": "saved-agent-session",
        "label": "Placeholder title",
        "conversation": {"backend": "claude", "session_id": "placeholder-open"},
        "created_at": task.created_at,
        "updated_at": task.updated_at
    })));
    fixture.write_iced(vec![task.clone()], vec![]);
    let saved = cx.read(|cx| {
        cx.global::<crate::work_sidebar::IcedWorkSource>()
            .workspaces[0]
            .clone()
    });
    std::fs::write(
        fixture.iced.join("workspaces.json"),
        serde_json::to_vec(&json!({"active_workspace": 0, "workspaces": [saved]})).unwrap(),
    )
    .unwrap();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake, cx);
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(host.clone())));
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
            link_generation: "fixture-link".into(),
        })
        .unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    peer.workers
        .send(Ok(MirrorSnapshot {
            revision: 1,
            store_revision: 1,
            store_path: fixture.source().to_string_lossy().into_owned(),
            ..Default::default()
        }))
        .unwrap();
    mirror_wait(cx, |cx| {
        host.read_with(cx, |host, _| host.test_worker_revision() == Some(1))
    });
    let before = std::fs::read(fixture.source()).unwrap();
    let home = fixture.iced.parent().unwrap().join("home");
    let source = cx.read(|cx| crate::data::TaskSource::resolve(&fixture.iced, cx));
    let data = crate::data::IcedWorkData::read_with_progress(
        &fixture.iced,
        &source,
        Some(&home),
        1,
        &saved,
        gitterm_core::work::summary::Focus::Latest,
        None,
        true,
        |_| {},
    )
    .unwrap();
    let sidebar = cx.new(|_| crate::work_sidebar::task_host_index_fixture::seed(data));
    sidebar.update(cx, |sidebar, cx| sidebar.load(true, cx));
    wait_until(cx, |cx| {
        sidebar.read_with(cx, |sidebar, _| sidebar.has_loaded())
    });
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    host.read_with(cx, |host, _| {
        assert_eq!(
            host.host()
                .store()
                .as_ref()
                .unwrap()
                .get("linked")
                .unwrap()
                .sessions,
            task.sessions
        );
    });
    host.update(cx, |host, cx| host.quit(cx));
}
