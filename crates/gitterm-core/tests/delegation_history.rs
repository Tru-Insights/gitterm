use gitterm_core::chat::{
    history::{
        history_anchor_positions, history_replay, history_timeline, parse_claude_transcript_timed,
        HistoryEvent,
    },
    state::AgentEvent,
    transcript_model::{delegation::DelegationCard, model::ChatModel},
};
use serde_json::json;

fn transcript(requests: &[(&str, &str)]) -> String {
    let mut lines = vec![json!({"type":"user", "message":{"content":"prompt"}})];
    for (tool, id) in requests {
        lines.push(json!({"type":"assistant", "message":{"content":[{
            "type":"tool_use", "id":id, "name":format!("mcp__gitterm_tasks__{tool}"), "input":{}
        }]}}));
        lines.push(json!({"type":"user", "message":{"content":[{
            "type":"tool_result", "tool_use_id":id,
            "content":[{"type":"text", "text":json!({"delegation_id":id}).to_string()}]
        }]}}));
        lines.push(json!({"type":"assistant", "message":{"content":[{
            "type":"text", "text":format!("after {id}")
        }]}}));
    }
    lines.push(json!({"type":"user", "message":{"content":"last prompt"}}));
    lines
        .into_iter()
        .map(|line| line.to_string() + "\n")
        .collect()
}

fn replay(source: &str) -> ChatModel {
    // Agent-owned tasks have no app task store. Remote and agent-hosted
    // history also use this timeline before their asynchronous roster arrives.
    let replay = history_replay(parse_claude_transcript_timed(source), &[]);
    ChatModel::from_timed_conversation(&replay.events, &replay.source_times, None)
}

fn page_transcript() -> String {
    [
        json!({"type":"user", "timestamp":"2026-12-01T10:00:00Z", "message":{"content":"prompt"}}),
        json!({"type":"assistant", "timestamp":"2026-12-01T10:01:00Z", "message":{"content":[{"type":"text", "text":"before é"}]}}),
        json!({"type":"assistant", "timestamp":"2026-12-01T10:03:00Z", "message":{"content":[{"type":"text", "text":"after 🦀"}]}}),
        json!({"type":"user", "timestamp":"2026-12-01T10:04:00Z", "message":{"content":"last prompt"}}),
    ].into_iter().map(|line| line.to_string() + "\n").collect()
}

fn page_card() -> DelegationCard {
    let mut card = card("page-review");
    card.delegation.created_at = "2026-12-01T10:02:00Z".into();
    card
}

fn order(model: &ChatModel) -> Vec<String> {
    model
        .rows
        .iter()
        .map(|row| row.roster_id.clone().unwrap_or_else(|| row.body.clone()))
        .collect()
}

#[test]
fn agent_owned_page_card_arriving_after_replay_splits_text_at_creation_time() {
    let mut model = replay(&page_transcript());
    model.upsert_delegation(page_card());
    assert_eq!(
        order(&model),
        [
            "prompt",
            "before é",
            "dlg:page-review",
            "after 🦀",
            "last prompt"
        ]
    );
}

#[test]
fn reopen_with_late_page_roster_preserves_live_row_order() {
    let mut lines: Vec<_> = page_transcript().lines().map(str::to_owned).collect();
    lines.splice(1..1, [
        json!({"type":"assistant","timestamp":"2026-12-01T10:00:20Z","message":{"content":[{"type":"tool_use","id":"worker","name":"mcp__gitterm_tasks__delegate_task","input":{}}]}}).to_string(),
        json!({"type":"user","timestamp":"2026-12-01T10:00:30Z","message":{"content":[{"type":"tool_result","tool_use_id":"worker","content":"{\"delegation_id\":\"worker\"}"}]}}).to_string(),
    ]);
    let source = lines.join("\n");
    let mut live = replay(&lines[..4].join("\n"));
    live.upsert_delegation(card("worker"));
    live.upsert_delegation(page_card());
    live.apply_agent(&AgentEvent::Harness(
        gitterm_core::chat::types::HarnessEvent::TextDelta("after 🦀".into()),
    ));
    live.apply_agent(&AgentEvent::user_prompt("last prompt"));
    let mut reopened = replay(&source);
    reopened.upsert_delegations(vec![page_card(), card("worker")]);
    assert_eq!(order(&reopened), order(&live));
}

#[test]
fn later_rosters_keep_chronology_at_shared_non_rendering_boundaries() {
    use gitterm_core::chat::transcript_model::events::{Entry, Record};
    use gitterm_core::chat::types::HarnessEvent;
    let mut model = ChatModel::from_records(&[
        Record {
            at_ms: Some(100),
            entry: Entry::Harness(HarnessEvent::TextDelta("prefix".into())),
        },
        Record {
            at_ms: Some(1000),
            entry: Entry::Harness(HarnessEvent::TextDelta(String::new())),
        },
    ]);
    let summary =
        |id: &str, time: &str| gitterm_core::chat::transcript_model::model::DelegationSummary {
            id: id.into(),
            created_at: format!("1970-01-01T00:00:{time}Z"),
            title: id.into(),
            body: String::new(),
        };
    model.upsert_delegation_summaries(vec![summary("older", "00.500"), summary("newer", "02")]);
    model.upsert_delegation_summaries(vec![summary("middle", "00.750")]);
    assert_eq!(
        order(&model),
        ["prefix", "dlg:older", "dlg:middle", "dlg:newer"]
    );
    model.apply_agent(&AgentEvent::Harness(HarnessEvent::TextDelta(
        "new segment".into(),
    )));
    assert_eq!(model.rows.last().unwrap().body, "new segment");

    let mut empty = ChatModel::from_records(&[Record {
        at_ms: Some(1000),
        entry: Entry::TurnTiming {
            start_ms: None,
            end_ms: Some(1000),
            split_ms: None,
        },
    }]);
    empty.upsert_delegation_summaries(vec![summary("older", "00.500"), summary("newer", "02")]);
    empty.upsert_delegation_summaries(vec![summary("middle", "00.750")]);
    assert_eq!(order(&empty), ["dlg:older", "dlg:middle", "dlg:newer"]);
}

#[test]
fn late_page_card_precedes_non_rendering_subagent_event_inside_merged_text() {
    use gitterm_core::chat::transcript_model::{
        events::{Entry, Record},
        model::DelegationSummary,
    };
    use gitterm_core::chat::types::HarnessEvent;
    let mut model = ChatModel::from_records(&[
        Record {
            at_ms: Some(100),
            entry: Entry::Harness(HarnessEvent::TextDelta("before".into())),
        },
        Record {
            at_ms: Some(200),
            entry: Entry::Harness(HarnessEvent::SubagentEvent {
                parent_tool_use_id: "absent".into(),
                event: Box::new(HarnessEvent::TextDelta("background".into())),
            }),
        },
        Record {
            at_ms: Some(300),
            entry: Entry::Harness(HarnessEvent::TextDelta("after".into())),
        },
    ]);
    let summary = |id: &str, time: &str| DelegationSummary {
        id: id.into(),
        created_at: format!("1970-01-01T00:00:00.{time}Z"),
        title: id.into(),
        body: String::new(),
    };
    model.upsert_delegation_summaries(vec![summary("first", "150")]);
    assert_eq!(order(&model), ["before", "dlg:first", "after"]);
    model.upsert_delegation_summaries(vec![summary("second", "250")]);
    assert_eq!(
        order(&model),
        ["before", "dlg:first", "dlg:second", "after"]
    );
}

#[test]
fn equal_creation_times_follow_the_source_event_and_missing_times_stay_unknown() {
    use gitterm_core::chat::transcript_model::{
        events::{Entry, Record},
        model::DelegationSummary,
    };
    let mut model = ChatModel::from_records(&[
        Record {
            at_ms: Some(1000),
            entry: Entry::UserPrompt("equal event".into()),
        },
        Record {
            at_ms: Some(2000),
            entry: Entry::UserPrompt("later event".into()),
        },
    ]);
    model.upsert_delegation_summaries(
        [
            ("one", "1970-01-01T00:00:01Z"),
            ("two", "1970-01-01T00:00:01Z"),
            ("old-peer", ""),
            ("invalid", "not-a-time"),
        ]
        .into_iter()
        .map(|(id, created_at)| DelegationSummary {
            id: id.into(),
            created_at: created_at.into(),
            title: id.into(),
            body: String::new(),
        })
        .collect(),
    );
    assert_eq!(
        order(&model),
        [
            "equal event",
            "dlg:one",
            "dlg:two",
            "later event",
            "dlg:old-peer",
            "dlg:invalid"
        ]
    );
}

#[test]
fn late_page_roster_preserves_submillisecond_precision_and_timezone_equality() {
    let source = [
        json!({"type":"assistant","timestamp":"2026-12-01T10:00:00.000100Z","message":{"content":[{"type":"text","text":"before"}]}}),
        json!({"type":"assistant","timestamp":"2026-12-01T10:00:00.000900Z","message":{"content":[{"type":"text","text":"after"}]}}),
        json!({"type":"user","timestamp":"2026-12-01T10:01:00Z","message":{"content":"last"}}),
    ].into_iter().map(|line|line.to_string()+"\n").collect::<String>();
    for created in [
        "2026-12-01T10:00:00.000500Z",
        "2026-12-01T02:00:00.000900-08:00",
    ] {
        let mut card = page_card();
        card.delegation.created_at = created.into();
        let mut late = replay(&source);
        late.upsert_delegation(card.clone());
        let events: Vec<_> = history_timeline(
            parse_claude_transcript_timed(&source),
            &[("page-review".into(), created.into())],
        )
        .into_iter()
        .map(|event| match event {
            HistoryEvent::Harness(event) => AgentEvent::Harness(event),
            HistoryEvent::Other(value) => AgentEvent::Other(value),
        })
        .collect();
        let mut early = ChatModel::from_conversation(&events);
        early.upsert_delegation(card);
        assert_eq!(
            order(&late),
            order(&early),
            "late placement must match the shared history rule at {created}"
        );
    }
}

#[test]
fn timestamped_records_keep_exact_creation_time_with_millisecond_source_fallback() {
    use gitterm_core::chat::transcript_model::{
        events::{Entry, Record},
        model::DelegationSummary,
    };
    let mut model = ChatModel::from_records(&[
        Record {
            at_ms: Some(1),
            entry: Entry::UserPrompt("before".into()),
        },
        Record {
            at_ms: Some(2),
            entry: Entry::UserPrompt("after".into()),
        },
    ]);
    model.upsert_delegation_summaries(vec![DelegationSummary {
        id: "page".into(),
        created_at: "1970-01-01T00:00:00.001500Z".into(),
        title: "Review".into(),
        body: String::new(),
    }]);
    assert_eq!(order(&model), ["before", "dlg:page", "after"]);
}

#[test]
fn late_page_roster_distinguishes_a_leap_second_from_the_following_midnight() {
    let source = [
        json!({"type":"assistant","timestamp":"2016-12-31T23:59:60.250Z","message":{"content":[{"type":"text","text":"before"}]}}),
        json!({"type":"assistant","timestamp":"2017-01-01T00:00:00Z","message":{"content":[{"type":"text","text":"after"}]}}),
        json!({"type":"user","timestamp":"2017-01-01T00:01:00Z","message":{"content":"last"}}),
    ].into_iter().map(|line|line.to_string()+"\n").collect::<String>();
    let mut model = replay(&source);
    let mut card = page_card();
    card.delegation.created_at = "2016-12-31T23:59:60.500Z".into();
    model.upsert_delegation(card);
    assert_eq!(
        order(&model),
        ["before", "dlg:page-review", "after", "last"]
    );
}

#[test]
fn late_page_roster_batches_two_hundred_cards_in_ten_thousand_events() {
    use gitterm_core::chat::transcript_model::{
        events::{Entry, Record},
        model::DelegationSummary,
    };
    use gitterm_core::chat::types::HarnessEvent;
    let records: Vec<_> = (0..10_000)
        .map(|n| Record {
            at_ms: Some(n * 1000),
            entry: Entry::Harness(HarnessEvent::TextDelta(format!("{n} é🦀 "))),
        })
        .collect();
    let mut model = ChatModel::from_records(&records);
    let source_id = model.rows[0].id;
    let text = model.rows[0].body.clone();
    let summaries: Vec<_> = (0..200)
        .rev()
        .map(|n| DelegationSummary {
            id: format!("page-{n}"),
            title: "Review".into(),
            body: String::new(),
            created_at: chrono::DateTime::from_timestamp_millis((n * 50 * 1000) + 500)
                .unwrap()
                .to_rfc3339(),
        })
        .collect();
    model.upsert_delegation_summaries(summaries.clone());
    assert_eq!(model.rows.len(), 401);
    assert_eq!(model.rows[0].id, source_id);
    assert_eq!(
        model
            .rows
            .iter()
            .filter(|row| row.roster_id.is_none())
            .map(|row| row.body.as_str())
            .collect::<String>(),
        text
    );
    assert_eq!(
        model
            .rows
            .iter()
            .filter_map(|row| row.roster_id.clone())
            .collect::<Vec<_>>(),
        (0..200)
            .map(|n| format!("dlg:page-{n}"))
            .collect::<Vec<_>>()
    );
    model.insertions.clear();
    assert!(model.upsert_delegation_summaries(summaries).is_empty());
    assert!(model.insertions.is_empty());
}

#[test]
fn late_page_roster_splits_thinking_and_preserves_stream_and_tool_indexes() {
    use gitterm_core::chat::transcript_model::events::{Entry, Record};
    use gitterm_core::chat::types::{HarnessEvent, ItemKind};
    let start = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let mut model = ChatModel::from_records(&[
        Record {
            at_ms: Some(start),
            entry: Entry::UserPrompt("prompt".into()),
        },
        Record {
            at_ms: Some(start + 60_000),
            entry: Entry::Harness(HarnessEvent::ThinkingDelta("before é".into())),
        },
        Record {
            at_ms: Some(start + 180_000),
            entry: Entry::Harness(HarnessEvent::ThinkingDelta("after 🦀".into())),
        },
    ]);
    let prefix_id = model.rows[1].id;
    model.upsert_delegation(page_card());
    assert_eq!(model.rows[1].id, prefix_id);
    assert_eq!(model.rows[2].roster_id.as_deref(), Some("dlg:page-review"));
    assert!(model.rows[1].body.contains("before é"));
    assert!(model.rows[3].body.contains("after 🦀"));
    model.apply_agent(&AgentEvent::Harness(HarnessEvent::ThinkingDelta(
        " continued".into(),
    )));
    assert!(model.rows[3].body.contains("after 🦀 continued"));
    model.apply_agent(&AgentEvent::Harness(HarnessEvent::ItemStarted {
        id: "tool".into(),
        kind: ItemKind::ToolCall {
            name: "Bash".into(),
            input: json!({}),
        },
    }));
    let mut earlier = page_card();
    earlier.delegation.delegation_id = "earlier".into();
    earlier.delegation.created_at = "2026-12-01T10:00:30Z".into();
    model.upsert_delegation(earlier);
    model.apply_agent(&AgentEvent::Harness(HarnessEvent::ItemCompleted {
        id: "tool".into(),
        output: "correct tool".into(),
        is_error: false,
    }));
    assert_eq!(
        model
            .rows
            .last()
            .unwrap()
            .tool
            .as_ref()
            .unwrap()
            .output
            .as_deref(),
        Some("correct tool")
    );
}

#[test]
fn late_batch_orders_page_cards_once_and_request_anchor_wins() {
    let source = page_transcript();
    let mut model = replay(&source);
    let mut cards: Vec<_> = [
        "2026-12-01T10:02:30Z",
        "2026-12-01T10:01:30Z",
        "2026-12-01T10:02:00Z",
    ]
    .into_iter()
    .enumerate()
    .map(|(n, time)| {
        let mut card = page_card();
        card.delegation.delegation_id = format!("page-{n}");
        card.delegation.created_at = time.into();
        card
    })
    .collect();
    model.upsert_delegations(cards.clone());
    assert_eq!(
        order(&model),
        [
            "prompt",
            "before é",
            "dlg:page-1",
            "dlg:page-2",
            "dlg:page-0",
            "after 🦀",
            "last prompt"
        ]
    );
    let identities: Vec<_> = model.rows.iter().map(|row| row.id).collect();
    assert!(model.upsert_delegations(cards.clone()).is_empty());
    cards[0].delegation.status = gitterm_core::tasks::DelegationStatus::Completed;
    assert_eq!(model.upsert_delegations(cards).len(), 1);
    assert_eq!(
        identities,
        model.rows.iter().map(|row| row.id).collect::<Vec<_>>()
    );

    let source = transcript(&[("review_request", "review")]);
    let mut model = replay(&source);
    let mut card = card("review");
    card.delegation.created_at = "2099-01-01T00:00:00Z".into();
    model.upsert_delegation(card);
    assert_placed(&model, "review");
}

fn card(id: &str) -> DelegationCard {
    let kind = match id {
        "review" => "review",
        "consult" => "consult",
        _ => "implement",
    };
    serde_json::from_value(json!({
        "delegation":{
            "delegation_id":id, "kind":kind,
            "parent":{"session_uid":"parent", "workspace":"fixture", "cwd":"/fixture"},
            "child":{"runner":"task_session", "task_id":id, "preset_name":"Codex"},
            "brief":"fixture", "status":{"state":"running"},
            "created_at":"2026-12-01T10:00:00Z", "updated_at":"2026-12-01T10:00:00Z"
        }
    }))
    .unwrap()
}

fn assert_placed(model: &ChatModel, id: &str) {
    let index = model
        .rows
        .iter()
        .position(|row| {
            row.delegation
                .as_ref()
                .is_some_and(|card| card.delegation.delegation_id == id)
        })
        .unwrap();
    assert!(
        model.rows[index - 1].tool.is_some(),
        "{id} must follow its request result"
    );
    assert_eq!(model.rows[index + 1].body, format!("after {id}"));
    assert_eq!(
        model
            .rows
            .iter()
            .filter(|row| row.roster_id.as_deref() == Some(&format!("dlg:{id}")))
            .count(),
        1
    );
}

#[test]
fn agent_owned_history_restores_request_positions_without_a_task_store() {
    let source = transcript(&[
        ("delegate_task", "worker"),
        ("review_request", "review"),
        ("consult_request", "consult"),
    ]);
    let mut model = replay(&source);
    for id in ["worker", "review", "consult"] {
        model.upsert_delegation(card(id));
        assert_placed(&model, id);
    }
}

#[test]
fn late_roster_populates_request_positions_in_long_history() {
    let ids: Vec<_> = (0..100).map(|n| format!("worker-{n}")).collect();
    let requests: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(n, id)| {
            (
                ["delegate_task", "review_request", "consult_request"][n % 3],
                id.as_str(),
            )
        })
        .collect();
    let mut source = String::new();
    for (index, request) in requests.iter().enumerate() {
        for n in 0..100 {
            source.push_str(
                &json!({"type":"user", "message":{"content":format!("prompt {}", index * 100 + n)}}).to_string(),
            );
            source.push('\n');
        }
        source.push_str(&transcript(std::slice::from_ref(request)));
    }
    let mut model = replay(&source);
    assert!(
        model.rows.iter().all(|row| !row
            .roster_id
            .as_deref()
            .is_some_and(|id| id.starts_with("dlg:"))),
        "unfilled anchors must not render"
    );
    let retained: Vec<_> = model.rows.iter().map(|row| row.id).collect();
    model.apply_agent(&AgentEvent::user_prompt("live output before the roster"));
    let rows_before_roster = model.rows.len();
    // The agent's roster is newest first, independently of transcript order.
    for id in ids.iter().rev() {
        model.upsert_delegation(card(id));
        assert_placed(&model, id);
    }
    assert_eq!(model.rows.len(), rows_before_roster + ids.len());
    assert_eq!(
        retained,
        model
            .rows
            .iter()
            .filter(|row| row.delegation.is_none())
            .take(retained.len())
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        "existing transcript rows retain identity"
    );
}

#[test]
fn request_results_discover_ids_once_and_preserve_creation_time_fallback() {
    let mut source = transcript(&[("delegate_task", "worker"), ("delegate_task", "worker")]);
    source.push_str(
        &json!({"type":"user", "timestamp":"2026-12-01T11:00:00Z", "message":{"content":"later"}})
            .to_string(),
    );
    let entries = parse_claude_transcript_timed(&source);
    let automatic = history_anchor_positions(&entries, &[]);
    assert_eq!(automatic.len(), 1);
    let with_roster = history_anchor_positions(
        &entries,
        &[
            ("worker".into(), "2026-12-01T10:00:00Z".into()),
            ("worker".into(), "2026-12-01T10:00:00Z".into()),
            ("page-review".into(), "2026-12-01T10:30:00Z".into()),
        ],
    );
    assert_eq!(with_roster[0], automatic[0]);
    assert_eq!(with_roster[1], (entries.len() - 1, "page-review".into()));
}

#[test]
fn request_result_id_accepts_mcp_envelopes_and_ignores_unrelated_results() {
    let source = transcript(&[("review_request", "review")]);
    let entries = parse_claude_transcript_timed(&source);
    for output in [
        json!({"delegation_id":"review"}),
        json!({"content":[{"type":"text", "text":"{\"delegation_id\":\"review\"}"}]}),
        json!([{"type":"text", "text":"{\"delegation_id\":\"review\"}"}]),
        json!({"structuredContent":{"delegation_id":"review"}}),
    ] {
        let mut entries = entries.clone();
        for timed in &mut entries {
            if let gitterm_core::harness::transcript::TranscriptEntry::Harness(
                gitterm_core::chat::types::HarnessEvent::ItemCompleted { output: text, .. },
            ) = &mut timed.entry
            {
                *text = output.to_string();
            }
        }
        assert_eq!(history_anchor_positions(&entries, &[]).len(), 1, "{output}");
    }
    for (tool, output, error) in [
        (
            "mcp__other__review_request",
            "{\"delegation_id\":\"wrong-server\"}",
            false,
        ),
        (
            "mcp__gitterm_tasks__delegation_get",
            "{\"delegation_id\":\"existing\"}",
            false,
        ),
        (
            "mcp__gitterm_tasks__review_request",
            "{\"delegation_id\":\"failed\"}",
            true,
        ),
        (
            "mcp__gitterm_tasks__review_request",
            "{\"delegation_id\":\"failed\",\"isError\":true}",
            false,
        ),
        ("mcp__gitterm_tasks__review_request", "{partial", false),
        (
            "mcp__gitterm_tasks__review_request",
            "{\"delegation_id\":\"\"}",
            false,
        ),
        (
            "mcp__gitterm_tasks__review_request",
            "{\"brief\":{\"delegation_id\":\"unrelated\"}}",
            false,
        ),
    ] {
        let mut entries = entries.clone();
        for timed in &mut entries {
            use gitterm_core::chat::types::{HarnessEvent, ItemKind};
            use gitterm_core::harness::transcript::TranscriptEntry;
            match &mut timed.entry {
                TranscriptEntry::Harness(HarnessEvent::ItemStarted {
                    kind: ItemKind::ToolCall { name, .. },
                    ..
                }) => *name = tool.into(),
                TranscriptEntry::Harness(HarnessEvent::ItemCompleted {
                    output: text,
                    is_error,
                    ..
                }) => {
                    *text = output.into();
                    *is_error = error;
                }
                _ => {}
            }
        }
        assert!(
            history_anchor_positions(&entries, &[]).is_empty(),
            "{tool}: {output}"
        );
    }
}

#[test]
fn resume_as_chat_copy_does_not_show_the_original_chats_cards() {
    let source = transcript(&[("delegate_task", "worker")]);
    let mut original = replay(&source);
    original.upsert_delegation(card("worker"));
    original.finish_delegation_roster();
    let mut copy = replay(&source);
    copy.finish_delegation_roster();
    assert_eq!(
        original
            .rows
            .iter()
            .filter(|row| row.delegation.is_some())
            .count(),
        1
    );
    assert!(copy
        .rows
        .iter()
        .all(|row| row.kind != gitterm_core::chat::transcript_model::model::RowKind::Delegation));
    let events = history_timeline(parse_claude_transcript_timed(&source), &[]);
    assert!(!events.iter().any(
        |event| matches!(event, HistoryEvent::Other(value) if value["kind"] == "delegation_anchor")
    ));
}

#[test]
fn missing_delegation_does_not_leave_a_requested_stub_row() {
    let mut model = replay(&transcript(&[
        ("delegate_task", "worker"),
        ("review_request", "missing"),
    ]));
    model.upsert_delegation(card("worker"));
    model.finish_delegation_roster();
    assert_eq!(
        model
            .rows
            .iter()
            .filter(
                |row| row.kind == gitterm_core::chat::transcript_model::model::RowKind::Delegation
            )
            .count(),
        1
    );
    assert_placed(&model, "worker");
}

#[test]
fn replay_source_times_do_not_add_conversation_events() {
    let entries = parse_claude_transcript_timed(&page_transcript());
    let legacy = history_timeline(entries.clone(), &[]);
    let replay = history_replay(entries, &[]);
    assert_eq!(replay.events.len(), legacy.len());
    assert_eq!(replay.source_times.len(), 4);
    assert!(!replay.events.iter().any(
        |event| matches!(event, AgentEvent::Other(value) if value["kind"] == "history_timestamp")
    ));
}

#[test]
fn mixed_late_batch_ends_the_open_stream_when_a_card_lands_at_the_tail() {
    use gitterm_core::chat::transcript_model::events::{Entry, Record};
    use gitterm_core::chat::types::HarnessEvent;
    for thinking in [false, true] {
        let event = |text: &str| {
            if thinking {
                HarnessEvent::ThinkingDelta(text.into())
            } else {
                HarnessEvent::TextDelta(text.into())
            }
        };
        let mut model = ChatModel::from_records(&[
            Record {
                at_ms: Some(0),
                entry: Entry::UserPrompt("prompt".into()),
            },
            Record {
                at_ms: Some(1000),
                entry: Entry::Harness(event("existing output")),
            },
        ]);
        let mut historical = card("historical");
        historical.delegation.created_at = "1970-01-01T00:00:00.500Z".into();
        let mut tail = card("tail");
        tail.delegation.created_at = "1970-01-01T00:00:02Z".into();
        model.upsert_delegations(vec![historical, tail]);
        model.apply_agent(&AgentEvent::Harness(event("new output")));
        assert_eq!(model.rows.len(), 5);
        assert!(model.rows[2].body.contains("existing output"));
        assert!(!model.rows[2].body.contains("new output"));
        assert_eq!(model.rows[3].roster_id.as_deref(), Some("dlg:tail"));
        assert!(model.rows[4].body.contains("new output"));
    }
}
