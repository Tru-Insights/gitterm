pub use gitterm_core::chat::transcript_model::composer::*;

/// Source of the menu entries, asked again each time the menu opens.
#[cfg(target_os = "macos")]
pub type CheckoutSource = std::rc::Rc<dyn Fn(&gpui::App) -> Vec<CheckoutChoice>>;

#[cfg(target_os = "macos")]
pub(crate) use ui::ComposerRender;

#[cfg(target_os = "macos")]
mod ui {
    use super::*;
    use crate::view::ChatView;
    use gpui::{
        Context, Div, Entity, Focusable, InteractiveElement, IntoElement, ParentElement, Stateful,
        StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px, rgb,
    };
    use gpui_component::{
        Disableable,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        input::{Textarea, TextareaState},
    };

    /// Shared Iced-style popup surface for slash and composer chip menus.
    fn plain_menu(
        id: &'static str,
        palette: crate::ChatPalette,
        min_width: f32,
        max_height: f32,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .debug_selector(move || id.into())
            .absolute()
            .bottom(gpui::relative(1.))
            .mb(px(6.))
            .left_0()
            .min_w(px(min_width))
            .max_h(px(max_height))
            .overflow_y_scroll()
            .occlude()
            .flex()
            .flex_col()
            .p(px(4.))
            .bg(rgb(palette.alt))
            .border_1()
            .border_color(rgb(palette.strong))
            .rounded(px(8.))
    }

    /// Plain, non-button menu row. Callers attach their existing click behavior.
    fn plain_menu_row(
        id: String,
        appearance: crate::ChatAppearance,
        palette: crate::ChatPalette,
        selected: bool,
        disabled: bool,
    ) -> Stateful<Div> {
        let selector = id.clone();
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .gap(px(8.))
            .w_full()
            .px(px(8.))
            .py(px(5.))
            .text_size(px(appearance.size(12.5)))
            .text_color(rgb(palette.fg))
            .when(selected, |row| row.bg(rgb(palette.block)))
            .when(disabled, |row| row.opacity(0.45))
            .hover(|row| row.bg(rgb(palette.block)))
    }

    fn menu_hint(
        text: impl Into<gpui::SharedString>,
        appearance: crate::ChatAppearance,
        palette: crate::ChatPalette,
    ) -> Div {
        div()
            .px(px(8.))
            .pt(px(4.))
            .pb(px(2.))
            .text_size(px(appearance.size(11.)))
            .text_color(rgb(palette.muted))
            .whitespace_nowrap()
            .child(text.into())
    }

    fn menu_section(
        text: &str,
        first: bool,
        appearance: crate::ChatAppearance,
        palette: crate::ChatPalette,
    ) -> Stateful<Div> {
        let selector = match text {
            "Effort" => "effort-section",
            "Context window" => "context-section",
            _ => "menu-section",
        };
        div()
            .id(selector)
            .debug_selector(move || selector.into())
            .px(px(8.))
            .pt(px(6.))
            .pb(px(2.))
            .mt(px(if first { 0. } else { 4. }))
            .when(!first, |section| {
                section.border_t_1().border_color(rgb(palette.border))
            })
            .text_size(px(appearance.size(10.5)))
            .text_color(rgb(palette.muted))
            .child(text.to_uppercase())
    }

    fn menu_mark(
        mark: &str,
        appearance: crate::ChatAppearance,
        palette: crate::ChatPalette,
    ) -> Div {
        div()
            .w(px(12.))
            .flex_none()
            .text_size(px(appearance.size(12.)))
            .text_color(rgb(palette.accent))
            .child(mark.to_owned())
    }
    pub(crate) trait ComposerRender {
        fn render_activity(&self, appearance: crate::ChatAppearance) -> impl IntoElement;
        #[allow(clippy::too_many_arguments)]
        fn render(
            &self,
            input: &Entity<TextareaState>,
            review: &crate::view::review_ui::ReviewComposer,
            unavailable: Option<String>,
            send_blocked: bool,
            slash_scroll: &gpui::ScrollHandle,
            appearance: crate::ChatAppearance,
            window: &gpui::Window,
            cx: &mut Context<ChatView>,
        ) -> impl IntoElement;
    }
    impl ComposerRender for ComposerState {
        fn render_activity(&self, appearance: crate::ChatAppearance) -> impl IntoElement {
            let palette = appearance.palette();
            let color = if self.pending_request {
                palette.warn
            } else if self.streaming {
                palette.accent
            } else {
                palette.result
            };
            div()
                .id("chat-activity")
                .debug_selector(|| "chat-activity".into())
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(6.))
                .pt(px(4.))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .font_family("Menlo")
                .text_size(px(appearance.size(12.)))
                .text_color(rgb(palette.muted))
                .child(div().size(px(7.)).flex_none().rounded_full().bg(rgb(color)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(self.status_at(now_ms())),
                )
        }

        // Keep host appearance explicit alongside the retained input and delivery state.
        #[allow(clippy::too_many_arguments)]
        fn render(
            &self,
            input: &Entity<TextareaState>,
            review: &crate::view::review_ui::ReviewComposer,
            unavailable: Option<String>,
            send_blocked: bool,
            slash_scroll: &gpui::ScrollHandle,
            appearance: crate::ChatAppearance,
            window: &gpui::Window,
            cx: &mut Context<ChatView>,
        ) -> impl IntoElement {
            let palette = appearance.palette();
            let disabled = unavailable.is_some();
            let owner = cx.entity().downgrade();
            let draft = input.read(cx).value();
            let focused = !disabled && input.read(cx).focus_handle(cx).is_focused(window);
            let show_slash = !disabled
                && input.read(cx).focus_handle(cx).is_focused(window)
                && input.read(cx).selected_range().start == draft.len();
            div().id("composer-controls").debug_selector(|| "composer-controls".into()).relative().flex().flex_col().gap(px(6.))
                .capture_any_mouse_down(cx.listener(|view, _, _, cx| view.reopen_slash(cx)))
                .on_click(cx.listener(|view, _, window, cx| { if view.review.open { view.close_review(window, cx); } view.close_picker(cx); view.reopen_slash(cx); cx.stop_propagation(); }))
                .on_drop(cx.listener(|view, paths: &gpui::ExternalPaths, window, cx| {
                    view.attach_paths(paths.0.to_vec(), cx);
                    view.focus_composer(window, cx);
                }))
                .children(self.notice.iter().map(|notice| div().debug_selector(|| "composer-notice".into()).text_color(rgb(palette.err)).child(notice.clone())))
                .child(div().id("composer-input").debug_selector(|| "composer-input".into())
                    .flex().items_end().gap(px(5.)).pr(px(4.)).rounded(px(6.)).bg(rgb(palette.alt))
                    .border_1().border_color(rgb(if focused { palette.accent } else { palette.strong }))
                    .when(focused, |frame| frame.shadow(vec![gpui::BoxShadow { color: rgb(palette.accent).into(), offset: gpui::point(px(0.), px(0.)), blur_radius: px(0.), spread_radius: px(1.), inset: false }]))
                    .child(div().flex_1().min_w_0().overflow_hidden()
                        .child(Textarea::new(input).disabled(disabled)
                            .on_paste(move |item, _, cx| owner.update(cx, |view, cx| view.paste_images(item, cx)).unwrap_or(false))
                            .appearance(false).bordered(false).min_h(px(36.)).max_h(px(198.)).bg(rgb(palette.alt)).text_color(rgb(palette.fg))
                            .pl(px(10.)).pr(px(5.)).py(px(7.))
                            .text_size(px(appearance.size(13.5)))))
                    // One text line tall, so the buttons centre on the last line at any font size.
                    .child(div().flex().flex_none().h(px(50.)).items_center().gap(px(5.))
                        .child({ let send = Button::new("send").debug_selector(|| "composer-send".into())
                            .child(div().text_size(px(appearance.size(13.))).child("Send")).px(px(14.)).py(px(5.)).h_auto().bg(rgb(palette.accent)).text_color(rgb(palette.base))
                            .accessibility_label("Send message")
                            .disabled(send_blocked)
                            // The instance `bg` outlives the disabled style.
                            .when(send_blocked, |send| send.opacity(0.4))
                            .on_click(cx.listener(|view, _, window, cx| view.send(window, cx)));
                            match self.send_tooltip(disabled || self.pending_request) { Some(tip) => send.tooltip(tip), None => send } })
                        .child(Button::new("stop").custom(ButtonCustomVariant::new(cx).color(rgb(palette.err).into()).foreground(rgb(palette.base).into()).hover(rgb(palette.err).into()).active(rgb(palette.err).into())).debug_selector(|| "composer-stop".into()).child(div().text_size(px(appearance.size(13.))).child("Stop")).px(px(14.)).py(px(5.)).h_auto().bg(rgb(palette.err)).text_color(rgb(palette.base)).border_1().border_color(rgb(palette.err)).rounded(px(6.))
                            .accessibility_label("Stop the current response")
                            .disabled(disabled || !self.streaming)
                            .when(disabled || !self.streaming, |stop| stop.opacity(0.4))
                            .on_click(cx.listener(|view, _, _, cx| view.stop(cx))))))
                .children(show_slash.then(|| {
                    let matches = self.slash_matches(&draft);
                    let waiting = !self.commands_ready && !self.slash_dismissed && draft.starts_with('/') && !draft[1..].chars().any(char::is_whitespace);
                    let selected = self.slash_index.min(matches.len().saturating_sub(1));
                    (!matches.is_empty() || waiting).then(|| {
                        plain_menu("slash-commands", palette, 210., 360.)
                            .right_0()
                            .track_scroll(slash_scroll)
                            .child(menu_hint(if waiting {
                                "Commands · listed after the session starts"
                            } else { "Commands · ↑↓ choose · Enter runs · Tab fills in" }, appearance, palette))
                            .children(matches.into_iter().enumerate().map(|(index, command)| {
                                let name = command.name.clone();
                                let selector = format!("slash-{name}");
                                plain_menu_row(selector, appearance, palette, index == selected, false)
                                    .cursor_pointer()
                                    .gap(px(12.))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, window, cx| { window.prevent_default(); cx.stop_propagation(); })
                                    .on_click(cx.listener(move |view, _, window, cx| view.select_slash(&name, window, cx)))
                                    .when_some(command.tooltip().map(str::to_owned), |row, tip| row.tooltip(move |window, cx| {
                                        gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                                    }))
                                    .child(div().id(format!("slash-label-{index}")).debug_selector(move || format!("slash-label-{index}")).w(gpui::relative(0.32)).min_w(px(140.)).overflow_hidden().child(command.label()))
                                    .child(div().flex_1().min_w_0().text_size(px(appearance.size(12.))).text_color(rgb(palette.muted)).overflow_hidden().child(command.description.clone()))
                            }))
                    })
                }).flatten())
                .child(div().id("composer-chips").relative().flex().flex_wrap().gap(px(4.))
                    .font_family("Menlo").text_size(px(appearance.size(12.))).text_color(rgb(palette.muted))
                    .children(self.chips().into_iter().map(|(id, label)| {
                        if id == "guidelines" {
                            return div().id("composer-guidelines").debug_selector(|| "composer-guidelines".into())
                                .px(px(8.)).py(px(4.)).cursor_default().child(label)
                                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new(GUIDELINES_TOOLTIP).build(window, cx))
                                .into_any_element();
                        }
                        let mut chip = Button::new(gpui::SharedString::from(format!("composer-{id}")))
                            .debug_selector(move || format!("composer-{id}"))
                            .child(div().flex().items_center().gap(px(5.)).font_family("Menlo").text_size(px(appearance.size(12.)))
                                .children((id == "checkout").then(|| div().id("composer-checkout-icon").debug_selector(|| "composer-checkout-icon".into()).size(px(12.)).flex_none()
                                    .child(gpui_component::Icon::default().data(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5"><path d="M1.5 4.2c0-.7.5-1.2 1.2-1.2h3.4l1.6 1.7h5.6c.7 0 1.2.5 1.2 1.2v6.4c0 .7-.5 1.2-1.2 1.2H2.7c-.7 0-1.2-.5-1.2-1.2z"/></svg>"#.as_slice()).size(px(12.)))))
                                .child(div().id(gpui::SharedString::from(format!("composer-{id}-label"))).debug_selector(move || format!("composer-{id}-label")).child(label)))
                            .disabled(match id {
                                "review" => !matches!(self.backend, Some(gitterm_core::chat::types::AgentBackend::Claude)),
                                "checkout" => false,
                                _ => disabled || crate::pickers::Picker::from_chip(id).is_none_or(|picker| self.catalog.options(picker).is_empty()),
                            })
                            .on_click(cx.listener(move |view, _, window, cx| {
                                if id == "review" { view.toggle_review(window, cx); }
                                else if let Some(picker) = crate::pickers::Picker::from_chip(id) { view.toggle_picker(picker, window, cx); }
                                cx.stop_propagation();
                            }))
                            .px(px(8.)).py(px(4.)).h_auto().bg(rgb(palette.block))
                            .text_color(rgb(if id == "mode" { mode_color(mode_tone(&self.mode_value), palette) } else { palette.muted }))
                            .border_1().border_color(rgb(if id == "mode" { mode_border(mode_tone(&self.mode_value), palette) } else { palette.strong })).rounded(px(6.));
                        let icon = match id {
                            "model" => Some(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="currentColor"><path d="M8 0.8l1.7 4.6 4.7 1.6-4.7 1.7L8 13.4 6.3 8.7 1.6 7l4.7-1.6z"/></svg>"#.as_slice()),
                            "effort" => Some(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6"><path d="M2.5 11.5a5.5 5.5 0 1 1 11 0"/><path d="M8 11.5l2.6-3.4"/></svg>"#.as_slice()),
                            "mode" => Some(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6"><rect x="3" y="7" width="10" height="7.5" rx="1.5"/><path d="M5.2 7V5a2.8 2.8 0 0 1 5.6 0v2"/></svg>"#.as_slice()),
                            _ => None,
                        };
                        if let Some(icon) = icon {
                            chip = chip.icon(gpui_component::Icon::default().data(icon).size(px(12.)));
                        }
                        if let Some(tip) = self.chip_tooltip(id, unavailable.as_deref()) { chip = chip.tooltip(tip); }
                        chip.into_any_element()
                    }))
                    .children(review.open.then(|| review.render(self.streaming || self.pending_request, appearance, cx))))
                .children(self.picker.filter(|picker| *picker == crate::pickers::Picker::Checkout).map(|_| {
                    plain_menu("checkout-picker", palette, 210., 320.)
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .children((!disabled && self.checkout_locked.is_none()).then(|| menu_hint("Run this chat in", appearance, palette)))
                        .children(self.checkout_choices.iter().filter(|_| !disabled && self.checkout_locked.is_none()).enumerate().map(|(index, choice)| {
                            let (path, label) = (choice.path.clone(), choice.label.clone());
                            let current = self.checkout_path.as_deref() == Some(choice.path.as_str());
                            plain_menu_row(format!("checkout-option-{index}"), appearance, palette, false, false)
                                .cursor_pointer()
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.choose_checkout(&path, &label, window, cx);
                                    cx.stop_propagation();
                                }))
                                .child(menu_mark(if current { "✓" } else { "" }, appearance, palette))
                                .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(choice.label.clone()))
                                .children((!choice.detail.is_empty()).then(|| div().ml_auto().max_w(px(220.)).overflow_hidden().whitespace_nowrap().text_align(gpui::TextAlign::Right).text_size(px(appearance.size(11.))).text_color(rgb(palette.muted)).child(choice.detail.clone())))
                        }))
                        .child(plain_menu_row("checkout-open-editor".into(), appearance, palette, false, false)
                            .cursor_pointer()
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.open_checkout_in_editor(window, cx);
                                cx.stop_propagation();
                            }))
                            .child(menu_mark("", appearance, palette))
                            .child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child("Open in editor"))
                            .child(div().ml_auto().max_w(px(220.)).overflow_hidden().whitespace_nowrap().text_align(gpui::TextAlign::Right).text_size(px(appearance.size(11.))).text_color(rgb(palette.muted)).child("Open this checkout folder")))
                }))
                .children(self.picker.filter(|picker| !disabled && *picker != crate::pickers::Picker::Checkout).map(|picker| {
                    let options = self.catalog.options(picker);
                    plain_menu("setting-picker", palette, if picker == crate::pickers::Picker::Mode { 190. } else { 210. }, 320.)
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .children((picker == crate::pickers::Picker::Mode || picker == crate::pickers::Picker::Model).then(|| menu_hint(options.first().map_or("", |row| row.section), appearance, palette)))
                        .children((picker == crate::pickers::Picker::Effort && options.first().is_some_and(|row| row.section != "Effort")).then(|| menu_section("Effort", true, appearance, palette)))
                        .children((picker == crate::pickers::Picker::Effort && options.first().is_some_and(|row| row.section != "Effort")).then(|| menu_hint("This model has no effort setting", appearance, palette)))
                        .children(options.iter().enumerate().map(|(index, row)| {
                            let change = row.change.clone();
                            let new_section = index == 0 || options[index - 1].section != row.section;
                            let mark = if row.selected { "✓" } else if self.pending_setting.as_ref() == Some(&row.change) { "…" } else { "" };
                            let mut option = plain_menu_row(format!("setting-option-{index}"), appearance, palette, false, row.disabled)
                                .when(!row.disabled, |item| item.cursor_pointer().on_click(cx.listener(move |view, _, window, cx| {
                                    view.choose_setting(change.clone(), window, cx);
                                    cx.stop_propagation();
                                })));
                            option = option.child(menu_mark(mark, appearance, palette))
                                .child(div().id(format!("setting-label-{index}")).debug_selector(move || format!("setting-label-{index}")).flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(row.label.clone()))
                                .children((!row.description.is_empty()).then(|| div().ml_auto().max_w(px(220.)).overflow_hidden().whitespace_nowrap().text_align(gpui::TextAlign::Right).text_size(px(appearance.size(11.))).text_color(rgb(palette.muted)).child(row.description.clone())));
                            if picker == crate::pickers::Picker::Effort {
                                div().flex().flex_col()
                                    .children(new_section.then(|| menu_section(row.section, index == 0 && row.section == "Effort", appearance, palette)))
                                    .child(option.into_any_element())
                                    .into_any_element()
                            } else {
                                option.into_any_element()
                            }
                        }))
                }))
        }
    }

    fn mode_color(tone: ModeTone, palette: crate::ChatPalette) -> u32 {
        match tone {
            ModeTone::Muted => palette.muted,
            ModeTone::Accent => palette.accent,
            ModeTone::Result => palette.result,
            ModeTone::Warn => palette.warn,
            ModeTone::Error => palette.err,
        }
    }

    fn mode_border(tone: ModeTone, palette: crate::ChatPalette) -> u32 {
        match tone {
            ModeTone::Muted => palette.strong,
            ModeTone::Accent => palette.accent,
            ModeTone::Result => palette.result,
            ModeTone::Warn => palette.warn,
            ModeTone::Error => palette.err,
        }
    }
}

#[cfg(test)]
#[path = "composer/tests.rs"]
mod tests;

/// Iced's `__insertComposerText`: the input engine replaces its selection,
/// emits Change (for auto-grow/slash state), and never emits PressEnter.
#[cfg(target_os = "macos")]
pub(crate) fn insert_dictation(
    input: &mut gpui_component::input::TextareaState,
    text: &str,
    focus: bool,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<gpui_component::input::TextareaState>,
) {
    use gpui::Focusable as _;
    if text.is_empty() {
        return;
    }
    input.replace(text.to_owned(), window, cx);
    cx.emit(gpui_component::input::InputEvent::Change);
    if focus {
        input.focus_handle(cx).focus(window, cx);
    }
}
