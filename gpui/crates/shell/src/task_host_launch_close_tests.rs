fn session_tasks(
    shell: &Entity<crate::Shell>,
    cx: &mut gpui::VisualTestContext,
) -> Vec<(crate::data::SessionId, Option<String>)> {
    cx.read(|cx| {
        let shell = shell.read(cx);
        shell
            .active(cx)
            .sessions
            .iter()
            .map(|s| (s.id, shell.session_task(s.id, cx)))
            .collect()
    })
}

/// The active session, and whether the dock shows its pane.
fn landed(
    shell: &Entity<crate::Shell>,
    cx: &mut gpui::VisualTestContext,
) -> (Option<crate::data::SessionId>, bool) {
    cx.read(|cx| {
        let state = shell.read(cx).active(cx);
        let active = state.active_session;
        let shown =
            active.is_some_and(|id| crate::pane_id_visible(state, &crate::session_pane_id(id), cx));
        (active, shown)
    })
}

/// A shell of three plain terminal panes, the first of them selected.
fn three_normal_panes(
    cx: &mut TestAppContext,
) -> (
    Entity<crate::Shell>,
    &mut gpui::VisualTestContext,
    [crate::data::SessionId; 3],
    Fixture,
) {
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    let (host, _) = fixture.start(cx);
    cx.update(gpui_component::init);
    let (shell, vcx) = caller_shell(&fixture, &host, cx);
    // The shell's worktree root must outlive the test window.
    for _ in 0..3 {
        shell.update_in(vcx, |shell, window, cx| shell.new_terminal(window, cx));
        vcx.run_until_parked();
    }
    let ids: Vec<_> = session_tasks(&shell, vcx)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let ids: [crate::data::SessionId; 3] = ids[ids.len() - 3..].try_into().unwrap();
    (shell, vcx, ids, fixture)
}

fn select_and_close(
    shell: &Entity<crate::Shell>,
    select: crate::data::SessionId,
    close: crate::data::SessionId,
    cx: &mut gpui::VisualTestContext,
) {
    shell.update_in(cx, |shell, window, cx| {
        shell.strip_outcome(
            crate::session_strip::Outcome::SelectSession(select),
            window,
            cx,
        );
        shell.strip_outcome(
            crate::session_strip::Outcome::CloseSession(close),
            window,
            cx,
        )
    });
    cx.run_until_parked();
}

/// Issue 97, Iced's `Event::TabClose` (src/main.rs): closing the active
/// normal pane keeps its index, so the pane to its right is active and shown.
#[gpui::test]
fn closing_the_middle_normal_pane_lands_on_the_right_one(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (shell, vcx, [_, b, c], _fixture) = three_normal_panes(cx);
    select_and_close(&shell, b, b, vcx);
    assert_eq!(landed(&shell, vcx), (Some(c), true));
}

/// Closing the last normal pane lands on the new last one.
#[gpui::test]
fn closing_the_last_normal_pane_lands_on_the_new_last(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (shell, vcx, [_, b, c], _fixture) = three_normal_panes(cx);
    select_and_close(&shell, c, c, vcx);
    assert_eq!(landed(&shell, vcx), (Some(b), true));
}

/// Closing a normal pane that is not active leaves the active pane active
/// and shown. (Iced keeps the active *index*, so closing a tab left of the
/// active one shifts its active tab one to the right; GPUI keeps the pane.)
#[gpui::test]
fn closing_an_inactive_normal_pane_keeps_the_active_one(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (shell, vcx, [a, b, c], _fixture) = three_normal_panes(cx);
    select_and_close(&shell, b, c, vcx);
    assert_eq!(landed(&shell, vcx), (Some(b), true));
    select_and_close(&shell, b, a, vcx);
    assert_eq!(landed(&shell, vcx), (Some(b), true));
}
