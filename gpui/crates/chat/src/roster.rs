pub use gitterm_core::chat::transcript_model::model::roster::*;

#[cfg(target_os = "macos")]
pub(crate) fn render(
    input: &[RosterEntry],
    hidden: &std::collections::HashSet<String>,
    now_ms: u64,
    appearance: crate::ChatAppearance,
    clocks: &mut std::collections::HashMap<String, gpui::Entity<Clock>>,
    cx: &mut gpui::Context<crate::ChatView>,
) -> impl gpui::IntoElement {
    use gpui::{
        AppContext, InteractiveElement, ParentElement, StatefulInteractiveElement, Styled, div, px,
        rgb,
    };
    use gpui_component::button::Button;
    let palette = appearance.palette();
    let rows: Vec<_> = rows(input, now_ms)
        .into_iter()
        .filter(|row| {
            !hidden.contains(&row.id)
                && exec_parent(&row.id).is_none_or(|parent| !hidden.contains(parent))
        })
        .collect();
    clocks.retain(|id, _| rows.iter().any(|row| &row.id == id));
    for row in input
        .iter()
        .filter(|entry| rows.iter().any(|row| row.id == entry.id))
    {
        if let Some(clock) = clocks.get(&row.id) {
            clock.update(cx, |clock, cx| clock.set(row.clone(), cx));
        } else {
            clocks.insert(row.id.clone(), cx.new(|cx| Clock::new(row.clone(), cx)));
        }
    }
    div()
        .id("chat-roster")
        .max_h(px(98.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(2.))
        .font_family("Menlo")
        .text_size(px(appearance.size(12.)))
        .text_color(rgb(palette.muted))
        .children((!rows.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .border_t_1()
                .border_color(rgb(palette.border))
                .pt(px(4.))
                .px(px(6.))
                .pb(px(6.))
                .children(rows.into_iter().map(|row| {
                    let id = row.id.clone();
                    let dismiss_id = row.id.clone();
                    let show_dismiss = shows_dismiss(row.state);
                    let selector = format!("roster-{}", row.id);
                    div()
                        .id(gpui::SharedString::from(selector.clone()))
                        .debug_selector(move || selector.clone())
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(4.))
                        .py(px(1.))
                        .cursor_pointer()
                        .rounded(px(4.))
                        .hover(|style| style.bg(rgb(palette.border)))
                        .on_click(cx.listener(move |view, _, window, cx| {
                            view.roster_outcome(RosterOutcome::Open { id: id.clone() }, window, cx)
                        }))
                        .child(
                            div()
                                .id(gpui::SharedString::from(format!("roster-dot-{}", row.id)))
                                .debug_selector({
                                    let id = row.id.clone();
                                    move || format!("roster-dot-{id}")
                                })
                                .size(px(7.))
                                .rounded_full()
                                .flex_shrink_0()
                                .bg(rgb(match row.state {
                                    WorkerState::Running => palette.accent,
                                    WorkerState::Queued => palette.muted,
                                    WorkerState::Waiting | WorkerState::Blocked => palette.warn,
                                    WorkerState::Done => palette.result,
                                    WorkerState::Failed => palette.err,
                                })),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .text_color(rgb(palette.fg))
                                .child(row.name),
                        )
                        // Iced's `.ro-what` gives checkout the flexible clipped area.
                        .child(
                            div()
                                .debug_selector({
                                    let id = row.id.clone();
                                    move || format!("roster-what-{id}")
                                })
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(row.what),
                        )
                        .child(
                            div()
                                .debug_selector({
                                    let id = row.id.clone();
                                    move || format!("roster-meta-{id}")
                                })
                                .whitespace_nowrap()
                                .child(clocks[&row.id].clone()),
                        )
                        .children(show_dismiss.then(|| {
                            Button::new(gpui::SharedString::from(format!(
                                "roster-dismiss-{}",
                                row.id
                            )))
                            .debug_selector(move || format!("roster-dismiss-{dismiss_id}"))
                            .label("×")
                            .tooltip("Hide from this list")
                            .accessibility_label("Hide from this list")
                            .h(px(16.))
                            .min_w(px(16.))
                            .px(px(4.))
                            .py_0()
                            .bg(gpui::rgba(0))
                            .border_0()
                            .on_click(cx.listener(
                                move |view, _, window, cx| {
                                    cx.stop_propagation();
                                    view.roster_outcome(
                                        RosterOutcome::Dismiss { id: row.id.clone() },
                                        window,
                                        cx,
                                    );
                                },
                            ))
                        }))
                }))
        }))
}

/// A clock owns its invalidation. In particular, ticking it must not notify
/// ChatView and invalidate the retained transcript or the host's observers.
#[cfg(target_os = "macos")]
pub(crate) struct Clock {
    entry: RosterEntry,
    text: String,
}
#[cfg(target_os = "macos")]
impl Clock {
    fn new(entry: RosterEntry, _: &mut gpui::Context<Self>) -> Self {
        let mut clock = Self {
            entry,
            text: String::new(),
        };
        clock.text = elapsed_text(&clock.entry, crate::composer::now_ms());
        clock
    }
    fn set(&mut self, entry: RosterEntry, cx: &mut gpui::Context<Self>) {
        self.entry = entry;
        // Other paints (typing/hover) sampled the clock too before extraction.
        self.tick(crate::composer::now_ms(), cx);
    }
    pub(crate) fn tick(&mut self, now: u64, cx: &mut gpui::Context<Self>) {
        let text = elapsed_text(&self.entry, now);
        if text != self.text {
            self.text = text;
            cx.notify();
        }
    }
}
#[cfg(target_os = "macos")]
impl gpui::Render for Clock {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        self.text.clone()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod clock_tests {
    use super::*;
    use gpui::{AppContext, TestAppContext};
    #[gpui::test]
    fn child_clock_publishes_only_changed_text_and_freezes_on_completion(cx: &mut TestAppContext) {
        let row = RosterEntry {
            id: "sub:placeholder".into(),
            name: "Worker".into(),
            model: String::new(),
            checkout: String::new(),
            activity: String::new(),
            state: WorkerState::Running,
            started_at_ms: Some(0),
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            sequence: 0,
        };
        let clock = cx.new(|cx| Clock::new(row.clone(), cx));
        clock.update(cx, |clock, cx| clock.tick(120_000, cx));
        let notifies = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = notifies.clone();
        let _observer = cx.update(|cx| cx.observe(&clock, move |_, _| count.set(count.get() + 1)));
        clock.update(cx, |clock, cx| clock.tick(120_500, cx));
        assert_eq!(notifies.get(), 0);
        clock.update(cx, |clock, cx| clock.tick(121_000, cx));
        assert_eq!(notifies.get(), 1);
        clock.update(cx, |clock, cx| {
            clock.set(
                RosterEntry {
                    state: WorkerState::Done,
                    ended_at_ms: Some(122_000),
                    ..row
                },
                cx,
            )
        });
        assert_eq!(notifies.get(), 2);
        clock.update(cx, |clock, cx| clock.tick(200_000, cx));
        assert_eq!(notifies.get(), 2);
        assert_eq!(clock.read_with(cx, |clock, _| clock.text.clone()), "2m 2s");
    }
}
