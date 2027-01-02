//! Real Shell adoption/attention wiring, deterministic terminal, no native app or PTY.
use super::*;
use gpui::TestAppContext;
use std::{cell::Cell, time::Duration};

thread_local! {
    pub(super) static TASK_PANE_SYNCS: Cell<usize> = const { Cell::new(0) };
    pub(super) static DIRECTORY_SCANS: Cell<usize> = const { Cell::new(0) };
    pub(super) static NOTIFICATION_SYNCS: Cell<usize> = const { Cell::new(0) };
    pub(super) static NOTIFICATION_BINDINGS: Cell<usize> = const { Cell::new(0) };
    pub(super) static MIRROR_WORKER_PROJECTIONS: Cell<usize> = const { Cell::new(0) };
    pub(super) static SPINE_CLOCK_TICKS: Cell<usize> = const { Cell::new(0) };
    pub(super) static PANE_RENDERS: RefCell<HashMap<gpui::EntityId, usize>> = RefCell::new(HashMap::new());
    pub(super) static SHELL_RENDERS: Cell<usize> = const { Cell::new(0) };
    pub(super) static PANEL_BUILDS: Cell<usize> = const { Cell::new(0) };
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
    for _ in 0..5 {
        h2_tests::draw(cx);
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.update(|window, cx| window.simulate_next_frame(cx));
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
    // TestPlatform draws dirty views without dispatching the display callback.
    cx.update(|window, cx| window.simulate_next_frame(cx));
    cx.run_until_parked();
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

fn wait_for_idle_loads(
    shell: &gpui::Entity<Shell>,
    cx: &mut gpui::VisualTestContext,
) -> (tempfile::TempDir, crate::chat::agent_fixture::AgentFixture) {
    let (owner, workspace, sidebar, checkout) = shell.read_with(cx, |shell, cx| {
        let workspace = shell.active_workspace(cx).unwrap();
        let checkout = shell
            .owner
            .read(cx)
            .model
            .workspaces
            .iter()
            .find(|row| row.id == workspace)
            .unwrap()
            .root
            .clone();
        (
            shell.owner.clone(),
            workspace,
            shell.work_sidebars[&workspace].clone(),
            checkout,
        )
    });
    // Wait for startup Work, Git status and saved facts to publish before
    // counting idle notifications.
    let fixture = crate::repo_client::attach_fixture_scope(cx, &checkout, &[]);
    owner.update(cx, |owner, cx| owner.refresh_repo_scope(cx));
    // The fixture swaps the Repo scope after mounting Work. Apply the new
    // scope now so the first unrelated branch reply cannot land in a sample.
    shell.update(cx, |shell, cx| shell.sync_work_watch(cx));
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        let status_ready = owner.read_with(cx, |owner, _| {
            owner.repo_agent_stream().is_some() && !owner.model.status_view(workspace).loading
        });
        let facts_ready = shell.read_with(cx, |shell, _| {
            shell.roster_facts.is_some() || shell.roster_facts_error.is_some()
        });
        let work_ready = sidebar.read_with(cx, |sidebar, _| {
            sidebar.initial_load_complete()
                && (sidebar.fixture_branch_generation().is_none()
                    || sidebar.fixture_has_branch_snapshot())
        });
        if status_ready && facts_ready && work_ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "initial idle test loads did not finish"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    fixture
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
    let _repo_fixture = wait_for_idle_loads(&shell, cx);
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
                recovery_held: false,
                queued_limit_label: None,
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
    let duration = Duration::from_secs(6);
    let measured = std::time::Instant::now();
    let mut per_second = Vec::new();
    let mut previous = 0;
    let mut elapsed = Duration::ZERO;
    while elapsed < duration {
        std::thread::sleep(Duration::from_millis(20).min(duration - elapsed));
        // Keep the test executor in step with the wall clock used by labels
        // and poll deadlines, including time spent drawing on a busy runner.
        let next = measured.elapsed().min(duration);
        cx.executor().advance_clock(next - elapsed);
        cx.run_until_parked(); // TestPlatform draws automatically on frame demand.
        if next.as_secs() > elapsed.as_secs() {
            let rendered = SHELL_RENDERS.get();
            per_second.push(rendered - previous);
            previous = rendered;
        }
        elapsed = next;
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
        SHELL_RENDERS.get() <= duration.as_secs() as usize + 2,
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
    let catalog = workspace_config::IcedCatalog::from_document(source, file.clone());
    let saved_round = || {
        let saved = workspace_bar::SavedFacts::read_projected(
            &catalog,
            &Default::default(),
            workspace_bar::Colors::new(true),
            &data::TaskSource::iced(source),
            None,
            &workspace_config::ChatFactsSource::Preview,
            None,
        )
        .unwrap();
        assert!(saved.ready_groups.is_empty());
        data::RosterFacts::read_from(source).unwrap();
    };
    let run = |cache: &Arc<ReadCache>| {
        for _ in 0..4 {
            cache.scope(saved_round);
        }
    };
    let baseline = Arc::new(ReadCache::recording());
    run(&baseline);
    let after = Arc::new(ReadCache::default());
    after.scope(saved_round);
    let warm = after.counts();
    run(&after);
    assert_eq!(
        after.counts(),
        warm,
        "zero reads/parses of unchanged fixture files"
    );
    let mut counts: Vec<_> = baseline.counts().into_iter().collect();
    assert!(counts.iter().all(|(path, _)| {
        !path.starts_with(source.join("chat-meta"))
            && !path.starts_with(source.join("merge-plans"))
            && path != &source.join("pr-watch.json")
    }));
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

#[gpui::test]
fn work_sidebar_branch_decoration_does_not_publish_shell(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h5_tests::fixture(cx);
    h2_tests::draw(cx);
    let sidebar = shell.read_with(cx, |shell, cx| {
        shell.work_sidebars[&shell.active_workspace(cx).unwrap()].clone()
    });
    let notifies = Rc::new(Cell::new(0));
    let count = notifies.clone();
    let _observer = cx.update(|_, cx| cx.observe(&shell, move |_, _| count.set(count.get() + 1)));
    sidebar.update(cx, |sidebar, cx| {
        sidebar.set_review_checkout(Some("/fixture/checkout".into()), cx);
    });
    assert_eq!(notifies.get(), 0);
}

type BigChats = Vec<(Entity<Pane>, Entity<chat::ChatPane>)>;

/// Seven workspaces holding 71 retained chats, the first with a long history.
fn big_fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Entity<Shell>,
    BigChats,
    &mut gpui::VisualTestContext,
) {
    big_fixture_with_remote(cx, false)
}

fn big_fixture_with_remote(
    cx: &mut TestAppContext,
    remote: bool,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Entity<Shell>,
    BigChats,
    &mut gpui::VisualTestContext,
) {
    big_fixture_sized(cx, remote, 7)
}

pub(super) fn big_fixture_sized(
    cx: &mut TestAppContext,
    remote: bool,
    workspaces: usize,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Entity<Shell>,
    BigChats,
    &mut gpui::VisualTestContext,
) {
    let checkouts = tempfile::tempdir_in("/private/tmp").unwrap();
    let (root, shell, cx) = h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"] = serde_json::json!(
            (0..workspaces)
                .map(|w| {
                    let dir = checkouts.path().join(format!("work-{w}"));
                    std::fs::create_dir(&dir).unwrap();
                    serde_json::json!({
                    "name": format!("Workspace {w}"), "abbrev": "W", "color": "blue",
                    "dir": dir, "active_tab": 0,
                        "tabs": (0..if workspaces == 7 { if w == 0 {11} else {10} } else { if w < 30 {2} else {1} }).map(|_| serde_json::json!({
                        "dir": dir, "tab_kind": "agent",
                        "agent_config": {"backend":"claude", "model":"default"},
                        "chat_session_id":"saved-chat"
                    })).collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>()
        );
        if remote {
            let host = notifications::tests::MINI;
            file["remote_agents"] = serde_json::json!([{
                "id": host, "name": "Fixture Mini", "endpoint": "http://127.0.0.1:1",
                "auth": {"type": "token", "token_ref": "fixture"}
            }]);
            file["workspaces"][6]["location"] = serde_json::json!({
                "kind": "remote_agent", "remote_id": host,
                "workspace_id": "fixture-budget-mini", "root": checkouts.path().join("work-6"),
            });
        }
    });
    // The Always-visible scrollbar's dependency idle hold uses wall time but
    // sleeps on the fake executor. Zero the invisible hold so it can settle.
    cx.update(|_, cx| {
        let theme = gpui::base::Theme::global_mut(cx);
        let motion = theme.scrollbar.motion().with_idle(Duration::ZERO);
        theme.scrollbar = theme.scrollbar.clone().with_motion(motion);
    });
    let chats = shell.update_in(cx, |shell, window, cx| {
        let shutdown = shell.owner.read(cx).chat_shutdown.clone();
        let mut chats = Vec::new();
        for state in &shell.workspaces {
            for session in &state.sessions {
                let chat = cx.new(|cx| {
                    chat::ChatPane::history(
                        shutdown.clone(),
                        chat::SavedChat {
                            uid: format!("budget-{}", session.id.token()),
                            cwd: root.path().into(),
                            provider: root.path().join("provider"),
                            session_id: Some("fixture-chat".into()),
                            records: (0..if chats.is_empty() { 10_000 } else { 200 })
                                .map(|_| gitterm_gpui_chat::events::Record {
                                    at_ms: None,
                                    entry: gitterm_gpui_chat::events::Entry::UserPrompt(
                                        "Long conversation record ".repeat(20),
                                    ),
                                })
                                .collect(),
                        },
                        window,
                        cx,
                    )
                });
                let pane = state.panes[&session_pane_id(session.id)].clone();
                pane.update(cx, |pane, cx| {
                    pane.content = pane::PaneContent::PreviewChat(chat.clone());
                    cx.notify();
                });
                chats.push((pane, chat));
            }
        }
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(notifications::Notifications::new(Instant::now()))
        });
        shell.sync_notification_panes(cx);
        cx.notify();
        chats
    });
    assert_eq!(chats.len(), if workspaces == 7 { 71 } else { 70 });
    (root, checkouts, shell, chats, cx)
}

/// Standing performance gate: 71 retained chats, including the hidden title mutation.
#[gpui::test]
fn big_workspace_attention_pulse_budget(cx: &mut TestAppContext) {
    check_attention_pulse_budget(cx, false);
}

#[gpui::test]
fn health_event_renders_only_status_views(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let health =
        cx.update(|cx| crate::local_agent::lifecycle::HealthFixture::install(&runtime, cx));
    let (_root, _checkouts, shell, chats, cx) = big_fixture_sized(cx, false, 40);
    cx.run_until_parked();
    let _repo = wait_for_idle_loads(&shell, cx);

    let reset = || {
        SHELL_RENDERS.set(0);
        PANEL_BUILDS.set(0);
        SIDEBAR_RENDERS.set(0);
        PANE_RENDERS.with_borrow_mut(|counts| counts.clear());
        typing_redraw_tests::PREPARES.set(0);
        typing_redraw_tests::SPINES.set(0);
        typing_redraw_tests::STRIPS.set(0);
        typing_redraw_tests::BARS.set(0);
    };
    // The banner has its own row, so showing or hiding it moves the views
    // below it: each may draw once more. Everything else keeps its cache.
    let check_moved = |case, frames, moved| {
        assert_eq!(SHELL_RENDERS.get(), frames, "{case}: Shell renders");
        assert_eq!(typing_redraw_tests::PREPARES.get(), 0, "{case}: prepare");
        assert_eq!(typing_redraw_tests::SPINES.get(), 0, "{case}: spine");
        assert!(typing_redraw_tests::STRIPS.get() <= moved, "{case}: strip");
        assert!(typing_redraw_tests::BARS.get() <= moved, "{case}: bar");
        assert!(SIDEBAR_RENDERS.get() <= moved, "{case}: Work sidebar");
        assert!(PANEL_BUILDS.get() <= frames, "{case}: workspace panel");
        PANE_RENDERS.with_borrow(|counts| {
            for (index, (pane, _)) in chats.iter().enumerate() {
                let allowed = if index == 0 { frames } else { 0 };
                assert!(
                    counts.get(&pane.entity_id()).copied().unwrap_or(0) <= allowed,
                    "{case}: pane {index} rendered"
                );
            }
        });
    };
    let check = |case, frames| check_moved(case, frames, 0);
    reset();
    for index in 0..100 {
        cx.update(|_, cx| health.ready(format!("fixture-{index}"), 0, cx));
        cx.run_until_parked();
    }
    check("Settings closed, 100 Ready changes", 0);

    open_health_settings(&shell, cx);
    reset();
    for _ in 0..100 {
        cx.update(|_, cx| health.ready("fixture-99".into(), 0, cx));
        cx.run_until_parked();
    }
    check("Settings open, 100 identical rows", 0);

    for index in 1..=100 {
        cx.update(|_, cx| health.ready("fixture-99".into(), index, cx));
        cx.run_until_parked();
    }
    check("100 counter changes inside one second", 0);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    check("trailing counter redraw", 1);
    reset();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    check("no repeating counter timer", 0);

    cx.update(|_, cx| health.ready("fixture-100".into(), 100, cx));
    cx.run_until_parked();
    check("one text change with Settings open", 1);
    reset();
    cx.update(|_, cx| health.stopped(cx));
    cx.run_until_parked();
    check_moved("one state change with Settings open", 1, 1);

    cx.update(|_, cx| health.ready("fixture-99".into(), 100, cx));
    shell.update(cx, |shell, cx| {
        shell.settings_sheet.as_ref().unwrap().update(cx, |_, cx| {
            cx.emit(workspace_settings_sheet::Outcome::Close);
        });
    });
    h2_tests::draw(cx);
    reset();
    for _ in 0..2 {
        cx.update(|_, cx| health.stopped(cx));
        cx.run_until_parked();
    }
    check_moved("banner appears once with Settings closed", 1, 1);
    reset();
    cx.update(|_, cx| health.ready("fixture-99".into(), 100, cx));
    cx.run_until_parked();
    check_moved("banner disappears once with Settings closed", 1, 1);
}

fn open_health_settings(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        let workspace = shell.active_workspace(cx).unwrap();
        shell.open_settings_sheet(workspace, window, cx);
        assert!(shell.settings_sheet.is_some());
    });
    cx.run_until_parked();
}

#[gpui::test]
#[ignore = "wall-clock draw comparison, run on its own in debug and release"]
fn health_event_draw_time_at_scale(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let health =
        cx.update(|cx| crate::local_agent::lifecycle::HealthFixture::install(&runtime, cx));
    let (_root, _checkouts, shell, chats, cx) = big_fixture_sized(cx, false, 40);
    let _repo = wait_for_idle_loads(&shell, cx);
    open_health_settings(&shell, cx);
    let owner = shell.read_with(cx, |shell, _| shell.owner.clone());
    let (_, pending) = &chats[69];
    pending.update(cx, |chat, cx| {
        let source = chat.runtime_source();
        chat.receive_runtime_event(
            &source,
            gitterm_core::chat::runtime::RuntimeEvent::Harness(
                gitterm_core::chat::types::HarnessEvent::RuntimeRequest {
                    request_id: "health-budget-request".into(),
                    tool_use_id: "health-budget-request".into(),
                    kind: gitterm_core::chat::types::RuntimeRequestKind::Permission {
                        tool_name: "fixture".into(),
                        input: serde_json::json!({}),
                        suggestions: vec![],
                        decision_reason: None,
                    },
                },
            ),
            cx,
        );
    });
    cx.run_until_parked();
    let draw = |cx: &mut gpui::VisualTestContext| {
        let elapsed = cx.update(|window, cx| {
            let start = Instant::now();
            window.draw(cx).clear(cx);
            start.elapsed()
        });
        cx.run_until_parked();
        elapsed
    };
    let mut status = Vec::new();
    let mut pulse = Vec::new();
    let mut shell_only = Vec::new();
    for _ in 0..21 {
        cx.update(|_, cx| health.stopped(cx));
        status.push(draw(cx));
        shell_only.push(draw(cx));
        assert!(owner.update(cx, |owner, cx| owner.tick_attention_pulse(cx)));
        pulse.push(draw(cx));
        cx.update(|_, cx| health.ready("fixture".into(), 0, cx));
        cx.run_until_parked();
    }
    let median = |mut samples: Vec<Duration>| {
        samples.sort_unstable();
        samples[samples.len() / 2]
    };
    let (health, pulse, shell) = (median(status), median(pulse), median(shell_only));
    eprintln!(
        "70 panes / 40 workspaces / 10,000 visible events, median full draw: health={health:?}, pulse={pulse:?}, Shell only={shell:?}"
    );
    // The two draws do the same work; leave room for scheduler noise.
    assert!(health <= pulse + pulse / 10);
    if !cfg!(debug_assertions) {
        assert!(health <= shell + Duration::from_millis(1));
    }
}

#[gpui::test]
fn saved_facts_and_repo_keys_do_not_poll(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (_root, _checkouts, shell, _chats, cx) = big_fixture(cx);
    cx.run_until_parked();
    let reads = crate::roster_sync_tests::FACTS_READS.get();
    let resolves = crate::typing_redraw_tests::REPO_KEY_RESOLVES.get();
    let mirror_loads = |cx: &App| {
        cx.try_global::<crate::task_host::GpuiTaskHost>()
            .map(|host| host.0.read(cx).test_mirror_store_loads())
    };
    let old_store_loads = shell.read_with(cx, |_, cx| mirror_loads(cx));
    for _ in 0..7 {
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
    }
    assert_eq!(crate::roster_sync_tests::FACTS_READS.get(), reads);
    assert_eq!(
        crate::typing_redraw_tests::REPO_KEY_RESOLVES.get(),
        resolves
    );
    assert_eq!(
        shell.read_with(cx, |_, cx| mirror_loads(cx)),
        old_store_loads
    );
}

/// The same idle ceilings with a real Watch and production row projection.
#[gpui::test]
fn big_workspace_agent_attention_pulse_budget(cx: &mut TestAppContext) {
    check_attention_pulse_budget(cx, true);
}

fn check_attention_pulse_budget(cx: &mut TestAppContext, agent_attention: bool) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let watches = agent_attention.then(|| notifications::tests::install_budget_watches(cx));
    let wire = watches.as_ref().map(|(local, _)| local);
    let (root, _checkouts, shell, chats, cx) = big_fixture_with_remote(cx, agent_attention);
    let counts = Rc::new([Cell::new(0), Cell::new(0), Cell::new(0)]);
    let pulse_events = Rc::new(Cell::new(0));
    let mut observers = Vec::new();
    cx.update(|_, cx| {
        let count = counts.clone();
        observers.push(cx.observe(&shell, move |_, _| count[1].set(count[1].get() + 1)));
        let count = counts.clone();
        let owner = shell.read(cx).owner.clone();
        observers.push(cx.observe(&owner, move |_, _| count[0].set(count[0].get() + 1)));
        for (pane, _) in &chats {
            let count = counts.clone();
            observers.push(cx.observe(pane, move |_, _| count[2].set(count[2].get() + 1)));
        }
        let count = pulse_events.clone();
        let owner = shell.read(cx).owner.clone();
        observers.push(
            cx.subscribe(&owner, move |_, _: &notifications::AttentionPulse, _| {
                count.set(count.get() + 1)
            }),
        );
    });
    let pending = &chats[if agent_attention { 60 } else { 70 }].1;
    let pending_uid = pending.read_with(cx, |chat, _| chat.target().session_uid);
    let row_changes = Rc::new(Cell::new(0));
    if let Some(wire) = &wire {
        wire.wait_for_front(cx);
        watches.as_ref().unwrap().1.wait_for_front(cx);
        let changes = row_changes.clone();
        observers.push(shell.update(cx, |shell, cx| {
            cx.subscribe(
                &shell.owner.clone(),
                move |_, _, _: &notifications::HostAttentionChanged, _| {
                    changes.set(changes.get() + 1);
                },
            )
        }));
        wire.emit(notifications::tests::watched_row(&pending_uid));
        notifications::tests::settle(cx, || row_changes.get() == 1);
    } else {
        pending.update(cx, |chat, cx| {
            let source = chat.runtime_source();
            chat.receive_runtime_event(
                &source,
                gitterm_core::chat::runtime::RuntimeEvent::Harness(
                    gitterm_core::chat::types::HarnessEvent::RuntimeRequest {
                        request_id: "budget-request".into(),
                        tool_use_id: "budget-request".into(),
                        kind: gitterm_core::chat::types::RuntimeRequestKind::Permission {
                            tool_name: "fixture".into(),
                            input: serde_json::json!({}),
                            suggestions: vec![],
                            decision_reason: None,
                        },
                    },
                ),
                cx,
            );
        });
        cx.run_until_parked();
    }
    cx.update(|window, cx| {
        let focus = shell.read(cx).focus.clone();
        focus.focus(window, cx);
    });
    workspace_navigation::settle_slide(cx, 0);
    // Settle dock/layout and scroll-fade timers before the ten-second budget.
    for _ in 0..100 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    let (_repo_root, repo_agent) = wait_for_idle_loads(&shell, cx);
    let reset = || {
        counts.iter().for_each(|c| c.set(0));
        pulse_events.set(0);
        SHELL_RENDERS.set(0);
        NOTIFICATION_SYNCS.set(0);
        SPINE_CLOCK_TICKS.set(0);
        PANE_RENDERS.with_borrow_mut(|counts| counts.clear());
        typing_redraw_tests::PREPARES.set(0);
        typing_redraw_tests::ATTENTION.set(0);
        typing_redraw_tests::TASK_INPUTS.set(0);
        typing_redraw_tests::SPINES.set(0);
        typing_redraw_tests::STRIPS.set(0);
        typing_redraw_tests::BARS.set(0);
    };
    let snapshot = || {
        (
            counts.each_ref().map(Cell::get),
            SHELL_RENDERS.get(),
            typing_redraw_tests::PREPARES.get(),
            typing_redraw_tests::TASK_INPUTS.get(),
            NOTIFICATION_SYNCS.get(),
            [
                typing_redraw_tests::SPINES.get(),
                typing_redraw_tests::STRIPS.get(),
                typing_redraw_tests::BARS.get(),
            ],
            PANE_RENDERS.with_borrow(|counts| counts.clone()),
        )
    };
    // Stage 4: settings and presentation saves go to the agent's service
    // (here a fake), layout and other GPUI-root saves to the writer. The
    // ten idle seconds make none of either.
    let stage4 = crate::stage4_live::fake::live(
        std::sync::Arc::new(crate::stage4_live::fake::FakeAgent::default()),
        root.path(),
        root.path(),
        serde_json::json!({}),
    );
    let writer = cx.update(|_, cx| {
        cx.set_global(stage4.clone());
        shell
            .read(cx)
            .owner
            .read(cx)
            .writer()
            .expect("fixture writer")
    });
    let submitted = writer.submitted();
    let work_updates = crate::work_sidebar::WORK_UPDATES.get();
    MIRROR_WORKER_PROJECTIONS.set(0);
    // The fixture's Repo Scope and Find backend share this request signer.
    // Even a request rejected by the fixture agent is counted here.
    let requests = crate::repo_client::FixtureRequests::record(&repo_agent.config);
    assert_eq!(
        shell.read_with(cx, |shell, cx| shell.owner.read(cx).repo_subscription()),
        shell.read_with(cx, |shell, cx| shell
            .active_workspace(cx)
            .map(|workspace| (workspace, 1)))
    );
    #[cfg(feature = "stt")]
    let dictation_idle = crate::dictation::idle_probe(&shell, cx);
    reset();
    for _ in 0..500 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    #[cfg(feature = "stt")]
    dictation_idle(cx);
    let pulse = snapshot();
    assert_eq!(
        requests.count(),
        0,
        "Repo and Find RPCs during the settled idle sample"
    );
    assert_eq!(
        MIRROR_WORKER_PROJECTIONS.get(),
        0,
        "idle clocks must not reproject worker rows"
    );
    if let Some((local, mini)) = &watches {
        local.assert_one_watch();
        mini.assert_one_watch();
        assert_eq!(
            typing_redraw_tests::ATTENTION.get(),
            0,
            "idle clock checks reuse the published attention rows"
        );
    }
    assert_eq!(stage4.writes(), 0, "Stage 4 writes while idle");
    assert_eq!(
        crate::work_sidebar::WORK_UPDATES.get(),
        work_updates,
        "Work deltas while idle"
    );
    assert_eq!(writer.submitted(), submitted, "GPUI root saves while idle");
    let pulse_clock_ticks = SPINE_CLOCK_TICKS.get();
    let pulse_event_count = pulse_events.get();
    eprintln!(
        "TRU-274 pulse budget (owner/Shell/panes, frames, prepares, task inputs, notification syncs, spine/strip/bar, pane renders): {pulse:?}; base spine clock ticks={pulse_clock_ticks}"
    );

    if let Some(wire) = &wire {
        wire.emit(
            gitterm_core::remote::protocol::v6::attention_watch_event::Event::RemovedSessionUid(
                pending_uid,
            ),
        );
        notifications::tests::settle(cx, || row_changes.get() == 2);
    } else {
        pending.update(cx, |chat, cx| {
            let source = chat.runtime_source();
            chat.receive_runtime_event(
                &source,
                gitterm_core::chat::runtime::RuntimeEvent::Harness(
                    gitterm_core::chat::types::HarnessEvent::RuntimeRequestResolved {
                        request_id: "budget-request".into(),
                    },
                ),
                cx,
            );
        });
        cx.run_until_parked();
    }
    reset();
    for _ in 0..500 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    let resolved = snapshot();
    let resolved_clock_ticks = SPINE_CLOCK_TICKS.get();
    let resolved_pulse_events = pulse_events.get();
    eprintln!("TRU-274 resolved budget: {resolved:?}");
    let hidden = {
        reset();
        NOTIFICATION_BINDINGS.set(0);
        let fronts = wire.map(notifications::tests::Wire::front_count);
        chats[70].0.update(cx, |pane, cx| {
            pane.title = "Changed hidden title".into();
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            NOTIFICATION_BINDINGS.get(),
            0,
            "titles do not change bindings"
        );
        if let Some(wire) = &wire {
            assert_eq!(Some(wire.front_count()), fronts);
        }
        let hidden = snapshot();
        eprintln!("TRU-274 hidden mutation budget: {hidden:?}");
        hidden
    };
    reset();
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    cx.run_until_parked();
    let unchanged_facts = counts[1].get();
    eprintln!("TRU-274 unchanged facts Shell notifies: {unchanged_facts}");
    assert_eq!(pulse.0, [0; 3]);
    assert_eq!(pulse_event_count, 20, "twenty dedicated attention pulses");
    assert_eq!(pulse_clock_ticks, 2, "preserve the base five-second clock");
    assert!(pulse.1 <= 22);
    assert_eq!((pulse.2, pulse.3, pulse.4), (0, 0, 0));
    assert!((19..=22).contains(&pulse.5[0]));
    assert!(pulse.5[1..].iter().all(|n| (19..=21).contains(n)));
    let visible = chats[0].0.entity_id();
    assert!(pulse.6.get(&visible).copied().unwrap_or(0) <= 22);
    assert!(
        pulse
            .6
            .iter()
            .all(|(id, count)| *id == visible || *count == 0),
        "hidden panes: {:?}",
        pulse.6
    );
    assert_eq!(resolved.0, [0; 3]);
    assert_eq!(resolved_pulse_events, 0);
    assert_eq!((resolved.2, resolved.3, resolved.4), (0, 0, 0));
    // The base five-second clock may invalidate only the spine, without
    // publishing Shell state or preparing the content again.
    assert_eq!(resolved_clock_ticks, 2);
    assert!(resolved.1 <= 2);
    assert!(resolved.5[0] <= 2);
    assert_eq!(&resolved.5[1..], &[0, 0]);
    assert!(
        resolved
            .6
            .iter()
            .all(|(id, count)| *id == visible && *count <= resolved_clock_ticks)
    );
    assert_eq!(hidden.0, [0, 1, 1]);
    assert!(hidden.1 <= 1);
    assert_eq!(
        (hidden.2, hidden.4),
        (1, 1),
        "base prepare and notification synchronization semantics"
    );
    assert_eq!(unchanged_facts, 0, "unchanged saved facts");
}

#[gpui::test]
fn saved_facts_refresh_publishes_changes_and_error_edges(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    workspace_navigation::settle_slide(cx, 0);
    let notifies = Rc::new(Cell::new(0));
    let count = notifies.clone();
    let _observer = cx.update(|_, cx| cx.observe(&shell, move |_, _| count.set(count.get() + 1)));
    let path = root.path().join("iced/tasks.json");
    let mut document = gitterm_core::tasks::TaskStoreDocument::default();
    document.tasks.push(tasks::fixture_task(
        "fixture-refresh",
        "Changed task",
        "task/fixture-refresh",
    ));
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    cx.run_until_parked();
    assert!(notifies.get() > 0);
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.roster_facts.as_ref().unwrap().tasks.len(), 1)
    });
    notifies.set(0);
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    cx.run_until_parked();
    assert_eq!(notifies.get(), 0, "identical successful read");

    std::fs::write(&path, "invalid task document").unwrap();
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    cx.run_until_parked();
    assert!(notifies.get() > 0, "new error must publish");
    shell.read_with(cx, |shell, _| assert!(shell.roster_facts_error.is_some()));
    notifies.set(0);
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    cx.run_until_parked();
    assert_eq!(notifies.get(), 0, "identical failed read");

    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    cx.run_until_parked();
    assert!(
        notifies.get() > 0,
        "recovery must clear the error even with identical facts"
    );
    shell.read_with(cx, |shell, _| assert!(shell.roster_facts_error.is_none()));
}

#[gpui::test]
fn bare_shell_notification_preserves_base_preparation_and_sync(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    workspace_navigation::settle_slide(cx, 0);
    NOTIFICATION_SYNCS.set(0);
    TASK_PANE_SYNCS.set(0);
    DIRECTORY_SCANS.set(0);
    typing_redraw_tests::PREPARES.set(0);
    typing_redraw_tests::SPINES.set(0);
    typing_redraw_tests::STRIPS.set(0);
    typing_redraw_tests::BARS.set(0);
    shell.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(
        (
            NOTIFICATION_SYNCS.get(),
            TASK_PANE_SYNCS.get(),
            DIRECTORY_SCANS.get(),
            typing_redraw_tests::PREPARES.get()
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(
        (
            typing_redraw_tests::SPINES.get(),
            typing_redraw_tests::STRIPS.get(),
            typing_redraw_tests::BARS.get()
        ),
        (1, 1, 1)
    );
}

/// Timings for the audit's whole-window costs. Run in release with --ignored.
#[gpui::test]
#[ignore]
fn whole_window_costs(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, _checkouts, shell, chats, cx) = big_fixture(cx);
    workspace_navigation::settle_slide(cx, 0);
    cx.run_until_parked();
    fn time(name: &str, n: u32, mut f: impl FnMut()) {
        f();
        let start = std::time::Instant::now();
        (0..n).for_each(|_| f());
        eprintln!("COST {name}: {:?}", start.elapsed() / n);
    }
    time("shell notify + draw", 200, || {
        shell.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    });
    time("owner notify + draw", 100, || {
        shell.update(cx, |shell, cx| shell.owner.update(cx, |_, cx| cx.notify()));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    });
    time("one hidden pane notify + draw", 100, || {
        chats[70].0.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    });
    time("draw, nothing changed", 200, || {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    });
    time("active workspace panel", 500, || {
        shell.update(cx, |shell, cx| {
            drop(shell.workspace_panel(shell.active(cx).workspace.id, cx))
        });
    });
    time("attention snapshot", 500, || {
        shell.update(cx, |shell, cx| drop(shell.attention_snapshot(cx)));
    });
    time("date formatter new", 500, || {
        drop(objc2_foundation::NSISO8601DateFormatter::new());
    });
}

/// Only the panels on screen are built: one at rest, never all seven.
#[gpui::test]
fn slide_builds_only_the_panels_it_shows(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, _checkouts, shell, _chats, cx) = big_fixture(cx);
    workspace_navigation::settle_slide(cx, 0);
    let redraw = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        PANEL_BUILDS.set(0);
        SHELL_RENDERS.set(0);
        shell.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert!(SHELL_RENDERS.get() > 0);
        (PANEL_BUILDS.get(), SHELL_RENDERS.get())
    };
    let (built, frames) = redraw(cx);
    assert_eq!(built, frames, "one panel a frame at rest");
    let clock = workspace_navigation::SlideClock::new();
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace(1, window, cx)
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    clock.advance(Duration::from_millis(30), cx);
    let (built, frames) = redraw(cx);
    assert!(
        (2 * frames..=3 * frames).contains(&built),
        "mid-slide: {built} panels in {frames} frames"
    );
    drop(clock);
}

#[gpui::test]
fn picks_made_during_a_workspace_save_apply_when_it_ends(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, _checkouts, shell, _chats, cx) = big_fixture(cx);
    workspace_navigation::settle_slide(cx, 0);
    let (first, second, third, tab) = shell.read_with(cx, |shell, _| {
        let id = |at: usize| shell.workspaces[at].workspace.id;
        (id(0), id(1), id(2), shell.workspaces[2].sessions[3].id)
    });
    let active = |cx: &mut gpui::VisualTestContext| {
        shell.read_with(cx, |shell, cx| {
            let id = shell.active_workspace(cx).unwrap();
            (id, shell.workspace(id).active_session)
        })
    };
    let start = |cx: &mut gpui::VisualTestContext| {
        shell.update(cx, |shell, cx| {
            shell
                .owner
                .update(cx, |owner, _| owner.begin_workspace_save())
        });
    };
    let finish = |cx: &mut gpui::VisualTestContext| {
        shell.update(cx, |shell, cx| {
            shell
                .owner
                .update(cx, |owner, cx| owner.finish_workspace_save(cx))
        });
        cx.run_until_parked();
    };
    // The last pick wins, and nothing moves before the save ends.
    start(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.pick_workspace_id(third, window, cx);
        shell.pick_workspace_id(second, window, cx);
        shell.owner.update(cx, |_, cx| cx.notify());
    });
    cx.run_until_parked();
    assert_eq!(active(cx).0, first);
    finish(cx);
    assert_eq!(active(cx).0, second);
    // A rail jump keeps its tab too.
    start(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.spine_outcome(
            crate::spine::Outcome::Jump {
                workspace: third,
                target: crate::spine::Target::Tab(tab.token()),
            },
            window,
            cx,
        )
    });
    finish(cx);
    assert_eq!(active(cx), (third, Some(tab)));
    // So does a click on the tab strip.
    let other = shell.read_with(cx, |shell, _| shell.workspaces[2].sessions[5].id);
    start(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.strip_outcome(
            crate::session_strip::Outcome::SelectSession(other),
            window,
            cx,
        )
    });
    assert_eq!(active(cx), (third, Some(tab)));
    finish(cx);
    assert_eq!(active(cx), (third, Some(other)));
    // Code that selects during a save is still ignored, not delayed.
    start(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(first, window, cx)
    });
    finish(cx);
    assert_eq!(active(cx).0, third);
    // A later selection replaces a kept pick.
    start(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.pick_workspace_id(first, window, cx);
        shell
            .owner
            .update(cx, |owner, cx| owner.finish_workspace_save(cx));
        shell.select_workspace_id(second, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(active(cx).0, second);
    // A kept pick lapses when a sheet opened meanwhile, or its workspace closed.
    start(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.pick_workspace_id(first, window, cx);
        shell.usage_open = true;
        shell
            .owner
            .update(cx, |owner, cx| owner.finish_workspace_save(cx));
    });
    cx.run_until_parked();
    assert_eq!(active(cx).0, second);
    shell.update(cx, |shell, _| {
        assert!(shell.pending_pick.is_none());
        shell.usage_open = false;
    });
    start(cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.pick_workspace_id(WorkspaceId::fixture(9_999), window, cx);
    });
    finish(cx);
    assert_eq!(active(cx).0, second);
}

thread_local! {
    pub(super) static IDLE_TASK_VISITS: Cell<usize> = const { Cell::new(0) };
}

#[gpui::test]
fn quiet_workspace_with_focused_composer_has_no_redraw_beyond_the_caret(cx: &mut TestAppContext) {
    use gitterm_terminal::TerminalView;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let checkout = tempfile::tempdir_in("/private/tmp").unwrap();
    let (_root, shell, cx) = h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"] = serde_json::json!([{
            "name": "Idle fixture", "abbrev": "I", "color": "blue",
            "dir": checkout.path(), "active_tab": 0,
            "tabs": vec![serde_json::json!({"dir": checkout.path()}); 6],
        }]);
    });
    cx.simulate_resize(size(px(1400.), px(800.)));
    cx.update(|window, cx| {
        crate::theme::apply_settings(&crate::settings::FixtureSettings::default(), None, cx);
        // Isolate other redraw sources while leaving the input focused.
        gpui_component::Theme::update(cx, |theme| {
            theme.cursor_blink = gpui_component::input::CursorBlink::steady();
        });
        window.activate_window();
    });
    let terminals = shell.update_in(cx, |shell, window, cx| {
        let state = shell.active(cx);
        let mut terminals = Vec::new();
        let mut subscriptions = Vec::new();
        for session in &state.sessions {
            let pane = state.panes[&session_pane_id(session.id)].clone();
            let terminal =
                cx.new(|cx| TerminalView::new_deferred(Default::default(), Default::default(), cx));
            subscriptions.push(adopt_view(
                &pane,
                terminal.clone(),
                sessions::fresh_target(),
                window,
                cx,
            ));
            terminals.push(terminal);
        }
        shell._subscriptions.extend(subscriptions);
        shell.new_claude_chat(None, window, cx);
        terminals
    });
    assert_eq!(terminals.len(), 6);
    let chat = shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("expected embedded chat");
        };
        chat.read(cx).test_view()
    });
    let _repo_fixture = wait_for_idle_loads(&shell, cx);
    let tasks: Vec<_> = (0..1000)
        .map(|index| {
            let mut task =
                tasks::fixture_task(&format!("idle-{index}"), "Idle fixture task", "task/idle");
            task.workspace.location = gitterm_core::tasks::WorkspaceLocationIdentity::Local {
                directory: checkout.path().into(),
            };
            task
        })
        .collect();
    shell.update(cx, |shell, cx| {
        shell.roster_facts = Some(std::sync::Arc::new(data::RosterFacts {
            workspace_tasks: [(
                shell.active(cx).workspace.id,
                tasks.iter().map(|task| task.task_id.clone()).collect(),
            )]
            .into(),
            tasks,
            ..Default::default()
        }));
        cx.notify();
    });
    chat.update_in(cx, |chat, window, cx| {
        chat.set_read_only(None, cx);
        chat.focus_composer(window, cx);
    });
    h2_tests::draw(cx);
    assert!(cx.update(|window, cx| {
        window.is_window_active() && chat.read(cx).composer_focus_handle(cx).is_focused(window)
    }));
    for _ in 0..200 {
        cx.executor().advance_clock(Duration::from_millis(10));
    }
    let reads = IDLE_TASK_VISITS.get();
    let renders = SHELL_RENDERS.get();
    let wakes: Vec<_> = terminals
        .iter()
        .map(|terminal| terminal.read_with(cx, |view, _| view.idle_probe()[0]))
        .collect();
    for _ in 0..3000 {
        cx.executor().advance_clock(Duration::from_millis(10));
        cx.run_until_parked();
    }
    assert_eq!(
        SHELL_RENDERS.get(),
        renders,
        "idle clocks did not dirty the window"
    );
    assert_eq!(
        IDLE_TASK_VISITS.get(),
        reads,
        "idle did not examine task records"
    );
    for (terminal, wake) in terminals.iter().zip(wakes) {
        assert_eq!(terminal.read_with(cx, |view, _| view.idle_probe()[0]), wake);
    }

    shell.update(cx, |shell, cx| shell.chrome.invalidate_pulse(cx));
    cx.run_until_parked();
    assert!(
        SHELL_RENDERS.get() > renders,
        "exercise a real spine invalidation"
    );
    assert_eq!(
        IDLE_TASK_VISITS.get(),
        reads,
        "the attention pulse reused task rows"
    );
}
