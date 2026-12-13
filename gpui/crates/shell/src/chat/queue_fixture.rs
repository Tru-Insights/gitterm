//! Synthetic inputs only; keep the real Live controller and intent callback.
use super::*;

pub(crate) fn state(pane: &ChatPane) -> &gitterm_core::chat::state::State {
    assert!(pane.controller.live);
    pane.controller.adapter.state()
}

pub(crate) fn start(
    pane: &mut ChatPane,
    preview: Arc<gitterm_core::preview::Preview>,
    program: &std::path::Path,
    records: Vec<Record>,
    window: &mut Window,
    cx: &mut Context<ChatPane>,
) {
    assert!(pane.controller.live);
    assert!(pane.controller.runtime.is_none());
    // The injected runtime stands in for a chat whose tab the agent already accepted.
    pane.durable_open_saved = true;
    // Replay the same 3,000-turn records as H4 without issuing 18,000 live
    // persistence notifications before mounting the busy turn under test.
    for record in records {
        let event = match record.entry {
            Entry::UserPrompt(text) => AgentEvent::user_prompt(&text),
            Entry::Harness(event) => AgentEvent::Harness(event),
            _ => panic!("unsupported queue fixture entry"),
        };
        pane.controller.adapter.receive(
            &pane.controller.source,
            &pane.controller.target,
            event,
            None,
            |_, _| {},
        );
    }
    pane.pending.push(Update {
        presentation: Some(gitterm_gpui_chat::adapter::Presentation::Replay),
        ..Update::default()
    });
    pane.start_fake_runtime(preview, program, window, cx)
        .unwrap();
}
