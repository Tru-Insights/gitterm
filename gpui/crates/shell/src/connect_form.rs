//! Iced's "Connect Remote Host" form. Preview keeps drafts local; Live uses
//! the same core persistence and validation as Iced, off the UI thread.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, rgb, rgba,
};
use gpui_component::{
    Sizable as _,
    button::Button,
    input::{Input, InputEvent, InputState},
};

use crate::stage4_live::Stage4Live;
use crate::theme::Palette;
use gitterm_core::remote::{config::RemoteAgentConfig, state::Identity};

pub const CONNECT_UNAVAILABLE: &str = "Connect · not available in preview";

#[derive(Clone, Debug)]
pub enum ConnectFormOutcome {
    Close,
    SaveFailed(String),
    Saved {
        agent: RemoteAgentConfig,
        attempt: u64,
    },
}

pub struct ConnectForm {
    name: Entity<InputState>,
    endpoint: Entity<InputState>,
    token: Entity<InputState>,
    status: Option<String>,
    live: Option<Stage4Live>,
    saved: Option<Identity>,
    saving: bool,
    attempt: u64,
    saved_token: String,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ConnectFormOutcome> for ConnectForm {}

impl ConnectForm {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| {
            let input = InputState::new(window, cx).placeholder("Mac mini");
            input.focus(window, cx);
            input
        });
        let endpoint = cx
            .new(|cx| InputState::new(window, cx).placeholder("http://host-or-tailscale-ip:7777"));
        let token = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("paste the agent token");
            input.set_masked(true, window, cx);
            input
        });
        let subscriptions = [&name, &endpoint, &token]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |this, _, event, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit(cx);
                    }
                })
            })
            .collect();
        Self {
            name,
            endpoint,
            token,
            status: None,
            live: None,
            saved: None,
            saving: false,
            attempt: 0,
            saved_token: String::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Draft values (name, endpoint); the token is never exposed here.
    pub fn draft(&self, cx: &App) -> (String, String) {
        (
            self.name.read(cx).value().to_string(),
            self.endpoint.read(cx).value().to_string(),
        )
    }

    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub(crate) fn enable_live(&mut self, live: Stage4Live) {
        self.live = Some(live);
    }

    pub(crate) fn is_saving(&self) -> bool {
        self.saving
    }

    pub(crate) fn saved_matches(&self, remote: &RemoteAgentConfig, attempt: u64) -> bool {
        self.attempt == attempt
            && self.saved.as_ref().is_some_and(|saved| {
                saved.remote_id() == remote.id && saved.endpoint() == remote.endpoint
            })
    }

    pub(crate) fn connection_failed(&mut self, error: &str, cx: &mut Context<Self>) {
        let token = self.saved_token.trim();
        let safe = if token.is_empty() {
            error.to_string()
        } else {
            error.replace(token, "[redacted]")
        };
        self.status = Some(format!("Connection failed: {safe}"));
        cx.notify();
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        let Some(live) = self.live.clone() else {
            self.status = Some(CONNECT_UNAVAILABLE.into());
            cx.notify();
            return;
        };
        if self.saving {
            return;
        }
        let name = self.name.read(cx).value().to_string();
        let endpoint = self.endpoint.read(cx).value().to_string();
        let token = self.token.read(cx).value().to_string();
        let saved = self.saved.clone();
        self.saving = true;
        self.attempt += 1;
        self.saved_token = token.clone();
        let write = cx
            .background_executor()
            .spawn(async move { live.save_connection(name, endpoint, token, saved) });
        cx.spawn(async move |form, cx| {
            let result = write.await;
            _ = form.update(cx, |form, cx| {
                form.saving = false;
                match result {
                    Ok(agent) => {
                        form.saved = Some(
                            Identity::new(agent.id.clone(), agent.endpoint.clone())
                                .expect("shared connect writer validated the saved identity"),
                        );
                        form.status = Some("Connecting…".into());
                        cx.emit(ConnectFormOutcome::Saved {
                            agent,
                            attempt: form.attempt,
                        });
                    }
                    Err(error) => {
                        form.status = Some(error.clone());
                        cx.emit(ConnectFormOutcome::SaveFailed(error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Focusable for ConnectForm {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl Render for ConnectForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let dark = p.base == 0x1e1e2e;
        let live = self.live.is_some();
        let field = |label: &'static str, selector: &'static str, state: &Entity<InputState>| {
            div()
                .debug_selector(move || selector.into())
                .when(live, |field| {
                    let state = state.clone();
                    // Iced focuses the whole field, including its padded area.
                    field.on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                        state.focus_handle(cx).focus(window, cx);
                    })
                })
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(p.subtext0))
                        .child(label),
                )
                .child(
                    Input::new(state)
                        .small()
                        .bg(rgb(p.base))
                        .when(live, |input| {
                            input
                                .focus_bordered(false)
                                .border_color(rgb(p.border))
                                .font_family("Menlo")
                                .text_size(px(12.))
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(px(3.))
                        }),
                )
        };
        let status: SharedString = self.status.clone().unwrap_or_default().into();
        let card = div()
            .id("connect-form-card")
            .debug_selector(|| "connect-form-card".into())
            .flex()
            .flex_col()
            .gap(px(if live { 10. } else { 4. }))
            .w(px(if live { 460. } else { 420. }))
            .py(px(if live { 24. } else { 20. }))
            .px(px(if live { 28. } else { 20. }))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(p.border))
            .bg(rgb(p.mantle))
            .text_color(rgb(p.text))
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(div().text_size(px(14.)).child("Connect Remote Host"))
            .child(div().h(px(8.)))
            .child(field("Name", "connect-form-name", &self.name))
            .child(field("Endpoint", "connect-form-endpoint", &self.endpoint))
            .child(field("Token", "connect-form-token", &self.token))
            .child(div().text_size(px(10.)).text_color(rgb(p.muted)).child(
                "This Mac's agent keeps the token. You can also enter a file: or keychain: reference.",
            ))
            .child(div().h(px(4.)))
            .child(
                div()
                    .debug_selector(|| "connect-form-status".into())
                    .text_size(px(11.))
                    .text_color(rgb(if self.status.as_deref() == Some("Connecting…") {
                        p.subtext0
                    } else {
                        p.red
                    }))
                    .child(status),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1())
                    .child(
                        Button::new("connect-form-close")
                            .debug_selector(|| "connect-form-close".into())
                            .outline()
                            .small()
                            .label("Close")
                            .when(live, |button| {
                                button
                                    .bg(rgba(0x00000000))
                                    .font_family("Menlo")
                                    .text_size(px(12.))
                                    .text_color(rgb(p.subtext0))
                                    .border_color(rgb(p.border))
                                    .rounded(px(3.))
                                    .px(px(14.))
                                    .py(px(4.))
                            })
                            .on_click(
                                cx.listener(|_, _, _, cx| cx.emit(ConnectFormOutcome::Close)),
                            ),
                    )
                    .child(
                        Button::new("connect-form-connect")
                            .debug_selector(|| "connect-form-connect".into())
                            .outline()
                            .small()
                            .label("Connect")
                            .when(live, |button| {
                                button
                                    .bg(rgba(0x00000000))
                                    .font_family("Menlo")
                                    .text_size(px(12.))
                                    .text_color(rgb(p.blue))
                                    .border_color(rgb(p.blue))
                                    .rounded(px(3.))
                                    .px(px(14.))
                                    .py(px(4.))
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            );
        div()
            .id("connect-form")
            .debug_selector(|| "connect-form".into())
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(if dark { 0x11111bcc } else { 0xdce0e8cc }))
            .on_key_down(cx.listener(|_, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.emit(ConnectFormOutcome::Close);
                    cx.stop_propagation();
                }
            }))
            .child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn preview_submit_is_disabled_and_connection_failure_is_redacted(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let (form, cx) = cx.add_window_view(ConnectForm::new);
        cx.update(|window, cx| {
            form.update(cx, |form, cx| {
                form.name
                    .update(cx, |input, cx| input.set_value("Mac mini", window, cx));
                form.endpoint.update(cx, |input, cx| {
                    input.set_value("fixture.invalid:7777", window, cx)
                });
                form.token.update(cx, |input, cx| {
                    input.set_value("synthetic-connect-secret", window, cx)
                });
                form.submit(cx);
                assert_eq!(form.status(), Some(CONNECT_UNAVAILABLE));
                form.saved_token = "synthetic-connect-secret".into();
                form.connection_failed("synthetic-connect-secret rejected", cx);
                assert_eq!(
                    form.status(),
                    Some("Connection failed: [redacted] rejected")
                );
            });
        });
    }
}
