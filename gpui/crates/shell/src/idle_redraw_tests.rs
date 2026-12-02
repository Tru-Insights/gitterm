//! Real Shell adoption/attention wiring, deterministic terminal, no native app or PTY.
use super::*;
use gpui::TestAppContext;
use std::{cell::Cell, time::Duration};

thread_local! {
    pub(super) static SHELL_RENDERS: Cell<usize> = const { Cell::new(0) };
    pub(super) static SIDEBAR_RENDERS: Cell<usize> = const { Cell::new(0) };
}

#[gpui::test]
fn maintenance_notifies_only_when_status_collection_starts(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let now = Instant::now();
    let owner = cx.new(|cx| {
        let mut model = WorkspaceStatus::default();
        let workspace = model.add("/placeholder/work".into(), now);
        model.dispatch(Intent::Activate(workspace), now);
        model.workspaces[0].status.last_poll = now;
        WorkspaceOwner::new(model, None, cx)
    });
    let notifies = Rc::new(Cell::new(0));
    let count = notifies.clone();
    let _observer = cx.update(|cx| cx.observe(&owner, move |_, _| count.set(count.get() + 1)));
    owner.update(cx, |owner, cx| {
        owner.dispatch(Intent::Maintenance { focused: true }, now, cx);
    });
    assert_eq!(notifies.get(), 0, "scheduling alone has no visible change");
    let due = now + Duration::from_secs(5);
    owner.update(cx, |owner, cx| {
        owner.dispatch(Intent::Maintenance { focused: true }, due, cx);
        assert!(owner.model.workspaces[0].status.git_status_loading);
    });
    assert_eq!(notifies.get(), 1, "the loading edge must still publish");
    owner.update(cx, |owner, cx| {
        owner.dispatch(Intent::Maintenance { focused: true }, due, cx);
    });
    assert_eq!(notifies.get(), 1, "an in-flight collection is unchanged");
}

#[gpui::test]
fn idle_live_shell_with_hidden_terminal_chat_and_sidebar_stops_notifying(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h5_tests::fixture(cx);
    cx.update(|_, cx| {
        chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                &root.path().join("live"),
                "placeholder-idle",
            )
            .unwrap()
            .for_gpui_live(),
            cx,
        )
        .unwrap();
    });
    let terminal = shell.update_in(cx, |shell, window, cx| {
        // Match task-host adoption, including its Shell observer. Leave the
        // terminal hidden behind the chat, as a background worker would be.
        let state = shell.active(cx);
        let pane = state.panes[&session_pane_id(state.sessions[0].id)].clone();
        let terminal = cx.new(|cx| {
            gitterm_terminal::TerminalView::new_deferred(Default::default(), Default::default(), cx)
        });
        let subscription = adopt_view(
            &pane,
            terminal.clone(),
            sessions::fresh_target(),
            window,
            cx,
        );
        shell._subscriptions.push(subscription);
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(notifications::Notifications::new(Instant::now()));
        });
        shell.new_claude_chat(None, window, cx);
        shell.sync_notification_panes(cx);
        terminal
    });
    let _attention_clock = shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |_, cx| notifications::start(cx))
    });
    for _ in 0..5 {
        h2_tests::draw(cx);
        cx.executor().advance_clock(Duration::from_millis(20));
    }
    shell.read_with(cx, |shell, cx| {
        assert!(shell.active_chat_pane(cx).is_some());
        assert!(shell.live_chat_enabled(cx));
        assert!(!shell.work_sidebars.is_empty());
        assert!(shell.owner.read(cx).notifications.is_some());
    });
    assert!(cx.debug_bounds("work-sidebar").is_some());
    let notifies = Rc::new(Cell::new(0));
    let count = notifies.clone();
    let _observer = cx.update(|_, cx| cx.observe(&shell, move |_, _| count.set(count.get() + 1)));

    // One real grid mutation must publish once even though this view never
    // paints. Its stale render snapshot must not become a 60Hz Shell clock.
    terminal.update(cx, |view, _| view.backend_mut().clear_screen());
    cx.executor().advance_clock(Duration::from_millis(20));
    h2_tests::draw(cx);
    assert!(
        notifies.get() > 0,
        "adopted terminal changes still reach Shell"
    );
    notifies.set(0);
    for _ in 0..300 {
        cx.executor().advance_clock(Duration::from_millis(20));
        h2_tests::draw(cx);
    }
    assert_eq!(notifies.get(), 0, "idle Shell notifications in six seconds");
    terminal.update(cx, |view, _| view.backend_mut().clear_screen());
    cx.executor().advance_clock(Duration::from_millis(20));
    h2_tests::draw(cx);
    assert!(
        notifies.get() > 0,
        "later terminal changes still reach Shell"
    );
}

/// Wall time drives displayed labels; the executor drives production timers.
/// Draw only on GPUI frame demand, never manufacture idle redraws.
#[gpui::test]
fn live_like_running_roster_idle_measurement(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h5_tests::fixture(cx);
    cx.update(|_, cx| {
        chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                &root.path().join("live"),
                "placeholder-idle",
            )
            .unwrap()
            .for_gpui_live(),
            cx,
        )
        .unwrap();
    });
    let terminal = shell.update_in(cx, |shell, window, cx| {
        // Match task-host adoption, including its Shell observer. Leave the
        // terminal hidden behind the chat, as a background worker would be.
        let state = shell.active(cx);
        let pane = state.panes[&session_pane_id(state.sessions[0].id)].clone();
        let terminal = cx.new(|cx| {
            gitterm_terminal::TerminalView::new_deferred(Default::default(), Default::default(), cx)
        });
        let subscription = adopt_view(
            &pane,
            terminal.clone(),
            sessions::fresh_target(),
            window,
            cx,
        );
        shell._subscriptions.push(subscription);
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(notifications::Notifications::new(Instant::now()));
        });
        shell.new_claude_chat(None, window, cx);
        shell.sync_notification_panes(cx);
        terminal
    });
    let _attention_clock = shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |_, cx| notifications::start(cx))
    });
    for _ in 0..5 {
        h2_tests::draw(cx);
        cx.executor().advance_clock(Duration::from_millis(20));
    }
    shell.read_with(cx, |shell, cx| {
        assert!(shell.active_chat_pane(cx).is_some());
        assert!(shell.live_chat_enabled(cx));
        assert!(!shell.work_sidebars.is_empty());
        assert!(shell.owner.read(cx).notifications.is_some());
    });
    assert!(cx.debug_bounds("work-sidebar").is_some());
    let chat = shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("chat")
        };
        chat.clone()
    });
    chat.update(cx, |pane, cx| {
        let rows = (0..3)
            .map(|index| gitterm_gpui_chat::model::roster::RosterEntry {
                id: format!("placeholder-worker-{index}"),
                name: "Worker".into(),
                model: "placeholder".into(),
                checkout: "/placeholder/worktree".into(),
                activity: String::new(),
                state: gitterm_gpui_chat::model::roster::WorkerState::Running,
                started_at_ms: Some(chrono::Utc::now().timestamp_millis() as u64 - 120_000),
                ended_at_ms: None,
                duration_ms: None,
                tokens: None,
                sequence: 0,
            })
            .collect();
        pane.test_view()
            .update(cx, |view, cx| view.set_roster(rows, cx));
    });
    h2_tests::draw(cx);
    let notifies = Rc::new(Cell::new(0));
    let count = notifies.clone();
    let _observer = cx.update(|_, cx| cx.observe(&shell, move |_, _| count.set(count.get() + 1)));

    let _terminal = terminal;
    SHELL_RENDERS.set(0);
    SIDEBAR_RENDERS.set(0);
    let measured = std::time::Instant::now();
    let mut per_second = Vec::new();
    let mut previous = 0;
    for step in 0..300 {
        std::thread::sleep(Duration::from_millis(20));
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked(); // TestPlatform draws automatically on frame demand.
        if step % 50 == 49 {
            let rendered = SHELL_RENDERS.get();
            per_second.push(rendered - previous);
            previous = rendered;
        }
    }
    eprintln!(
        "TRU-274 six seconds: window draws (Shell render entries)={:?}, shell_notifies={}, shell_renders={}, sidebar_renders={}",
        per_second,
        notifies.get(),
        SHELL_RENDERS.get(),
        SIDEBAR_RENDERS.get()
    );
    assert_eq!(notifies.get(), 0);
    assert!(
        SHELL_RENDERS.get() <= measured.elapsed().as_secs() as usize + 2,
        "one draw per displayed wall second, allowing boundary frames"
    );
    assert_eq!(
        SIDEBAR_RENDERS.get(),
        0,
        "clock ticks reuse the sidebar's layout and paint"
    );
    measure_fixture_files(&root.path().join("iced"));
}

fn measure_fixture_files(source: &std::path::Path) {
    use gitterm_core::{chat_facts, file_read_cache::ReadCache, merge_plan, prs, tasks};
    use std::sync::Arc;
    let mut file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap()).unwrap();
    file.workspaces[0].chats = vec!["placeholder-chat".into()];
    std::fs::write(
        source.join("workspaces.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();
    std::fs::write(
        source.join("tasks.json"),
        serde_json::to_vec(&tasks::TaskStoreDocument::default()).unwrap(),
    )
    .unwrap();
    let facts_dir = chat_facts::facts_dir(source);
    std::fs::create_dir_all(&facts_dir).unwrap();
    let facts = chat_facts::facts_path(
        &facts_dir,
        gitterm_core::chats::ChatBackend::Claude,
        "placeholder-chat",
    )
    .unwrap();
    std::fs::write(
        facts,
        serde_json::to_vec(&chat_facts::ChatFacts::default()).unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(merge_plan::plans_dir(source)).unwrap();
    std::fs::write(
        merge_plan::plan_path(&merge_plan::plans_dir(source), "placeholder-chat").unwrap(),
        serde_json::to_vec(&merge_plan::MergePlan {
            root_chat_id: "placeholder-chat".into(),
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    prs::WatchFile::default()
        .save(&prs::WatchFile::path_in(source))
        .unwrap();
    std::fs::write(source.join("remote-agents.json"), b"{}").unwrap();
    let saved_round = || {
        workspace_bar::SavedFacts::read_from(
            source,
            &file.workspaces,
            &Default::default(),
            workspace_bar::Colors::new(true),
            &data::TaskSource::iced(source),
        )
        .unwrap();
        data::RosterFacts::read_from(source).unwrap();
    };
    // Same production readers and idle cadences: PR/worker scans every 5s,
    // saved bar/roster facts every 15s, over sixty virtual seconds. No real clients,
    // provider histories, commands or native windows are accessed.
    let run = |cache: &Arc<ReadCache>, live: &pr_live::LivePrs| {
        for second in 0..60 {
            if second % 5 == 0 {
                live.refresh().unwrap();
                live.poll_worker_jobs().unwrap();
            }
            if second % 15 == 0 {
                cache.scope(saved_round);
            }
        }
    };
    let baseline = Arc::new(ReadCache::recording());
    let live = pr_live::LivePrs::idle_read_fixture(source, baseline.clone());
    run(&baseline, &live);
    let after = Arc::new(ReadCache::default());
    let live = pr_live::LivePrs::idle_read_fixture(source, after.clone());
    live.refresh().unwrap();
    live.poll_worker_jobs().unwrap();
    after.scope(saved_round); // cold fill is outside the steady-state interval
    let warm = after.counts();
    run(&after, &live);
    assert_eq!(
        after.counts(),
        warm,
        "zero reads/parses of unchanged fixture files"
    );
    let mut counts: Vec<_> = baseline.counts().into_iter().collect();
    counts.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, count) in counts {
        eprintln!(
            "TRU-274 unchanged {}: before reads={}/s parses={}/s; after reads=0/s parses=0/s",
            path.strip_prefix(source).unwrap().display(),
            count.reads as f64 / 60.,
            count.parses as f64 / 60.
        );
    }
}

/// Review F1: the cached Work sidebar shows each repo's "N running". A chat
/// starting or finishing a turn changes that without notifying the sidebar,
/// so the Shell tells it, once per real change.
#[gpui::test]
fn cached_work_sidebar_is_told_when_running_chats_change(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h5_tests::fixture(cx);
    for _ in 0..3 {
        h2_tests::draw(cx);
        cx.executor().advance_clock(Duration::from_millis(20));
    }
    let sidebar = shell.read_with(cx, |shell, _| {
        shell
            .work_sidebars
            .values()
            .next()
            .cloned()
            .expect("a Work sidebar")
    });
    let notifies = Rc::new(Cell::new(0));
    let count = notifies.clone();
    let _observer = cx.update(|_, cx| cx.observe(&sidebar, move |_, _| count.set(count.get() + 1)));
    // What the sidebar last showed differs from the owner's running chats.
    shell.update(cx, |shell, cx| {
        shell.work_running_seen = vec![(std::path::PathBuf::from("/placeholder/repo"), None)];
        shell.sync_work_running(cx);
    });
    assert_eq!(
        notifies.get(),
        1,
        "a running change reaches the cached sidebar"
    );
    shell.update(cx, |shell, cx| shell.sync_work_running(cx));
    assert_eq!(notifies.get(), 1, "no change, no sidebar redraw");
}
