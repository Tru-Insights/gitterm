//! Iced's subagent block (`ensureSubagent`/`subagentEvent`) in the model.
use super::*;

pub(crate) fn harness(event: HarnessEvent) -> Record {
    Record {
        at_ms: None,
        entry: Entry::Harness(event),
    }
}
pub(crate) fn tool(id: &str, name: &str, input: Value) -> HarnessEvent {
    HarnessEvent::ItemStarted {
        id: id.into(),
        kind: ItemKind::ToolCall {
            name: name.into(),
            input,
        },
    }
}
pub(crate) fn done(id: &str, is_error: bool) -> HarnessEvent {
    HarnessEvent::ItemCompleted {
        id: id.into(),
        output: "ok".into(),
        is_error,
    }
}
pub(crate) fn turn_done(status: TurnStatus) -> HarnessEvent {
    HarnessEvent::TurnCompleted {
        status,
        usage: Value::Null,
        cost_usd: None,
        rate_limit: None,
    }
}
/// `event` as it arrives from inside the subagents `path` (outermost first).
pub(crate) fn inside(path: &[&str], event: HarnessEvent) -> HarnessEvent {
    path.iter()
        .rev()
        .fold(event, |event, parent| HarnessEvent::SubagentEvent {
            parent_tool_use_id: (*parent).into(),
            event: Box::new(event),
        })
}
fn sub(model: &ChatModel, row: usize) -> &Subagent {
    model.rows[row].tool.as_ref().unwrap().sub.as_ref().unwrap()
}

/// S01–S05: everything a subagent and its own subagents do lands in the
/// root Agent card's block; nothing becomes a transcript row.
#[test]
fn s01_s05_subagent_events_nest_in_the_agent_card_with_iced_state() {
    let records = [
        harness(tool(
            "agent",
            "Agent",
            serde_json::json!({"description": "Review retry", "subagent_type": "reviewer"}),
        )),
        harness(inside(
            &["agent"],
            HarnessEvent::TurnStarted {
                session_id: None,
                model: Some("placeholder-model".into()),
            },
        )),
        harness(inside(
            &["agent"],
            HarnessEvent::TextDelta("First look.".into()),
        )),
        harness(inside(
            &["agent"],
            HarnessEvent::ThinkingDelta("hidden".into()),
        )),
        harness(inside(
            &["agent"],
            tool("read", "Read", serde_json::json!({"file_path": "src/a.rs"})),
        )),
        harness(inside(&["agent"], done("read", false))),
        harness(inside(
            &["agent"],
            tool("child", "Task", serde_json::json!({})),
        )),
        // A grandchild rolls up into the same block, through `subTools`.
        harness(inside(
            &["agent", "child"],
            tool("grep", "Grep", serde_json::json!({"pattern": "retry"})),
        )),
        harness(inside(&["agent", "child"], done("grep", true))),
        harness(inside(
            &["agent", "child"],
            HarnessEvent::TextDelta("  Found it.  \n\n".into()),
        )),
        // An event for a call this chat never saw is dropped.
        harness(inside(&["unknown"], HarnessEvent::TextDelta("lost".into()))),
    ];
    let mut model = ChatModel::from_records(&records);
    assert_eq!(model.rows.len(), 1, "no scoped rows: {:?}", model.rows);
    let block = sub(&model, 0);
    assert_eq!(
        block.description(&model.rows[0].tool.as_ref().unwrap().input),
        "Review retry · reviewer · placeholder-model"
    );
    assert_eq!(block.state, SubState::Running);
    assert!(block.tracked);
    assert_eq!(block.state_text(), "running · 3 tools");
    assert_eq!(
        block
            .tools
            .iter()
            .map(|tool| (tool.name.as_str(), tool.tip.as_str(), tool.result))
            .collect::<Vec<_>>(),
        [
            ("Read", "src/a.rs", Some(false)),
            ("Task", "Task", None),
            ("Grep", "retry", Some(true)),
        ]
    );
    assert_eq!(block.text, "First look.\n  Found it.  \n\n");
    assert_eq!(block.latest().as_deref(), Some("Found it."));
    // Tracked: the parent's result does not end it, its own completion does.
    model.apply(&harness(done("agent", false)));
    assert_eq!(sub(&model, 0).state, SubState::Running);
    model.apply(&harness(inside(
        &["agent"],
        turn_done(TurnStatus::Failed("Out of budget".into())),
    )));
    let block = sub(&model, 0);
    assert_eq!(block.state, SubState::Failed);
    assert_eq!(block.state_text(), "failed · 3 tools");
    assert!(block.text.ends_with("\n\nOut of budget"));
    assert_eq!(model.rows.len(), 1, "no notes for a subagent's turn");
}

/// S05: an untracked (foreground) subagent ends with its Agent call; a
/// grandchild's turn moves the root block's state (Iced rolls it up).
#[test]
fn s05_foreground_subagent_ends_with_its_call_and_states_use_iced_words() {
    let mut model =
        ChatModel::from_records(&[harness(tool("agent", "Agent", serde_json::json!({})))]);
    assert_eq!(sub(&model, 0).state_text(), "running");
    assert_eq!(sub(&model, 0).latest(), None);
    model.apply(&harness(done("agent", true)));
    assert_eq!(sub(&model, 0).state, SubState::Failed);
    let mut model = ChatModel::from_records(&[
        harness(tool("agent", "Agent", serde_json::json!({}))),
        harness(inside(&["agent"], tool("child", "Agent", Value::Null))),
        harness(inside(
            &["agent", "child"],
            HarnessEvent::TurnStarted {
                session_id: None,
                model: None,
            },
        )),
    ]);
    assert!(sub(&model, 0).tracked);
    model.apply(&harness(inside(
        &["agent", "child"],
        turn_done(TurnStatus::Interrupted),
    )));
    assert_eq!(sub(&model, 0).state_text(), "stopped · 1 tool");
    let long = "x".repeat(250);
    model.apply(&harness(inside(&["agent"], HarnessEvent::TextDelta(long))));
    assert_eq!(
        sub(&model, 0).latest().unwrap(),
        format!("{}…", "x".repeat(200))
    );
}

/// S02: a request from inside the subagent says `waiting for approval`
/// until it resolves, and asks the view to open the folds around the card.
#[test]
fn s02_subagent_request_shows_waiting_until_resolved() {
    let request = HarnessEvent::RuntimeRequest {
        request_id: "r".into(),
        tool_use_id: "bash".into(),
        kind: RuntimeRequestKind::Permission {
            tool_name: "Bash".into(),
            input: serde_json::json!({}),
            suggestions: vec![],
            decision_reason: None,
        },
    };
    let mut model =
        ChatModel::from_records(&[harness(tool("agent", "Agent", serde_json::json!({})))]);
    model.apply(&harness(inside(
        &["agent"],
        tool("bash", "Bash", serde_json::json!({"command": "ls"})),
    )));
    model.apply(&harness(inside(&["agent"], request)));
    assert_eq!(sub(&model, 0).state_text(), "waiting for approval · 1 tool");
    let roster = roster::rows(&model.subagent_roster(), 0);
    assert_eq!(roster[0].what, "waiting for approval");
    assert_eq!(roster[0].state, roster::WorkerState::Running);
    assert_eq!(model.reopened, [model.rows[0].id]);
    // The request keeps its own (hidden) row for the footer panel.
    assert_eq!(model.pending_rows(), [1]);
    model.apply(&harness(inside(
        &["agent"],
        HarnessEvent::RuntimeRequestResolved {
            request_id: "r".into(),
        },
    )));
    assert_eq!(sub(&model, 0).state_text(), "running · 1 tool");
}

fn at(ms: u64, event: HarnessEvent) -> Record {
    Record {
        at_ms: Some(ms),
        entry: Entry::Harness(event),
    }
}

#[test]
fn roster_background_stays_live_after_agent_result_then_freezes_usage_and_resumes() {
    let mut model = ChatModel::default();
    model.apply(&at(
        1_000,
        tool(
            "agent",
            "Agent",
            serde_json::json!({
                "description": "Check retry", "subagent_type": "reviewer", "model": "input-model"
            }),
        ),
    ));
    let row = |model: &ChatModel, now| roster::rows(&model.subagent_roster(), now).remove(0);
    assert_eq!(row(&model, 2_000).what, "Check retry — starting");
    model.apply(&at(
        2_000,
        inside(
            &["agent"],
            HarnessEvent::TurnStarted {
                session_id: None,
                model: Some("event-model".into()),
            },
        ),
    ));
    model.apply(&at(3_000, done("agent", false)));
    assert_eq!(row(&model, 4_000).state, roster::WorkerState::Running);
    assert_eq!(row(&model, 4_000).elapsed, "3.0s");
    assert_eq!(row(&model, 5_000).elapsed, "4.0s");
    assert!(!roster::shows_dismiss(row(&model, 5_000).state));
    model.apply(&harness(inside(
        &["agent"],
        HarnessEvent::TextDelta("First\n Latest ".into()),
    )));
    assert_eq!(row(&model, 5_000).what, "Check retry — Latest");
    model.apply(&harness(inside(
        &["agent"],
        tool(
            "read",
            "Read",
            serde_json::json!({
                "description": "Inspect module", "file_path": "src/placeholder.rs"
            }),
        ),
    )));
    assert_eq!(
        row(&model, 5_000).what,
        "Check retry — Read: Inspect module"
    );
    assert_eq!(row(&model, 5_000).name, "reviewer · input-model");
    model.apply(&at(9_000, inside(&["agent"], HarnessEvent::TurnCompleted {
        status: TurnStatus::Completed,
        usage: serde_json::json!({"duration_ms": 6_000, "output_tokens": 123, "total_tokens": 456}),
        cost_usd: None, rate_limit: None
    })));
    let finished = row(&model, 100_000);
    assert_eq!(finished.what, "Check retry — done");
    assert_eq!(finished.state, roster::WorkerState::Done);
    assert!(roster::shows_dismiss(finished.state));
    assert_eq!(finished.elapsed, "6.0s · ↓ 123 tokens");
    assert_eq!(row(&model, 200_000), finished);
    model.apply(&at(
        20_000,
        inside(
            &["agent"],
            HarnessEvent::TurnStarted {
                session_id: None,
                model: None,
            },
        ),
    ));
    assert_eq!(row(&model, 22_000).elapsed, "2.0s");
    model.apply(&at(
        23_000,
        inside(&["agent"], turn_done(TurnStatus::Interrupted)),
    ));
    assert_eq!(row(&model, 100_000).elapsed, "3.0s");
    assert_eq!(row(&model, 100_000).what, "Check retry — stopped");
}

#[test]
fn roster_foreground_ends_with_call_and_freezes_wall_clock() {
    for (failed, state, word) in [
        (false, roster::WorkerState::Done, "done"),
        (true, roster::WorkerState::Failed, "failed"),
    ] {
        let mut model = ChatModel::default();
        model.apply(&at(1_000, tool("agent", "Task", Value::Null)));
        model.apply(&at(4_000, done("agent", failed)));
        let rows = roster::rows(&model.subagent_roster(), 100_000);
        assert_eq!(rows[0].name, "Subagent");
        assert_eq!(rows[0].what, word);
        assert_eq!(rows[0].state, state);
        assert_eq!(rows[0].elapsed, "3.0s");
    }
}

#[test]
fn roster_replay_keeps_last_ten_finished_and_all_running_and_live_rows() {
    let mut records = Vec::new();
    for n in 0..13 {
        let id = format!("agent-{n}");
        records.push(harness(tool(&id, "Agent", Value::Null)));
        if n != 1 {
            records.push(harness(done(&id, false)));
        }
    }
    let mut model = ChatModel::from_records(&records);
    let ids = |model: &ChatModel| {
        model
            .subagent_roster()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&model),
        [
            "sub:agent-12",
            "sub:agent-11",
            "sub:agent-10",
            "sub:agent-9",
            "sub:agent-8",
            "sub:agent-7",
            "sub:agent-6",
            "sub:agent-5",
            "sub:agent-4",
            "sub:agent-3",
            "sub:agent-1"
        ]
    );
    assert!(
        roster::rows(&model.subagent_roster(), 100_000)
            .iter()
            .all(|row| row.elapsed.is_empty()),
        "replay never invents a start/end time"
    );
    for n in 13..25 {
        let id = format!("agent-{n}");
        model.apply(&at(1_000, tool(&id, "Agent", Value::Null)));
        model.apply(&at(2_000, done(&id, false)));
    }
    assert_eq!(ids(&model).len(), 23, "live completions are not capped");
}

#[test]
fn roster_replay_reads_start_marker_usage_and_restarted_marker() {
    use gitterm_core::chat::state::AgentEvent;
    let h = AgentEvent::Harness;
    let marker = |at| {
        AgentEvent::Other(
            serde_json::json!({"kind":"subagent_started_at", "id":"agent", "at_ms":at}),
        )
    };
    let start = || {
        inside(
            &["agent"],
            HarnessEvent::TurnStarted {
                session_id: None,
                model: Some("event-model".into()),
            },
        )
    };
    let mut model = ChatModel::from_conversation(&[
        h(tool("agent", "Agent", Value::Null)),
        h(start()),
        marker(1_000),
        h(inside(
            &["agent"],
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                usage: serde_json::json!({"duration_ms":3_000,"total_tokens":9}),
                cost_usd: None,
                rate_limit: None,
            },
        )),
    ]);
    let row = roster::rows(&model.subagent_roster(), 100_000).remove(0);
    assert_eq!(row.elapsed, "3.0s · ↓ 9 tokens");
    assert_eq!(row.name, "Subagent · event-model");
    // A replayed resumed run drops the old usage and learns its new marker.
    let events = [
        h(tool("agent", "Agent", Value::Null)),
        h(start()),
        marker(1_000),
        h(inside(&["agent"], turn_done(TurnStatus::Completed))),
        h(start()),
        marker(10_000),
    ];
    model = ChatModel::from_conversation(&events);
    assert_eq!(model.subagent_roster()[0].started_at_ms, Some(10_000));
    assert_eq!(
        roster::rows(&model.subagent_roster(), 12_000)[0].elapsed,
        "2.0s"
    );
}
