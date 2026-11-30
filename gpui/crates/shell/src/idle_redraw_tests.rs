//! Real Shell adoption/attention wiring, deterministic terminal, no native app or PTY.
use super::*;
use gpui::TestAppContext;
use std::{cell::Cell, time::Duration};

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
