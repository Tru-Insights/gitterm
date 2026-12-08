//! Synthetic input through the real Shell; no processes or saved user chats.
use super::*;
use gpui::TestAppContext;
use std::{
    cell::Cell,
    time::{Duration, SystemTime},
};

pub(super) static REPO_KEY_RESOLVES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
thread_local! {
    pub(super) static LEGACY_PROJECTION: Cell<bool> = const { Cell::new(false) };
    pub(super) static DELEGATION_SCANS: Cell<usize> = const { Cell::new(0) };
    pub(super) static TASK_PATH_REBUILDS: Cell<usize> = const { Cell::new(0) };


    pub(super) static ATTENTION: Cell<usize> = const { Cell::new(0) };
    pub(super) static TASK_INPUTS: Cell<usize> = const { Cell::new(0) };
    pub(super) static PREPARES: Cell<usize> = const { Cell::new(0) };
    pub(super) static SPINES: Cell<usize> = const { Cell::new(0) };
    pub(super) static STRIPS: Cell<usize> = const { Cell::new(0) };
    pub(super) static BARS: Cell<usize> = const { Cell::new(0) };
    pub(super) static NOW: Cell<Option<SystemTime>> = const { Cell::new(None) };
    pub(super) static ROWS: RefCell<Vec<spine::AttentionRow>> = const { RefCell::new(Vec::new()) };
}
fn counts() -> (usize, usize, usize, usize, usize, usize) {
    (
        PREPARES.get(),
        SPINES.get(),
        STRIPS.get(),
        BARS.get(),
        ATTENTION.get(),
        TASK_INPUTS.get(),
    )
}

#[gpui::test]
fn composer_typing_does_not_rebuild_shell_projections(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    h2_tests::click(cx, "pstrip-workspace-2");
    // The 400ms workspace slide changes the rail's clipping bounds even with
    // no input. Finish that navigation work before measuring composer edits.
    workspace_navigation::settle_slide(cx, 0);
    let chat = shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).expect("fixture history chat");
        let pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("chat")
        };
        chat.read(cx).test_view()
    });
    let submitted = Rc::new(RefCell::new(Vec::new()));
    let sent = submitted.clone();
    chat.update_in(cx, |view, window, cx| {
        view.set_read_only(None, cx);
        view.set_intent_callback(
            Rc::new(move |intent, _| {
                if let gitterm_gpui_chat::ChatIntent::Send { text, .. } = intent {
                    sent.borrow_mut().push(text);
                }
                gitterm_gpui_chat::adapter::Receipt::rejected("fixture")
            }),
            cx,
        );
        view.focus_composer(window, cx);
    });
    for mode in [SidebarMode::Work, SidebarMode::Tasks] {
        shell.update(cx, |shell, cx| {
            shell.update_regions(|regions| regions.sidebar_mode = mode, cx)
        });
        h2_tests::draw(cx);
        // Switching input modality is an intentional GPUI-wide style refresh.
        cx.simulate_keystrokes("left");
        h2_tests::draw(cx);
        let before = counts();
        let frames = idle_redraw_tests::SHELL_RENDERS.get();
        for _ in 0..20 {
            cx.simulate_input("x");
            h2_tests::draw(cx);
        }
        assert!(
            idle_redraw_tests::SHELL_RENDERS.get() > frames,
            "exercise real window frames"
        );
        assert_eq!(
            counts(),
            before,
            "typing must reuse all heavy shell paths ({mode:?})"
        );
    }
    cx.simulate_keystrokes("enter");
    assert_eq!(
        *submitted.borrow(),
        ["x".repeat(40)],
        "all measured keystrokes reached the real composer"
    );
}

#[gpui::test]
fn cached_spine_updates_task_attention_and_ages_on_iced_tick(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    let mut task = tasks::fixture_task("placeholder-task", "Task", "task/placeholder");
    task.workspace.location = gitterm_core::tasks::WorkspaceLocationIdentity::Local {
        directory: "/fixture/folder".into(),
    };
    task.updated_at = "2023-11-14T22:13:20Z".into();
    task.attention.reason = Some(gitterm_core::tasks::TaskAttentionReason::RequiresInput);
    task.attention.since = Some(task.updated_at.clone());
    NOW.set(Some(
        std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_059),
    ));
    shell.update(cx, |shell, cx| {
        shell.roster_facts = Some(std::sync::Arc::new(data::RosterFacts {
            workspace_tasks: [(1, [task.task_id.clone()].into())].into(),
            tasks: vec![task],
            ..Default::default()
        }));
        cx.notify();
    });
    h2_tests::draw(cx);
    ROWS.with_borrow(|rows| {
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "Input or approval needed");
        assert_eq!(spine::age(rows[0].waiting), "now");
    });
    shell.update(cx, |shell, cx| {
        std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap()).tasks[0]
            .attention
            .reason = Some(gitterm_core::tasks::TaskAttentionReason::ExecutionFailed);
        cx.notify();
    });
    h2_tests::draw(cx);
    ROWS.with_borrow(|rows| assert_eq!(rows[0].label, "Task failed"));
    let before = SPINES.get();
    NOW.set(Some(
        std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_064),
    ));
    assert_eq!(chrome_cache::AGE_INTERVAL, Duration::from_secs(5));
    cx.executor().advance_clock(Duration::from_secs(4));
    h2_tests::draw(cx);
    assert_eq!(SPINES.get(), before, "no age projection before Iced's tick");
    cx.executor().advance_clock(Duration::from_secs(1));
    h2_tests::draw(cx);
    assert!(SPINES.get() > before);
    ROWS.with_borrow(|rows| assert_eq!(spine::age(rows[0].waiting), "1m"));
    NOW.set(None);
}

#[gpui::test]
fn native_chat_attention_invalidates_cached_spine(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    h2_tests::click(cx, "pstrip-workspace-2");
    let chat = shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(notifications::Notifications::new(Instant::now()))
        });
        shell.sync_notification_panes(cx);
        let pane = shell.active_chat_pane(cx).unwrap();
        let pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("chat")
        };
        chat.clone()
    });
    h2_tests::draw(cx);
    let before = SPINES.get();
    chat.update(cx, |chat, cx| {
        chat.notification_attention.event(
            &gitterm_core::chat::types::HarnessEvent::Error("fixture failure".into()),
            false,
        );
        cx.notify();
    });
    h2_tests::draw(cx);
    assert!(
        SPINES.get() > before,
        "the real chat -> pane -> Shell observer chain invalidates chrome"
    );
    ROWS.with_borrow(|rows| {
        assert!(
            rows.iter()
                .any(|row| row.label
                    == gitterm_core::attention::AttentionReason::AgentFailed.label())
        )
    });
}

#[gpui::test]
fn hidden_task_rail_invalidations_wait_until_visible(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    workspace_navigation::settle_slide(cx, 0);
    shell.update(cx, |shell, cx| {
        shell.update_regions(
            |regions| {
                regions.sidebar_mode = SidebarMode::Tasks;
                regions.sidebar_collapsed = false;
            },
            cx,
        );
    });
    h2_tests::draw(cx);
    assert!(TASK_INPUTS.get() > 0, "prime the visible rail input");
    shell.update(cx, |shell, cx| {
        shell.update_regions(|regions| regions.sidebar_mode = SidebarMode::Work, cx);
    });
    h2_tests::draw(cx);
    TASK_INPUTS.set(0);
    idle_redraw_tests::SHELL_RENDERS.set(0);
    shell.update(cx, |shell, cx| shell.chrome.invalidate_task_rail(cx));
    cx.run_until_parked();
    assert_eq!(TASK_INPUTS.get(), 0);
    assert_eq!(
        idle_redraw_tests::SHELL_RENDERS.get(),
        0,
        "hidden rail does not demand a frame"
    );
    shell.update(cx, |shell, cx| {
        shell.update_regions(|regions| regions.sidebar_mode = SidebarMode::Tasks, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        TASK_INPUTS.get(),
        1,
        "showing consumes the invalidated input once"
    );
}

/// Exercise all chrome consumers after real chat notifications, with enough
/// records to expose task × session and session × delegation projections.
#[gpui::test]
fn chat_notify_projection_budget_and_legacy_inputs(cx: &mut TestAppContext) {
    use gitterm_core::{
        preview::{Preview, ProtectedRoots},
        tasks::*,
    };
    use std::sync::{Arc, atomic::Ordering};
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) =
        h2_tests::fixture_with(cx, false, |file| {
            file["workspaces"] =
                serde_json::json!((0..7).map(|w| serde_json::json!({
            "name":format!("Workspace {w}"),"abbrev":"W","color":"blue",
            "dir":format!("/fixture/work-{w}"),"active_tab":0,
            "tabs":(0..if w == 0 {11} else {10}).map(|s| serde_json::json!({
                "dir":format!("/fixture/work-{w}"),"task_id":format!("task-{}",w*10+s),
                "session_uid":format!("session-{w}-{s}")
            })).collect::<Vec<_>>()
        })).collect::<Vec<_>>());
        });
    let tasks: Vec<_> = (0..600)
        .map(|i| {
            let mut task =
                crate::tasks::fixture_task(&format!("task-{i}"), "Fixture task", "task/fixture");
            task.workspace.location = WorkspaceLocationIdentity::Local {
                directory: format!("/fixture/work-{}", i % 7).into(),
            };
            task.worktree.path = Some(root.path().join(format!("worktree-{i}")));
            task.worktree.state = TaskWorktreeState::Ready;
            task.attention.reason = Some(match i % 6 {
                0 => TaskAttentionReason::RequiresInput,
                1 => TaskAttentionReason::ExecutionFailed,
                2 => TaskAttentionReason::Interrupted,
                3 => TaskAttentionReason::ReadyForReview,
                4 => TaskAttentionReason::RemoteUnavailable,
                _ => TaskAttentionReason::CompletedUnread,
            });
            task.updated_at = "2026-01-01T00:00:00Z".into();
            task
        })
        .collect();
    let workers: Vec<Delegation> = (0..200).map(|i| serde_json::from_value(serde_json::json!({
        "delegation_id":format!("worker-{i}"),"kind":"implement",
        "parent":{"session_uid":format!("session-{}-{}",i%7,i%10),"cwd":"/fixture","workspace":"Fixture"},
        "child":{"runner":"task_session","task_id":format!("task-{}",i%600),"task_session_id":"child","preset_name":"Codex"},
        "result": if i%5==0 || i%5==2 {Some(serde_json::json!({"handoff":{"summary":"Fixture result","updated_at":"2026-01-01T00:00:00Z"}}))} else {None},
        "brief":"fixture","status":{"message":"fixture failure", "state":match i%5 {0=>"blocked",1=>"failed",2=>"completed",3=>"running",_=>"cancelled"}},
        "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
        "dismissed_at": if i%10==0 {Some("2026-01-01T00:00:00Z")} else {None}
    })).unwrap()).collect();
    let source = root.path().join("iced");
    std::fs::write(
        source.join("tasks.json"),
        serde_json::to_vec(&TaskStoreDocument {
            tasks: tasks.clone(),
            delegations: workers.clone(),
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    // A plain preview host seeds the real TaskStore (revision and task paths)
    // without starting workers or reading the user's home.
    let roots = Arc::new(
        Preview::validate(
            &root.path().join("task-preview"),
            ProtectedRoots::new(&root.path().join("home"), [source.clone()]).unwrap(),
        )
        .unwrap(),
    );
    let (sender, receiver) = gitterm_core::task_commands::runtime::command_channel();
    let host = cx
        .update(|_, cx| {
            task_host::TaskHostOwner::start(
                task_host::HostConfig {
                    roots,
                    iced_config: source.clone(),
                    ingress: task_host::Ingress::Channel(sender, receiver),
                },
                cx,
            )
        })
        .unwrap();
    cx.update(|_, cx| cx.set_global(task_host::GpuiTaskHost(host.clone())));
    NOW.set(Some(
        std::time::UNIX_EPOCH + Duration::from_secs(1_767_225_600),
    ));
    let chat = shell.update_in(cx, |shell, window, cx| {
        shell.roster_facts = Some(Arc::new(data::RosterFacts {
            workspace_tasks: (1..=7)
                .map(|w| (w, tasks.iter().map(|t| t.task_id.clone()).collect()))
                .collect(),
            tasks,
            workers,
            ..Default::default()
        }));
        let state = &shell.workspaces[0];
        let session = &state.sessions[0];
        let chat = cx.new(|cx| {
            chat::ChatPane::history(
                shell.owner.read(cx).chat_shutdown.clone(),
                chat::SavedChat {
                    uid: "fixture-chat".into(),
                    cwd: root.path().into(),
                    provider: root.path().join("provider"),
                    session_id: None,
                    records: (0..10_000)
                        .map(|_| gitterm_gpui_chat::events::Record {
                            at_ms: None,
                            entry: gitterm_gpui_chat::events::Entry::UserPrompt(
                                "fixture history".into(),
                            ),
                        })
                        .collect(),
                },
                window,
                cx,
            )
        });
        state.panes[&session_pane_id(session.id)].update(cx, |pane, _| {
            pane.content = pane::PaneContent::PreviewChat(chat.clone())
        });
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(notifications::Notifications::new(Instant::now()))
        });
        shell.sync_notification_panes(cx);
        cx.notify();
        chat
    });
    workspace_navigation::settle_slide(cx, 0);
    h2_tests::draw(cx);
    shell.read_with(cx, |shell, cx| {
        assert_eq!(
            shell
                .workspaces
                .iter()
                .map(|w| w.sessions.len())
                .sum::<usize>(),
            71
        );
        let fresh = shell.attention_snapshot(cx);
        for state in &shell.workspaces {
            for session in &state.sessions {
                let old = shell.session_attention(state, session.id, cx);
                let cached = shell.chrome.attention(shell, cx);
                assert_eq!(
                    fresh.sessions[&session.id], old,
                    "fresh snapshot session {:?}",
                    session.id
                );
                assert_eq!(
                    cached.sessions[&session.id], old,
                    "cached snapshot session {:?}",
                    session.id
                );
            }
        }
        let modern = (
            format!("{:?}", shell.spine_input(cx)),
            format!("{:?}", shell.bar_input(cx)),
            format!("{:?}", shell.strip_input(cx)),
        );
        let legacy_scans_before = DELEGATION_SCANS.get();
        LEGACY_PROJECTION.set(true);
        let legacy_attention = notifications::AttentionSnapshot::default();
        let legacy = (
            format!(
                "{:?}",
                shell.spine_input_with_attention(cx, &legacy_attention)
            ),
            format!(
                "{:?}",
                shell.bar_input_with_attention(cx, &legacy_attention)
            ),
            format!(
                "{:?}",
                shell.strip_input_with_attention(cx, &legacy_attention)
            ),
        );
        LEGACY_PROJECTION.set(false);
        eprintln!(
            "legacy delegation scans for three Inputs: {}",
            DELEGATION_SCANS.get() - legacy_scans_before
        );
        assert_eq!(
            modern, legacy,
            "all three chrome Inputs match the old projection"
        );
    });
    DELEGATION_SCANS.set(0);
    TASK_PATH_REBUILDS.set(0);
    idle_redraw_tests::DIRECTORY_SCANS.set(0);
    ATTENTION.set(0);
    let resolves = REPO_KEY_RESOLVES.load(Ordering::Relaxed);
    for _ in 0..100 {
        chat.update(cx, |_, cx| cx.notify());
        h2_tests::draw(cx);
        // Demand every consumer even if a headless frame clips a region.
        shell.read_with(cx, |shell, cx| {
            let attention = shell.chrome.attention(shell, cx);
            let _ = shell.spine_input_with_attention(cx, &attention);
            let _ = shell.strip_input_with_attention(cx, &attention);
            let _ = shell.chrome.bar_input(shell, cx);
            let _ = shell.bottom_repos(cx);
        });
    }
    assert_eq!(
        DELEGATION_SCANS.get(),
        100,
        "one delegation pass per invalidation"
    );
    assert_eq!(
        ATTENTION.get(),
        7100,
        "one live attention projection per pane per invalidation"
    );
    assert_eq!(TASK_PATH_REBUILDS.get(), 0, "unchanged store revision");
    assert_eq!(
        REPO_KEY_RESOLVES.load(Ordering::Relaxed),
        resolves,
        "render never resolves repo keys"
    );
    assert_eq!(
        idle_redraw_tests::DIRECTORY_SCANS.get(),
        100,
        "retain the notification counter"
    );
    eprintln!(
        "100 chat notifies: delegation_scans={}, live_attention={}, task_path_rebuilds={}, repo_key_resolves={}, directory_scans={}",
        DELEGATION_SCANS.get(),
        ATTENTION.get(),
        TASK_PATH_REBUILDS.get(),
        REPO_KEY_RESOLVES.load(Ordering::Relaxed) - resolves,
        idle_redraw_tests::DIRECTORY_SCANS.get()
    );
    // A real store revision must rebuild task identities; a rail-only path
    // change reuses those task inputs but still resolves the changed path set.
    std::fs::create_dir(root.path().join("new-directory")).unwrap();
    let changed_path = root.path().join("new-directory/..");
    host.update(cx, |host, _| {
        let store = host.host_mut().store_mut().as_mut().unwrap();
        let mut task = store.tasks()[0].clone();
        task.workspace.location = WorkspaceLocationIdentity::Local {
            directory: changed_path.clone(),
        };
        store.replace(task).unwrap();
    });
    shell.update(cx, |shell, cx| {
        shell.sync_task_directories(cx);
        assert_eq!(TASK_PATH_REBUILDS.get(), 1);
        assert_eq!(
            shell.task_directories.repo_key(&changed_path),
            gitterm_core::workspace_config::RepoKey::local(root.path())
        );
        let old = shell.task_directories.clone();
        shell.rail_worktrees = Some((root.path().join("new-directory"), vec![]));
        shell.sync_task_directories(cx);
        assert!(!Rc::ptr_eq(&old, &shell.task_directories));
        assert_eq!(TASK_PATH_REBUILDS.get(), 1, "rail changes reuse task paths");
    });
    NOW.set(None);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn repo_catalog_edits_discard_old_run_settings_before_refresh(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h5_tests::fixture(cx);
    shell.update(cx, |shell, cx| {
        assert!(!shell.bottom_repos(cx).is_empty());
        shell.owner.update(cx, |owner, _| {
            let mut workspaces = owner.iced_catalog().unwrap().workspaces.clone();
            workspaces[0].dir = "/fixture/changed-repo".into();
            workspaces[0].home = Some("/fixture/changed-repo".into());
            workspaces[0].repos = vec!["/fixture/changed-repo".into()];
            workspaces[0].run_command = Some("fixture changed command".into());
            owner.set_iced_workspaces_for_test(workspaces, 0);
        });
        shell.refresh_saved_facts(cx);
        assert!(
            shell.bottom_repos(cx).is_empty(),
            "an old local command must not survive a catalog/location edit"
        );
    });
    h2_tests::draw(cx);
    shell.update(cx, |shell, cx| {
        assert_eq!(
            shell.bottom_repos(cx)[0].command.as_deref(),
            Some("fixture changed command")
        );
        let old = shell.repo_snapshot.clone();
        shell.refresh_saved_facts(cx);
        assert_eq!(
            shell.repo_snapshot, old,
            "periodic refresh retains the same catalog's keys until replacement"
        );
    });
}
