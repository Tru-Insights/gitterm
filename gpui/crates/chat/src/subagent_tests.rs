//! Iced's subagent block (`ensureSubagent`/`subagentEvent`) in the model.
use crate::events::*;
use serde_json::Value;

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
