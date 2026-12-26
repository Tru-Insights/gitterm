//! H4 host wiring on the headless test platform; only isolated transcript fixtures.
use super::*;
use find_sidebar::{FindOutcome, ResumeMode};
use gitterm_core::chats::ChatRef;
use gpui::{TestAppContext, VisualTestContext};
use std::sync::Arc;

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

pub(crate) fn synthetic_transcript() -> Vec<gitterm_gpui_chat::events::Record> {
    use gitterm_gpui_chat::events::{Entry, HarnessEvent, ItemKind, Record, TurnStatus};
    let mut records = Vec::new();
    for turn in 0..3_000 {
        let entries = [
            Entry::UserPrompt(format!("Placeholder prompt {turn}")),
            Entry::Harness(HarnessEvent::TurnStarted {
                session_id: None,
                model: None,
            }),
            Entry::Harness(HarnessEvent::ItemStarted {
                id: format!("tool-{turn}"),
                kind: ItemKind::ToolCall {
                    name: "Bash".into(),
                    input: serde_json::json!({"command":"placeholder"}),
                },
            }),
            Entry::Harness(HarnessEvent::ItemCompleted {
                id: format!("tool-{turn}"),
                output: "synthetic output".into(),
                is_error: false,
            }),
            Entry::Harness(HarnessEvent::TextDelta(
                "## Synthetic answer\n\n**Long markdown** with `code`. ".repeat(24),
            )),
            Entry::Harness(HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                usage: serde_json::Value::Null,
                rate_limit: None,
                cost_usd: None,
            }),
        ];
        records.extend(
            entries
                .into_iter()
                .map(|entry| Record { at_ms: None, entry }),
        );
    }
    records
}

fn synthetic_roster() -> data::RosterFacts {
    use gitterm_core::tasks::*;
    let mut facts = data::RosterFacts::default();
    for n in 0..876 {
        let id = format!("placeholder-task-{n}");
        let mut task = crate::tasks::fixture_task(&id, "Placeholder task", "task/placeholder");
        task.lifecycle = TaskLifecycle::Running;
        facts.tasks.push(task);
        facts.workers.push(Delegation::new_requested(
            NewDelegation {
                kind: DelegationKind::Implement,
                parent: DelegationParent {
                    session_uid: "owner-first".into(),
                    chat_session_id: Some("first".into()),
                    workspace: "First".into(),
                    cwd: "/fixture".into(),
                },
                child: DelegationChild::TaskSession {
                    task_id: id.clone(),
                    task_session_id: Some(format!("child-{n}")),
                    conversation: None,
                    preset_name: Some("Codex".into()),
                    model: Some("placeholder".into()),
                    role: None,
                },
                brief: "Placeholder worker".into(),
                target: None,
                previous: None,
                options: Default::default(),
            },
            "2026-01-01T00:00:00Z",
        ));
        facts.workers.last_mut().unwrap().status = DelegationStatus::Running;
        facts.tabs.push(serde_json::from_value(serde_json::json!({"dir":"/fixture", "task_id":id, "task_session_id":format!("child-{n}")})).unwrap());
    }
    facts
}

#[gpui::test]
fn unchanged_shell_frames_reuse_find_facts(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = fixture_records(cx, synthetic_transcript());
    shell.update(cx, |shell, cx| {
        shell.roster_facts = Some(std::sync::Arc::new(synthetic_roster()));
        cx.notify();
    });
    click(cx, "Find");
    for _ in 0..3 {
        draw(cx);
    }
    let before = find_sidebar::FIND_FACTS.get();
    assert!(before > 0);
    for _ in 0..20 {
        shell.update_in(cx, |shell, window, cx| {
            cx.notify();
            std::hint::black_box(shell.render(window, cx).into_any_element());
        });
        draw(cx);
    }
    assert_eq!(
        find_sidebar::FIND_FACTS.get(),
        before,
        "no-op notify must not rebuild Find facts or tab snapshots"
    );
    click(cx, "Work");
    let closed = find_sidebar::FIND_FACTS.get();
    shell.update_in(cx, |shell, window, cx| {
        std::hint::black_box(shell.render(window, cx).into_any_element());
    });
    assert_eq!(
        find_sidebar::FIND_FACTS.get(),
        closed,
        "closed Find must not scan transcripts"
    );
}

#[gpui::test]
fn dead_workers_use_reconciled_tasks_and_do_not_repeat_activity_ticks(cx: &mut TestAppContext) {
    use gitterm_core::{
        preview::{Preview, ProtectedRoots},
        tasks::*,
    };
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let stale = synthetic_roster();
    let mut tasks = stale.tasks.clone();
    for task in &mut tasks {
        task.lifecycle = TaskLifecycle::Interrupted;
    }
    let source = root.path().join("host-source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("tasks.json"),
        serde_json::to_vec(&TaskStoreDocument {
            tasks,
            delegations: stale.workers.clone(),
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let roots = Arc::new(
        Preview::validate(
            &root.path().join("host-preview"),
            ProtectedRoots::new(&root.path().join("fixture-home"), [source.clone()]).unwrap(),
        )
        .unwrap(),
    );
    let (sender, receiver) = gitterm_core::task_commands::runtime::command_channel();
    let host = cx
        .update(|_, cx| {
            task_host::TaskHostOwner::start(
                task_host::HostConfig {
                    roots,
                    iced_config: source,
                    ingress: task_host::Ingress::Channel(sender, receiver),
                },
                cx,
            )
        })
        .unwrap();
    cx.update(|_, cx| cx.set_global(task_host::GpuiTaskHost(host.clone())));
    let chat = shell.update_in(cx, |shell, window, cx| {
        shell.roster_facts = Some(std::sync::Arc::new(stale));
        let workspace = shell.active(cx);
        let chat = workspace
            .panes
            .values()
            .find_map(|pane| match &pane.read(cx).content {
                pane::PaneContent::PreviewChat(chat) => Some(chat.clone()),
                _ => None,
            })
            .unwrap();
        let inputs = shell.roster_inputs_for_view(&chat, cx);
        let projection = shell.roster_for_view(&inputs);
        assert_eq!(
            projection.rows.len(),
            10,
            "Iced retains the ten newest finished workers"
        );
        assert!(
            projection
                .rows
                .iter()
                .all(|row| !row.state.is_live() && row.ended_at_ms.is_some())
        );
        // Isolate the roster clock from the host's unrelated one-shot history
        // and sidebar loads. It runs even when this view has not been painted.
        cx.new(|cx| {
            let mut view = gitterm_gpui_chat::ChatView::new(vec![], window, cx);
            view.set_roster(projection.rows, cx);
            view
        })
    });
    for _ in 0..3 {
        draw(cx);
    }
    // Finish the one-shot card/text animations before counting clock ticks.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    draw(cx);
    let notifications = Rc::new(std::cell::Cell::new(0));
    let count = notifications.clone();
    let _subscription =
        cx.update(|_, cx| cx.observe(&chat, move |_, _| count.set(count.get() + 1)));
    for _ in 0..6 {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(500));
        draw(cx);
    }
    assert_eq!(
        notifications.get(),
        0,
        "only dead workers: no repeating activity notification"
    );
    host.update(cx, |host, cx| host.quit(cx));
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    draw(cx);
}
pub(super) fn fixture(
    cx: &mut TestAppContext,
) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
    fixture_records(cx, vec![])
}

pub(crate) fn fixture_records(
    cx: &mut TestAppContext,
    records: Vec<gitterm_gpui_chat::events::Record>,
) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let source = root.path().join("iced");
    std::fs::create_dir(&source).unwrap();
    let work = root.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("file.txt"), "covered file").unwrap();
    std::fs::write(source.join("workspaces.json"), serde_json::json!({
        "active_workspace": 0,
        "workspaces": [
            {"name": "First", "abbrev": "F", "color": "blue", "dir": &work, "tabs": [
                {"dir": &work, "session_uid": "owner-first", "tab_kind": "agent", "agent_config": {"backend":"claude", "model":"default"}, "chat_session_id":"first"},
                {"dir": &work, "session_uid": "owner-second", "tab_kind": "agent", "agent_config": {"backend":"claude", "model":"default"}, "chat_session_id":"second"}
            ]},
            {"name": "Other", "abbrev": "O", "color": "green", "dir": root.path().join("other"), "tabs": []}
        ]
    }).to_string()).unwrap();
    let home = root.path().join("home");
    let transcripts = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&transcripts).unwrap();
    for id in ["first", "second", "closed"] {
        std::fs::write(
            transcripts.join(format!("{id}.jsonl")),
            serde_json::json!({
                "type": "user", "cwd": &work, "message": {"content": format!("Transcript {id}")}
            })
            .to_string(),
        )
        .unwrap();
    }
    let mut store = preview::tests::guarded_store(&root.path().join("preview"));
    let model = workspace_config::load_iced_workspaces_from(&mut store, &source);
    let layout = store.guard.as_ref().unwrap().preview().layout();
    for id in ["first", "second"] {
        store.chats.push(chat::SavedChat {
            uid: format!("saved-{id}"),
            cwd: work.clone(),
            provider: store.guard.as_ref().unwrap().preview().provider(),
            session_id: Some(id.into()),
            records: records.clone(),
        });
    }
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
        let mut shell = Shell::with_owner(
            Rc::new(data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            window,
            cx,
        )
        .unwrap();
        shell.find_home = Some(home);
        shell
    });
    draw(cx);
    (root, shell, cx)
}

#[gpui::test]
fn find_mount_select_close_filters_and_tab_owners(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let (_runtime, _find) = crate::find_sidebar::tests::attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &root.path().join("home"),
        Default::default(),
        true,
    );
    let before = std::fs::read(root.path().join("iced/workspaces.json")).unwrap();
    click(cx, "Find");
    crate::find_sidebar::tests::wait_find(cx, |cx| {
        shell.read_with(cx, |shell, _| {
            shell
                .find_state
                .borrow()
                .index(&None)
                .is_some_and(|index| index.entries.len() == 3)
        })
    });
    assert!(cx.debug_bounds("find-sidebar").is_some());
    let (owner, sidebar, session_entity) = cx.read(|cx| {
        let shell = shell.read(cx);
        let owner = shell.find_owner(cx);
        let views = &shell.find_views[&owner];
        let state = shell.active(cx);
        assert_eq!(
            shell
                .find_state
                .borrow()
                .index(&None)
                .unwrap()
                .entries
                .len(),
            3
        );
        (
            owner,
            views.sidebar.clone(),
            state.panes[&session_pane_id(state.active_session.unwrap())].entity_id(),
        )
    });
    sidebar.update(cx, |_, cx| {
        cx.emit(FindOutcome::Select {
            id: ChatRef::new(None, "closed"),
        })
    });
    crate::find_sidebar::tests::wait_find(cx, |cx| {
        shell.read_with(cx, |shell, _| {
            shell.find_state.borrow().preview(&owner).is_some()
        })
    });
    assert!(cx.debug_bounds("find-centre").is_some());
    cx.read(|cx| {
        let shell = shell.read(cx);
        assert_eq!(
            shell.find_state.borrow().preview(&owner).unwrap().messages[0].text,
            "Transcript closed"
        );
        assert_eq!(
            shell.active(cx).panes[&session_pane_id(shell.active(cx).active_session.unwrap())]
                .entity_id(),
            session_entity
        );
    });
    // A different tab gets a different retained owner and no inherited selection.
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.select_session(1, window, cx)));
    draw(cx);
    assert!(cx.debug_bounds("find-centre").is_none());
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.select_session(0, window, cx)));
    draw(cx);
    assert!(cx.debug_bounds("find-centre").is_some());
    cx.read(|cx| assert_eq!(shell.read(cx).find_views[&owner].sidebar, sidebar));
    click(cx, "find-close-preview");
    assert!(cx.debug_bounds("find-centre").is_none());
    assert!(cx.debug_bounds("session-content").is_some());
    sidebar.update(cx, |_, cx| {
        cx.emit(FindOutcome::SetScope(
            gitterm_core::chats::ChatScope::Workspace,
        ));
        cx.emit(FindOutcome::SetQuery("closed".into()));
    });
    crate::find_sidebar::tests::wait_find(cx, |cx| {
        shell.read_with(cx, |shell, _| {
            let state = shell.find_state.borrow();
            state.answered(&None) && state.filtered_entries().len() == 1
        })
    });
    cx.read(|cx| {
        assert_eq!(
            shell.read(cx).find_state.borrow().filtered_entries().len(),
            1
        )
    });
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.select_workspace_id(WorkspaceId::fixture(2), window, cx)
        })
    });
    draw(cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        let state = shell.find_state.borrow();
        assert_eq!(state.filter().machine, None);
        assert_eq!(
            state.filter().workspace_root,
            Some(root.path().join("other"))
        );
        assert!(state.filtered_entries().is_empty());
    });
    assert_eq!(
        std::fs::read(root.path().join("iced/workspaces.json")).unwrap(),
        before
    );
}

#[gpui::test]
fn find_open_resume_select_existing_history_and_refuse_new_process(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let before = std::fs::read(root.path().join("iced/workspaces.json")).unwrap();
    click(cx, "Find");
    let (owner, sidebar) = cx.read(|cx| {
        let shell = shell.read(cx);
        let owner = shell.find_owner(cx);
        (owner.clone(), shell.find_views[&owner].sidebar.clone())
    });
    for outcome in [
        FindOutcome::Open {
            id: ChatRef::new(None, "second"),
        },
        FindOutcome::Resume {
            id: ChatRef::new(None, "first"),
            mode: ResumeMode::Chat,
        },
    ] {
        sidebar.update(cx, |_, cx| cx.emit(outcome));
        draw(cx);
    }
    cx.read(|cx| {
        assert!(
            shell
                .read(cx)
                .owner
                .read(cx)
                .error
                .as_deref()
                .unwrap()
                .contains("not available in preview")
        );
    });
    sidebar.update(cx, |_, cx| {
        cx.emit(FindOutcome::Open {
            id: ChatRef::local("first"),
        })
    });
    draw(cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        assert_eq!(shell.find_owner(cx), owner);
        assert_eq!(shell.active(cx).sessions.len(), 2);
        assert!(shell.owner.read(cx).chats.is_empty());
        assert!(matches!(
            shell.active(cx).panes[&session_pane_id(shell.active(cx).active_session.unwrap())]
                .read(cx)
                .content,
            pane::PaneContent::PreviewChat(_)
        ));
    });
    sidebar.update(cx, |_, cx| {
        cx.emit(FindOutcome::Resume {
            id: ChatRef::new(None, "closed"),
            mode: ResumeMode::RecreateDirectory,
        })
    });
    draw(cx);
    cx.read(|cx| {
        assert!(
            shell
                .read(cx)
                .owner
                .read(cx)
                .error
                .as_ref()
                .unwrap()
                .contains("not available in preview")
        )
    });
    assert_eq!(
        std::fs::read(root.path().join("iced/workspaces.json")).unwrap(),
        before
    );
}

#[gpui::test]
fn file_open_event_close_button_and_escape_return_to_same_session(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let (owner, workspace, session, pane) = cx.read(|cx| {
        let shell = shell.read(cx);
        let state = shell.active(cx);
        let session = state.active_session.unwrap();
        (
            shell.owner.clone(),
            state.workspace.id,
            session,
            state.panes[&session_pane_id(session)].entity_id(),
        )
    });
    for escape in [false, true] {
        owner.update(cx, |owner, cx| {
            owner.open_file(workspace, root.path().join("work/file.txt"), cx)
        });
        draw(cx);
        assert!(cx.debug_bounds("close-file-viewer").is_some());
        if escape {
            cx.simulate_keystrokes("escape");
            draw(cx);
        } else {
            click(cx, "close-file-viewer");
        }
        assert!(cx.debug_bounds("close-file-viewer").is_none());
        cx.read(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.active(cx).active_session, Some(session));
            assert_eq!(
                shell.active(cx).panes[&session_pane_id(session)].entity_id(),
                pane
            );
            assert!(shell.content.read(cx).selected.is_none());
        });
    }
}

#[gpui::test]
fn find_open_rows_refresh_and_keep_needs_you_before_working_before_idle(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = fixture(cx);
    let sessions = cx.read(|cx| shell.read(cx).active(cx).sessions.clone());
    for (first_title, second_title, expected) in [
        ("Idle", "◐ Working", 1),
        ("✳ Needs you", "◐ Working", 0),
        ("Idle", "Idle", 0),
    ] {
        // Selecting a row restores that tab's own sidebar mode.
        if cx.read(|cx| shell.read(cx).active(cx).store.regions.sidebar_mode) != SidebarMode::Find {
            click(cx, "Find");
        }
        shell.update(cx, |shell, cx| {
            for (session, title) in sessions.iter().zip([first_title, second_title]) {
                shell.active(cx).panes[&session_pane_id(session.id)].update(cx, |pane, cx| {
                    pane.title = title.into();
                    pane.content = pane::PaneContent::IcedSession(title.into());
                    cx.notify();
                });
            }
            cx.notify();
        });
        draw(cx);
        click(cx, "find-open-0");
        cx.read(|cx| {
            assert_eq!(
                shell.read(cx).active(cx).active_session,
                Some(sessions[expected].id)
            )
        });
    }
}
