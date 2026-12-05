use super::*;
use serde_json::{Value, json};
pub(crate) fn card(kind: &str, state: &str) -> DelegationCard {
    serde_json::from_value(json!({
        "delegation": {
            "delegation_id":"review-1","kind":kind,
            "parent":{"session_uid":"parent","workspace":"sample","cwd":"/private/tmp/sample"},
            "child": if kind=="implement" {json!({"runner":"task_session","task_id":"task","task_session_id":"worker-session","preset_name":"Codex","model":"test-model"})}else{json!({"runner":"codex_review","model":"test-model"})},
            "brief":"Inspect the change","status":{"state":state},
            "created_at":"2026-11-20T00:00:00Z","updated_at":"2026-11-20T00:01:00Z",
            "target":{"mode":{"type":"base","reference":"v6"},"focus":"edge cases"}
        },
        "worker":if kind=="implement" {json!({"preset":"Codex","model":"test-model","role":"scoped","title":"Implement change","issue_key":"TRU-274","branch":"task/change","worktree_path":"/private/tmp/sample","session_state":"running","tab_open":true,"progress":"Checking tests"})} else {Value::Null}
    })).unwrap()
}
pub(crate) fn with_findings() -> DelegationCard {
    let mut card = card("review", "completed");
    card.delegation.result=Some(serde_json::from_value(json!({
        "reviewed":{"head":"123456789abc","dirty":true,"target_description":"vs v6"},
        "findings":{"verdict":"needs_changes","structured":true,"summary":"One issue","reviewer":{"harness":"Codex"},
            "findings":[{"id":"F1","severity":"P1","title":"Handle empty input","body":"Return early.","file":"src/lib.rs","line_start":12,"line_end":14}]}
    })).unwrap());
    card
}
