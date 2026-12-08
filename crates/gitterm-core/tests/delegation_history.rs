use gitterm_core::chat::{
    history::{
        history_anchor_positions, history_timeline, parse_claude_transcript_timed, HistoryEvent,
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
    let events: Vec<_> = history_timeline(parse_claude_transcript_timed(source), &[])
        .into_iter()
        .map(|event| match event {
            HistoryEvent::Harness(event) => AgentEvent::Harness(event),
            HistoryEvent::Other(value) => AgentEvent::Other(value),
        })
        .collect();
    ChatModel::from_conversation(&events)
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
    let anchors: Vec<_> = model
        .rows
        .iter()
        .filter(|row| {
            row.roster_id
                .as_deref()
                .is_some_and(|id| id.starts_with("dlg:"))
        })
        .map(|row| (row.id, row.roster_id.clone()))
        .collect();
    model.apply_agent(&AgentEvent::user_prompt("live output before the roster"));
    let rows_before_roster = model.rows.len();
    // The agent's roster is newest first, independently of transcript order.
    for id in ids.iter().rev() {
        model.upsert_delegation(card(id));
        assert_placed(&model, id);
    }
    assert_eq!(
        model.rows.len(),
        rows_before_roster,
        "late cards fill existing anchors"
    );
    assert_eq!(anchors.len(), 100);
    assert_eq!(
        anchors,
        model
            .rows
            .iter()
            .filter(|row| row.delegation.is_some())
            .map(|row| (row.id, row.roster_id.clone()))
            .collect::<Vec<_>>(),
        "hydration preserves row identity"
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
