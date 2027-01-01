//! Headless synthetic render regressions; never load a saved conversation.
use super::*;
use gpui::{TestAppContext, VisualTestContext};

thread_local! {
    pub(crate) static TRANSCRIPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static BLOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FOLDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static MARKDOWN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn counts() -> (usize, usize, usize) {
    (BLOCKS.get(), FOLDS.get(), MARKDOWN.get())
}

fn transcript(turns: usize) -> Vec<Record> {
    let mut records = Vec::new();
    for mut record in tests::finished_turns(turns) {
        if let Entry::Harness(HarnessEvent::TextDelta(text)) = &mut record.entry {
            text.push_str(
                &"\n\n## Result\n\nA **synthetic** answer with `code` and a long explanation. "
                    .repeat(12),
            );
        }
        let started = matches!(
            record.entry,
            Entry::Harness(HarnessEvent::TurnStarted { .. })
        );
        let at_ms = record.at_ms;
        records.push(record);
        if started {
            records.push(Record {
                at_ms,
                entry: Entry::Harness(HarnessEvent::TextDelta(
                    "Checking **markdown** and `code` before the tools.".into(),
                )),
            });
        }
    }
    records
}

#[gpui::test]
fn noop_frames_reuse_large_transcript_derivations(cx: &mut TestAppContext) {
    let (chat, cx) = tests::setup(transcript(3_000), cx);
    tests::draw(cx);
    let before = counts();
    assert!(before.0 > 0 && before.1 > 0 && before.2 > 0);
    for _ in 0..20 {
        chat.update(cx, |_, cx| cx.notify());
        tests::draw(cx);
    }
    assert_eq!(counts(), before);
    chat.update(cx, |view, cx| {
        view.append_event(HarnessEvent::TextDelta("\nChanged **source**.".into()), cx);
    });
    tests::draw(cx);
    let changed = counts();
    assert!(changed.0 > before.0 && changed.1 > before.1);
    chat.update(cx, |_, cx| cx.notify());
    tests::draw(cx);
    assert_eq!(
        counts(),
        changed,
        "the changed source must then be retained"
    );
}

#[gpui::test]
fn composer_typing_reuses_long_transcript_derivations(cx: &mut TestAppContext) {
    let (chat, cx) = tests::setup(transcript(3_000), cx);
    tests::draw(cx);
    chat.update_in(cx, |view, window, cx| {
        view.set_intent_callback(Rc::new(|_, _| Receipt::rejected("synthetic")), cx);
        view.set_read_only(None, cx);
        view.composer
            .update(cx, |input, cx| input.focus(window, cx));
    });
    tests::draw(cx);
    // GPUI refreshes the entire window when switching mouse/keyboard modality.
    // Set keyboard modality before measuring actual composer edits.
    cx.simulate_keystrokes("left");
    tests::draw(cx);
    let before = counts();
    let renders = TRANSCRIPTS.get();
    let anchor = chat.read_with(cx, |view, cx| view.scroller.read(cx).logical_scroll_top());
    for _ in 0..20 {
        cx.simulate_input("x");
        // Explicit invalidation also exercises ChatView::render when the input
        // implementation can paint its own subtree without a parent render.
        chat.update(cx, |_, cx| cx.notify());
        tests::draw(cx);
    }
    assert_eq!(
        counts(),
        before,
        "typing must not regroup or parse the transcript"
    );
    assert_eq!(
        TRANSCRIPTS.get(),
        renders,
        "typing must reuse transcript layout and paint"
    );
    chat.read_with(cx, |view, cx| {
        assert_eq!(
            view.composer.read(cx).value().as_str(),
            "xxxxxxxxxxxxxxxxxxxx"
        );
        assert_eq!(view.scroller.read(cx).logical_scroll_top(), anchor);
    });
}

#[gpui::test]
fn roster_clock_ticks_reuse_transcript_but_content_changes_invalidate_it(cx: &mut TestAppContext) {
    let (chat, cx) = tests::setup(transcript(50), cx);
    let now = crate::composer::now_ms();
    chat.update(cx, |view, cx| {
        view.set_roster(
            (0..3)
                .map(|index| roster::RosterEntry {
                    id: format!("placeholder-{index}"),
                    name: "Worker".into(),
                    model: "placeholder".into(),
                    checkout: "/placeholder/worktree".into(),
                    activity: String::new(),
                    state: roster::WorkerState::Running,
                    started_at_ms: Some(now - 120_000),
                    ended_at_ms: None,
                    duration_ms: None,
                    tokens: None,
                    recovery_held: false,
                    queued_limit_label: None,
                    sequence: 0,
                })
                .collect(),
            cx,
        )
    });
    chat.update(cx, |view, cx| {
        view.append_record(
            &crate::events::Record {
                at_ms: Some(now - 120_000),
                entry: crate::events::Entry::Harness(crate::model::subagent_tests::tool(
                    "placeholder-agent",
                    "Agent",
                    serde_json::json!({}),
                )),
            },
            cx,
        );
    });
    assert!(chat.read_with(cx, |view, _| view.roster_clocks.is_empty()));
    let summary = cx
        .debug_bounds("chat-roster-toggle")
        .expect("agent summary");
    cx.simulate_click(summary.center(), gpui::Modifiers::none());
    tests::draw(cx);
    assert!(chat.read_with(cx, |view, _| {
        view.roster
            .iter()
            .any(|row| row.id == "sub:placeholder-agent")
    }));
    let before = TRANSCRIPTS.get();
    let clocks = chat.read_with(cx, |view, _| {
        view.roster_clocks.values().cloned().collect::<Vec<_>>()
    });
    let notifies = Rc::new(std::cell::Cell::new(0));
    let count = notifies.clone();
    let _observer = cx.update(|_, cx| cx.observe(&chat, move |_, _| count.set(count.get() + 1)));
    for second in 1..=6 {
        for clock in &clocks {
            clock.update(cx, |clock, cx| clock.tick(now + second * 1000, cx));
        }
        tests::draw(cx);
    }
    assert_eq!(notifies.get(), 0, "row ticks never notify the chat's host");
    assert_eq!(
        TRANSCRIPTS.get(),
        before,
        "unchanged transcript reuses layout and paint"
    );
    chat.update(cx, |view, cx| {
        view.append_event(HarnessEvent::TextDelta("Changed **source**.".into()), cx)
    });
    tests::draw(cx);
    assert!(
        TRANSCRIPTS.get() > before,
        "real content still invalidates the cached view"
    );
}

#[gpui::test]
fn running_delegation_card_duration_is_never_frozen_by_transcript_cache(cx: &mut TestAppContext) {
    let (chat, cx) = tests::setup(vec![], cx);
    for kind in ["consult", "implement"] {
        chat.update(cx, |view, cx| {
            view.set_delegations(vec![crate::delegation::tests::card(kind, "running")], cx)
        });
        tests::draw(cx);
        chat.read_with(cx, |view, _| assert!(!view.timed_cards.is_empty()));
        let before = TRANSCRIPTS.get();
        chat.update(cx, |view, cx| {
            view.tick_activity(crate::composer::now_ms() + 2_000, cx)
        });
        tests::draw(cx);
        assert!(
            TRANSCRIPTS.get() > before,
            "the running duration still paints at its original sampling cadence"
        );
    }
}

/// Baseline, run by hand: `cargo test --release -p gitterm-gpui-chat long_chat_update_cost -- --ignored --nocapture`
#[gpui::test]
#[ignore = "timing measurement"]
fn long_chat_update_cost(cx: &mut TestAppContext) {
    let (chat, cx) = tests::setup(transcript(1_700), cx);
    tests::draw(cx);
    let rows = chat.read_with(cx, |view, _| view.model.rows.len());
    let views = chat.read_with(cx, |view, _| view.row_views.iter().flatten().count());
    eprintln!("{rows} rows, {views} row views");
    chat.update(cx, |view, cx| {
        view.append_event(
            HarnessEvent::TurnStarted {
                session_id: None,
                model: None,
            },
            cx,
        );
        view.append_event(HarnessEvent::TextDelta("start".into()), cx);
    });
    tests::draw(cx);
    let time = |label: &str,
                count: u32,
                cx: &mut VisualTestContext,
                run: &mut dyn FnMut(&mut ChatView, &mut Context<ChatView>)| {
        let mut worst = Duration::ZERO;
        let started = std::time::Instant::now();
        for _ in 0..count {
            let one = std::time::Instant::now();
            chat.update(cx, |view, cx| run(view, cx));
            worst = worst.max(one.elapsed());
        }
        eprintln!(
            "{label}: {:?} each, worst {worst:?}",
            started.elapsed() / count
        );
    };
    time("text delta", 50, cx, &mut |view, cx| {
        view.append_event(HarnessEvent::TextDelta(" more".into()), cx)
    });
    time("sync_card_clocks", 50, cx, &mut |view, _| {
        view.sync_card_clocks()
    });
    time("refresh_external_roster", 50, cx, &mut |view, _| {
        view.refresh_external_roster()
    });
    time("derive", 50, cx, &mut |view, _| {
        view.derived.invalidate();
        view.derived.get(&view.model);
    });
    time("sync_runs (derived cached)", 50, cx, &mut |view, cx| {
        view.sync_runs(cx)
    });
    time("sync_block_gaps", 50, cx, &mut |view, cx| {
        view.sync_block_gaps(cx)
    });
    time("sync_queued", 50, cx, &mut |view, cx| view.sync_queued(cx));
    let before = TRANSCRIPTS.get();
    let started = std::time::Instant::now();
    for _ in 0..20 {
        chat.update(cx, |view, cx| {
            view.append_event(HarnessEvent::TextDelta(" more".into()), cx)
        });
        tests::draw(cx);
    }
    eprintln!(
        "delta + draw: {:?} each, {} transcript renders for 20",
        started.elapsed() / 20,
        TRANSCRIPTS.get() - before
    );
    let before = TRANSCRIPTS.get();
    let started = std::time::Instant::now();
    for _ in 0..20 {
        chat.update(cx, |view, cx| {
            view.tick_activity(crate::composer::now_ms(), cx)
        });
        tests::draw(cx);
    }
    eprintln!(
        "timer tick + draw: {:?} each, {} transcript renders for 20",
        started.elapsed() / 20,
        TRANSCRIPTS.get() - before
    );
}

/// A chat that worked while hidden, then is shown: its queued updates.
#[gpui::test]
#[ignore = "timing measurement"]
fn hidden_backlog_cost(cx: &mut TestAppContext) {
    use crate::adapter::ChatAdapter;
    use gitterm_core::{
        chat::{
            state::AgentEvent,
            types::{AgentBackend, AgentBackendConfig},
        },
        session,
    };
    let (chat, cx) = tests::setup(vec![], cx);
    let mut adapter = ChatAdapter::default();
    let target = session::Target {
        tab_id: 1,
        session_uid: "synthetic".into(),
        task_id: None,
        task_session_id: None,
    };
    adapter.bind_session(Some("synthetic-history".into()));
    let stamp = adapter.begin_runtime(target.clone());
    let (ticket, _) = adapter
        .begin_history(
            target.clone(),
            AgentBackendConfig::Claude {
                model: String::new(),
                permission_mode: None,
                effort: None,
            },
        )
        .unwrap();
    let history = transcript(1_700)
        .into_iter()
        .map(|record| match record.entry {
            Entry::Harness(event) => AgentEvent::Harness(event),
            Entry::UserPrompt(text) => AgentEvent::user_prompt(&text),
            _ => unreachable!(),
        })
        .collect();
    let update = adapter
        .complete_history(&ticket, &target, AgentBackend::Claude, Ok(history))
        .unwrap()
        .unwrap();
    chat.update_in(cx, |view, window, cx| {
        view.present(&stamp, adapter.state(), update, window, cx)
    });
    tests::draw(cx);
    for ready in [false, true] {
        let mut events = vec![HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        }];
        if ready {
            events.insert(
                0,
                HarnessEvent::Ready {
                    session_id: None,
                    permission_mode: None,
                    models: vec![],
                    modes: vec![],
                    commands: vec![],
                },
            );
        }
        for index in 0..100 {
            events.push(HarnessEvent::TextDelta(format!("Step {index}")));
            events.push(crate::model::subagent_tests::tool(
                &format!("tool-{ready}-{index}"),
                "Bash",
                serde_json::json!({"command": "check"}),
            ));
            events.push(HarnessEvent::ItemCompleted {
                id: format!("tool-{ready}-{index}"),
                output: "ok".into(),
                is_error: false,
            });
        }
        let updates: Vec<_> = events
            .into_iter()
            .filter_map(|event| {
                adapter.receive(&stamp, &target, AgentEvent::Harness(event), None, |_, _| {})
            })
            .collect();
        let count = updates.len() as u32;
        let started = std::time::Instant::now();
        chat.update_in(cx, |view, window, cx| {
            view.present_all(&stamp, adapter.state(), updates, window, cx);
        });
        let applied = started.elapsed();
        tests::draw(cx);
        eprintln!(
            "commands ready {ready}: {count} queued updates applied in {applied:?} ({:?} each), first draw {:?}",
            applied / count,
            started.elapsed() - applied
        );
    }
}
