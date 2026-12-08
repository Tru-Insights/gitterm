//! Synthetic input through the real Shell; no processes or saved user chats.
use super::*;
use gpui::TestAppContext;
use std::{
    cell::Cell,
    time::{Duration, SystemTime},
};

thread_local! {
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
