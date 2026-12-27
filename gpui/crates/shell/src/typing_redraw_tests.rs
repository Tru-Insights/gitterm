//! Input through the real Shell with isolated homes and fixture processes.
use super::*;
use gpui::TestAppContext;
use std::{
    cell::Cell,
    time::{Duration, SystemTime},
};

thread_local! {
    // Count on each test's GPUI thread, isolated from parallel test threads.
    pub(super) static REPO_KEY_RESOLVES: Cell<usize> = const { Cell::new(0) };
    pub(super) static LEGACY_PROJECTION: Cell<bool> = const { Cell::new(false) };
    pub(super) static DELEGATION_SCANS: Cell<usize> = const { Cell::new(0) };
    pub(super) static TASK_PATH_REBUILDS: Cell<usize> = const { Cell::new(0) };


    pub(super) static ATTENTION: Cell<usize> = const { Cell::new(0) };
    pub(super) static RUNTIME_APPLY_TIME: Cell<Option<Duration>> = const { Cell::new(None) };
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
            workspace_tasks: [(WorkspaceId::fixture(1), [task.task_id.clone()].into())].into(),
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
    use std::sync::Arc;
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
                .map(|w| {
                    (
                        WorkspaceId::fixture(w),
                        tasks.iter().map(|t| t.task_id.clone()).collect(),
                    )
                })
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
    use gitterm_core::chat::{runtime::RuntimeEvent, state::AgentEvent, types::HarnessEvent};
    let events = chat.update(cx, |chat, cx| chat.live_claude_event_fixture(cx));
    events
        .send(RuntimeEvent::Harness(HarnessEvent::Ready {
            session_id: None,
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        }))
        .unwrap();
    events
        .send(RuntimeEvent::Harness(HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        }))
        .unwrap();
    cx.run_until_parked();
    h2_tests::draw(cx);
    assert!(chat.read_with(cx, |chat, _| chat.conversation_events().len()) >= 10_000);
    let notifications = Rc::new(Cell::new(0));
    let _observed = cx.update(|_, cx| {
        let notifications = notifications.clone();
        cx.observe(&chat, move |_, _| {
            notifications.set(notifications.get() + 1)
        })
    });
    DELEGATION_SCANS.set(0);
    TASK_PATH_REBUILDS.set(0);
    idle_redraw_tests::DIRECTORY_SCANS.set(0);
    ATTENTION.set(0);
    let resolves = REPO_KEY_RESOLVES.get();
    RUNTIME_APPLY_TIME.set(Some(Duration::ZERO));
    let started = Instant::now();
    for _ in 0..6400 {
        events
            .send(RuntimeEvent::Harness(HarnessEvent::TextDelta(
                "delta ".into(),
            )))
            .unwrap();
    }
    cx.run_until_parked();
    let drain_elapsed = started.elapsed();
    let apply_elapsed = RUNTIME_APPLY_TIME.take().unwrap();
    assert!(!apply_elapsed.is_zero());
    let draw_started = Instant::now();
    h2_tests::draw(cx);
    let draw_elapsed = draw_started.elapsed();
    let streamed_bytes = chat.read_with(cx, |chat, _| {
        chat.conversation_events()
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Harness(HarnessEvent::TextDelta(text)) => Some(text.len()),
                _ => None,
            })
            .sum::<usize>()
    });
    assert_eq!(streamed_bytes, 6400 * "delta ".len());
    assert!(
        (1..=100).contains(&notifications.get()),
        "one notification per input batch"
    );
    assert_eq!(DELEGATION_SCANS.get(), 0);
    assert_eq!(ATTENTION.get(), 0);
    assert_eq!(TASK_PATH_REBUILDS.get(), 0);
    assert_eq!(REPO_KEY_RESOLVES.get(), resolves);
    assert_eq!(idle_redraw_tests::DIRECTORY_SCANS.get(), 0);
    eprintln!(
        "6400 live Claude events at 71 panes: {apply_elapsed:?} applying events ({:?} per event), {drain_elapsed:?} draining the GPUI executor, {draw_elapsed:?} final draw, {} chat notifications, {} shared attention projections",
        apply_elapsed / 6400,
        notifications.get(),
        ATTENTION.get()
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
            let mut workspaces = owner.iced_catalog().unwrap().workspaces().to_vec();
            workspaces[0].dir = "/fixture/changed-repo".into();
            workspaces[0].home = Some("/fixture/changed-repo".into());
            workspaces[0].repos = vec!["/fixture/changed-repo".into()];
            workspaces[0].run_command = Some("fixture changed command".into());
            owner.set_iced_workspaces_for_test(workspaces, 0);
        });
        shell.refresh_saved_facts(cx);
        assert!(
            !shell.bottom_repos(cx).is_empty(),
            "repo edits replace settings synchronously without a blank frame"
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

#[gpui::test]
fn tab_only_catalog_edits_reuse_repo_snapshot(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    for edit in 0..3 {
        shell.update(cx, |shell, cx| {
            let before = format!("{:?}", shell.bottom_repos(cx));
            let key = shell.repo_snapshot_key.clone();
            let resolves = REPO_KEY_RESOLVES.get();
            shell.owner.update(cx, |owner, cx| {
                let mut workspaces = owner.iced_catalog().unwrap().workspaces().to_vec();
                match edit {
                    0 => {
                        let tab = workspaces[0].tabs[0].clone();
                        workspaces[0].tabs.push(tab);
                    }
                    1 => workspaces[0].active_tab = Some(1),
                    _ => {
                        workspaces[0].tabs.pop();
                        workspaces[0].chats.push("fixture-chat".into());
                    }
                }
                owner.set_iced_workspaces_for_test(workspaces, 0);
                cx.notify();
            });
            shell.refresh_saved_facts_if_catalog_changed(true, cx);
            assert_eq!(shell.repo_snapshot_key, key);
            assert_eq!(format!("{:?}", shell.bottom_repos(cx)), before);
            assert_eq!(
                REPO_KEY_RESOLVES.get(),
                resolves,
                "tab edits never resolve repo keys"
            );
        });
        h2_tests::draw(cx);
    }
}

#[gpui::test]
fn safe_mode_construction_populates_repo_snapshot(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.update(|cx| cx.set_global(safe_mode::SafeMode(true)));
    let (_root, shell, cx) = h7_tests::fixture(cx);
    shell.read_with(cx, |shell, cx| {
        assert!(safe_mode::active(cx));
        assert_eq!(
            shell.bottom_repos(cx)[0].command.as_deref(),
            Some("printf x >> h7-run.txt")
        );
        assert!(
            shell
                .repo_snapshot
                .homes
                .contains_key(&shell.active_workspace(cx).unwrap())
        );
    });
}

#[gpui::test]
fn repo_edit_immediately_preserves_run_focus_restart_and_shortcut(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h7_tests::fixture(cx);
    let changed = root.path().join("changed");
    std::fs::create_dir(&changed).unwrap();
    shell.update(cx, |shell, cx| {
        let resolves = REPO_KEY_RESOLVES.get();
        shell.owner.update(cx, |owner, cx| {
            let mut workspaces = owner.iced_catalog().unwrap().workspaces().to_vec();
            workspaces[0].dir = changed.to_string_lossy().into();
            workspaces[0].home = Some(changed.to_string_lossy().into());
            workspaces[0].repos = vec![changed.to_string_lossy().into()];
            workspaces[0].run_command = Some("printf x >> changed-run.txt".into());
            owner.set_iced_workspaces_for_test(workspaces, 0);
            cx.notify();
        });
        shell.refresh_saved_facts_if_catalog_changed(true, cx);
        let repos = shell.bottom_repos(cx);
        assert_eq!(
            repos[0].key,
            Some(gitterm_core::workspace_config::RepoKey::local(&changed))
        );
        assert_eq!(
            repos[0].command.as_deref(),
            Some("printf x >> changed-run.txt")
        );
        assert_eq!(repos[0].run_state, bottom_panel::RunState::Run);
        assert_eq!(
            REPO_KEY_RESOLVES.get() - resolves,
            3,
            "one resolve per distinct dir, including shared catalog repo"
        );
    });
    h2_tests::draw(cx);
    cx.update(|window, cx| window.dispatch_action(Box::new(app_menus::RunRepoCommand), cx));
    let path = changed.join("changed-run.txt");
    let wait = |expected: &str, cx: &mut gpui::VisualTestContext| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(&path).ok().as_deref() != Some(expected) {
            assert!(Instant::now() < deadline, "fixture run output");
            std::thread::sleep(Duration::from_millis(10));
            h2_tests::draw(cx);
        }
        h2_tests::draw(cx);
    };
    wait("x", cx);
    let terminal = shell.read_with(cx, |shell, cx| {
        assert_eq!(
            shell.bottom_repos(cx)[0].run_state,
            bottom_panel::RunState::Focus
        );
        let state = shell.active(cx);
        let id = bottom_pane_ids(state, cx)[0].clone();
        let pane::PaneContent::Terminal(view) = &state.panes[&id].read(cx).content else {
            panic!("terminal");
        };
        view.clone()
    });
    cx.update(|window, cx| window.dispatch_action(Box::new(app_menus::RunRepoCommand), cx));
    h2_tests::draw(cx);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "x",
        "shortcut focuses existing run"
    );
    terminal.update(cx, |view, _| view.backend_mut().cancel());
    shell.read_with(cx, |shell, cx| {
        assert_eq!(
            shell.bottom_repos(cx)[0].run_state,
            bottom_panel::RunState::Restart
        )
    });
    cx.update(|window, cx| window.dispatch_action(Box::new(app_menus::RunRepoCommand), cx));
    wait("xx", cx);
}

// Demand the actual cached inputs, rather than the fresh action projections.
fn cached_attention_inputs(shell: &Shell, cx: &App) -> (String, String, String) {
    let attention = shell.chrome.attention(shell, cx);
    (
        format!("{:?}", shell.spine_input_with_attention(cx, &attention)),
        format!("{:?}", shell.strip_input_with_attention(cx, &attention)),
        format!("{:?}", shell.chrome.bar_input(shell, cx)),
    )
}

#[gpui::test]
fn cached_attention_inputs_follow_delegation_completion(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][0]["tabs"][0]["session_uid"] = "fixture-parent".into();
    });
    let worker = serde_json::from_value(serde_json::json!({
        "delegation_id":"fixture-worker","kind":"implement",
        "parent":{"session_uid":"fixture-parent","cwd":"/fixture","workspace":"Fixture"},
        "child":{"runner":"task_session","task_id":"fixture-task","task_session_id":"fixture-child","preset_name":"Codex"},
        "brief":"fixture","status":{"state":"running"},
        "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"
    })).unwrap();
    shell.update(cx, |shell, cx| {
        shell.roster_facts = Some(std::sync::Arc::new(data::RosterFacts {
            workers: vec![worker],
            ..Default::default()
        }));
        cx.notify();
    });
    h2_tests::draw(cx);
    let before = shell.read_with(cx, cached_attention_inputs);
    shell.update(cx, |shell, cx| {
        std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap()).workers[0].status =
            gitterm_core::tasks::DelegationStatus::Completed;
        assert_eq!(
            cached_attention_inputs(shell, cx),
            before,
            "cache primed before notify"
        );
        cx.notify();
    });
    h2_tests::draw(cx);
    let after = shell.read_with(cx, cached_attention_inputs);
    assert_ne!(after.0, before.0, "spine");
    assert_ne!(after.1, before.1, "strip");
    assert_ne!(after.2, before.2, "bar");
}

#[gpui::test]
fn cached_live_waiting_age_changes_only_after_tick(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    h2_tests::click(cx, "pstrip-workspace-2");
    workspace_navigation::settle_slide(cx, 0);
    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(notifications::Notifications::new(Instant::now()));
        });
        shell.sync_notification_panes(cx);
    });
    let chat = shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("chat");
        };
        chat.clone()
    });
    chat.update(cx, |chat, cx| {
        chat.notification_attention.event(
            &gitterm_core::chat::types::HarnessEvent::Error("fixture failure".into()),
            false,
        );
        chat.notification_attention
            .test_waiting_since(Instant::now() - Duration::from_secs(59));
        cx.notify();
    });
    h2_tests::draw(cx);
    let before = shell.read_with(cx, cached_attention_inputs);
    shell.read_with(cx, |shell, cx| {
        let attention = shell.chrome.attention(shell, cx);
        let rows = shell.spine_input_with_attention(cx, &attention).attention;
        assert_eq!(rows.len(), 1);
        assert_eq!(spine::age(rows[0].waiting), "now");
    });
    chat.update(cx, |chat, _| {
        chat.notification_attention
            .test_waiting_since(Instant::now() - Duration::from_secs(64))
    });
    shell.update(cx, |shell, cx| {
        assert_eq!(cached_attention_inputs(shell, cx), before);
        shell.chrome.tick(cx);
        let after = cached_attention_inputs(shell, cx);
        assert_ne!(
            after.0, before.0,
            "tick must discard cached session waiting ages"
        );
        let attention = shell.chrome.attention(shell, cx);
        assert!(
            shell
                .spine_input_with_attention(cx, &attention)
                .attention
                .iter()
                .any(|row| spine::age(row.waiting) == "1m")
        );
    });
}

#[gpui::test]
fn cached_attention_inputs_follow_terminal_input_flip(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h5_tests::fixture(cx);
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.new_terminal(window, cx)));
    h2_tests::draw(cx);
    let pane = shell.read_with(cx, |shell, cx| {
        let state = shell.active(cx);
        state.panes[&session_pane_id(state.active_session.unwrap())].clone()
    });
    let before = shell.read_with(cx, cached_attention_inputs);
    pane.update(cx, |pane, cx| {
        pane.terminal_title_changed("✳ Fixture question", cx);
        cx.notify();
    });
    h2_tests::draw(cx);
    let needs_input = shell.read_with(cx, cached_attention_inputs);
    assert_ne!(needs_input.0, before.0);
    assert_ne!(needs_input.1, before.1);
    assert_ne!(needs_input.2, before.2);
    pane.update(cx, |pane, cx| {
        pane.terminal_input(cx);
    });
    h2_tests::draw(cx);
    let answered = shell.read_with(cx, cached_attention_inputs);
    assert_ne!(answered.0, needs_input.0);
    assert_ne!(answered.1, needs_input.1);
    assert_ne!(answered.2, needs_input.2);
}

#[cfg(unix)]
#[gpui::test]
fn background_repo_refresh_uses_only_repo_key(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h5_tests::fixture(cx);
    let first = root.path().join("work");
    let second = root.path().join("second");
    let alias = root.path().join("alias");
    std::fs::create_dir(&second).unwrap();
    std::os::unix::fs::symlink(&first, &alias).unwrap();
    let (key, old) = shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, _| {
            let mut workspaces = owner.iced_catalog().unwrap().workspaces().to_vec();
            workspaces[0].dir = alias.to_string_lossy().into();
            workspaces[0].home = Some(alias.to_string_lossy().into());
            workspaces[0].repos = vec![alias.to_string_lossy().into()];
            owner.set_iced_workspaces_for_test(workspaces, 0);
        });
        shell.sync_repo_snapshot(cx);
        (
            shell.repo_snapshot_key.clone().unwrap(),
            shell.repo_snapshot.clone(),
        )
    });
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&second, &alias).unwrap();
    shell.update(cx, |shell, cx| {
        shell.refresh_repo_snapshot_in_background(cx);
        // Host/run outcomes and tab-only saves may obsolete facts, but do not
        // obsolete a repo refresh. Do this before the background job completes.
        shell.saved_facts_generation = shell.saved_facts_generation.wrapping_add(1);
        shell.owner.update(cx, |owner, _| {
            let mut workspaces = owner.iced_catalog().unwrap().workspaces().to_vec();
            workspaces[0].chats.push("fixture-chat".into());
            owner.set_iced_workspaces_for_test(workspaces, 0);
        });
        assert_eq!(
            shell.repo_snapshot, old,
            "keep old snapshot while resolving"
        );
    });
    h2_tests::draw(cx);
    shell.update(cx, |shell, cx| {
        assert_eq!(
            shell.bottom_repos(cx)[0].key,
            Some(gitterm_core::workspace_config::RepoKey::local(&second))
        );
        shell.owner.update(cx, |owner, _| {
            let mut workspaces = owner.iced_catalog().unwrap().workspaces().to_vec();
            workspaces[0].run_command = Some("new command".into());
            owner.set_iced_workspaces_for_test(workspaces, 0);
        });
        shell.sync_repo_snapshot(cx);
        let current = shell.repo_snapshot.clone();
        shell.apply_repo_snapshot(&key, old, cx);
        assert_eq!(
            shell.repo_snapshot, current,
            "old repo key cannot replace edited settings"
        );
    });
}
