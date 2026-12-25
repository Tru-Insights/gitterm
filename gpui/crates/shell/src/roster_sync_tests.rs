//! Real runtime-event/observer path, with synthetic chats and task records only.
use super::*;
use gitterm_core::{chat::runtime::RuntimeEvent, chat::types::HarnessEvent, tasks::*};
use gpui::{TestAppContext, VisualTestContext};
use std::cell::Cell;

thread_local! {
    pub(super) static INPUT_CLONES: Cell<usize> = const { Cell::new(0) };
    pub(super) static PR_PARSES: Cell<usize> = const { Cell::new(0) };
    pub(super) static PR_REFRESHES: Cell<usize> = const { Cell::new(0) };
    pub(super) static FACTS_APPLIED_WHILE_DIRTY: Cell<usize> = const { Cell::new(0) };
    pub(super) static FACTS_READS: Cell<usize> = const { Cell::new(0) };
    pub(super) static SYNCS: Cell<usize> = const { Cell::new(0) };
    pub(super) static WORKERS_VISITED: Cell<usize> = const { Cell::new(0) };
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

const WORKSPACES: usize = 10;
// Each Shell workspace also has its Git status and Files panes.
const TABS_PER_WORKSPACE: usize = 5;
const PANES: usize = 70;
const CHATS: usize = 33;
pub(super) const WORKERS: usize = 2_644;
const TASKS: usize = 868;

pub(super) fn live_scale_fixture(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    Entity<Shell>,
    Entity<chat::ChatPane>,
    &mut VisualTestContext,
) {
    let (root, shell, cx) = h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"] =
            serde_json::json!((0..WORKSPACES)
            .map(|workspace| {
                let dir = format!("/fixture/workspace-{workspace}");
                let tabs = (0..TABS_PER_WORKSPACE)
                    .map(|pane| {
                        let n = workspace * TABS_PER_WORKSPACE + pane;
                        if n < CHATS {
                            serde_json::json!({
                                "dir": dir, "tab_kind": "agent",
                                "session_uid": format!("placeholder-tab-{n}"),
                                "chat_session_id": format!("placeholder-chat-{n}"),
                                "agent_config": {"backend":"claude", "model":"default"}
                            })
                        } else {
                            serde_json::json!({"dir": dir})
                        }
                    })
                    .collect::<Vec<_>>();
                serde_json::json!({
                    "name": format!("Placeholder {workspace}"), "abbrev": "W", "color": "blue",
                    "dir": dir, "active_tab": 0, "tabs": tabs
                })
            })
            .collect::<Vec<_>>());
    });
    let chat = shell.update_in(cx, |shell, window, cx| {
        let owner = shell.owner.read(cx);
        let mut facts = data::RosterFacts {
            tabs: owner
                .iced_catalog()
                .unwrap()
                .open()
                .flat_map(|(_, workspace)| workspace.tabs.iter().cloned())
                .collect(),
            ..Default::default()
        };
        for n in 0..TASKS {
            let task_id = format!("placeholder-task-{n}");
            facts.tasks.push(tasks::fixture_task(
                &task_id,
                "Placeholder task",
                "task/placeholder",
            ));
            facts.tabs.push(
                serde_json::from_value(serde_json::json!({
                    "dir": "/fixture/workers", "task_id": task_id,
                    "task_session_id": format!("placeholder-worker-session-{n}")
                }))
                .unwrap(),
            );
        }
        for n in 0..WORKERS {
            let task = n % TASKS;
            let parent = n % (CHATS * 4);
            let mut worker = Delegation::new_requested(
                NewDelegation {
                    kind: DelegationKind::Implement,
                    parent: DelegationParent {
                        session_uid: format!("placeholder-tab-{parent}"),
                        chat_session_id: Some(format!("placeholder-chat-{parent}")),
                        workspace: "Placeholder".into(),
                        cwd: "/fixture".into(),
                    },
                    child: DelegationChild::TaskSession {
                        task_id: format!("placeholder-task-{task}"),
                        task_session_id: Some(format!("placeholder-worker-session-{task}")),
                        conversation: None,
                        preset_name: Some("Codex".into()),
                        model: None,
                        role: None,
                    },
                    brief: "Placeholder worker".into(),
                    target: None,
                    previous: None,
                    options: Default::default(),
                },
                "2026-01-01T00:00:00Z",
            );
            worker.delegation_id = format!("placeholder-worker-{n}");
            worker.status = DelegationStatus::Running;
            facts.workers.push(worker);
        }
        let shutdown = owner.chat_shutdown.clone();
        let provider = owner.preview().unwrap().provider();
        let mut chats = Vec::new();
        for state in &shell.workspaces {
            for session in &state.sessions {
                if chats.len() == CHATS {
                    break;
                }
                let n = chats.len();
                let workspace = state.workspace.id;
                let chat = cx.new(|cx| {
                    let mut chat = chat::ChatPane::history(
                        shutdown.clone(),
                        chat::SavedChat {
                            uid: format!("placeholder-tab-{n}"),
                            cwd: root.path().into(),
                            provider: provider.clone(),
                            session_id: Some(format!("placeholder-chat-{n}")),
                            records: vec![],
                        },
                        window,
                        cx,
                    );
                    chat.bind_tab_context(workspace, session.id, cx);
                    chat
                });
                state.panes[&session_pane_id(session.id)].update(cx, |pane, _| {
                    pane.content = pane::PaneContent::PreviewChat(chat.clone());
                });
                chats.push(chat);
            }
        }
        assert_eq!(shell.workspaces.len(), WORKSPACES);
        assert_eq!(
            shell
                .workspaces
                .iter()
                .map(|state| state.panes.len())
                .sum::<usize>(),
            PANES
        );
        assert_eq!(chats.len(), CHATS);
        // The owner tracks the sending chat for each sidebar's running count.
        let chat = chats.remove(0);
        shell.owner.update(cx, |owner, cx| {
            owner
                .chats
                .insert(chat.read(cx).target().session_uid, chat.clone());
        });
        shell.roster_facts = Some(std::sync::Arc::new(facts));
        shell.ensure_rosters(window, cx);
        assert_eq!(shell.work_sidebars.len(), WORKSPACES);
        chat
    });
    (root, shell, chat, cx)
}

#[gpui::test]
#[ignore = "wall clock measurement for release builds"]
fn roster_sync_release_timing(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, _, cx) = live_scale_fixture(cx);
    const SYNCS_TO_TIME: usize = 20;
    shell.update(cx, |shell, cx| {
        shell.sync_rosters(cx);
        let before = counts();
        let start = Instant::now();
        for _ in 0..SYNCS_TO_TIME {
            shell.sync_rosters(cx);
        }
        let ms = start.elapsed().as_secs_f64() * 1_000. / SYNCS_TO_TIME as f64;
        eprintln!("TRU-303 release: {ms:.3} ms per sync ({SYNCS_TO_TIME} syncs)");
        assert_eq!(counts(), (before.0 + SYNCS_TO_TIME, before.1, before.2));
    });
}

#[gpui::test]
fn roster_sync_turn_and_sidebar_work(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, chat, cx) = live_scale_fixture(cx);
    let measure = |label, before: (usize, usize, usize, usize)| {
        let after = (
            SYNCS.get(),
            WORKERS_VISITED.get(),
            PROJECTIONS.get(),
            CARDS.get(),
        );
        let work = (
            after.0 - before.0,
            after.1 - before.1,
            after.2 - before.2,
            after.3 - before.3,
        );
        eprintln!("TRU-303 {label} (syncs, workers visited, projections, cards): {work:?}");
        work
    };
    let before = || {
        (
            SYNCS.get(),
            WORKERS_VISITED.get(),
            PROJECTIONS.get(),
            CARDS.get(),
        )
    };
    let edge = |chat: &Entity<chat::ChatPane>, event, cx: &mut VisualTestContext| {
        chat.update(cx, |chat, cx| {
            chat.receive_runtime_event(&chat.runtime_source(), RuntimeEvent::Harness(event), cx)
        });
    };
    let start = before();
    edge(
        &chat,
        HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        },
        cx,
    );
    let send = measure("turn start", start);
    let start = before();
    edge(
        &chat,
        HarnessEvent::TurnCompleted {
            status: gitterm_core::chat::types::TurnStatus::Completed,
            usage: serde_json::Value::Null,
            rate_limit: None,
            cost_usd: None,
        },
        cx,
    );
    let finish = measure("turn end", start);
    let start = before();
    let sidebar = shell.read_with(cx, |shell, _| {
        shell.work_sidebars.values().next().unwrap().clone()
    });
    sidebar.update(cx, |_, cx| cx.notify());
    let sidebar = measure("sidebar notify", start);
    assert_eq!(send, (1, WORKERS, 0, 0));
    assert_eq!(finish, (1, WORKERS, 0, 0));
    assert_eq!((sidebar.0, sidebar.1), (0, 0));
    assert_eq!(sidebar.2, 0);
    assert_eq!(sidebar.3, 0);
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

// Inject facts as the saved-facts completion does, then run its roster update.
fn refresh(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.update(cx, |shell, cx| shell.sync_rosters(cx));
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
    let summary = cx
        .debug_bounds("chat-roster-toggle")
        .expect("agent summary");
    cx.simulate_click(summary.center(), gpui::Modifiers::none());
    h2_tests::draw(cx);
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

#[gpui::test]
fn roster_assignment_matches_per_view_oracle(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, chats, cx) = fixture(cx);
    shell.update(cx, |shell, cx| {
        shell.roster_inputs_seen.clear();
        let original = shell.roster_facts.take().unwrap();
        let assert_equivalent = |shell: &Shell, cx: &App| {
            let inputs = shell.changed_roster_inputs(cx);
            assert_eq!(inputs.len(), chats.len());
            for (view, inputs) in inputs {
                assert_eq!(inputs.unwrap(), shell.roster_inputs_for_view(&view, cx));
            }
        };
        assert_equivalent(shell, cx);

        // Duplicate runtime owners, including the empty UID, while saved chat
        // identities and catalog tab UIDs remain available for fallback.
        for view in &chats[..2] {
            view.update(cx, |view, _| {
                view.probe_restore_uid(String::new());
                view.probe_saved_session_id(String::new());
                assert_eq!(view.roster_identity().2, Some(""));
            });
        }
        let mut facts = (*original).clone();
        let ids = [
            "",
            "owner-first",
            "owner-second",
            "first",
            "second",
            "placeholder-third",
            "placeholder-unmounted",
        ];
        let original = &original;
        facts.workers =
            ids.into_iter()
                .flat_map(|parent| {
                    [None].into_iter().chain(ids.map(Some)).enumerate().map(
                        move |(n, conversation)| {
                            let mut worker = original.workers[n % original.workers.len()].clone();
                            worker.delegation_id = format!("placeholder-{parent}-{n}");
                            worker.parent.session_uid = parent.into();
                            worker.parent.chat_session_id = conversation.map(str::to_owned);
                            worker
                        },
                    )
                })
                .collect();
        for uid in ["", "owner-first", "placeholder-unmounted"] {
            facts.tabs.push(
                serde_json::from_value(serde_json::json!({
                    "dir": "/placeholder", "tab_kind": "agent", "session_uid": uid
                }))
                .unwrap(),
            );
        }
        shell.roster_facts = Some(std::sync::Arc::new(facts));
        assert_equivalent(shell, cx);

        // Make a workspace remote without changing the mounted pane order.
        let rows = shell
            .owner
            .read(cx)
            .iced_catalog()
            .unwrap()
            .workspaces()
            .to_vec();
        let mut rows = rows;
        rows[0].location = Some(
            gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                remote_id: "placeholder".into(),
                workspace_id: "placeholder".into(),
                root: "/placeholder".into(),
            },
        );
        shell
            .owner
            .update(cx, |owner, _| owner.set_iced_workspaces_for_test(rows, 0));
        assert_equivalent(shell, cx);
    });
}

#[gpui::test]
fn saved_facts_coalesce_requests_and_publish_during_a_steady_stream(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    let path = root.path().join("iced/tasks.json");
    for n in 0..3 {
        let applied = FACTS_APPLIED_WHILE_DIRTY.get();
        let title = format!("Placeholder revision {n}");
        let task = tasks::fixture_task("placeholder", &title, "task/placeholder");
        std::fs::write(
            &path,
            serde_json::to_vec(&TaskStoreDocument {
                tasks: vec![task],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let before = FACTS_READS.get();
        let syncs = SYNCS.get();
        shell.update(cx, |shell, cx| {
            let generation = shell.saved_facts_generation;
            for _ in 0..12 {
                shell.refresh_saved_facts(cx);
            }
            assert!(shell.saved_facts_running && shell.saved_facts_dirty);
            assert_eq!(shell.saved_facts_generation, generation + 1);
            assert_eq!(FACTS_READS.get(), before + 1);
        });
        cx.run_until_parked();
        assert_eq!(FACTS_READS.get(), before + 2);
        assert_eq!(FACTS_APPLIED_WHILE_DIRTY.get(), applied + 1);
        assert_eq!(
            SYNCS.get(),
            syncs + 1,
            "the unchanged trailing result does no roster work"
        );
        shell.read_with(cx, |shell, _| {
            assert!(!shell.saved_facts_running && !shell.saved_facts_dirty);
            assert_eq!(shell.roster_facts.as_ref().unwrap().tasks[0].title, title);
        });
    }
}

#[gpui::test]
fn catalog_change_during_a_facts_read_invalidates_the_sidebars_once(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = h2_tests::fixture_catalog(cx, false);
    let generations = |shell: &Shell, cx: &App| {
        shell
            .work_sidebars
            .values()
            .map(|sidebar| sidebar.read(cx).test_catalog_generation())
            .collect::<Vec<_>>()
    };
    let before = FACTS_READS.get();
    shell.update(cx, |shell, cx| {
        assert!(!shell.work_sidebars.is_empty());
        shell.refresh_saved_facts(cx);
        assert!(shell.saved_facts_running && !shell.saved_facts_dirty);
        let sidebars = generations(shell, cx);
        shell.owner.update(cx, |owner, _| {
            let mut workspaces = owner.iced_catalog().unwrap().workspaces().to_vec();
            workspaces[0].chats.push("placeholder-chat".into());
            owner.set_iced_workspaces_for_test(workspaces, 0);
        });
        for _ in 0..5 {
            shell.refresh_saved_facts_if_catalog_changed(cx);
        }
        assert_eq!(
            generations(shell, cx),
            sidebars.iter().map(|n| n + 1).collect::<Vec<_>>(),
            "one catalog change restarts each sidebar's load once"
        );
        assert!(shell.saved_facts_dirty);
    });
    cx.run_until_parked();
    assert_eq!(FACTS_READS.get(), before + 2, "exactly one trailing read");
    shell.read_with(cx, |shell, cx| {
        assert!(!shell.saved_facts_running && !shell.saved_facts_dirty);
        assert_eq!(
            shell.saved_facts_catalog_key,
            shell
                .owner
                .read(cx)
                .iced_catalog()
                .map(Shell::saved_facts_catalog_key)
        );
    });
}

#[gpui::test]
fn preview_workspace_mounted_after_facts_restores_the_saved_tab_roster(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][1]["tabs"][1]["session_uid"] = serde_json::json!("placeholder-parent");
    });
    let worker: Delegation = serde_json::from_value(serde_json::json!({
        "delegation_id": "placeholder-worker", "kind": "implement",
        "parent": {"session_uid": "placeholder-parent", "chat_session_id": "saved-chat",
                   "workspace": "Named work", "cwd": "/fixture/work"},
        "child": {"runner": "task_session", "task_id": "placeholder-task"},
        "brief": "Placeholder", "status": {"state": "completed"},
        "result": {"handoff": {"summary": "Placeholder result", "updated_at": "2026-01-01T00:00:00Z"}},
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
    }))
    .unwrap();
    std::fs::write(
        root.path().join("iced/tasks.json"),
        serde_json::to_vec(&TaskStoreDocument {
            delegations: vec![worker],
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    shell.update(cx, |shell, cx| shell.refresh_saved_facts(cx));
    h2_tests::draw(cx);
    shell.read_with(cx, |shell, _| {
        assert_eq!(shell.roster_facts.as_ref().unwrap().workers.len(), 1);
        assert!(
            shell
                .roster_inputs_seen
                .values()
                .all(|inputs| inputs.workers.is_empty())
        );
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(shell.workspaces[1].workspace.id, window, cx)
    });
    h2_tests::draw(cx);
    shell.read_with(cx, |shell, cx| {
        let state = shell.active(cx);
        let pane = &state.panes[&session_pane_id(state.active_session.unwrap())];
        let pane::PaneContent::PreviewChat(view) = &pane.read(cx).content else {
            panic!("saved chat did not mount");
        };
        assert_eq!(
            view.read(cx).test_cards()[0].delegation.delegation_id,
            "placeholder-worker"
        );
        assert_eq!(
            shell.roster_projections_seen[&view.entity_id()].rows[0].id,
            "dlg:placeholder-worker"
        );
    });
}
