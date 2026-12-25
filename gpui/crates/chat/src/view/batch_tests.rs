//! A queue applied at once must leave the chat as if applied one by one.
use super::*;
use crate::adapter::ChatAdapter;
use gitterm_core::{
    chat::{
        state::{AgentEvent, RuntimeStamp},
        types::{AgentBackend, AgentBackendConfig, TurnStatus},
    },
    session,
};
use gpui::TestAppContext;

#[derive(Default)]
struct Case {
    history: usize,
    /// Applied and drawn before the chat is hidden.
    before: Vec<HarnessEvent>,
    queue: Vec<AgentEvent>,
    /// The update that carries a late rejection of the open card's answer.
    receipt_at: Option<usize>,
    /// The update after which a history read arrives.
    replay_at: Option<usize>,
    /// A mode picked before the first turn was sent and then refused.
    refused_pick: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    Following,
    ScrolledUp,
    Finding,
}

fn target() -> session::Target {
    session::Target {
        tab_id: 1,
        session_uid: "synthetic".into(),
        task_id: None,
        task_session_id: None,
    }
}

fn started() -> HarnessEvent {
    HarnessEvent::TurnStarted {
        session_id: None,
        model: None,
    }
}
fn ended() -> HarnessEvent {
    HarnessEvent::TurnCompleted {
        status: TurnStatus::Completed,
        usage: serde_json::Value::Null,
        cost_usd: None,
        rate_limit: None,
    }
}
fn text(text: impl Into<String>) -> HarnessEvent {
    HarnessEvent::TextDelta(text.into())
}
fn tool(id: &str) -> [HarnessEvent; 2] {
    [
        crate::model::subagent_tests::tool(id, "Bash", serde_json::json!({"command": "check"})),
        HarnessEvent::ItemCompleted {
            id: id.into(),
            output: "result".into(),
            is_error: false,
        },
    ]
}
fn ask(id: &str) -> HarnessEvent {
    HarnessEvent::RuntimeRequest {
        request_id: id.into(),
        tool_use_id: format!("use-{id}"),
        kind: crate::events::RuntimeRequestKind::Question {
            questions: serde_json::json!([{ "question": "Which?", "options": [{"label": "A"}] }]),
        },
    }
}

fn new_chat(history: usize) -> (ChatAdapter, RuntimeStamp, Update) {
    let mut adapter = ChatAdapter::default();
    adapter.bind_session(Some("synthetic-history".into()));
    let stamp = adapter.begin_runtime(target());
    let (ticket, _) = adapter
        .begin_history(
            target(),
            AgentBackendConfig::Claude {
                model: String::new(),
                permission_mode: None,
                effort: None,
            },
        )
        .unwrap();
    let events = tests::finished_turns(history)
        .into_iter()
        .map(|record| match record.entry {
            Entry::Harness(event) => AgentEvent::Harness(event),
            Entry::UserPrompt(text) => AgentEvent::user_prompt(&text),
            _ => unreachable!(),
        })
        .collect();
    let replay = adapter
        .complete_history(&ticket, &target(), AgentBackend::Claude, Ok(events))
        .unwrap()
        .unwrap();
    (adapter, stamp, replay)
}

fn snapshot(view: &ChatView, cx: &App) -> Vec<(&'static str, String)> {
    let sorted = |set: &HashSet<u64>| {
        let mut ids: Vec<_> = set.iter().copied().collect();
        ids.sort_unstable();
        format!("{ids:?}")
    };
    let mut folded: Vec<_> = view.folded.iter().collect();
    folded.sort();
    let mut cards: Vec<_> = view
        .cards
        .iter()
        .map(|(id, card)| (*id, card.read(cx).submission()))
        .collect();
    cards.sort();
    let scroller = view.scroller.read(cx);
    let derived = view.derived.get(&view.model);
    vec![
        (
            "rows",
            format!("{:#?}", view.model.rows)
                .lines()
                // Runtime ids and the clock differ between any two chats.
                .filter(|line| {
                    let value = line.trim().trim_end_matches(',');
                    !value.starts_with("generation:")
                        && !value.starts_with("instance:")
                        && value
                            .parse::<u64>()
                            .map_or(true, |at| at < 1_000_000_000_000)
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        ("blocks", format!("{:?}", derived.starts)),
        ("pending", format!("{:?}", derived.pending)),
        ("history start", view.history_start.to_string()),
        ("folded", format!("{folded:?}")),
        ("open runs", sorted(&view.open_runs)),
        ("open work", sorted(&view.open_work)),
        ("open subagents", sorted(&view.open_subs)),
        ("cards", format!("{cards:?}")),
        (
            "find",
            format!(
                "{:?} {:?}",
                view.find.current,
                view.find
                    .matches
                    .iter()
                    .map(|found| (found.row, found.occurrence))
                    .collect::<Vec<_>>()
            ),
        ),
        ("following", scroller.is_following_tail().to_string()),
        ("scroll", format!("{:?}", scroller.logical_scroll_top())),
        ("items", scroller.item_count().to_string()),
        ("new messages", view.new_messages.to_string()),
        ("running", view.turn_running.to_string()),
        ("status", view.composer_state.status.clone()),
        ("notice", format!("{:?}", view.composer_state.notice)),
        (
            "settings",
            format!(
                "{:?}",
                (
                    &view.composer_state.model,
                    &view.composer_state.mode,
                    &view.composer_state.mode_value,
                    &view.composer_state.effort,
                    view.composer_state.picker,
                    &view.composer_state.prestart,
                    view.composer_state.prestart_sent,
                )
            ),
        ),
        ("submission", format!("{:?}", view.submission)),
        (
            "roster",
            format!(
                "{:?}",
                view.roster.iter().map(|row| &row.id).collect::<Vec<_>>()
            ),
        ),
        (
            "mounted rows",
            format!(
                "{:?}",
                view.row_views
                    .iter()
                    .map(|row| row.as_ref().map(|row| {
                        let row = row.read(cx);
                        (row.index, row.open, row.row.id, row.top_gap)
                    }))
                    .collect::<Vec<_>>()
            ),
        ),
    ]
}

/// The chat after `queue`, applied at once or one update at a time. The pane
/// gives every queued update the state after the last one; so does this.
fn shown(
    case: &Case,
    look: Look,
    at_once: bool,
    cx: &mut TestAppContext,
) -> Vec<(&'static str, String)> {
    let (mut adapter, stamp, replay) = new_chat(case.history);
    let (chat, cx) = tests::setup(vec![], cx);
    let receipt = Receipt {
        state: ReceiptState::ChannelAccepted,
        ..Receipt::rejected("synthetic")
    };
    let sent = receipt.clone();
    let feed = |adapter: &mut ChatAdapter, event: AgentEvent| {
        adapter
            .receive(&stamp, &target(), event, None, |_, _| {})
            .unwrap()
    };
    chat.update_in(cx, |view, window, cx| {
        view.set_intent_callback(Rc::new(move |_, _| sent.clone()), cx);
        view.set_read_only(None, cx);
        view.present(&stamp, adapter.state(), replay, window, cx);
        for event in &case.before {
            let update = feed(&mut adapter, AgentEvent::Harness(event.clone()));
            view.present(&stamp, adapter.state(), update, window, cx);
        }
    });
    tests::draw(cx);
    if case.receipt_at.is_some() {
        let card = chat.read_with(cx, |view, _| view.cards.values().next().unwrap().clone());
        card.update(cx, |card, cx| {
            card.emit(
                ChatIntent::DismissQuestion {
                    request_id: "before".into(),
                },
                cx,
            )
        });
    }
    match look {
        Look::Following => {}
        Look::ScrolledUp => {
            chat.update_in(cx, |view, window, cx| {
                view.scroll_key(scroll::ScrollKey::Top, window, cx)
            });
            tests::draw(cx);
            assert!(!chat.read_with(cx, |view, cx| view.scroller.read(cx).is_following_tail()));
        }
        Look::Finding => {
            chat.update_in(cx, |view, window, cx| {
                view.open_find(&Find, window, cx);
                view.change_find("result".into(), window, cx);
            });
            tests::draw(cx);
        }
    }
    let mut updates: Vec<_> = case
        .queue
        .iter()
        .map(|event| feed(&mut adapter, event.clone()))
        .collect();
    if let Some(at) = case.receipt_at {
        let mut rejected = receipt;
        rejected.state = ReceiptState::Rejected("late".into());
        updates[at].receipts.push(rejected);
    }
    if let Some(at) = case.replay_at {
        updates.insert(
            at,
            Update {
                presentation: Some(Presentation::Replay),
                ..Update::default()
            },
        );
    }
    chat.update_in(cx, |view, window, cx| {
        if case.refused_pick {
            let change = gitterm_core::chat::types::SettingChange::Mode("plan".into());
            view.composer_state.prestart = vec![change.clone()];
            view.composer_state.prestart_sent = true;
            view.composer_state.pending_setting = Some(change);
        }
        if at_once {
            view.present_all(&stamp, adapter.state(), updates, window, cx);
        } else {
            for update in updates {
                view.present(&stamp, adapter.state(), update, window, cx);
            }
        }
    });
    let mut result = chat.read_with(cx, snapshot);
    tests::draw(cx);
    result.extend(chat.read_with(cx, snapshot));
    result
}

fn check(name: &str, case: Case, cx: &mut TestAppContext) {
    for look in [Look::Following, Look::ScrolledUp, Look::Finding] {
        let one_by_one = shown(&case, look, false, cx);
        let at_once = shown(&case, look, true, cx);
        for ((what, expected), (_, actual)) in one_by_one.iter().zip(&at_once) {
            let different: Vec<_> = expected
                .lines()
                .zip(actual.lines())
                .filter(|(expected, actual)| expected != actual)
                .take(8)
                .collect();
            assert!(
                expected == actual,
                "{name}, {look:?}: {what} (one by one, at once): {different:#?}"
            );
        }
    }
}

fn harness(events: Vec<HarnessEvent>) -> Vec<AgentEvent> {
    events.into_iter().map(AgentEvent::Harness).collect()
}

#[gpui::test]
fn a_queue_applied_at_once_matches_one_by_one(cx: &mut TestAppContext) {
    let case = |queue| Case {
        history: 8,
        queue,
        ..Case::default()
    };
    let mut work = vec![started(), HarnessEvent::ThinkingDelta("thinking".into())];
    for index in 0..6 {
        work.push(text(format!("Step {index} result")));
        work.extend(tool(&format!("tool-{index}")));
    }
    let mut finished = work.clone();
    finished.extend([text("\n\nresult ".repeat(40)), ended()]);
    check("still working", case(harness(work.clone())), cx);
    check("finished turn", case(harness(finished.clone())), cx);
    check(
        "history read arrives in the queue",
        Case {
            replay_at: Some(5),
            ..case(harness(finished))
        },
        cx,
    );
    check(
        "history read arrives last",
        Case {
            replay_at: Some(work.len()),
            ..case(harness(work.clone()))
        },
        cx,
    );
    check(
        "refused pre-start pick",
        Case {
            refused_pick: true,
            ..case(harness(work))
        },
        cx,
    );

    let mut turns = Vec::new();
    for _ in 0..3 {
        turns.push(AgentEvent::user_prompt("next question"));
        turns.extend(harness(vec![started(), text("answer result"), ended()]));
    }
    check("several turns", case(turns.clone()), cx);
    turns.push(AgentEvent::user_prompt("last question"));
    check("ends with a prompt", case(turns), cx);

    // A subagent row nested under an earlier tool moves the rows after it.
    let mut nested = vec![
        started(),
        crate::model::subagent_tests::tool("agent", "Agent", serde_json::json!({"prompt": "look"})),
        text("meanwhile result"),
    ];
    nested.extend(tool("later"));
    nested.push(HarnessEvent::ItemCompleted {
        id: "agent".into(),
        output: "agent result".into(),
        is_error: false,
    });
    nested.push(ended());
    check("subagent", case(harness(nested)), cx);
}

/// One by one, a turn that is briefly taller than its final fold hides an extra
/// page of old blocks. At once, the page start is where a reload puts it.
#[gpui::test]
fn a_queue_in_a_long_chat_hides_what_a_reload_hides(cx: &mut TestAppContext) {
    for history in [60, 80, 120] {
        let mut events = vec![started()];
        for index in 0..30 {
            events.push(text(format!("Step {index}")));
            events.extend(tool(&format!("tool-{index}")));
        }
        events.extend([text("done"), ended()]);
        let (mut adapter, stamp, replay) = new_chat(history);
        let (chat, cx) = tests::setup(vec![], cx);
        chat.update_in(cx, |view, window, cx| {
            view.present(&stamp, adapter.state(), replay, window, cx)
        });
        tests::draw(cx);
        let updates = events
            .into_iter()
            .map(|event| {
                adapter
                    .receive(
                        &stamp,
                        &target(),
                        AgentEvent::Harness(event),
                        None,
                        |_, _| {},
                    )
                    .unwrap()
            })
            .collect();
        chat.update_in(cx, |view, window, cx| {
            view.present_all(&stamp, adapter.state(), updates, window, cx);
            assert_eq!(
                view.history_start,
                view.derived.get(&view.model).initial_start(),
                "{history} turns"
            );
        });
        tests::draw(cx);
    }
}

#[gpui::test]
fn a_queue_never_hides_history_from_a_scrolled_up_reader(cx: &mut TestAppContext) {
    let (mut adapter, stamp, replay) = new_chat(60);
    let (chat, cx) = tests::setup(vec![], cx);
    chat.update_in(cx, |view, window, cx| {
        view.present(&stamp, adapter.state(), replay, window, cx)
    });
    tests::draw(cx);
    chat.update_in(cx, |view, window, cx| {
        view.scroll_key(scroll::ScrollKey::Top, window, cx)
    });
    tests::draw(cx);
    let mut events = Vec::new();
    for _ in 0..60 {
        events.extend([started(), text("answer"), ended()]);
    }
    let mut events = harness(events);
    // The reader's own prompt resumes following, but only after it applied.
    events.push(AgentEvent::user_prompt("last"));
    let updates = events
        .into_iter()
        .map(|event| {
            adapter
                .receive(&stamp, &target(), event, None, |_, _| {})
                .unwrap()
        })
        .collect();
    chat.update_in(cx, |view, window, cx| {
        let start = view.history_start;
        view.present_all(&stamp, adapter.state(), updates, window, cx);
        assert!(
            view.derived.get(&view.model).initial_start() > start,
            "the queue must be long enough to hide history"
        );
        assert_eq!(view.history_start, start);
    });
}

#[gpui::test]
fn queued_requests_and_receipts_match_one_by_one(cx: &mut TestAppContext) {
    let resolved = HarnessEvent::RuntimeRequestResolved {
        request_id: "late".into(),
    };
    for (name, queue) in [
        ("left open", vec![started(), text("before"), ask("open")]),
        (
            "unanswered at turn end",
            vec![started(), ask("late"), text("after"), ended()],
        ),
        (
            "resolved in the queue",
            vec![started(), ask("late"), resolved, text("after"), ask("next")],
        ),
    ] {
        let case = Case {
            history: 4,
            queue: harness(queue),
            ..Case::default()
        };
        check(name, case, cx);
    }
    for end in [vec![text("still going")], vec![text("done"), ended()]] {
        let mut queue = vec![text("one")];
        queue.extend(end);
        let case = Case {
            history: 4,
            before: vec![started(), ask("before")],
            queue: harness(queue),
            receipt_at: Some(0),
            ..Case::default()
        };
        check("receipt for an open card", case, cx);
    }
}

#[gpui::test]
fn a_large_queue_derives_the_transcript_once(cx: &mut TestAppContext) {
    let (mut adapter, stamp, replay) = new_chat(300);
    let (chat, cx) = tests::setup(vec![], cx);
    chat.update_in(cx, |view, window, cx| {
        view.present(&stamp, adapter.state(), replay, window, cx)
    });
    tests::draw(cx);
    let mut events = vec![started()];
    for index in 0..100 {
        events.push(text(format!("Step {index}")));
        events.extend(tool(&format!("tool-{index}")));
    }
    let updates: Vec<_> = events
        .into_iter()
        .map(|event| {
            adapter
                .receive(
                    &stamp,
                    &target(),
                    AgentEvent::Harness(event),
                    None,
                    |_, _| {},
                )
                .unwrap()
        })
        .collect();
    assert_eq!(updates.len(), 301);
    let before = perf::FOLDS.get();
    chat.update_in(cx, |view, window, cx| {
        view.present_all(&stamp, adapter.state(), updates, window, cx)
    });
    let derived = perf::FOLDS.get() - before;
    assert!(derived <= 2, "{derived} derivations for one queue");
}
