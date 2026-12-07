//! Real runtime-event/observer path, with synthetic chats and task records only.
use super::*;
use gitterm_core::{chat::runtime::RuntimeEvent, chat::types::HarnessEvent, tasks::*};
use gpui::{TestAppContext, VisualTestContext};
use std::cell::Cell;

thread_local! {
    pub(super) static SYNCS: Cell<usize> = const { Cell::new(0) };
    pub(super) static PROJECTIONS: Cell<usize> = const { Cell::new(0) };
    // Count the host's actual calls to ChatView::set_delegations, including replay.
    pub(super) static CARDS: Cell<usize> = const { Cell::new(0) };
}
fn counts() -> (usize, usize, usize) {
    (SYNCS.get(), PROJECTIONS.get(), CARDS.get())
}

fn event(chat: &Entity<chat::ChatPane>, event: HarnessEvent, cx: &mut VisualTestContext) {
    chat.update(cx, |chat, cx| {
        chat.receive_runtime_event(&chat.runtime_source(), RuntimeEvent::Harness(event), cx)
    });
    h2_tests::draw(cx);
}

fn fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    Entity<Shell>,
    Vec<Entity<chat::ChatPane>>,
    &mut VisualTestContext,
) {
    let (root, shell, cx) = h4_tests::fixture(cx);
    shell.update_in(cx, |shell, window, cx| shell.select_session(1, window, cx));
    h2_tests::draw(cx);
    shell.update_in(cx, |shell, window, cx| {
        let owner = shell.owner.read(cx);
        let saved = chat::SavedChat {
            uid: "placeholder-third".into(),
            cwd: root.path().join("work"),
            provider: owner.preview().unwrap().provider(),
            session_id: Some("placeholder-third".into()),
            records: vec![],
        };
        shell.new_claude_chat(Some(saved), window, cx);
    });
    h2_tests::draw(cx);
    let chats = shell.update(cx, |shell, cx| {
        let chats: Vec<_> = shell.workspaces.iter().flat_map(|w| w.panes.values())
            .filter_map(|pane| match &pane.read(cx).content {
                pane::PaneContent::PreviewChat(chat) => Some(chat.clone()),
                _ => None,
            }).collect();
        assert!(chats.len() >= 3);
        let mut facts = data::RosterFacts::default();
        for n in 0..4 {
            let id = format!("placeholder-task-{n}");
            let mut task = tasks::fixture_task(&id, "Placeholder task", "task/placeholder");
            task.lifecycle = TaskLifecycle::Running;
            facts.tasks.push(task);
            let mut worker: Delegation = serde_json::from_value(serde_json::json!({
                "delegation_id":format!("placeholder-worker-{n}"), "kind":"implement",
                "parent":{"session_uid":"owner-first", "chat_session_id":"first", "workspace":"First", "cwd":"/placeholder"},
                "child":{"runner":"task_session", "task_id":id, "task_session_id":format!("placeholder-child-{n}"), "preset_name":"Codex"},
                "brief":"Placeholder", "status":{"state":"running"},
                "created_at":"2026-01-01T00:00:00Z", "updated_at":"2026-01-01T00:00:00Z"
            })).unwrap();
            // Give another chat its own worker, so unrelated projections are measurable.
            if n == 3 {
                worker.parent.session_uid = "owner-second".into();
                worker.parent.chat_session_id = Some("second".into());
            }
            facts.workers.push(worker);
            facts.tabs.push(serde_json::from_value(serde_json::json!({
                "dir":"/placeholder", "task_id":id, "task_session_id":format!("placeholder-child-{n}")
            })).unwrap());
        }
        shell.roster_facts = Some(std::sync::Arc::new(facts));
        shell.sync_rosters(cx);
        chats
    });
    for chat in &chats {
        event(
            chat,
            HarnessEvent::TurnStarted {
                session_id: None,
                model: None,
            },
            cx,
        );
    }
    (root, shell, chats, cx)
}

#[gpui::test]
fn streamed_chat_chunks_do_not_sync_any_rosters_or_cards(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, _shell, chats, cx) = fixture(cx);
    let before = counts();
    for n in 0..30 {
        event(
            &chats[0],
            HarnessEvent::TextDelta("placeholder word ".into()),
            cx,
        );
        event(
            &chats[0],
            HarnessEvent::ThinkingDelta("placeholder thought".into()),
            cx,
        );
        let id = format!("placeholder-tool-{n}");
        event(
            &chats[0],
            HarnessEvent::ItemStarted {
                id: id.clone(),
                kind: gitterm_core::chat::types::ItemKind::ToolCall {
                    name: "Bash".into(),
                    input: serde_json::json!({}),
                },
            },
            cx,
        );
        event(
            &chats[0],
            HarnessEvent::ItemInputDelta {
                id: id.clone(),
                partial_json: "{}".into(),
            },
            cx,
        );
        event(
            &chats[0],
            HarnessEvent::ItemCompleted {
                id,
                output: "placeholder output chunk".into(),
                is_error: false,
            },
            cx,
        );
    }
    assert_eq!(
        counts(),
        before,
        "streamed chunks must do zero host roster/card work"
    );
}

// Exercise the production sidebar observer, including hidden chats. Saved-facts
// completion and the task-host observer enter the same sync path.
fn refresh(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    let sidebar = shell.read_with(cx, |shell, _| {
        shell.work_sidebars.values().next().unwrap().clone()
    });
    sidebar.update(cx, |_, cx| cx.notify());
    h2_tests::draw(cx);
}

fn owner_chat(chats: &[Entity<chat::ChatPane>], cx: &VisualTestContext) -> Entity<chat::ChatPane> {
    chats
        .iter()
        .find(|chat| chat.read_with(cx, |chat, _| chat.matches_chat("first")))
        .unwrap()
        .clone()
}

#[gpui::test]
fn delegation_and_task_changes_rebuild_only_the_affected_chat(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, chats, cx) = fixture(cx);
    let chat = owner_chat(&chats, cx);
    let before = counts();
    shell.update(cx, |shell, _| {
        let facts = std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap());
        let mut worker = facts.workers[0].clone();
        worker.delegation_id = "placeholder-added".into();
        facts.workers.push(worker);
    });
    refresh(&shell, cx);
    assert_eq!(PROJECTIONS.get(), before.1 + 1);
    assert_eq!(CARDS.get(), before.2 + 1);
    chat.read_with(cx, |chat, _| {
        assert!(
            chat.test_cards()
                .iter()
                .any(|c| c.delegation.delegation_id == "placeholder-added")
        )
    });

    let before = counts();
    shell.update(cx, |shell, _| {
        std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap())
            .workers
            .last_mut()
            .unwrap()
            .status = DelegationStatus::Completed
    });
    refresh(&shell, cx);
    assert_eq!(PROJECTIONS.get(), before.1 + 1);
    assert_eq!(CARDS.get(), before.2 + 1);
    chat.read_with(cx, |chat, _| {
        assert_eq!(
            chat.test_cards()
                .iter()
                .find(|c| c.delegation.delegation_id == "placeholder-added")
                .unwrap()
                .delegation
                .status,
            DelegationStatus::Completed
        )
    });

    let before = counts();
    shell.update(cx, |shell, _| {
        std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap()).tasks[0].title =
            "Changed placeholder task".into()
    });
    refresh(&shell, cx);
    assert_eq!(PROJECTIONS.get(), before.1 + 1);
    assert_eq!(CARDS.get(), before.2 + 1);
    chat.read_with(cx, |chat, _| {
        assert_eq!(
            chat.test_cards()
                .iter()
                .find(|c| c.delegation.delegation_id == "placeholder-worker-0")
                .unwrap()
                .worker
                .as_ref()
                .unwrap()["title"],
            "Changed placeholder task"
        )
    });

    let before = counts();
    shell.update(cx, |shell, _| {
        let facts = std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap());
        facts.tasks.push(tasks::fixture_task(
            "placeholder-unrelated",
            "Unrelated",
            "task/unrelated",
        ));
    });
    refresh(&shell, cx);
    assert_eq!(
        (PROJECTIONS.get(), CARDS.get()),
        (before.1, before.2),
        "unrelated tasks do not rebuild any chat"
    );

    let before = counts();
    shell.update(cx, |shell, _| {
        std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap()).tasks[0].updated_at =
            "2026-01-02T00:00:00Z".into()
    });
    refresh(&shell, cx);
    assert_eq!(
        PROJECTIONS.get(),
        before.1 + 1,
        "changed relevant input is reconsidered"
    );
    assert_eq!(
        CARDS.get(),
        before.2,
        "equal projections never reach the view"
    );
    let before = counts();
    refresh(&shell, cx);
    assert_eq!(
        (PROJECTIONS.get(), CARDS.get()),
        (before.1, before.2),
        "repeated notifications reuse snapshots"
    );
}

#[gpui::test]
fn worker_tab_and_chat_running_edges_refresh_roster_and_cards(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, chats, cx) = fixture(cx);
    let chat = owner_chat(&chats, cx);
    let tab = shell.update(cx, |shell, _| {
        std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap())
            .tabs
            .remove(0)
    });
    let before = counts();
    event(
        &chat,
        HarnessEvent::TurnCompleted {
            status: gitterm_core::chat::types::TurnStatus::Completed,
            usage: serde_json::Value::Null,
            rate_limit: None,
            cost_usd: None,
        },
        cx,
    );
    assert!(
        SYNCS.get() > before.0,
        "a turn-end edge must invalidate worker state"
    );
    assert_eq!(PROJECTIONS.get(), before.1 + 1);
    assert_eq!(CARDS.get(), before.2 + 1);
    chat.read_with(cx, |chat, _| {
        assert_eq!(
            chat.test_cards()
                .iter()
                .find(|c| c.delegation.delegation_id == "placeholder-worker-0")
                .unwrap()
                .worker
                .as_ref()
                .unwrap()["session_state"],
            "exited"
        )
    });
    shell.update(cx, |shell, _| {
        std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap())
            .tabs
            .push(tab)
    });
    let before = counts();
    event(
        &chat,
        HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        },
        cx,
    );
    assert!(SYNCS.get() > before.0);
    assert_eq!(PROJECTIONS.get(), before.1 + 1);
    assert_eq!(CARDS.get(), before.2 + 1);
    chat.read_with(cx, |chat, _| {
        assert_eq!(
            chat.test_cards()
                .iter()
                .find(|c| c.delegation.delegation_id == "placeholder-worker-0")
                .unwrap()
                .worker
                .as_ref()
                .unwrap()["session_state"],
            "running"
        )
    });
}

#[gpui::test]
fn subagent_start_and_finish_stay_local_to_the_chat(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, _shell, chats, cx) = fixture(cx);
    let before = counts();
    // The third chat is visible. A real runtime event reaches the local model.
    let chat = chats
        .iter()
        .find(|chat| chat.read_with(cx, |chat, _| chat.matches_chat("placeholder-third")))
        .unwrap();
    event(
        chat,
        HarnessEvent::ItemStarted {
            id: "placeholder-subagent".into(),
            kind: gitterm_core::chat::types::ItemKind::ToolCall {
                name: "Agent".into(),
                input: serde_json::json!({"subagent_type":"Placeholder reviewer"}),
            },
        },
        cx,
    );
    assert!(cx.debug_bounds("roster-sub:placeholder-subagent").is_some());
    assert!(
        cx.debug_bounds("roster-dismiss-sub:placeholder-subagent")
            .is_none()
    );
    event(
        chat,
        HarnessEvent::ItemCompleted {
            id: "placeholder-subagent".into(),
            output: "Placeholder result".into(),
            is_error: false,
        },
        cx,
    );
    assert!(cx.debug_bounds("roster-sub:placeholder-subagent").is_some());
    assert!(
        cx.debug_bounds("roster-dismiss-sub:placeholder-subagent")
            .is_some(),
        "finished subagent exposes Iced's dismiss control"
    );
    assert_eq!(
        counts(),
        before,
        "subagents never reproject other chats or host delegations"
    );
}

#[gpui::test]
fn provider_identity_change_reassigns_the_worker_without_a_running_edge(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, chats, cx) = fixture(cx);
    shell.update(cx, |shell, _| {
        let parent =
            &mut std::sync::Arc::make_mut(shell.roster_facts.as_mut().unwrap()).workers[0].parent;
        parent.session_uid = "placeholder-unmounted-parent".into();
        parent.chat_session_id = Some("placeholder-new-id".into());
    });
    refresh(&shell, cx);
    let chat = chats
        .iter()
        .find(|chat| chat.read_with(cx, |chat, _| chat.matches_chat("placeholder-third")))
        .unwrap();
    let before = counts();
    event(
        chat,
        HarnessEvent::TurnStarted {
            session_id: Some("placeholder-new-id".into()),
            model: None,
        },
        cx,
    );
    assert_eq!(PROJECTIONS.get(), before.1 + 1);
    assert_eq!(CARDS.get(), before.2 + 1);
    chat.read_with(cx, |chat, _| {
        assert!(
            chat.test_cards()
                .iter()
                .any(|c| c.delegation.delegation_id == "placeholder-worker-0")
        )
    });
}
