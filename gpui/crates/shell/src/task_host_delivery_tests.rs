use super::*;
use gitterm_core::tasks::{DelegationResult, DelegationStatus, TaskHandoff};

fn finished(mut delegation: Delegation, uid: &str) -> Delegation {
    delegation.parent.session_uid = uid.to_string();
    delegation.parent.chat_session_id = None;
    delegation.status = DelegationStatus::Completed;
    delegation.result = Some(DelegationResult {
        handoff: Some(handoff(&format!("Result of {}", delegation.delegation_id))),
        findings: None,
        reviewed: None,
    });
    delegation
}

fn handoff(summary: &str) -> TaskHandoff {
    TaskHandoff {
        summary: summary.to_string(),
        decisions: vec![],
        next_steps: vec![],
        blockers: vec![],
        updated_by_session_id: None,
        updated_at: "2026-11-20T12:02:00Z".into(),
    }
}

#[test]
fn checkout_head_is_reread_when_a_card_appears_or_changes_state() {
    let card = |id: &str, done: bool| {
        let delegation = worker_delegation(id, "worker", &format!("child-{id}"));
        gitterm_gpui_chat::delegation::DelegationCard {
            delegation: if done {
                finished(delegation, "parent-chat")
            } else {
                delegation
            },
            activity: Some("busy".into()),
            held: false,
            worker: None,
            checkout_head: None,
        }
    };
    let running = crate::chat::card_states(&[card("d1", false)]);
    assert_ne!(running, crate::chat::card_states(&[]));
    assert_ne!(running, crate::chat::card_states(&[card("d1", true)]));
    let mut quiet = card("d1", false);
    quiet.activity = Some("still busy".into());
    assert_eq!(running, crate::chat::card_states(&[quiet]));
}
