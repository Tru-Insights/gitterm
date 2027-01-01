pub use gitterm_core::chat::transcript_model::model::roster::*;

#[cfg(target_os = "macos")]
pub(crate) fn render_summary(
    counts: RosterCounts,
    open: bool,
    appearance: crate::ChatAppearance,
    cx: &mut gpui::Context<crate::ChatView>,
) -> Option<impl gpui::IntoElement> {
    use gpui::{InteractiveElement, ParentElement, Styled, div, px, rgb};
    use gpui_component::button::Button;
    if counts.total() == 0 {
        return None;
    }
    let palette = appearance.palette();
    let color = match counts.summary_state() {
        Some(WorkerState::Waiting | WorkerState::Blocked) => palette.warn,
        Some(WorkerState::Failed) => palette.err,
        Some(WorkerState::Running | WorkerState::Queued) => palette.accent,
        Some(WorkerState::Done) | None => palette.result,
    };
    let mut parts = Vec::new();
    for (count, label) in [
        (counts.waiting, "waiting"),
        (counts.blocked, "blocked"),
        (counts.failed, "failed"),
        (counts.running, "running"),
        (counts.queued, "queued"),
        (counts.done, "done"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    let label = parts.join(" · ");
    let action = if open {
        "Hide agent list"
    } else {
        "Show agent list"
    };
    let accessibility_label = format!("{action}, {}", parts.join(", "));
    Some(
        Button::new("chat-roster-toggle")
            .debug_selector(|| "chat-roster-toggle".into())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .id("chat-roster-summary-dot")
                            .debug_selector(|| "chat-roster-summary-dot".into())
                            .size(px(6.))
                            .flex_none()
                            .rounded_full()
                            .bg(rgb(color)),
                    )
                    .child(label)
                    .child(if open { "▾" } else { "▴" }),
            )
            .accessibility_label(accessibility_label)
            .text_size(px(appearance.size(11.5)))
            .px(px(7.))
            .py(px(2.))
            .h_auto()
            .bg(gpui::rgba(0))
            .border_1()
            .border_color(rgb(color))
            .text_color(rgb(color))
            .flex_none()
            .on_click(cx.listener(|view, _, _, cx| view.toggle_roster(cx))),
    )
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render(
    input: &[RosterEntry],
    hidden: &std::collections::HashSet<String>,
    archive_count: usize,
    now_ms: u64,
    appearance: crate::ChatAppearance,
    scroll: &gpui::ScrollHandle,
    clocks: &mut std::collections::HashMap<String, gpui::Entity<Clock>>,
    cx: &mut gpui::Context<crate::ChatView>,
) -> impl gpui::IntoElement {
    use gpui::{
        AppContext, InteractiveElement, ParentElement, StatefulInteractiveElement, Styled, div,
        prelude::FluentBuilder, px, rgb,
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
    let clock_ids: std::collections::HashSet<_> = rows
        .iter()
        .filter(|row| row.state != WorkerState::Queued)
        .map(|row| row.id.as_str())
        .collect();
    clocks.retain(|id, _| clock_ids.contains(id.as_str()));
    for row in input
        .iter()
        .filter(|entry| clock_ids.contains(entry.id.as_str()))
    {
        if let Some(clock) = clocks.get(&row.id) {
            clock.update(cx, |clock, cx| clock.set(row.clone(), cx));
        } else {
            clocks.insert(row.id.clone(), cx.new(|cx| Clock::new(row.clone(), cx)));
        }
    }
    let hide_finished = hideable_finished(input, hidden).next().is_some();
    div()
        .id("chat-roster")
        .debug_selector(|| "chat-roster".into())
        .min_h_0()
        .max_h_full()
        .overflow_y_scroll()
        .track_scroll(scroll)
        .occlude()
        .flex()
        .flex_col()
        .gap(px(2.))
        .font_family("Menlo")
        .text_size(px(appearance.size(12.)))
        .text_color(rgb(palette.muted))
        .bg(rgb(palette.alt))
        .border_1()
        .border_color(rgb(palette.strong))
        .rounded(px(8.))
        .children((!rows.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .pt(px(4.))
                .px(px(6.))
                .pb(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(4.))
                        .py(px(3.))
                        .text_color(rgb(palette.fg))
                        .child("Agents")
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(6.))
                                .children((archive_count > 0).then(|| {
                                    let label = format!("Archive {archive_count} stopped");
                                    Button::new("roster-archive-stopped")
                                        .debug_selector(|| "roster-archive-stopped".into())
                                        .label(label.clone())
                                        .accessibility_label(label)
                                        .px(px(7.))
                                        .py(px(2.))
                                        .h_auto()
                                        // The chat stays dark in the Light theme.
                                        .bg(rgb(palette.alt))
                                        .border_color(rgb(palette.warn))
                                        .text_color(rgb(palette.warn))
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            cx.emit(RosterOutcome::ArchiveStopped);
                                        }))
                                }))
                                .children(hide_finished.then(|| {
                                    Button::new("roster-hide-finished")
                                        .debug_selector(|| "roster-hide-finished".into())
                                        .label("Hide finished")
                                        .accessibility_label("Hide finished agent rows")
                                        .px(px(7.))
                                        .py(px(2.))
                                        .h_auto()
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.hide_finished_roster(cx)
                                        }))
                                })),
                        ),
                )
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
                                .when(row.state == WorkerState::Queued, |meta| {
                                    meta.min_w_0().whitespace_normal().child(row.elapsed)
                                })
                                .children(clocks.get(&row.id).cloned()),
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
            recovery_held: false,
            queued_limit_label: None,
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
