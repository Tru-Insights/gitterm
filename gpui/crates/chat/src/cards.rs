use crate::{
    adapter::Receipt,
    appearance::ChatAppearance,
    events::RuntimeRequestKind,
    intents::{ChatIntent, PermissionDecision, Question, QuestionAnswer},
    model::Row,
    view::IntentCallback,
};
use gitterm_core::chat::transcript_model::cards::*;
use gpui::prelude::FluentBuilder;
use gpui::{
    AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement, ParentElement, Render,
    Styled, Subscription, Window, div, px, relative, rgb,
};
use gpui_component::{
    Disableable,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement,
};

struct AnswerDraft {
    selected: Vec<String>,
    other_on: bool,
    other: Entity<InputState>,
}

/// The old page's `filter: brightness(1.1)` on a hovered button.
fn brighten(color: u32) -> u32 {
    [16, 8, 0].into_iter().fold(0, |out, shift| {
        let channel = (color >> shift) & 0xff;
        out | ((channel * 11 / 10).min(0xff) << shift)
    })
}

#[derive(Clone, Copy)]
enum QuestionButtonStyle {
    Primary,
    Secondary,
    Selected,
    Danger,
}

/// Retained separately from rich row views so virtual row eviction never loses answers.
pub(crate) struct CardView {
    row: Row,
    callback: Option<IntentCallback>,
    read_only: bool,
    pub(super) preview: bool,
    pub(super) appearance: ChatAppearance,
    pub(super) pending_count: usize,
    questions: Result<Vec<Question>, String>,
    drafts: Vec<AnswerDraft>,
    deny_reason: Entity<InputState>,
    submitted: Option<ChatIntent>,
    receipt: Option<Receipt>,
    _subscriptions: Vec<Subscription>,
}
impl CardView {
    pub fn new(
        row: Row,
        callback: Option<IntentCallback>,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let questions = match &row.request.as_ref().expect("request card").kind {
            RuntimeRequestKind::Question { questions } => {
                serde_json::from_value::<Vec<Question>>(questions.clone())
                    .map_err(|error| format!("Cannot answer malformed questionnaire: {error}"))
            }
            _ => Ok(vec![]),
        };
        let mut subscriptions = vec![];
        let drafts = questions
            .as_ref()
            .ok()
            .into_iter()
            .flatten()
            .map(|_| {
                let other = cx.new(|cx| InputState::new(window, cx).placeholder("Your answer"));
                subscriptions.push(cx.subscribe(&other, |_, _, event, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                }));
                AnswerDraft {
                    selected: vec![],
                    other_on: false,
                    other,
                }
            })
            .collect();
        let deny_reason =
            cx.new(|cx| InputState::new(window, cx).placeholder("Reason for denying (optional)"));
        subscriptions.push(
            cx.subscribe_in(&deny_reason, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.deny(cx);
                }
            }),
        );
        Self {
            deny_reason,
            preview: false,
            appearance: ChatAppearance::default(),
            pending_count: 1,
            row,
            callback,
            read_only,
            questions,
            drafts,
            submitted: None,
            receipt: None,
            _subscriptions: subscriptions,
        }
    }
    pub fn set_callback(&mut self, callback: Option<IntentCallback>, cx: &mut Context<Self>) {
        self.callback = callback;
        cx.notify();
    }
    pub fn matches_request(&self, row: &Row) -> bool {
        self.row.scope == row.scope
            && self
                .row
                .request
                .as_ref()
                .zip(row.request.as_ref())
                .is_some_and(|(old, new)| {
                    old.id == new.id && old.kind == new.kind && old.identity == new.identity
                })
    }
    pub fn sync(&mut self, row: Row, read_only: bool, cx: &mut Context<Self>) {
        self.row = row;
        self.read_only = read_only;
        cx.notify();
    }
    pub fn update_receipt(&mut self, receipt: &Receipt, cx: &mut Context<Self>) {
        if self
            .receipt
            .as_ref()
            .is_some_and(|old| old.accepts_update(receipt))
            && !self.row.request.as_ref().expect("request").resolved
        {
            self.receipt = Some(receipt.clone());
            if receipt.state.retryable() {
                self.submitted = None;
            }
            cx.notify();
        }
    }
    #[cfg(test)]
    pub fn submission(&self) -> String {
        let receipt = self.receipt.as_ref().map(|receipt| &receipt.state);
        format!("{:?} {receipt:?}", self.submitted)
    }
    fn enabled(&self) -> bool {
        !self.read_only
            && self.callback.is_some()
            && self.submitted.is_none()
            && self.row.decision.is_none()
            && !self.row.request.as_ref().expect("request").resolved
            && self.row.scope.is_empty()
    }
    pub(super) fn emit(&mut self, intent: ChatIntent, cx: &mut Context<Self>) {
        let request = self.row.request.as_ref().expect("request");
        if !self.enabled() || intent.request_id() != Some(request.id.as_str()) {
            return;
        }
        match (&intent, &request.kind) {
            (
                ChatIntent::Permission { decision, .. },
                RuntimeRequestKind::Permission { suggestions, .. },
            ) => {
                if let PermissionDecision::AllowAlways { suggestion } = decision
                    && (self.preview
                        || !offered_options(suggestions)
                            .iter()
                            .any(|(offered, _)| *offered == suggestion))
                {
                    return;
                }
            }
            (
                ChatIntent::AnswerQuestion { .. } | ChatIntent::DismissQuestion { .. },
                RuntimeRequestKind::Question { .. },
            ) => {}
            _ => return,
        }
        self.submitted = Some(intent.clone());
        let intent = if let Some(identity) = &request.identity {
            ChatIntent::Answer {
                identity: identity.clone(),
                answer: Box::new(intent),
            }
        } else {
            intent
        };
        let receipt = (self.callback.as_ref().expect("enabled callback"))(intent, cx);
        self.receipt = Some(receipt.clone());
        self.update_receipt(&receipt, cx);
        cx.notify();
    }
    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.emit(
            ChatIntent::DismissQuestion {
                request_id: self.row.request.as_ref().expect("request").id.clone(),
            },
            cx,
        );
    }
    fn deny(&mut self, cx: &mut Context<Self>) {
        self.permission(
            PermissionDecision::Deny {
                reason: self.deny_reason.read(cx).value().to_string(),
            },
            cx,
        );
    }
    fn permission(&mut self, decision: PermissionDecision, cx: &mut Context<Self>) {
        self.emit(
            ChatIntent::Permission {
                request_id: self.row.request.as_ref().unwrap().id.clone(),
                decision,
            },
            cx,
        );
    }
    fn choose(&mut self, index: usize, label: Option<String>, cx: &mut Context<Self>) {
        if !self.enabled() {
            return;
        }
        let Ok(questions) = &self.questions else {
            return;
        };
        let Some(question) = questions.get(index) else {
            return;
        };
        let draft = &mut self.drafts[index];
        if let Some(label) = label {
            if !question.options.iter().any(|option| option.label == label) {
                return;
            }
            if question.multi_select {
                if draft.selected.contains(&label) {
                    draft.selected.retain(|value| value != &label);
                } else {
                    draft.selected.push(label);
                }
            } else {
                draft.selected = vec![label];
                draft.other_on = false;
            }
        } else {
            draft.other_on = !draft.other_on;
            if draft.other_on && !question.multi_select {
                draft.selected.clear();
            }
        }
        cx.notify();
    }
    fn answers(&self, cx: &gpui::App) -> Option<Vec<QuestionAnswer>> {
        let questions = self.questions.as_ref().ok()?;
        if questions.is_empty() {
            return None;
        }
        questions
            .iter()
            .zip(&self.drafts)
            .map(|(question, draft)| {
                let selected: Vec<_> = question
                    .options
                    .iter()
                    .filter(|option| draft.selected.contains(&option.label))
                    .map(|option| option.label.clone())
                    .collect();
                let text = draft.other.read(cx).value().trim().to_owned();
                let free_text = (draft.other_on && !text.is_empty()).then_some(text);
                if selected.is_empty() && free_text.is_none() {
                    return None;
                }
                Some(QuestionAnswer {
                    question: question.question.clone(),
                    selected,
                    free_text,
                })
            })
            .collect()
    }
    fn submit(&mut self, cx: &mut Context<Self>) {
        if let Some(answers) = self.answers(cx) {
            self.emit(
                ChatIntent::AnswerQuestion {
                    request_id: self.row.request.as_ref().unwrap().id.clone(),
                    answers,
                },
                cx,
            );
        }
    }
    // Iced's global button CSS and `.rq-options button.selected`.
    fn question_button(
        &self,
        id: impl Into<gpui::ElementId>,
        style: QuestionButtonStyle,
        cx: &gpui::App,
    ) -> Button {
        let palette = self.appearance.palette();
        let primary = matches!(style, QuestionButtonStyle::Primary);
        let danger = matches!(style, QuestionButtonStyle::Danger);
        let selected = matches!(style, QuestionButtonStyle::Selected);
        let bg = if primary {
            rgb(palette.accent).into()
        } else if danger {
            rgb(palette.err).into()
        } else if selected {
            gpui::Hsla {
                a: 0.18,
                ..rgb(palette.accent).into()
            }
        } else {
            rgb(palette.block).into()
        };
        let fg = rgb(if primary || danger {
            palette.base
        } else {
            palette.fg
        });
        let hover = if primary {
            rgb(brighten(palette.accent)).into()
        } else if danger {
            rgb(brighten(palette.err)).into()
        } else if selected {
            bg
        } else {
            rgb(palette.border).into()
        };
        let border = rgb(if primary || selected {
            palette.accent
        } else if danger {
            palette.err
        } else {
            palette.strong
        });
        Button::new(id)
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(border.into())
                    .foreground(fg.into())
                    .hover(hover)
                    .active(hover)
                    .shadow(false),
            )
            .h_auto()
            .max_w_full()
            .px(px(14.))
            .py(px(7.))
            .line_height(relative(1.2))
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .rounded(px(6.))
            .cursor_pointer()
    }

    fn render_question(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let appearance = self.appearance;
        let palette = appearance.palette();
        let mut content = div()
            .tab_group()
            .flex()
            .flex_col()
            .text_size(px(appearance.font_size))
            .text_color(rgb(palette.fg))
            .line_height(relative(1.2));
        if self.row.request.as_ref().unwrap().resolved || self.row.decision.is_some() {
            return content.into_any_element(); // Iced removes the resolved panel.
        }
        if self.submitted.is_none() && !self.enabled() {
            return content
                .child(if self.row.scope.is_empty() {
                    "Read-only chat"
                } else {
                    "Worker request · read-only"
                })
                .into_any_element();
        }
        let count = self.questions.as_ref().map_or(0, Vec::len);
        content = content.child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.))
                .mb(px(6.))
                .debug_selector(|| "question-head".into())
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(if count == 1 {
                            "Claude has a question".into()
                        } else {
                            format!("Claude has {count} questions")
                        }),
                )
                .children((self.pending_count > 1).then(|| {
                    div()
                        .ml_auto()
                        .text_color(rgb(palette.muted))
                        .text_size(px(appearance.size(12.)))
                        .child(format!("1 of {}", self.pending_count))
                })),
        );
        if self.submitted.is_some() {
            return content
                .child(
                    div()
                        .debug_selector(|| "question-sending".into())
                        .text_color(rgb(palette.muted))
                        .text_size(px(appearance.size(12.)))
                        .child("Sending answer…"),
                )
                .into_any_element();
        }
        match &self.questions {
            Err(error) => content = content.child(error.clone()),
            Ok(questions) => {
                for (index, question) in questions.iter().enumerate() {
                    let draft = &self.drafts[index];
                    let mut head = div()
                        .flex()
                        .items_baseline()
                        .gap(px(8.))
                        .mb(px(5.))
                        .debug_selector(move || format!("question-heading-{index}"));
                    if !question.header.is_empty() {
                        head = head.child(
                            div()
                                .debug_selector(move || format!("question-chip-{index}"))
                                .flex_none()
                                .text_size(px(appearance.size(10.)))
                                .text_color(rgb(palette.base))
                                .bg(rgb(palette.accent))
                                .rounded(px(4.))
                                .px(px(5.))
                                .py(px(1.))
                                .child(question.header.to_uppercase()),
                        );
                    }
                    // Iced's .rq-qhead span shrinks and wraps; a bare GPUI text
                    // child keeps its one-line width and is clipped by the card.
                    head = head.child(
                        div()
                            .debug_selector(move || format!("question-text-{index}"))
                            .flex_1()
                            .min_w_0()
                            .child(question.question.clone()),
                    );
                    if question.multi_select {
                        head = head.child(
                            div()
                                .text_color(rgb(palette.muted))
                                .text_size(px(appearance.size(11.)))
                                .child("choose any"),
                        );
                    }
                    let mut options = div()
                        .flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .debug_selector(move || format!("question-options-{index}"));
                    for (oi, option) in question.options.iter().enumerate() {
                        let label = option.label.clone();
                        let selected = draft.selected.contains(&label);
                        options = options.child(
                            self.question_button(
                                ("option", index * 1000 + oi),
                                if selected {
                                    QuestionButtonStyle::Selected
                                } else {
                                    QuestionButtonStyle::Secondary
                                },
                                cx,
                            )
                            .debug_selector(move || format!("question-option-{index}-{oi}"))
                            .accessibility_label(if option.description.is_empty() {
                                label.clone()
                            } else {
                                format!("{label}: {}", option.description)
                            })
                            .toggled(selected)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_start()
                                    .w_full()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_size(px(appearance.size(13.)))
                                    .child(label.clone())
                                    .children((!option.description.is_empty()).then(|| {
                                        div()
                                            .debug_selector(move || {
                                                format!("question-option-description-{index}-{oi}")
                                            })
                                            .w_full()
                                            .text_size(px(appearance.size(11.)))
                                            .text_color(rgb(palette.muted))
                                            .child(option.description.clone())
                                    })),
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.choose(index, Some(label.clone()), cx),
                            )),
                        );
                    }
                    options = options.child(
                        self.question_button(
                            ("other", index),
                            if draft.other_on {
                                QuestionButtonStyle::Selected
                            } else {
                                QuestionButtonStyle::Secondary
                            },
                            cx,
                        )
                        .debug_selector(move || format!("question-other-{index}"))
                        .accessibility_label("Other…")
                        .toggled(draft.other_on)
                        .child(div().text_size(px(appearance.size(13.))).child("Other…"))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.choose(index, None, cx);
                                if this.enabled() && this.drafts[index].other_on {
                                    this.drafts[index]
                                        .other
                                        .read(cx)
                                        .focus_handle(cx)
                                        .focus(window, cx);
                                }
                            },
                        )),
                    );
                    content = content.child(
                        div()
                            .flex()
                            .flex_col()
                            .mb(px(10.))
                            .child(head)
                            .child(options)
                            .children(draft.other_on.then(|| {
                                div()
                                    .flex()
                                    .mt(px(6.))
                                    .debug_selector(move || format!("question-other-row-{index}"))
                                    .child(
                                        Input::new(&draft.other)
                                            .appearance(false)
                                            .h_auto()
                                            .flex_1()
                                            .min_w(px(160.))
                                            .px(px(8.))
                                            .py(px(6.))
                                            .bg(rgb(palette.alt))
                                            .text_color(rgb(palette.fg))
                                            .text_size(px(appearance.size(13.)))
                                            .line_height(relative(1.2))
                                            .border_1()
                                            .border_color(rgb(palette.strong))
                                            .rounded(px(6.)),
                                    )
                            })),
                    );
                }
            }
        }
        let disabled = self.answers(cx).is_none();
        content
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .debug_selector(|| "question-actions".into())
                    .child(
                        self.question_button("submit", QuestionButtonStyle::Primary, cx)
                            .debug_selector(|| "question-submit".into())
                            .accessibility_label("Submit")
                            .child(div().text_size(px(appearance.size(13.))).child("Submit"))
                            .disabled(disabled)
                            .when(disabled, |b| b.opacity(0.4))
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    )
                    .child(
                        self.question_button("dismiss", QuestionButtonStyle::Secondary, cx)
                            .debug_selector(|| "question-dismiss".into())
                            .accessibility_label("Dismiss")
                            .child(div().text_size(px(appearance.size(13.))).child("Dismiss"))
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                    ),
            )
            // Single-line Input propagates indentation actions rather than the
            // root's Tab action; move focus as a browser text field does.
            .on_action(
                cx.listener(|_, _: &gpui_component::input::IndentInline, window, cx| {
                    window.focus_next(cx)
                }),
            )
            .on_action(
                cx.listener(|_, _: &gpui_component::input::OutdentInline, window, cx| {
                    window.focus_prev(cx)
                }),
            )
            // Iced does not submit the Other input on Enter or dismiss on Esc.
            .on_action(
                cx.listener(|_, _: &gpui_component::input::Enter, _, cx| cx.stop_propagation()),
            )
            .on_action(
                cx.listener(|_, _: &gpui_component::input::Escape, _, cx| cx.stop_propagation()),
            )
            .into_any_element()
    }
}
impl Render for CardView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if matches!(
            self.row.request.as_ref().unwrap().kind,
            RuntimeRequestKind::Question { .. }
        ) {
            return self.render_question(cx);
        }
        let appearance = self.appearance;
        let palette = appearance.palette();
        let mut content = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .text_size(px(appearance.font_size))
            .text_color(rgb(palette.fg))
            .line_height(relative(1.2));
        if self.row.request.as_ref().expect("request").resolved {
            return content
                .child(if self.row.decision.is_some() {
                    "Recorded answer above"
                } else {
                    "Resolved · decision not recorded"
                })
                .into_any_element();
        }
        let permission = matches!(
            self.row.request.as_ref().unwrap().kind,
            RuntimeRequestKind::Permission { .. }
        );
        if let Some(answer) = &self.submitted
            && !permission
        {
            return content
                .child(format!(
                    "{} · {}",
                    self.receipt
                        .as_ref()
                        .map(|r| r.state.label())
                        .unwrap_or_else(|| "Preparing command".into()),
                    answer_label(answer)
                ))
                .into_any_element();
        }
        if !self.enabled() && self.submitted.is_none() {
            return content
                .child(if self.row.decision.is_some() {
                    "Recorded answer above"
                } else if self.row.request.as_ref().unwrap().resolved {
                    "Resolved · decision not recorded"
                } else if !self.row.scope.is_empty() {
                    "Worker request · read-only"
                } else {
                    "Read-only chat"
                })
                .into_any_element();
        }
        let failed = self.receipt.as_ref().is_some_and(|receipt| {
            matches!(
                receipt.state,
                crate::adapter::ReceiptState::Rejected(_)
                    | crate::adapter::ReceiptState::Uncertain(_)
            )
        });
        if let Some(receipt) = &self.receipt
            && (!permission || failed)
        {
            content = content.child(
                div()
                    .debug_selector(|| "permission-receipt".into())
                    .child(receipt.state.label()),
            );
        }
        match &self.row.request.as_ref().unwrap().kind {
            RuntimeRequestKind::Permission {
                tool_name,
                input,
                suggestions,
                decision_reason,
            } => {
                content = content.child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap(px(8.))
                        .mb(px(6.))
                        .debug_selector(|| "permission-head".into())
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(format!("Allow {tool_name}?")),
                        )
                        .children((self.pending_count > 1).then(|| {
                            div()
                                .ml_auto()
                                .text_color(rgb(palette.muted))
                                .text_size(px(appearance.size(12.)))
                                .debug_selector(|| "permission-count".into())
                                .child(format!("1 of {}", self.pending_count))
                        })),
                );
                if let Some(description) = input["description"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                {
                    content = content.child(
                        div()
                            .text_color(rgb(palette.muted))
                            .text_size(px(appearance.size(12.5)))
                            .child(description.to_owned()),
                    );
                }
                if let Some(reason) = decision_reason.as_ref().filter(|value| !value.is_empty()) {
                    content = content.child(
                        div()
                            .text_color(rgb(palette.muted))
                            .text_size(px(appearance.size(12.5)))
                            .child(reason.clone()),
                    );
                }
                content = content.child(
                    div()
                        .debug_selector(|| "permission-command".into())
                        .max_h(px(200.))
                        .child(
                            div()
                                .max_h(px(200.))
                                .overflow_y_scrollbar()
                                .px(px(8.))
                                .py(px(6.))
                                .bg(rgb(palette.alt))
                                .rounded(px(4.))
                                .font_family("Menlo")
                                .text_size(px(appearance.size(12.5)))
                                .whitespace_normal()
                                .debug_selector(|| "permission-command-text".into())
                                .child(permission_salient(tool_name, input)),
                        ),
                );
                if self.submitted.is_some() && failed {
                    // The failure is shown above and its answer cannot be resent.
                } else if self.submitted.is_some() {
                    content = content.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .debug_selector(|| "permission-actions".into())
                            .child(
                                div()
                                    .debug_selector(|| "permission-sending".into())
                                    .text_color(rgb(palette.muted))
                                    .text_size(px(appearance.size(12.)))
                                    .child("Sending answer…"),
                            ),
                    );
                } else {
                    let mut actions = div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .debug_selector(|| "permission-actions".into());
                    actions = actions.child(
                        self.question_button("allow", QuestionButtonStyle::Primary, cx)
                            .debug_selector(|| "permission-allow".into())
                            .flex_none()
                            .accessibility_label("Allow once")
                            .child(
                                div()
                                    .text_size(px(appearance.size(13.)))
                                    .child("Allow once"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.permission(PermissionDecision::Allow, cx)
                            })),
                    );
                    for (index, (suggestion, label)) in
                        offered_options(suggestions).into_iter().enumerate()
                    {
                        let suggestion = suggestion.clone();
                        let tooltip = if suggestion["destination"] == "localSettings" {
                            format!(
                                "Saves {} to .claude/settings.local.json",
                                describe_rule(&suggestion)
                            )
                        } else {
                            "Answers with the agent's own option".into()
                        };
                        actions = actions.child(
                            self.question_button(
                                ("always", index),
                                QuestionButtonStyle::Secondary,
                                cx,
                            )
                            .debug_selector(move || format!("permission-always-{index}"))
                            .flex_none()
                            .accessibility_label(label.clone())
                            .child(div().text_size(px(appearance.size(13.))).child(label))
                            .tooltip(tooltip)
                            .disabled(self.preview)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.permission(
                                        PermissionDecision::AllowAlways {
                                            suggestion: suggestion.clone(),
                                        },
                                        cx,
                                    )
                                },
                            )),
                        );
                    }
                    actions = actions.child(
                        div()
                            .id("deny-reason")
                            .debug_selector(|| "deny-reason".into())
                            .flex_1()
                            .min_w(px(160.))
                            .child(
                                Input::new(&self.deny_reason)
                                    .appearance(false)
                                    .h_auto()
                                    .w_full()
                                    .px(px(8.))
                                    .py(px(6.))
                                    .bg(rgb(palette.alt))
                                    .text_color(rgb(palette.fg))
                                    .text_size(px(appearance.size(13.)))
                                    .line_height(relative(1.2))
                                    .border_1()
                                    .border_color(rgb(palette.strong))
                                    .rounded(px(6.)),
                            ),
                    );
                    if self.preview && !offered_options(suggestions).is_empty() {
                        actions = actions.child(
                            div()
                                .flex_none()
                                .text_color(rgb(palette.muted))
                                .text_size(px(appearance.size(12.)))
                                .child("not available in preview"),
                        );
                    }
                    actions = actions.child(
                        self.question_button("deny", QuestionButtonStyle::Danger, cx)
                            .debug_selector(|| "permission-deny".into())
                            .flex_none()
                            .accessibility_label("Deny")
                            .child(div().text_size(px(appearance.size(13.))).child("Deny"))
                            .on_click(cx.listener(|this, _, _, cx| this.deny(cx))),
                    );
                    content = content.child(actions);
                }
            }
            RuntimeRequestKind::Question { .. } => unreachable!("rendered separately"),
        }
        content
            .on_action(
                cx.listener(|this, _: &gpui_component::input::Enter, window, cx| {
                    if this
                        .deny_reason
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                    {
                        window.prevent_default();
                        cx.stop_propagation();
                    } else {
                        cx.propagate();
                    }
                }),
            )
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "cards_tests.rs"]
mod tests;
