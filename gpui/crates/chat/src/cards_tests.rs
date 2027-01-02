use super::*;
use crate::{
    events::{Entry, HarnessEvent, Record},
    model::ChatModel,
};
use gpui::TestAppContext;
use serde_json::json;
use std::{cell::RefCell, rc::Rc};

fn row(kind: RuntimeRequestKind) -> Row {
    ChatModel::from_records(&[Record {
        at_ms: None,
        entry: Entry::Harness(HarnessEvent::RuntimeRequest {
            request_id: "synthetic-request".into(),
            tool_use_id: "synthetic-tool".into(),
            kind,
        }),
    }])
    .rows
    .remove(0)
}
fn permission_row() -> Row {
    row(RuntimeRequestKind::Permission {
        tool_name: "Bash".into(),
        input: json!({"command":"echo synthetic"}),
        suggestions: vec![
            json!({"type":"addRules", "destination":"localSettings", "rules":[{"toolName":"Bash", "ruleContent":"echo synthetic"}]}),
        ],
        decision_reason: None,
    })
}

fn permission_visual_fixture<'a>(
    command: &str,
    cx: &'a mut TestAppContext,
) -> (Entity<CardView>, &'a mut gpui::VisualTestContext) {
    cx.update(gpui_component::init);
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let mut source = row(RuntimeRequestKind::Permission {
            tool_name: "Bash".into(),
            input: json!({"command":command, "description":"Run the requested command"}),
            suggestions: vec![
                json!({"type":"addRules", "destination":"localSettings", "rules":[{"toolName":"Bash", "ruleContent":command}]}),
            ],
            decision_reason: Some("This command needs permission".into()),
        });
        source.request.as_mut().unwrap().resolved = false;
        let callback: IntentCallback = Rc::new(|_, _| {
            let mut receipt = Receipt::rejected("synthetic");
            receipt.state = crate::adapter::ReceiptState::ChannelAccepted;
            receipt
        });
        let card = cx.new(|cx| CardView::new(source, Some(callback), false, window, cx));
        card.update(cx, |card, _| card.pending_count = 3);
        gpui_component::Root::new(card, window, cx)
    });
    let card = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<CardView>().unwrap()
    });
    cx.simulate_resize(gpui::size(px(760.), px(600.)));
    permission_draw(cx);
    (card, cx)
}

fn permission_draw(cx: &mut gpui::VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| {
        _ = window.draw(cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
fn permission_actions_are_compact_ordered_and_wrap_at_narrow_width(cx: &mut TestAppContext) {
    let long = (0..80)
        .map(|line| format!("printf 'synthetic line {line} with a long argument';"))
        .collect::<Vec<_>>()
        .join("\n");
    let (_, cx) = permission_visual_fixture(&long, cx);
    let head = cx.debug_bounds("permission-head").unwrap();
    let count = cx.debug_bounds("permission-count").unwrap();
    assert!(count.top() >= head.top());
    assert!(count.bottom() <= head.bottom());
    let command = cx.debug_bounds("permission-command").unwrap();
    assert!(
        command.size.height <= px(200.),
        "command bounds: {:?}",
        command.size
    );
    assert!(
        cx.debug_bounds("permission-command-text")
            .unwrap()
            .size
            .height
            > command.size.height,
        "the complete multi-line command remains inside the scroll area"
    );
    let actions = cx.debug_bounds("permission-actions").unwrap();
    let allow = cx.debug_bounds("permission-allow").unwrap();
    let remember = cx.debug_bounds("permission-always-0").unwrap();
    let reason = cx.debug_bounds("deny-reason").unwrap();
    let deny = cx.debug_bounds("permission-deny").unwrap();
    assert!((allow.top() - remember.top()).abs() < px(1.));
    assert!((remember.top() - reason.top()).abs() < px(1.));
    assert!((reason.top() - deny.top()).abs() < px(1.));
    assert!(allow.right() <= remember.left());
    assert!(remember.right() <= reason.left());
    assert!(reason.right() <= deny.left());
    assert!(allow.size.width < actions.size.width);
    assert!(remember.size.width < actions.size.width);
    assert!(deny.size.width < actions.size.width);

    cx.simulate_resize(gpui::size(px(340.), px(600.)));
    permission_draw(cx);
    let actions = cx.debug_bounds("permission-actions").unwrap();
    let allow = cx.debug_bounds("permission-allow").unwrap();
    let remember = cx.debug_bounds("permission-always-0").unwrap();
    let reason = cx.debug_bounds("deny-reason").unwrap();
    let deny = cx.debug_bounds("permission-deny").unwrap();
    for button in [allow, remember, deny] {
        assert!(button.left() >= actions.left());
        assert!(button.right() <= actions.right());
        assert!(button.size.width < actions.size.width);
    }
    assert!(allow.top() <= remember.top());
    assert!(remember.bottom() <= reason.top());
    assert!((reason.top() - deny.top()).abs() < px(1.));
    assert!(reason.right() <= actions.right());
    assert!(deny.right() <= actions.right());
}

#[gpui::test]
fn permission_sending_keeps_context_and_replaces_only_actions(cx: &mut TestAppContext) {
    let (card, cx) = permission_visual_fixture("printf synthetic", cx);
    card.update(cx, |card, cx| {
        card.permission(PermissionDecision::Allow, cx)
    });
    permission_draw(cx);
    assert!(cx.debug_bounds("permission-head").is_some());
    assert!(cx.debug_bounds("permission-count").is_some());
    assert!(cx.debug_bounds("permission-command").is_some());
    assert!(cx.debug_bounds("permission-sending").is_some());
    assert!(cx.debug_bounds("permission-actions").is_some());
    assert!(cx.debug_bounds("permission-receipt").is_none());
}

#[gpui::test]
fn permission_answer_that_fails_is_shown_and_only_a_rejected_one_can_be_retried(
    cx: &mut TestAppContext,
) {
    let (card, cx) = permission_visual_fixture("printf synthetic", cx);
    for (state, retry) in [
        (
            crate::adapter::ReceiptState::Rejected("not written".into()),
            true,
        ),
        (
            crate::adapter::ReceiptState::Uncertain("partial write".into()),
            false,
        ),
    ] {
        card.update(cx, |card, cx| {
            card.permission(PermissionDecision::Allow, cx);
            let mut receipt = card.receipt.clone().unwrap();
            receipt.state = state;
            card.update_receipt(&receipt, cx);
        });
        permission_draw(cx);
        assert!(cx.debug_bounds("permission-receipt").is_some());
        assert!(cx.debug_bounds("permission-sending").is_none());
        assert_eq!(cx.debug_bounds("permission-allow").is_some(), retry);
    }
}

#[gpui::test]
fn permission_decisions_lock_locally_and_preserve_offered_rule(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    let intents = Rc::new(RefCell::new(vec![]));
    for mode in 0..3 {
        cx.update(|window, cx| {
            let captured = intents.clone();
            let callback: IntentCallback = Rc::new(move |intent, _| { captured.borrow_mut().push(intent); let mut r = Receipt::rejected("synthetic"); r.state = crate::adapter::ReceiptState::ChannelAccepted; r });
            let card = cx.new(|cx| CardView::new(permission_row(), Some(callback), false, window, cx));
            card.update(cx, |card, cx| {
                let decision = match mode { 0 => PermissionDecision::Allow, 1 => PermissionDecision::AllowAlways { suggestion: json!({"type":"addRules", "destination":"localSettings", "rules":[{"toolName":"Bash", "ruleContent":"echo synthetic"}]}) }, _ => PermissionDecision::Deny { reason: String::new() } };
                card.permission(decision.clone(), cx);
                assert_eq!(intents.borrow().last(), Some(&ChatIntent::Permission { request_id:"synthetic-request".into(), decision }));
                assert!(!card.enabled());
                card.permission(PermissionDecision::Allow, cx);
                assert!(card.row.decision.is_none());
                assert!(!card.row.request.as_ref().unwrap().resolved);
            });
        });
    }
    assert_eq!(intents.borrow().len(), 3);
}

#[gpui::test]
fn questionnaire_single_multi_other_and_validation(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    let intents = Rc::new(RefCell::new(vec![]));
    cx.update(|window, cx| {
        let captured = intents.clone();
        let callback: IntentCallback = Rc::new(move |intent, _| { captured.borrow_mut().push(intent); let mut r = Receipt::rejected("synthetic"); r.state = crate::adapter::ReceiptState::ChannelAccepted; r });
        let source = row(RuntimeRequestKind::Question { questions: json!([
            {"header":"Policy", "question":"Which policy?", "options":[{"label":"Fixed"},{"label":"Backoff"}]},
            {"question":"Which checks?", "multiSelect":true, "options":[{"label":"Unit"},{"label":"Integration"}]}
        ]) });
        let card = cx.new(|cx| CardView::new(source, Some(callback), false, window, cx));
        card.update(cx, |card, cx| {
            card.submit(cx);
            assert!(intents.borrow().is_empty());
            card.choose(0, Some("Fixed".into()), cx);
            card.choose(0, Some("Backoff".into()), cx);
            assert_eq!(card.drafts[0].selected, vec!["Backoff"]);
            card.choose(0, None, cx);
            assert!(card.drafts[0].selected.is_empty());
            card.drafts[0].other.update(cx, |input, cx| input.set_value(" Custom policy ", window, cx));
            card.choose(1, Some("Integration".into()), cx);
            card.choose(1, Some("Unit".into()), cx);
            card.choose(1, Some("Unit".into()), cx);
            card.choose(1, Some("Unit".into()), cx);
            card.choose(1, None, cx);
            card.drafts[1].other.update(cx, |input, cx| input.set_value(" Manual ", window, cx));
            card.submit(cx);
            assert_eq!(*intents.borrow(), vec![ChatIntent::AnswerQuestion { request_id:"synthetic-request".into(), answers:vec![
                QuestionAnswer { question:"Which policy?".into(), selected:vec![], free_text:Some("Custom policy".into()) },
                QuestionAnswer { question:"Which checks?".into(), selected:vec!["Unit".into(),"Integration".into()], free_text:Some("Manual".into()) },
            ] }]);
            assert_question_encoding(
                intents.borrow()[0].clone(),
                card.row.request.as_ref().unwrap().kind.clone(),
            );
            card.choose(0, Some("Fixed".into()), cx);
            card.submit(cx);
            assert_eq!(intents.borrow().len(), 1);
        });
    });
}

fn assert_question_encoding(intent: ChatIntent, kind: RuntimeRequestKind) {
    use crate::adapter::{Admission, ChatAdapter};
    use gitterm_core::{
        chat::{
            state::AgentEvent,
            types::{AgentBackendConfig, HarnessCommand, RuntimeDecision},
        },
        session,
    };
    let target = session::Target {
        tab_id: 7,
        session_uid: "synthetic-chat".into(),
        task_id: None,
        task_session_id: None,
    };
    let mut adapter = ChatAdapter::default();
    let stamp = adapter.begin_runtime(target.clone());
    adapter
        .receive(
            &stamp,
            &target,
            AgentEvent::Harness(HarnessEvent::RuntimeRequest {
                request_id: "synthetic-request".into(),
                tool_use_id: "synthetic-tool".into(),
                kind,
            }),
            None,
            |_, _| {},
        )
        .unwrap();
    let prepared = adapter
        .admit(
            ChatIntent::Answer {
                identity: adapter
                    .state()
                    .request_identity(&stamp, &[], "synthetic-request")
                    .unwrap(),
                answer: Box::new(intent),
            },
            Admission {
                authority: session::State {
                    target: target.clone(),
                    control: session::TurnControl::Harness,
                    task_live: false,
                    last_tab: false,
                },
                config: AgentBackendConfig::Claude {
                    model: String::new(),
                    permission_mode: Some("default".into()),
                    effort: None,
                },
                process_running: true,
                just_spawned: false,
                message_id: "synthetic-message".into(),
            },
        )
        .unwrap_or_else(|receipt| panic!("{receipt:?}"));
    let mut delivered = false;
    adapter.execute(prepared, &target, 1, |command| {
        let HarnessCommand::Answer {
            request_id,
            decision: RuntimeDecision::AnswerQuestion { answers },
        } = command
        else {
            panic!("wrong command: {command:?}")
        };
        assert_eq!(request_id, "synthetic-request");
        assert_eq!(
            serde_json::to_value(answers).unwrap(),
            json!({"Which policy?":"Custom policy", "Which checks?":"Unit, Integration, Manual"})
        );
        delivered = true;
        Ok(())
    });
    assert!(delivered);
}

#[gpui::test]
fn read_only_recorded_resolved_and_worker_cards_cannot_emit(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    cx.update(|window, cx| {
        let callback: IntentCallback = Rc::new(|_, _| panic!("disabled card emitted"));
        for mode in 0..4 {
            let mut source = permission_row();
            if mode == 1 {
                source.decision = Some(crate::events::DecisionState::Answered);
            }
            if mode == 2 {
                source.request.as_mut().unwrap().resolved = true;
            }
            if mode == 3 {
                source.scope = "worker".into();
            }
            let card =
                cx.new(|cx| CardView::new(source, Some(callback.clone()), mode == 0, window, cx));
            card.update(cx, |card, cx| {
                assert!(!card.enabled());
                card.permission(PermissionDecision::Allow, cx);
            });
        }
    });
}

#[gpui::test]
fn receipts_unlock_only_definitive_rejection_and_resolution_wins(cx: &mut TestAppContext) {
    use crate::adapter::ReceiptState;
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    cx.update(|window, cx| {
        let callback: IntentCallback = Rc::new(|_, _| {
            let mut receipt = Receipt::rejected("synthetic");
            receipt.state = ReceiptState::ChannelAccepted;
            receipt
        });
        let card = cx.new(|cx| CardView::new(permission_row(), Some(callback), false, window, cx));
        card.update(cx, |card, cx| {
            card.permission(
                PermissionDecision::Deny {
                    reason: String::new(),
                },
                cx,
            );
            let mut rejected = card.receipt.clone().unwrap();
            rejected.state = ReceiptState::Rejected("not written".into());
            card.update_receipt(&rejected, cx);
            assert!(card.enabled());
            assert!(!card.row.request.as_ref().unwrap().resolved);
            card.permission(PermissionDecision::Allow, cx);
            let mut uncertain = card.receipt.clone().unwrap();
            uncertain.state = ReceiptState::Uncertain("partial write".into());
            card.update_receipt(&uncertain, cx);
            assert!(!card.enabled());
            let mut late = uncertain.clone();
            late.state = ReceiptState::Rejected("late".into());
            card.update_receipt(&late, cx);
            assert!(!card.enabled());
            assert!(matches!(
                card.receipt.as_ref().unwrap().state,
                ReceiptState::Uncertain(_)
            ));
            let mut row = card.row.clone();
            row.request.as_mut().unwrap().resolved = true;
            card.sync(row, false, cx);
            card.update_receipt(&rejected, cx);
            assert!(!card.enabled());
            assert!(card.row.decision.is_none());
        });
    });
}

#[gpui::test]
fn card_rejects_wrong_request_kind_and_unoffered_rule(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    cx.update(|window, cx| {
        let callback: IntentCallback = Rc::new(|_, _| panic!("invalid card intent emitted"));
        let card = cx.new(|cx| CardView::new(permission_row(), Some(callback), false, window, cx));
        card.update(cx, |card, cx| {
            card.emit(ChatIntent::Permission { request_id: "another-request".into(), decision: PermissionDecision::Allow }, cx);
            card.dismiss(cx);
            card.emit(ChatIntent::AnswerQuestion { request_id:"synthetic-request".into(), answers:vec![] }, cx);
            card.emit(ChatIntent::Permission { request_id:"synthetic-request".into(), decision:PermissionDecision::AllowAlways { suggestion:json!({"type":"addRules","destination":"userSettings"}) } }, cx);
            card.permission(PermissionDecision::AllowAlways { suggestion:json!({"type":"addRules","destination":"localSettings","rules":[{"toolName":"Bash","ruleContent":"different"}]}) }, cx);
            assert!(card.enabled());
            assert!(card.receipt.is_none());
        });
    });
}

#[gpui::test]
fn malformed_question_can_dismiss_and_retry_only_after_non_delivery(cx: &mut TestAppContext) {
    use crate::adapter::ReceiptState;
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    let intents = Rc::new(RefCell::new(vec![]));
    cx.update(|window, cx| {
        let captured = intents.clone();
        let callback: IntentCallback = Rc::new(move |intent, _| {
            captured.borrow_mut().push(intent);
            let mut receipt = Receipt::rejected("synthetic");
            receipt.state = ReceiptState::ChannelAccepted;
            receipt
        });
        let card = cx.new(|cx| {
            CardView::new(
                row(RuntimeRequestKind::Question {
                    questions: json!({"invalid":"array required"}),
                }),
                Some(callback),
                false,
                window,
                cx,
            )
        });
        card.update(cx, |card, cx| {
            assert!(card.questions.is_err());
            card.submit(cx);
            assert!(intents.borrow().is_empty());
            card.dismiss(cx);
            card.dismiss(cx);
            assert_eq!(intents.borrow().len(), 1);
            let mut receipt = card.receipt.clone().unwrap();
            receipt.state = ReceiptState::Rejected("not written".into());
            card.update_receipt(&receipt, cx);
            card.dismiss(cx);
            assert_eq!(
                intents.borrow().as_slice(),
                &[
                    ChatIntent::DismissQuestion {
                        request_id: "synthetic-request".into()
                    },
                    ChatIntent::DismissQuestion {
                        request_id: "synthetic-request".into()
                    },
                ]
            );
            let mut receipt = card.receipt.clone().unwrap();
            receipt.state = ReceiptState::Uncertain("partial write".into());
            card.update_receipt(&receipt, cx);
            card.dismiss(cx);
            assert_eq!(intents.borrow().len(), 2);
        });
    });
}

#[gpui::test]
fn question_description_fits_selected_and_unselected_options(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let (root, cx) = cx.add_window_view(|window, cx| {
        let callback: IntentCallback = Rc::new(|_, _| panic!("selection must not submit"));
        let card = cx.new(|cx| CardView::new(row(RuntimeRequestKind::Question { questions:json!([
            {"question":"Which checks?", "multiSelect":true, "options":[{"label":"Unit", "description":"Run the focused checks and inspect the resulting output before continuing."}]}
        ]) }), Some(callback), false, window, cx));
        gpui_component::Root::new(card, window, cx)
    });
    let card = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<CardView>().unwrap()
    });
    cx.simulate_resize(gpui::size(px(320.), px(600.)));
    for selected in [false, true] {
        if selected {
            card.update(cx, |card, cx| {
                card.choose(0, Some("Unit".into()), cx);
                card.choose(0, None, cx);
            });
        }
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let button = cx.debug_bounds("question-option-0-0").unwrap();
        let description = cx.debug_bounds("question-option-description-0-0").unwrap();
        assert!(button.size.height > px(24.));
        assert!(description.size.height > px(16.));
        assert!(description.top() >= button.top());
        assert!(description.bottom() <= button.bottom());
        assert!(description.left() >= button.left());
        assert!(description.right() <= button.right());
    }
}

#[gpui::test]
fn deny_reason_enter_emits_typed_text_without_submitting_composer(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    let captured = Rc::new(RefCell::new(vec![]));
    cx.update(|window, cx| {
        let output = captured.clone();
        let callback: IntentCallback = Rc::new(move |intent, _| {
            output.borrow_mut().push(intent);
            Receipt::rejected("fixture")
        });
        let card = cx.new(|cx| CardView::new(permission_row(), Some(callback), false, window, cx));
        card.update(cx, |card, cx| {
            card.deny_reason.update(cx, |input, cx| {
                input.set_value("  preserve this reason  ", window, cx)
            });
            card.deny(cx);
        });
    });
    assert!(
        matches!(&captured.borrow()[0], ChatIntent::Permission { decision: PermissionDecision::Deny { reason }, .. } if reason == "  preserve this reason  ")
    );
}

#[gpui::test]
fn preview_remember_stays_disabled_at_card_boundary(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let cx = cx.add_empty_window();
    cx.update(|window, cx| {
        let callback: IntentCallback = Rc::new(|_, _| panic!("preview remember reached dispatch"));
        let card = cx.new(|cx| CardView::new(permission_row(), Some(callback), false, window, cx));
        card.update(cx, |card, cx| {
            card.preview = true;
            let RuntimeRequestKind::Permission { suggestions, .. } =
                &card.row.request.as_ref().unwrap().kind
            else {
                unreachable!()
            };
            card.permission(
                PermissionDecision::AllowAlways {
                    suggestion: suggestions[0].clone(),
                },
                cx,
            );
            assert!(card.submitted.is_none());
        });
    });
}

// Headless renderer: no app process, real configuration or runtime is opened.
fn question_fixture(
    questions: serde_json::Value,
    intents: Rc<RefCell<Vec<ChatIntent>>>,
    cx: &mut TestAppContext,
) -> (Entity<CardView>, &mut gpui::VisualTestContext) {
    cx.update(gpui_component::init);
    let (root, cx) = cx.add_window_view(move |window, cx| {
        let callback: IntentCallback = Rc::new(move |intent, _| {
            intents.borrow_mut().push(intent);
            let mut receipt = Receipt::rejected("synthetic");
            receipt.state = crate::adapter::ReceiptState::ChannelAccepted;
            receipt
        });
        let card = cx.new(|cx| {
            CardView::new(
                row(RuntimeRequestKind::Question { questions }),
                Some(callback),
                false,
                window,
                cx,
            )
        });
        gpui_component::Root::new(card, window, cx)
    });
    let card = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<CardView>().unwrap()
    });
    cx.simulate_resize(gpui::size(px(620.), px(600.)));
    question_draw(cx);
    (card, cx)
}
fn question_draw(cx: &mut gpui::VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| {
        _ = window.draw(cx);
    });
    cx.run_until_parked();
}
fn question_click(selector: &'static str, cx: &mut gpui::VisualTestContext) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    question_draw(cx);
}
fn question_actions_are_inline(cx: &mut gpui::VisualTestContext) {
    let submit = cx.debug_bounds("question-submit").unwrap();
    let dismiss = cx.debug_bounds("question-dismiss").unwrap();
    assert_eq!(submit.top(), dismiss.top());
    assert_eq!(dismiss.left() - submit.right(), px(6.));
    assert!(submit.size.width < px(150.));
}
fn question_is_sending(cx: &mut gpui::VisualTestContext) {
    assert!(cx.debug_bounds("question-head").is_some());
    assert!(cx.debug_bounds("question-sending").is_some());
    assert!(cx.debug_bounds("question-actions").is_none());
    assert!(cx.debug_bounds("question-options-0").is_none());
}

#[gpui::test]
fn single_question_has_inline_chip_options_actions_and_sending_state(cx: &mut TestAppContext) {
    let intents = Rc::new(RefCell::new(vec![]));
    let (_, cx) = question_fixture(
        json!([{"header":"Policy", "question":"Which policy?", "options":[{"label":"Fixed"}, {"label":"Backoff"}]}]),
        intents.clone(),
        cx,
    );
    question_actions_are_inline(cx);
    let first = cx.debug_bounds("question-option-0-0").unwrap();
    let second = cx.debug_bounds("question-option-0-1").unwrap();
    let other = cx.debug_bounds("question-other-0").unwrap();
    assert_eq!(first.top(), second.top());
    assert_eq!(first.top(), other.top());
    assert_eq!(second.left() - first.right(), px(6.));
    let chip = cx.debug_bounds("question-chip-0").unwrap();
    assert!(chip.size.height < first.size.height);
    assert!(chip.bottom() <= first.top() - px(5.));
    question_click("question-submit", cx); // disabled until one answer per question
    assert!(intents.borrow().is_empty());
    question_click("question-option-0-0", cx);
    question_click("question-option-0-1", cx);
    question_click("question-submit", cx);
    assert_eq!(
        *intents.borrow(),
        vec![ChatIntent::AnswerQuestion {
            request_id: "synthetic-request".into(),
            answers: vec![QuestionAnswer {
                question: "Which policy?".into(),
                selected: vec!["Backoff".into()],
                free_text: None
            }]
        }]
    );
    question_is_sending(cx);
}

#[gpui::test]
fn long_question_text_wraps_inside_the_card_like_iced(cx: &mut TestAppContext) {
    let intents = Rc::new(RefCell::new(vec![]));
    let long = "Placeholder question that is much longer than one line of the card, so it has to wrap onto further lines instead of running past the right edge where it would be clipped";
    let (_, cx) = question_fixture(
        json!([{"header":"Scope", "question": long, "options":[{"label":"Yes"}, {"label":"No"}]}]),
        intents,
        cx,
    );
    let chip = cx.debug_bounds("question-chip-0").unwrap();
    let heading = cx.debug_bounds("question-heading-0").unwrap();
    let options = cx.debug_bounds("question-options-0").unwrap();
    assert!(
        heading.size.height > chip.size.height * 2.,
        "{heading:?} did not wrap"
    );
    let text = cx.debug_bounds("question-text-0").unwrap();
    assert!(
        text.right() <= options.right(),
        "{text:?} runs past {options:?}"
    );
}

#[gpui::test]
fn multi_question_wraps_and_sends_options_in_payload_order_plus_other(cx: &mut TestAppContext) {
    let intents = Rc::new(RefCell::new(vec![]));
    let (_, cx) = question_fixture(
        json!([{"question":"Which checks?", "multiSelect":true, "options":[{"label":"Unit"}, {"label":"Integration"}]}]),
        intents.clone(),
        cx,
    );
    question_actions_are_inline(cx);
    question_click("question-option-0-1", cx);
    question_click("question-option-0-0", cx);
    question_click("question-other-0", cx);
    cx.simulate_input(" Manual ");
    question_draw(cx);
    question_click("question-submit", cx);
    assert_eq!(
        *intents.borrow(),
        vec![ChatIntent::AnswerQuestion {
            request_id: "synthetic-request".into(),
            answers: vec![QuestionAnswer {
                question: "Which checks?".into(),
                selected: vec!["Unit".into(), "Integration".into()],
                free_text: Some("Manual".into())
            }]
        }]
    );
    question_is_sending(cx);
}

#[gpui::test]
fn other_focus_enter_escape_and_submit_match_iced(cx: &mut TestAppContext) {
    let intents = Rc::new(RefCell::new(vec![]));
    let (card, cx) = question_fixture(
        json!([{"question":"Which policy?", "options":[{"label":"Fixed"}]}]),
        intents.clone(),
        cx,
    );
    question_click("question-option-0-0", cx);
    question_click("question-other-0", cx);
    cx.simulate_input(" Custom policy "); // Other click must move keyboard focus here.
    cx.simulate_keystrokes("enter escape");
    question_draw(cx);
    assert!(intents.borrow().is_empty()); // neither key answers/dismisses an input
    card.read_with(cx, |card, cx| {
        assert!(card.drafts[0].selected.is_empty());
        assert_eq!(
            card.drafts[0].other.read(cx).value().as_str(),
            " Custom policy "
        );
    });
    question_actions_are_inline(cx);
    // shortcut: Iced's browser moves focus Other -> Submit on Tab and Enter
    // activates it; GPUI has no Tab traversal between buttons (refactor issue
    // 155). Submit is clicked here instead.
    question_click("question-submit", cx);
    assert_eq!(
        *intents.borrow(),
        vec![ChatIntent::AnswerQuestion {
            request_id: "synthetic-request".into(),
            answers: vec![QuestionAnswer {
                question: "Which policy?".into(),
                selected: vec![],
                free_text: Some("Custom policy".into())
            }]
        }]
    );
    question_is_sending(cx);
}

#[gpui::test]
fn dismiss_has_same_sending_state_and_resolution_removes_question(cx: &mut TestAppContext) {
    let intents = Rc::new(RefCell::new(vec![]));
    let (card, cx) = question_fixture(
        json!([{"question":"Which policy?", "options":[]}]),
        intents.clone(),
        cx,
    );
    question_actions_are_inline(cx);
    question_click("question-dismiss", cx);
    assert_eq!(
        *intents.borrow(),
        vec![ChatIntent::DismissQuestion {
            request_id: "synthetic-request".into()
        }]
    );
    question_is_sending(cx);
    card.update(cx, |card, cx| {
        let mut row = card.row.clone();
        row.request.as_mut().unwrap().resolved = true;
        card.sync(row, false, cx);
    });
    question_draw(cx);
    assert!(cx.debug_bounds("question-head").is_none());
    assert!(cx.debug_bounds("question-sending").is_none());
    assert!(cx.debug_bounds("question-actions").is_none());
}
