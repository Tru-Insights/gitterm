use super::*;
use gitterm_core::{
    chats::{ChatPreview, ChatPreviewMessage, ChatRef, ChatScope},
    find::state::{Effect, Filter},
};
use gpui::{TestAppContext, VisualTestContext};
use std::time::{Duration, Instant, SystemTime};

fn load_preview_data(path: &std::path::Path, backend: ChatBackend) -> Result<PreviewData, String> {
    let _file = std::fs::File::open(path).map_err(|e| format!("Read {}: {e}", path.display()))?;
    let mut data = PreviewData::from(gitterm_core::find::load_preview(path, backend));
    if backend == ChatBackend::Claude {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("Read {}: {e}", path.display()))?;
        let events = gitterm_core::chat::history::parse_claude_transcript(&text)
            .into_iter()
            .map(gitterm_core::chat::state::AgentEvent::from)
            .collect::<Vec<_>>();
        data.summary = Summary::from_digest(digest::digest(&events));
    }
    Ok(data)
}

fn chat(id: &str, repo: &str, backend: ChatBackend) -> ChatIndexEntry {
    ChatIndexEntry {
        id: id.into(),
        backend,
        path: format!("/fixture/{id}.jsonl").into(),
        cwd: repo.into(),
        repo_root: None,
        is_worktree: false,
        branch: Some("main".into()),
        title: format!("Title {id}"),
        latest: Some(format!("Latest {id}")),
        mtime: SystemTime::now() - Duration::from_secs(3 * 3600),
        size: 2048,
        dead_cwd: false,
        facts: None,
        root_id: None,
    }
}

fn load(state: &mut State, machine: Machine, entries: Vec<ChatIndexEntry>) {
    state.set_agent_results(machine, Ok((state.filter().clone(), entries)));
}

fn fixture() -> (State, FindFacts) {
    let mut state = State::default();
    load(
        &mut state,
        Some("remote".into()),
        vec![chat("same", "/other/repo", ChatBackend::Pi)],
    );
    load(
        &mut state,
        None,
        vec![
            chat("first", "/work/api", ChatBackend::Claude),
            chat("second", "/other/web", ChatBackend::Codex),
            chat("same", "/work/api", ChatBackend::Pi),
        ],
    );
    (
        state,
        FindFacts {
            machines: vec![
                MachineFacts {
                    id: None,
                    name: "This Mac".into(),
                    status: String::new(),
                    reachable: true,
                    claude_chat: true,
                },
                MachineFacts {
                    id: Some("remote".into()),
                    name: "Build machine".into(),
                    status: "connected".into(),
                    reachable: true,
                    claude_chat: true,
                },
                MachineFacts {
                    id: Some("offline".into()),
                    name: "Offline".into(),
                    status: "disconnected".into(),
                    reachable: false,
                    claude_chat: false,
                },
            ],
            local_files_openable: true,
            ..FindFacts::default()
        },
    )
}

#[test]
fn empty_find_keeps_no_matches_while_the_next_text_is_pending() {
    let mut state = State::default();
    let facts = FindFacts::default();
    let mut filter = state.filter().clone();
    filter.scope = ChatScope::Machine;
    filter.query = "first".into();
    state.reduce(Intent::SetFilter(filter.clone()));
    let note = |state: &State| {
        rows(state, "tab", &facts, &Disclosures::default())
            .into_iter()
            .find_map(|row| match row {
                Row::Note(note) => Some(note),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(note(&state), "indexing conversations…");
    load(&mut state, None, vec![]);
    filter.query.push('s');
    state.reduce(Intent::SetFilter(filter));
    assert!(!state.answered(&None));
    assert_eq!(note(&state), "no matches in this scope");
}

#[gpui::test]
fn open_find_sidebar_follows_live_chat_changes(cx: &mut TestAppContext) {
    use gitterm_core::chat::{runtime::RuntimeEvent, types::HarnessEvent};
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = crate::h4_tests::fixture_records(cx, vec![]);
    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(crate::notifications::Notifications::new(Instant::now()));
        });
        shell.sync_notification_panes(cx);
    });
    let chat = shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("chat")
        };
        chat.clone()
    });
    let event = |event, cx: &mut VisualTestContext| {
        chat.update(cx, |chat, cx| {
            let source = chat.runtime_source();
            chat.receive_runtime_event(&source, RuntimeEvent::Harness(event), cx);
        });
        cx.run_until_parked();
    };
    event(
        HarnessEvent::TurnStarted {
            session_id: Some("first".into()),
            model: None,
        },
        cx,
    );
    shell.update_in(cx, |shell, window, cx| shell.open_find_sidebar(window, cx));
    crate::workspace_navigation::settle_slide(cx, 0);
    let sidebar = shell.read_with(cx, |shell, cx| {
        shell.find_views[&shell.find_owner(cx)].sidebar.clone()
    });
    let before = sidebar.read_with(cx, |sidebar, _| sidebar.facts.overview.clone());
    event(
        HarnessEvent::ItemStarted {
            id: "live-find-tool".into(),
            kind: gitterm_core::chat::types::ItemKind::ToolCall {
                name: "Bash".into(),
                input: serde_json::json!({"command":"echo live-find-result"}),
            },
        },
        cx,
    );
    let after = sidebar.read_with(cx, |sidebar, _| sidebar.facts.overview.clone());
    assert_ne!(
        after, before,
        "the mounted Find sidebar must receive the new live step"
    );
    assert!(after.chats.iter().any(|chat| {
        chat.step
            .as_deref()
            .is_some_and(|step| step.contains("live-find-result"))
    }));
}

#[test]
fn find_sidebar_workspace_scope_shows_owned_chat_outside_workspace_folder() {
    let mut state = State::default();
    state.reduce(Intent::SetFilter(Filter {
        scope: ChatScope::Workspace,
        workspace_root: Some("/w/acme".into()),
        workspace_chat_ids: vec!["owned-chat".into()],
        ..Filter::default()
    }));
    load(
        &mut state,
        None,
        vec![chat("owned-chat", "/w", ChatBackend::Claude)],
    );
    let rows = chats(rows(
        &state,
        "tab",
        &FindFacts::default(),
        &Disclosures::default(),
    ));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, ChatRef::local("owned-chat"));
}

fn chats(rows: Vec<Row>) -> Vec<ChatRow> {
    rows.into_iter()
        .filter_map(|row| {
            if let Row::Chat(row) = row {
                Some(*row)
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn rows_use_core_order_iced_repo_groups_and_labels() {
    let (state, facts) = fixture();
    let rows = rows(&state, "tab", &facts, &Disclosures::default());
    let groups: Vec<_> = rows
        .iter()
        .filter_map(|r| {
            if let Row::Group { label, count } = r {
                Some((label.as_str(), *count))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(groups, [("API", 2), ("WEB", 1)]);
    let rows = chats(rows);
    assert_eq!(
        rows.iter().map(|r| r.id.id.as_str()).collect::<Vec<_>>(),
        ["first", "same", "second"]
    );
    assert_eq!(
        (
            rows[0].title.as_str(),
            rows[0].age.as_str(),
            rows[0].backend.label()
        ),
        ("Title first", "3h", "claude")
    );
    assert_eq!(rows[0].details, ["↳ Latest first"]);
    assert_eq!(rows[0].matched_detail, None);
    assert_eq!(rows[0].branch.as_deref(), Some("main"));
    assert_eq!(rows[2].backend.label(), "codex");
}

#[test]
fn matched_facts_line_uses_iced_accent_without_highlighting_other_details() {
    let mut state = State::default();
    let mut entry = chat("example", "/work", ChatBackend::Claude);
    entry.facts = Some(gitterm_core::chat_facts::ChatFacts {
        issue_keys: vec!["TRU-999".into()],
        ..Default::default()
    });
    load(&mut state, None, vec![entry]);
    state.reduce(Intent::SetFilter(Filter {
        query: "tru-999".into(),
        ..Default::default()
    }));
    let rows = chats(rows(
        &state,
        "tab",
        &FindFacts::default(),
        &Disclosures::default(),
    ));
    assert_eq!(
        rows[0].details[rows[0].matched_detail.unwrap()],
        "matched key TRU-999"
    );
    assert_eq!(rows[0].matched_detail, Some(1));
}

#[test]
fn scopes_and_backend_chips_produce_filter_outcomes_preserving_host_axes() {
    let (mut state, facts) = fixture();
    assert_eq!(
        scopes(&state, &facts)
            .iter()
            .map(|c| c.label.as_str())
            .collect::<Vec<_>>(),
        ["This workspace", "This Mac", "Everywhere"]
    );
    for control in scopes(&state, &facts).into_iter().chain(backends()) {
        let old = state.filter().clone();
        let Intent::SetFilter(filter) = control.outcome.intent(&state, "tab").unwrap() else {
            panic!("filter")
        };
        assert_eq!(filter.machine, old.machine);
        assert_eq!(filter.workspace_root, old.workspace_root);
        assert_eq!(filter.query, old.query);
        match control.outcome {
            FindOutcome::SetScope(scope) => {
                assert_eq!(filter.scope, scope);
                assert_eq!(filter.backend, old.backend);
            }
            FindOutcome::SetBackend(backend) => {
                assert_eq!(filter.backend, backend);
                assert_eq!(filter.scope, old.scope);
            }
            _ => panic!("filter control"),
        }
        state.reduce(Intent::SetFilter(filter));
    }
    let intent = FindOutcome::SetQuery("TITLE FIRST".into())
        .intent(&state, "tab")
        .unwrap();
    state.reduce(intent);
    assert_eq!(state.filter().query, "TITLE FIRST");
    assert_eq!(
        backends()
            .iter()
            .map(|c| c.label.as_str())
            .collect::<Vec<_>>(),
        ["All", "claude", "codex", "pi"]
    );
}

#[test]
fn reducer_filters_workspace_backend_query_and_machine_without_view_policy() {
    let (mut state, facts) = fixture();
    for outcome in [
        FindOutcome::SetScope(ChatScope::Workspace),
        FindOutcome::SetBackend(Some(ChatBackend::Claude)),
        FindOutcome::SetQuery("FIRST".into()),
    ] {
        let intent = outcome.intent(&state, "tab").unwrap();
        state.reduce(intent);
    }
    load(
        &mut state,
        None,
        vec![chat("first", "/work/api", ChatBackend::Claude)],
    );
    let chat_rows = chats(rows(&state, "tab", &facts, &Disclosures::default()));
    assert_eq!(chat_rows.len(), 1);
    assert_eq!(chat_rows[0].id, ChatRef::local("first"));
    let mut filter = state.filter().clone();
    filter.scope = ChatScope::Machine;
    filter.machine = Some("remote".into());
    filter.query.clear();
    filter.backend = None;
    state.reduce(Intent::SetFilter(filter));
    load(
        &mut state,
        Some("remote".into()),
        vec![chat("same", "/other/repo", ChatBackend::Pi)],
    );
    assert_eq!(scopes(&state, &facts)[1].label, "Build machine");
    assert_eq!(
        chats(rows(&state, "tab", &facts, &Disclosures::default()))[0].id,
        ChatRef::new(Some("remote"), "same")
    );
}

#[test]
fn everywhere_is_configured_machine_order_and_search_expands_sections() {
    let (mut state, facts) = fixture();
    state.reduce(Intent::SetFilter(Filter {
        scope: ChatScope::Everywhere,
        query: "title".into(),
        ..Filter::default()
    }));
    for machine in [None, Some("remote".into())] {
        let entries = state.index(&machine).unwrap().entries.clone();
        load(&mut state, machine, entries);
    }
    let rows = rows(&state, "tab", &facts, &Disclosures::default());
    let machines: Vec<_> = rows
        .iter()
        .filter_map(|r| {
            if let Row::Machine {
                label,
                count,
                expanded,
                ..
            } = r
            {
                Some((label.as_str(), *count, *expanded))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        machines,
        [
            ("THIS MAC", 3, true),
            ("BUILD MACHINE", 1, true),
            ("OFFLINE", 0, true)
        ]
    );
    let rows = chats(rows);
    assert_eq!(
        rows.last().unwrap().id,
        ChatRef::new(Some("remote"), "same")
    );
    assert!(
        rows.last()
            .unwrap()
            .meta
            .contains(&"@ Build machine".into())
    );
}

#[test]
fn core_folding_keeps_parent_and_expands_matching_child() {
    let mut state = State::default();
    let root = chat("root", "/work", ChatBackend::Claude);
    let mut child = chat("worker", "/work", ChatBackend::Claude);
    child.root_id = Some(root.id.clone());
    load(&mut state, None, vec![child, root]);
    state.reduce(Intent::SetFilter(Filter {
        query: "worker".into(),
        ..Filter::default()
    }));
    let rows = chats(rows(
        &state,
        "tab",
        &FindFacts::default(),
        &Disclosures::default(),
    ));
    assert_eq!(
        rows.iter().map(|r| r.id.id.as_str()).collect::<Vec<_>>(),
        ["root", "worker"]
    );
    assert_eq!(rows[0].fold, Some(true));
    assert!(rows[1].child);
}

#[test]
fn select_is_machine_qualified_preview_is_stamp_guarded_and_close_is_owner_scoped() {
    let (mut state, facts) = fixture();
    let id = ChatRef::new(Some("remote"), "same");
    let select = FindOutcome::Select { id: id.clone() };
    let intent = select.intent(&state, "tab").unwrap();
    let Effect::LoadPreview(stamp) = state.reduce(intent).remove(0) else {
        panic!("preview")
    };
    assert_eq!(stamp.backend, ChatBackend::Pi);
    assert_eq!(stamp.chat, id);
    assert_eq!(stamp.path.to_str(), Some("/fixture/same.jsonl"));
    let mut stale = stamp.clone();
    stale.generation += 1;
    state.reduce(Intent::PreviewFinished {
        stamp: stale,
        result: Ok(ChatPreview::default().into()),
    });
    assert!(state.preview("tab").is_none());
    state.reduce(Intent::PreviewFinished {
        stamp,
        result: Ok(ChatPreview {
            messages: vec![ChatPreviewMessage {
                is_user: true,
                text: "Hello".into(),
            }],
            message_count: Some(9),
        }
        .into()),
    });
    assert_eq!(state.preview("tab").unwrap().messages[0].text, "Hello");
    let intent = FindOutcome::ClosePreview
        .intent(&state, "other-tab")
        .unwrap();
    state.reduce(intent);
    assert!(state.selected("tab").is_some());
    let intent = select.intent(&state, "tab").unwrap();
    state.reduce(intent);
    assert!(
        state.selected("tab").is_none(),
        "core toggles repeated selection"
    );
    assert!(
        FindOutcome::Select {
            id: ChatRef::local("missing")
        }
        .intent(&state, "tab")
        .is_none()
    );
    assert!(
        chats(rows(&state, "tab", &facts, &Disclosures::default()))
            .iter()
            .all(|r| !r.selected)
    );
}

#[test]
fn each_open_and_resume_action_has_the_iced_outcome_and_precedence() {
    let (_, mut facts) = fixture();
    let mut entry = chat("first", "/work", ChatBackend::Claude);
    let id = ChatRef::local("first");
    let (actions, _) = preview_actions(&entry, &id, &facts);
    assert_eq!(
        actions,
        [
            Control {
                label: "Resume as Session".into(),
                outcome: FindOutcome::Resume {
                    id: id.clone(),
                    mode: ResumeMode::Session
                }
            },
            Control {
                label: "Resume as Chat".into(),
                outcome: FindOutcome::Resume {
                    id: id.clone(),
                    mode: ResumeMode::Chat
                }
            }
        ]
    );
    entry.dead_cwd = true;
    assert_eq!(
        preview_actions(&entry, &id, &facts).0,
        [Control {
            label: "Recreate directory & resume".into(),
            outcome: FindOutcome::Resume {
                id: id.clone(),
                mode: ResumeMode::RecreateDirectory
            }
        }]
    );
    facts.open_sessions.push(OpenSession {
        id: id.clone(),
        title: "First".into(),
        workspace: "Work".into(),
        marker: "●".into(),
        detail: String::new(),
        selected: true,
    });
    assert_eq!(
        preview_actions(&entry, &id, &facts).0,
        [Control {
            label: "Go to Session".into(),
            outcome: FindOutcome::Open { id: id.clone() }
        }]
    );
    let remote = ChatRef::new(Some("remote"), "first");
    assert!(
        preview_actions(&entry, &remote, &facts).0.is_empty(),
        "dead remote cwd has no rescue"
    );
    facts.running_remote.push(remote.clone());
    assert_eq!(
        preview_actions(&entry, &remote, &facts).0,
        [Control {
            label: "Open Chat".into(),
            outcome: FindOutcome::Resume {
                id: remote.clone(),
                mode: ResumeMode::Chat
            }
        }]
    );
    facts.machines[1].reachable = false;
    assert!(
        preview_actions(&entry, &remote, &facts).0.is_empty(),
        "unreachable precedes running"
    );
    entry.dead_cwd = false;
    facts.running_remote.clear();
    facts.machines[1].reachable = true;
    facts.machines[1].claude_chat = false;
    assert_eq!(preview_actions(&entry, &remote, &facts).0.len(), 1);
    entry.backend = ChatBackend::Codex;
    assert_eq!(
        preview_actions(&entry, &id, &FindFacts::default()).0,
        actions
    );
    facts.machines[1].claude_chat = true;
    assert_eq!(preview_actions(&entry, &remote, &facts).0.len(), 1);
    for outcome in [
        FindOutcome::Open { id: id.clone() },
        FindOutcome::Resume {
            id,
            mode: ResumeMode::Session,
        },
    ] {
        assert!(outcome.intent(&State::default(), "tab").is_none());
    }
}

// Mock GPUI test-platform windows only: no native GUI or production state.
fn click(selector: &'static str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        _ = window.draw(cx);
    });
    cx.run_until_parked();
    let bounds = cx.debug_bounds(selector).expect("visible Find control");
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
fn native_query_filters_row_and_open_marker_emit_typed_outcomes(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (state, mut facts) = fixture();
    facts.open_sessions.push(OpenSession {
        id: ChatRef::local("first"),
        title: "First".into(),
        workspace: "Work".into(),
        marker: "●".into(),
        detail: String::new(),
        selected: false,
    });
    let state = Rc::new(RefCell::new(state));
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| FindSidebar::new(state, "tab".into(), facts, window, cx));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindSidebar>().unwrap()
    });
    let events = Rc::new(RefCell::new(vec![]));
    cx.update(|_, cx| {
        let events = events.clone();
        cx.subscribe(&view, move |_, outcome: &FindOutcome, _| {
            events.borrow_mut().push(outcome.clone())
        })
        .detach();
    });
    view.update_in(cx, |view, window, cx| {
        view.query.update(cx, |input, cx| input.focus(window, cx))
    });
    cx.simulate_input("First");
    cx.run_until_parked();
    assert_eq!(
        events.borrow().last(),
        Some(&FindOutcome::SetQuery("First".into()))
    );
    click("find-scope-0", cx);
    click("find-backend-2", cx);
    click("find-chat-2", cx);
    click("find-focus-2", cx);
    assert_eq!(
        &events.borrow()[events.borrow().len() - 4..],
        &[
            FindOutcome::SetScope(ChatScope::Workspace),
            FindOutcome::SetBackend(Some(ChatBackend::Codex)),
            FindOutcome::Select {
                id: ChatRef::local("first")
            },
            FindOutcome::Open {
                id: ChatRef::local("first")
            }
        ]
    );
}

pub(crate) fn attach_find_fixture(
    cx: &mut VisualTestContext,
    base: &Path,
    home: &Path,
    catalog: gitterm_core::workspace_config::WorkspacesFile,
    publish: bool,
) -> (
    std::sync::Arc<tokio::runtime::Runtime>,
    gitterm::agentd::FindFixture,
) {
    let executor = std::sync::Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    );
    let fixture = gitterm::agentd::FindFixture::start(&executor, base, home, catalog);
    if publish {
        fixture.publish();
    }
    cx.update(|_, cx| {
        cx.set_global(crate::content::client::FixtureFolders(
            base.parent().unwrap().into(),
        ));
        cx.set_global(crate::repo_client::FixtureScope(
            gitterm_core::remote::repo::Scope {
                backend: fixture.backend.clone(),
                workspace_uid: "fixture".into(),
            },
            executor.clone(),
        ));
    });
    (executor, fixture)
}

pub(crate) fn wait_find(
    cx: &mut VisualTestContext,
    ready: impl Fn(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready(cx) {
        assert!(
            Instant::now() < deadline,
            "Find fixture did not deliver the expected update"
        );
        draw_host(cx);
        std::thread::sleep(Duration::from_millis(5));
    }
    draw_host(cx);
}

fn answered(
    shell: &Entity<crate::Shell>,
    cx: &mut VisualTestContext,
    machine: Machine,
    expected: usize,
) {
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, _| {
            let state = shell.find_state.borrow();
            state.answered(&machine)
                && state
                    .index(&machine)
                    .is_some_and(|index| index.entries.len() == expected)
        })
    });
}

#[gpui::test]
fn find_typing_cancels_superseded_requests_at_the_host(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h4_tests::fixture(cx);
    let (_runtime, find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &root.path().join("home"),
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.open_find_sidebar(window, cx);
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::SetScope(ChatScope::Machine),
            window,
            cx,
        );
    });
    answered(&shell, cx, None, 3);
    let sidebar = shell.read_with(cx, |shell, cx| {
        shell.find_views[&shell.find_owner(cx)].sidebar.clone()
    });
    sidebar.update_in(cx, |view, window, cx| {
        view.query.update(cx, |input, cx| input.focus(window, cx));
    });

    let first = find.hold_query("Transcript");
    let second = find.hold_query("Transcript f");
    cx.simulate_input("Transcript");
    wait_find(cx, |_| first.started());
    cx.simulate_input(" f");
    wait_find(cx, |_| second.started());
    cx.simulate_input("irst");
    answered(&shell, cx, None, 1);
    wait_find(cx, |_| first.cancelled() && second.cancelled());
    shell.read_with(cx, |shell, _| {
        let state = shell.find_state.borrow();
        assert_eq!(state.filter().query, "Transcript first");
        assert_eq!(state.index(&None).unwrap().entries[0].id, "first");
    });
    assert!(cx.debug_bounds("find-chat-2").is_some());
    assert!(cx.debug_bounds("find-chat-3").is_none());
}

fn publish_chat(project: &Path, cwd: &Path, id: &str, title: &str, stamp: u32) {
    std::fs::write(
        project.join(format!("{id}.jsonl")),
        format!(
            "{}\n",
            serde_json::json!({
                "type": "user", "cwd": cwd, "timestamp": format!("2025-09-01T00:00:{stamp:02}Z"),
                "message": {"role": "user", "content": title},
            })
        ),
    )
    .unwrap();
}

#[gpui::test]
fn find_ranks_only_when_visible_ids_or_filter_change(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h4_tests::fixture(cx);
    let home = root.path().join("ranking-home");
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    publish_chat(&project, root.path(), "orchard-first", "orchard apple", 1);
    publish_chat(&project, root.path(), "outside", "spruce", 2);
    let (_runtime, find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &home,
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.open_find_sidebar(window, cx);
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::SetScope(ChatScope::Machine),
            window,
            cx,
        );
        shell.find_outcome(&owner, &FindOutcome::SetQuery("orchard".into()), window, cx);
    });
    answered(&shell, cx, None, 1);
    let sidebar = shell.read_with(cx, |shell, cx| {
        shell.find_views[&shell.find_owner(cx)].sidebar.clone()
    });
    find.abort_ranks(1);
    sidebar.update(cx, |sidebar, cx| {
        sidebar.relevant = true;
        sidebar.request_rank(cx);
    });
    let wait_rank = |cx: &mut VisualTestContext| {
        wait_find(cx, |cx| {
            sidebar.read_with(cx, |view, _| !view.relevance.in_flight)
        });
    };
    wait_rank(cx);
    assert_eq!(find.rank_counts(), (2, 1));
    let publish = |cx: &mut VisualTestContext| {
        find.publish();
        let revision = find.revision();
        wait_find(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                shell.find_searches.local_revision() == Some(&revision)
            })
        });
        wait_rank(cx);
    };

    publish_chat(&project, root.path(), "outside", "spruce changes", 3);
    publish(cx);
    assert_eq!(
        find.rank_counts(),
        (2, 1),
        "updated chat outside the visible rows"
    );
    publish_chat(
        &project,
        root.path(),
        "orchard-first",
        "orchard apple changes",
        4,
    );
    publish(cx);
    assert_eq!(find.rank_counts(), (2, 1), "updated text in a visible chat");
    publish_chat(&project, root.path(), "orchard-second", "orchard pear", 5);
    publish(cx);
    assert_eq!(find.rank_counts(), (3, 2), "visible IDs changed");

    let set_query = |cx: &mut VisualTestContext, text: &str| {
        shell.update_in(cx, |shell, window, cx| {
            let owner = shell.find_owner(cx);
            shell.find_outcome(&owner, &FindOutcome::SetQuery(text.into()), window, cx);
        });
    };
    find.abort_ranks(2);
    set_query(cx, "orchard apple");
    answered(&shell, cx, None, 1);
    wait_rank(cx);
    sidebar.read_with(cx, |view, _| {
        assert_eq!(view.relevance.result.as_ref().unwrap().0.text, "orchard");
        assert_eq!(
            view.relevance.aborted.as_ref().unwrap().text,
            "orchard apple"
        );
        assert!(view.relevance.error.is_none());
    });
    assert_eq!(find.rank_counts(), (5, 2), "one retry and no paid call");
    publish_chat(
        &project,
        root.path(),
        "orchard-first",
        "orchard apple again",
        6,
    );
    publish(cx);
    assert_eq!(
        find.rank_counts(),
        (5, 2),
        "second abort stays suppressed for the key"
    );
    set_query(cx, "orchard");
    answered(&shell, cx, None, 2);
    wait_rank(cx);
    assert_eq!(find.rank_counts(), (5, 2), "reuse the held ranking");
}

#[gpui::test]
fn refresh_find_access_retries_on_local_session_recovery(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::Relaxed;
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h4_tests::fixture(cx);
    let (_runtime, find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &root.path().join("home"),
        Default::default(),
        true,
    );
    let (commands, _incoming) = tokio::sync::mpsc::unbounded_channel();
    let changes = Rc::new(std::cell::Cell::new(0));
    let (fake, live, _observed) = shell.update_in(cx, |_, _, cx| {
        let (fake, live) = crate::stage4_live::fake::install(
            root.path(),
            &gitterm_core::settings::DesktopSettings::default(),
            cx,
        );
        *fake.find_access.lock().unwrap() = Some(Err(search::UNAVAILABLE.into()));
        let observed = {
            let changes = changes.clone();
            cx.observe_global::<search::ExactAccess>(move |_, _| changes.set(changes.get() + 1))
        };
        cx.set_global(crate::local_agent::Access::linked(
            crate::chat::remote::Binding {
                agent: crate::local_agent::agent_under(root.path()).unwrap(),
                agent_local: true,
                tools_workspace: None,
                client: std::sync::Arc::new(crate::remote_client::Offline),
                running_chats: Default::default(),
            },
            &commands,
        ));
        (fake, live, observed)
    });
    wait_find(cx, |_| changes.get() == 1);
    assert_eq!(fake.find_checks.load(Relaxed), 1);
    *fake.find_access.lock().unwrap() = Some(Ok(find.backend.clone()));
    live.fixture_session_online(false);
    draw_host(cx);
    assert_eq!(changes.get(), 1, "same unavailable value");
    live.fixture_session_online(true);
    wait_find(cx, |_| changes.get() == 2);
    assert_eq!(fake.find_checks.load(Relaxed), 2);
    shell.read_with(cx, |_, cx| assert!(search::backend(cx, &None).is_ok()));

    shell.update_in(cx, |shell, window, cx| {
        shell.refresh_find_access(window, cx)
    });
    wait_find(cx, |cx| {
        fake.find_checks.load(Relaxed) == 3
            && shell.read_with(cx, |shell, _| shell.find_searches.access_query.is_none())
    });
    assert_eq!(changes.get(), 2, "same exact backend");
}

#[gpui::test]
fn overview_exact_looks_up_changed_open_ids_and_retries_failed_lookups(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][0]["tabs"][0]["chat_session_id"] = serde_json::json!("first-fixture");
    });
    let home = root.path().join("overview-home");
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    for (id, title) in [
        ("first-fixture", "First"),
        ("saved-chat", "Saved"),
        ("outside", "Outside"),
    ] {
        publish_chat(&project, root.path(), id, title, 1);
    }
    let (_runtime, find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &home,
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| shell.open_find_sidebar(window, cx));
    let idle_at_revision = |cx: &mut VisualTestContext| {
        let revision = find.revision();
        wait_find(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                shell.overview_reads.exact.get(&None).is_some_and(|exact| {
                    exact.revision.as_ref() == Some(&revision) && exact.lookup.is_none()
                })
            })
        });
    };
    idle_at_revision(cx);
    find.take_exact_lookups();
    publish_chat(&project, root.path(), "outside", "Outside changed", 2);
    find.publish();
    idle_at_revision(cx);
    assert!(find.take_exact_lookups().is_empty());

    publish_chat(&project, root.path(), "first-fixture", "First changed", 3);
    find.publish();
    idle_at_revision(cx);
    assert_eq!(find.take_exact_lookups(), [["claude:first-fixture"]]);
    let title = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |shell, _| {
            shell.overview_reads.entries[&ChatRef::local("first-fixture")]
                .chat
                .title
                .clone()
        })
    };
    assert_eq!(title(cx), "First changed");

    find.fail_lookup("claude:first-fixture");
    publish_chat(&project, root.path(), "first-fixture", "First recovered", 4);
    find.publish();
    idle_at_revision(cx);
    assert_eq!(find.take_exact_lookups(), [["claude:first-fixture"]]);
    assert_eq!(title(cx), "First changed");

    publish_chat(&project, root.path(), "outside", "Outside changed again", 5);
    find.publish();
    idle_at_revision(cx);
    assert_eq!(find.take_exact_lookups(), [["claude:first-fixture"]]);
    assert_eq!(title(cx), "First recovered");

    std::fs::remove_file(project.join("first-fixture.jsonl")).unwrap();
    find.publish();
    idle_at_revision(cx);
    assert_eq!(find.take_exact_lookups(), [["claude:first-fixture"]]);
    shell.read_with(cx, |shell, _| {
        assert!(
            !shell
                .overview_reads
                .entries
                .contains_key(&ChatRef::local("first-fixture"))
        );
    });

    let expected = shell.update_in(cx, |shell, window, cx| {
        let mut ids: Vec<_> = shell.overview_reads.exact[&None]
            .ids
            .iter()
            .cloned()
            .collect();
        ids.sort_unstable();
        shell.overview_exact_updated(
            &None,
            pb::FindWatchEvent {
                revision: Some(find.revision()),
                reset: true,
                ..Default::default()
            },
            window,
            cx,
        );
        ids
    });
    idle_at_revision(cx);
    assert_eq!(find.take_exact_lookups(), [expected]);
}

#[gpui::test]
fn find_overview_names_the_host_on_agent_errors(cx: &mut TestAppContext) {
    use crate::remote_shell::Connection;
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h4_tests::fixture(cx);
    let (_runtime, find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &root.path().join("home"),
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.remote.remotes.push(
            serde_json::from_value(serde_json::json!({
                "id": "fixture-remote", "name": "Fixture Mac", "endpoint": "http://127.0.0.1:9",
                "auth": {"type": "token", "token_ref": "fixture"},
            }))
            .unwrap(),
        );
        shell.remote.connections.insert(
            "fixture-remote".into(),
            Connection::Connected {
                capabilities: vec![],
            },
        );
        shell.open_find_sidebar(window, cx);
        assert_eq!(
            shell.find_facts(cx).overview_error.as_deref(),
            Some("Fixture Mac · Update agent")
        );
        shell
            .remote
            .connections
            .insert("fixture-remote".into(), Connection::Unreachable);
        shell.note_find_remote_connection("fixture-remote", cx);
    });
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            shell.find_facts(cx).overview_error.as_deref()
                == Some("Fixture Mac · Find results are stale · Agent unavailable")
        })
    });
    let remote = Some("fixture-remote".to_owned());
    let initial = |shell: &mut crate::Shell, cx: &mut Context<crate::Shell>, caps: &[&str]| {
        shell.remote.connections.insert(
            "fixture-remote".into(),
            Connection::Connected {
                capabilities: caps.iter().map(|cap| (*cap).into()).collect(),
            },
        );
        shell.note_find_remote_connection("fixture-remote", cx);
    };
    let exact = gitterm_core::remote::find::EXACT_CAPABILITY;
    shell.update_in(cx, |shell, window, cx| {
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::SetScope(ChatScope::Everywhere),
            window,
            cx,
        );
        initial(shell, cx, &[exact]);
    });
    answered(&shell, cx, remote.clone(), 3);
    let generation = shell.read_with(cx, |shell, _| shell.find_searches.watch_generation(&remote));
    let watches = find.watch_count();
    let signals = Rc::new(std::cell::Cell::new(0));
    let _subscription = shell.update(cx, |shell, cx| {
        let signals = signals.clone();
        let subscription = cx.subscribe_self(move |_, _: &search::RemoteFindChanged, _| {
            signals.set(signals.get() + 1);
        });
        initial(shell, cx, &[exact, "unrelated-fixture-capability"]);
        subscription
    });
    draw_host(cx);
    assert_eq!(signals.get(), 0);
    shell.update(cx, |shell, cx| {
        initial(shell, cx, &[exact, gitterm_core::remote::find::CAPABILITY])
    });
    wait_find(cx, |_| signals.get() == 1);
    shell.update(cx, |shell, cx| {
        shell
            .remote
            .connections
            .insert("fixture-remote".into(), Connection::Connecting);
        shell.note_find_remote_connection("fixture-remote", cx);
    });
    wait_find(cx, |_| signals.get() == 2);
    shell.update(cx, |shell, cx| {
        initial(shell, cx, &[exact, gitterm_core::remote::find::CAPABILITY]);
    });
    wait_find(cx, |_| signals.get() == 3);
    assert_eq!(
        shell.read_with(cx, |shell, _| shell.find_searches.watch_generation(&remote)),
        generation,
    );
    assert_eq!(find.watch_count(), watches, "keep healthy Find watches");
}

#[gpui::test]
fn live_find_typing_refinement_click_and_index_refresh(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h4_tests::fixture(cx);
    let home = root.path().join("home");
    let transcripts = home.join(".claude/projects/fixture");
    let work = root.path().join("work");
    for n in 0..260 {
        std::fs::write(
            transcripts.join(format!("placeholder-{n}.jsonl")),
            serde_json::json!({
                "type":"user", "cwd":work, "message":{"content":format!("Placeholder topic {n:03}")}
            })
            .to_string(),
        )
        .unwrap();
    }
    cx.update(|_, cx| {
        let services = gitterm_core::preview::service::ServiceContext::production(
            &root.path().join("iced"),
            "find-fixture",
        )
        .unwrap();
        crate::chat::policy::install_live(services, cx).unwrap();
    });
    let (_runtime, fixture) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &home,
        Default::default(),
        true,
    );
    click("Find", cx);
    shell.update_in(cx, |shell, window, cx| {
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::SetScope(ChatScope::Machine),
            window,
            cx,
        );
    });
    answered(&shell, cx, None, 200);
    shell.update_in(cx, |shell, window, cx| {
        let owner = shell.find_owner(cx);
        shell.find_outcome(&owner, &FindOutcome::MoreResults(None), window, cx);
    });
    answered(&shell, cx, None, 263);
    let sidebar = shell.read_with(cx, |shell, cx| {
        shell.find_views[&shell.find_owner(cx)].sidebar.clone()
    });
    sidebar.update_in(cx, |view, window, cx| {
        view.query.update(cx, |input, cx| input.focus(window, cx))
    });
    cx.simulate_input("Placeholder topic 15");
    draw_host(cx);
    let assert_matches = |expected: usize, cx: &mut VisualTestContext| {
        answered(&shell, cx, None, expected);
        assert_eq!(cx.debug_bounds("find-chat-2").is_some(), expected > 0);
        assert_eq!(cx.debug_bounds("find-chat-3").is_some(), expected > 1);
    };
    assert_matches(10, cx);
    cx.simulate_input("7");
    draw_host(cx);
    assert_matches(1, cx);
    click("find-chat-2", cx);
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            shell
                .find_state
                .borrow()
                .preview(&shell.find_owner(cx))
                .is_some()
        })
    });
    shell.read_with(cx, |shell, cx| {
        let state = shell.find_state.borrow();
        let owner = shell.find_owner(cx);
        assert_eq!(
            state.selected(&owner).unwrap().chat,
            ChatRef::local("placeholder-157")
        );
        assert_eq!(
            state.preview(&owner).unwrap().messages[0].text,
            "Placeholder topic 157"
        );
    });
    click("find-chat-2", cx);
    draw_host(cx);
    shell.read_with(cx, |shell, cx| {
        assert!(
            shell
                .find_state
                .borrow()
                .selected(&shell.find_owner(cx))
                .is_none()
        )
    });
    // Repository file content is not an indexed field in Iced.
    std::fs::write(work.join("search.txt"), "Only file content").unwrap();
    sidebar.update_in(cx, |view, window, cx| {
        view.query.update(cx, |input, cx| input.focus(window, cx))
    });
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("Only file content");
    draw_host(cx);
    assert_matches(0, cx);
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("New indexed title");
    draw_host(cx);
    assert_matches(0, cx);
    std::fs::write(
        transcripts.join("new-chat.jsonl"),
        serde_json::json!({
            "type":"user", "cwd":work, "message":{"content":"New indexed title"}
        })
        .to_string(),
    )
    .unwrap();
    fixture.publish();
    assert_matches(1, cx);
    click("find-chat-2", cx);
    draw_host(cx);
    shell.read_with(cx, |shell, cx| {
        assert_eq!(
            shell
                .find_state
                .borrow()
                .selected(&shell.find_owner(cx))
                .unwrap()
                .chat,
            ChatRef::local("new-chat")
        )
    });
}

#[gpui::test]
fn find_remote_workspace_previews_use_the_agent(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["remote_agents"] = serde_json::json!([{"id":"mini","name":"Mini","endpoint":"http://127.0.0.1:9","auth":{"type":"token","token_ref":"fixture"}}]);
        file["workspaces"][1]["tabs"] = serde_json::json!([]);
        file["workspaces"][1]["location"] = serde_json::json!({"kind":"remote_agent","remote_id":"mini","workspace_id":"fixture","root":"/home/fixture/code"});
    });
    let home = root.path().join("home");
    let cwd = root.path().join("checkout");
    std::fs::create_dir(&cwd).unwrap();
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("remote-chat.jsonl"), serde_json::json!({
        "type": "user", "cwd": cwd, "message": {"role": "user", "content": "Remote fixture prompt"}
    }).to_string()).unwrap();
    let (_runtime, _fixture) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &home,
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        let mut handshake = crate::remote_shell_tests::FakeRemote::default();
        handshake
            .capabilities
            .push(gitterm_core::remote::find::EXACT_CAPABILITY.into());
        shell.set_remote_client(std::sync::Arc::new(handshake));
        shell.select_workspace_id(crate::WorkspaceId::fixture(2), window, cx);
        shell.open_find_sidebar(window, cx);
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::SetScope(ChatScope::Machine),
            window,
            cx,
        );
    });
    let machine = Some("mini".into());
    answered(&shell, cx, machine, 1);
    let chat = ChatRef::new(Some("mini"), "remote-chat");
    shell.update_in(cx, |shell, window, cx| {
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::Select { id: chat.clone() },
            window,
            cx,
        );
    });
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            let state = shell.find_state.borrow();
            state
                .preview(&shell.find_owner(cx))
                .is_some_and(|preview| preview.messages[0].text == "Remote fixture prompt")
        })
    });
}

#[gpui::test]
fn live_codex_preview_reads_from_the_owning_agent(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_catalog(cx, false);
    let home = root.path().join("find-home");
    let dir = home.join(".codex/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let rollout = dir.join("rollout-from-agent.jsonl");
    std::fs::write(
        &rollout,
        serde_json::json!({
            "type": "response_item", "payload": {"type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "Codex fixture prompt"}]}
        })
        .to_string(),
    )
    .unwrap();
    let (_runtime, _fixture) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &home,
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.open_find_sidebar(window, cx);
        shell.reduce_find(
            Intent::Select {
                owner: shell.find_owner(cx),
                chat: ChatRef::local("saved-codex"),
                path: rollout.clone(),
                backend: ChatBackend::Codex,
            },
            window,
            cx,
        );
    });
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            let state = shell.find_state.borrow();
            state.preview(&shell.find_owner(cx)).is_some_and(|preview| {
                preview
                    .messages
                    .first()
                    .is_some_and(|entry| entry.text == "Codex fixture prompt")
            })
        })
    });
}

#[gpui::test]
fn native_preview_buttons_emit_resume_and_close_and_raw_toggle_is_local(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (mut state, facts) = fixture();
    let select = FindOutcome::Select {
        id: ChatRef::local("first"),
    }
    .intent(&state, "tab")
    .unwrap();
    state.reduce(select);
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(Rc::new(RefCell::new(state)), "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = Rc::new(RefCell::new(vec![]));
    cx.update(|_, cx| {
        let events = events.clone();
        cx.subscribe(&view, move |_, outcome: &FindOutcome, _| {
            events.borrow_mut().push(outcome.clone())
        })
        .detach();
    });
    click("find-preview-action-0", cx);
    click("find-preview-action-1", cx);
    click("find-preview-conversation", cx);
    assert!(view.read_with(cx, |view, _| view.raw_expanded));
    click("find-close-preview", cx);
    assert_eq!(
        *events.borrow(),
        [
            FindOutcome::Unavailable("Resume as Session".into()),
            FindOutcome::Unavailable("Resume as Chat".into()),
            FindOutcome::ClosePreview
        ]
    );
}

#[test]
fn open_lines_match_iced_title_and_place_limits() {
    let mut session = OpenSession {
        id: ChatRef::local("first"),
        title: "Revisiting GPUI discussion".into(),
        workspace: "Work".into(),
        marker: "✳ ".into(),
        detail: "main — Latest prompt".into(),
        selected: true,
    };
    assert_eq!(
        open_lines(&session),
        (
            "Revisiting GPUI discussion".into(),
            "Work · main — Latest prompt".into(),
        )
    );
    session.title = "é".repeat(49);
    session.detail = "界".repeat(80);
    assert_eq!(
        open_lines(&session),
        (
            format!("{}…", "é".repeat(47)),
            format!("Work · {}…", "界".repeat(64)),
        )
    );
}

#[gpui::test]
fn measured_rows_are_left_aligned_and_never_overlap(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (state, mut facts) = fixture();
    facts.open_sessions = [
        ("first", "Short", "main"),
        (
            "same",
            "A longer open conversation title that wraps",
            "feature/long-branch-name",
        ),
        ("second", "Third", "main — Last user prompt"),
    ]
    .into_iter()
    .map(|(id, title, detail)| OpenSession {
        id: ChatRef::local(id),
        title: title.into(),
        workspace: "Work".into(),
        marker: "✳".into(),
        detail: detail.into(),
        selected: id == "first",
    })
    .collect();
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            FindSidebar::new(
                Rc::new(RefCell::new(state)),
                "tab".into(),
                facts,
                window,
                cx,
            )
        });
        gpui_component::Root::new(view, window, cx)
    });
    for width in [280., 480.] {
        cx.simulate_resize(gpui::size(px(width), px(1200.)));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let bounds = |cx: &mut VisualTestContext, selector| cx.debug_bounds(selector).unwrap();
        let mut previous = bounds(cx, "find-open");
        let disclosure = bounds(cx, "find-open-part-0");
        assert_eq!(disclosure.left(), previous.left() + px(6.));
        assert_eq!(disclosure.top(), previous.top() + px(6.));
        for i in 0..3 {
            let row = bounds(cx, Box::leak(format!("find-open-{i}").into_boxed_str()));
            let icon = bounds(
                cx,
                Box::leak(format!("find-open-icon-{i}").into_boxed_str()),
            );
            assert_eq!(icon.left(), row.left() + px(8.));
        }
        let backfill = bounds(cx, "find-backfill");
        assert_eq!(
            bounds(cx, "find-backfill-label").left(),
            backfill.left() + px(8.)
        );
        for (row, title, detail) in [
            ("find-open-0", "find-open-title-0", "find-open-detail-0"),
            ("find-open-1", "find-open-title-1", "find-open-detail-1"),
            ("find-open-2", "find-open-title-2", "find-open-detail-2"),
        ] {
            let row = bounds(cx, row);
            let title = bounds(cx, title);
            let detail = bounds(cx, detail);
            assert!(
                previous.bottom() <= row.top(),
                "open rows overlap at {width}px"
            );
            assert!(title.bottom() <= detail.top(), "title overlaps detail");
            assert!(
                detail.bottom() <= row.bottom(),
                "two-line content escapes button"
            );
            assert_eq!(title.left(), detail.left());
            assert!(title.left() < row.left() + px(40.), "open text is centred");
            previous = row;
        }
        for selector in [
            "find-machine-0",
            "find-group-1",
            "find-chat-2",
            "find-chat-3",
            "find-group-4",
            "find-chat-5",
        ] {
            let row = bounds(cx, selector);
            assert!(
                previous.bottom() <= row.top(),
                "{selector} overlaps preceding row"
            );
            assert!(row.left() < px(20.), "{selector} is centred");
            previous = row;
        }
        for (row, title, latest, meta) in [
            (
                "find-chat-2",
                "find-title-2",
                "find-detail-2-0",
                "find-meta-2",
            ),
            (
                "find-chat-3",
                "find-title-3",
                "find-detail-3-0",
                "find-meta-3",
            ),
        ] {
            let row = bounds(cx, row);
            let title = bounds(cx, title);
            let latest = bounds(cx, latest);
            let meta = bounds(cx, meta);
            assert!(title.bottom() <= latest.top());
            assert!(latest.bottom() <= meta.top());
            assert!(meta.bottom() <= row.bottom());
            assert_eq!(title.left(), latest.left());
            assert_eq!(latest.left(), meta.left());
            assert_eq!(title.left(), row.left() + px(8.));
        }
    }
}

#[test]
fn fixture_text_and_order_match_iced_find_sidebar() {
    let (state, mut facts) = fixture();
    facts.open_sessions.push(OpenSession {
        id: ChatRef::local("first"),
        title: "Title first".into(),
        workspace: "Work".into(),
        marker: "✳".into(),
        detail: "main".into(),
        selected: false,
    });
    // src/main.rs view_chat_row: dot + title, latest, then age, branch,
    // open-in (when present), and remaining status indicators. No backend
    // name or workspace/age line is inserted into an indexed chat row.
    let text: Vec<Vec<String>> = rows(&state, "tab", &facts, &Disclosures::default())
        .into_iter()
        .map(|row| match row {
            Row::Machine { label, .. } => vec![label],
            Row::Group { label, count } => vec![format!("{label} {count}")],
            Row::Note(note) => vec![note],
            Row::Chat(row) => {
                let mut text = vec![format!("● {}", row.title)];
                text.extend(row.details);
                let mut meta = vec![row.age];
                meta.extend(row.branch);
                meta.extend(row.open.map(|control| control.label));
                meta.extend(row.meta);
                text.push(meta.join(" | "));
                text
            }
        })
        .collect();
    assert_eq!(
        text,
        [
            vec!["THIS MAC"],
            vec!["API 2"],
            vec![
                "● Title first",
                "↳ Latest first",
                "3h | main | ● open in Work"
            ],
            vec!["● Title same", "↳ Latest same", "3h | main"],
            vec!["WEB 1"],
            vec!["● Title second", "↳ Latest second", "3h | main"],
        ]
    );
}

fn preview_state(state: &mut State, id: ChatRef, data: PreviewData) {
    let intent = FindOutcome::Select { id }.intent(state, "tab").unwrap();
    let Effect::LoadPreview(stamp) = state.reduce(intent).remove(0) else {
        panic!("preview load");
    };
    state.reduce(Intent::PreviewFinished {
        stamp,
        result: Ok(data),
    });
}

fn observe_preview(
    view: &Entity<FindPreview>,
    cx: &mut VisualTestContext,
) -> Rc<RefCell<Vec<FindOutcome>>> {
    let events = Rc::new(RefCell::new(vec![]));
    cx.update(|_, cx| {
        let captured = events.clone();
        cx.subscribe(view, move |_, outcome: &FindOutcome, _| {
            captured.borrow_mut().push(outcome.clone())
        })
        .detach();
    });
    events
}

#[test]
fn overview_facts_follow_iced_machine_repo_branch_harness_order() {
    let (state, facts) = fixture();
    let mut session = OpenSession {
        id: ChatRef::local("first"),
        title: "Title".into(),
        workspace: "Work".into(),
        marker: "✦".into(),
        detail: "main".into(),
        selected: false,
    };
    assert_eq!(
        overview_place(&facts, &session, entry(&state, &session.id)),
        "This Mac · api · main · claude"
    );
    session.id = ChatRef::new(Some("remote"), "same");
    assert_eq!(
        overview_place(&facts, &session, entry(&state, &session.id)),
        "Build machine · repo · main · pi"
    );
    assert_eq!(
        overview_place(&facts, &session, None),
        "Build machine · Work · main"
    );
}

#[gpui::test]
fn n13_overview_groups_idle_fold_and_live_navigation(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (state, mut facts) = fixture();
    for (id, marker) in [("first", "●"), ("second", "▶"), ("same", "✦")] {
        facts.open_sessions.push(OpenSession {
            id: ChatRef::local(id),
            title: format!("{id} title"),
            workspace: "Work".into(),
            marker: marker.into(),
            detail: "main".into(),
            selected: false,
        });
    }
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(Rc::new(RefCell::new(state)), "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = observe_preview(&view, cx);
    for width in [480., 1000.] {
        cx.simulate_resize(gpui::size(px(width), px(1200.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let bounds = |cx: &mut VisualTestContext, selector| cx.debug_bounds(selector).unwrap();
        let overview = bounds(cx, "find-overview");
        let fold = bounds(cx, "find-overview-idle");
        let arrow = bounds(cx, "find-overview-idle-part-0");
        let label = bounds(cx, "find-overview-idle-part-1");
        let count = bounds(cx, "find-overview-idle-part-2");
        assert_eq!(fold.left(), overview.left() + px(18.));
        assert_eq!(fold.right(), overview.right() - px(18.));
        assert_eq!(arrow.left(), fold.left() + px(6.));
        assert_eq!(arrow.top(), fold.top() + px(10.));
        assert_eq!(label.left(), arrow.right() + px(8.));
        assert_eq!(count.left(), label.right() + px(8.));
        assert_eq!(fold.bottom(), arrow.bottom() + px(4.));
        assert!(cx.debug_bounds("find-overview-row-2").is_none());
        click("find-overview-idle", cx);
        assert!(view.read_with(cx, |v, _| v.idle_expanded));
        for i in 0..3 {
            let row = bounds(
                cx,
                Box::leak(format!("find-overview-row-{i}").into_boxed_str()),
            );
            let icon = bounds(
                cx,
                Box::leak(format!("find-overview-icon-{i}").into_boxed_str()),
            );
            let title = bounds(
                cx,
                Box::leak(format!("find-overview-title-{i}").into_boxed_str()),
            );
            let meta = bounds(
                cx,
                Box::leak(format!("find-overview-meta-{i}").into_boxed_str()),
            );
            let detail = bounds(
                cx,
                Box::leak(format!("find-overview-detail-{i}").into_boxed_str()),
            );
            let right = bounds(
                cx,
                Box::leak(format!("find-overview-right-{i}").into_boxed_str()),
            );
            assert_eq!(row.left(), overview.left() + px(18.));
            assert_eq!(icon.left(), row.left() + px(10.));
            assert_eq!(title.left(), icon.right() + px(8.));
            assert_eq!(right.right(), row.right() - px(10.));
            assert_eq!(right.top(), title.top());
            assert_eq!(title.top(), row.top() + px(5.));
            assert_eq!(meta.top(), title.bottom() + px(1.));
            assert_eq!(detail.top(), meta.bottom() + px(1.));
            assert_eq!(meta.left(), title.left());
            assert_eq!(detail.left(), title.left());
            assert_eq!(row.bottom(), detail.bottom() + px(5.));
            assert!(meta.right() + px(8.) <= right.left());
        }
        click("find-overview-idle", cx);
        assert!(!view.read_with(cx, |v, _| v.idle_expanded));
    }
    click("find-overview-row-0", cx);
    click("find-overview-row-1", cx);
    click("find-overview-idle", cx);
    click("find-overview-row-2", cx);
    click("find-overview-idle", cx);
    assert_eq!(
        *events.borrow(),
        ["first", "second", "same"].map(|id| FindOutcome::Open {
            id: ChatRef::local(id)
        })
    );
}

#[gpui::test]
fn n13b_summary_folds_match_iced_limits_and_files_emit_local_open(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (mut state, facts) = fixture();
    preview_state(
        &mut state,
        ChatRef::local("first"),
        PreviewData {
            tail: ChatPreview::default(),
            summary: Summary {
                ask: Some(
                    (0..6)
                        .map(|i| format!("ask {i}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                reply: Some(
                    (0..18)
                        .map(|i| format!("reply {i}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                files: vec!["src/main.rs".into()],
                ..Summary::default()
            },
        },
    );
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(Rc::new(RefCell::new(state)), "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = observe_preview(&view, cx);
    cx.simulate_resize(gpui::size(px(1000.), px(1800.)));
    click("find-summary-ask", cx);
    assert!(view.read_with(cx, |v, _| v.ask_expanded));
    click("find-summary-ask", cx);
    assert!(!view.read_with(cx, |v, _| v.ask_expanded));
    click("find-summary-reply", cx);
    assert!(view.read_with(cx, |v, _| v.reply_expanded));
    click("find-summary-reply", cx);
    assert!(!view.read_with(cx, |v, _| v.reply_expanded));
    for (row, label) in [
        ("find-summary-ask", "find-summary-ask-label"),
        ("find-summary-reply", "find-summary-reply-label"),
    ] {
        let row = cx.debug_bounds(row).unwrap();
        let label = cx.debug_bounds(label).unwrap();
        assert_eq!(label.left(), row.left() + px(6.));
    }
    click("find-summary-file-0", cx);
    let file = cx.debug_bounds("find-summary-file-0").unwrap();
    let label = cx.debug_bounds("find-summary-file-label-0").unwrap();
    assert_eq!(label.left(), file.left() + px(6.));
    let fold = cx.debug_bounds("find-preview-conversation").unwrap();
    let arrow = cx.debug_bounds("find-preview-conversation-part-0").unwrap();
    assert_eq!(arrow.left(), fold.left() + px(6.));
    assert_eq!(
        *events.borrow(),
        [FindOutcome::OpenFile("/work/api/src/main.rs".into())]
    );
    assert_eq!(clip_lines("one\ntwo\nthree", 2), ("one\ntwo".into(), true));
    assert_eq!(
        clip_lines(&"é".repeat(201), 4),
        (format!("{}…", "é".repeat(199)), true)
    );
}

#[gpui::test]
fn n12_and_n13d_workspace_and_waiting_actions_are_notice_only(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (mut state, mut facts) = fixture();
    facts.workspaces = vec![
        WorkspaceFacts {
            id: 1,
            name: "Owner".into(),
            chats: vec!["first".into()],
            open: true,
        },
        WorkspaceFacts {
            id: 1,
            name: "Other".into(),
            chats: vec![],
            open: true,
        },
    ];
    facts.open_sessions.push(OpenSession {
        id: ChatRef::local("first"),
        title: "Waiting".into(),
        workspace: "Owner".into(),
        marker: "●".into(),
        detail: "main".into(),
        selected: false,
    });
    preview_state(
        &mut state,
        ChatRef::local("first"),
        ChatPreview::default().into(),
    );
    let state = Rc::new(RefCell::new(state));
    let retained = state.clone();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(state, "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = observe_preview(&view, cx);
    cx.simulate_resize(gpui::size(px(1000.), px(1200.)));
    for selector in [
        "find-workspace-owner",
        "find-workspace-add",
        "find-summary-prompt",
    ] {
        click(selector, cx);
    }
    assert_eq!(
        *events.borrow(),
        [
            FindOutcome::Unavailable("Go to Owner".into()),
            FindOutcome::Unavailable("Add to workspace…".into()),
            // N13d: Iced navigates to the waiting session.
            FindOutcome::Open {
                id: ChatRef::local("first")
            },
        ]
    );
    assert_eq!(
        retained.borrow().selected("tab").unwrap().chat,
        ChatRef::local("first")
    );
    assert!(!view.read_with(cx, |v, _| v.raw_expanded));
    view.update(cx, |v, cx| {
        v.facts.workspaces[0].chats.clear();
        v.facts.open_sessions.clear();
        cx.notify();
    });
    click("find-workspace-make", cx);
    assert_eq!(
        events.borrow().last(),
        Some(&FindOutcome::Unavailable("Make workspace".into()))
    );
}

#[gpui::test]
fn n14_relevant_guard_and_n14a_widen_clicks_preserve_filters(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (mut state, mut facts) = fixture();
    state.reduce(Intent::SetFilter(Filter {
        query: "Title".into(),
        scope: ChatScope::Workspace,
        workspace_root: Some("/work".into()),
        ..Filter::default()
    }));
    state.set_agent_match_counts(None, Some((1, 2)));
    state.set_agent_match_counts(Some("remote".into()), Some((1, 1)));
    let suggestions = widen_suggestions(&state, &facts);
    assert_eq!(
        suggestions
            .iter()
            .map(|c| c.label.as_str())
            .collect::<Vec<_>>(),
        [
            "1 match elsewhere on this machine",
            "1 match on other machines"
        ]
    );
    facts.relevance_available = true;
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            FindSidebar::new(
                Rc::new(RefCell::new(state)),
                "tab".into(),
                facts,
                window,
                cx,
            )
        });
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindSidebar>().unwrap()
    });
    let events = Rc::new(RefCell::new(vec![]));
    cx.update(|_, cx| {
        let captured = events.clone();
        cx.subscribe(&view, move |_, outcome: &FindOutcome, _| {
            captured.borrow_mut().push(outcome.clone())
        })
        .detach();
    });
    cx.simulate_resize(gpui::size(px(600.), px(1800.)));
    click("find-relevant", cx);
    assert!(view.read_with(cx, |v, _| v.relevant));
    click("find-relevant", cx);
    assert!(!view.read_with(cx, |v, _| v.relevant));
    view.update(cx, |v, cx| {
        v.facts.relevance_down = true;
        cx.notify();
    });
    click("find-relevant", cx);
    assert!(!view.read_with(cx, |v, _| v.relevant));
    for selector in ["find-widen-0", "find-widen-1", "find-backfill"] {
        click(selector, cx);
    }
    assert_eq!(
        *events.borrow(),
        [
            FindOutcome::SetScope(ChatScope::Machine),
            FindOutcome::SetScope(ChatScope::Everywhere),
            FindOutcome::Unavailable("Index older chats".into())
        ]
    );
    view.update(cx, |v, cx| {
        v.facts.relevance_available = false;
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("find-relevant").is_none());
}

fn draw_host(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

#[gpui::test]
fn n16_escape_dismisses_file_before_preview_then_returns_to_overview(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h7_tests::fixture(cx);
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(crate::app_menus::ChatsOverviewOpen), cx)
    });
    draw_host(cx);
    let mut item = chat(
        "preview",
        root.path().join("work").to_str().unwrap(),
        ChatBackend::Claude,
    );
    item.dead_cwd = false;
    let owner = cx.read(|cx| shell.read(cx).find_owner(cx));
    shell.update(cx, |shell, cx| {
        shell
            .find_state
            .borrow_mut()
            .reduce(Intent::SourceChanged(None));
        load(&mut shell.find_state.borrow_mut(), None, vec![item]);
        let mut state = shell.find_state.borrow_mut();
        let intent = FindOutcome::Select {
            id: ChatRef::local("preview"),
        }
        .intent(&state, &owner)
        .unwrap();
        let Effect::LoadPreview(stamp) = state.reduce(intent).remove(0) else {
            panic!("load");
        };
        state.reduce(Intent::PreviewFinished {
            stamp,
            result: Ok(ChatPreview::default().into()),
        });
        cx.notify();
    });
    draw_host(cx);
    assert!(cx.debug_bounds("find-centre").is_some());
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.find_outcome(
                &owner,
                &FindOutcome::OpenFile(root.path().join("work/file.txt")),
                window,
                cx,
            )
        })
    });
    draw_host(cx);
    assert!(cx.debug_bounds("close-file-viewer").is_some());
    cx.simulate_keystrokes("escape");
    draw_host(cx);
    assert!(cx.debug_bounds("close-file-viewer").is_none());
    assert!(cx.read(|cx| {
        shell
            .read(cx)
            .find_state
            .borrow()
            .selected(&owner)
            .is_some()
    }));
    cx.simulate_keystrokes("escape");
    draw_host(cx);
    assert!(cx.read(|cx| {
        shell
            .read(cx)
            .find_state
            .borrow()
            .selected(&owner)
            .is_none()
    }));
    assert!(cx.debug_bounds("find-overview").is_some());
}

fn tree_snapshot(root: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut entries = vec![];
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            entries.extend(tree_snapshot(&path));
        } else {
            match std::fs::read(&path) {
                Ok(bytes) => entries.push((path, bytes)),
                // A writer's temp file renamed away between listing and read.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("read {}: {error}", path.display()),
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

/// The tree once background writers (preview temp files, index loads) have
/// gone quiet: two snapshots 200 ms apart agree, within a 30 s deadline.
fn settled_tree_snapshot(root: &std::path::Path) -> Vec<(PathBuf, Vec<u8>)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let first = tree_snapshot(root);
        std::thread::sleep(std::time::Duration::from_millis(200));
        let second = tree_snapshot(root);
        if first == second {
            return second;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the preview tree never settled"
        );
    }
}

#[gpui::test]
fn pw_notices_do_not_write_or_create_a_process_or_session(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h7_tests::fixture(cx);
    cx.update(|window, cx| {
        window.dispatch_action(Box::new(crate::app_menus::ChatsOverviewOpen), cx)
    });
    draw_host(cx);
    let before = settled_tree_snapshot(root.path());
    let sessions = cx.read(|cx| {
        shell
            .read(cx)
            .workspaces
            .iter()
            .map(|w| w.sessions.len())
            .sum::<usize>()
    });
    let owner = cx.read(|cx| shell.read(cx).find_owner(cx));
    for label in [
        "Resume as Session",
        "Resume as Chat",
        "Open Chat",
        "Recreate directory & resume",
        "Go to Owner",
        "Make workspace",
        "Add to workspace…",
        "Add its coordinator to workspace…",
        "Other",
        "Go to prompt",
        "Index older chats",
    ] {
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell.find_outcome(&owner, &FindOutcome::Unavailable(label.into()), window, cx)
            })
        });
        draw_host(cx);
        cx.read(|cx| {
            let shell = shell.read(cx);
            assert_eq!(
                shell.owner.read(cx).error.as_deref(),
                Some(format!("{label} · not available in preview").as_str())
            );
            assert_eq!(
                shell
                    .workspaces
                    .iter()
                    .map(|w| w.sessions.len())
                    .sum::<usize>(),
                sessions
            );
            assert!(
                shell
                    .workspaces
                    .iter()
                    .all(|w| w.panes.values().all(|p| p.read(cx).session.is_none()))
            );
        });
    }
    assert_eq!(settled_tree_snapshot(root.path()), before);
}

#[test]
fn summary_reads_whole_claude_transcript_and_excludes_failed_edits() {
    let dir = tempfile::tempdir_in("/private/tmp").unwrap();
    let path = dir.path().join("chat.jsonl");
    let lines = [
        serde_json::json!({"type":"user","message":{"content":"original request"}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Write","input":{"file_path":"old.rs"}}]}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"b","name":"Edit","input":{"file_path":"failed.rs"}}]}}),
        serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b","is_error":true}]}}),
        serde_json::json!({"type":"user","isMeta":true,"message":{"content":"ignore me"}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}),
    ].map(|v| v.to_string()).join("\n");
    std::fs::write(&path, &lines).unwrap();
    let data = load_preview_data(&path, ChatBackend::Claude).unwrap();
    assert_eq!(data.summary.ask.as_deref(), Some("original request"));
    assert_eq!(data.summary.reply.as_deref(), Some("done"));
    assert_eq!(data.summary.files, ["old.rs"]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), lines);
}

#[test]
fn n14_confidence_choice_and_source_guard_match_iced() {
    let (mut state, _) = fixture();
    let old = rank_key(&state).unwrap();
    let mut filter = state.filter().clone();
    filter.query = "first".into();
    state.reduce(Intent::SetFilter(filter));
    assert_ne!(rank_key(&state).as_ref(), Some(&old));
}

#[gpui::test]
fn n14_toggle_restores_recency_and_confident_order_keeps_adjacent_repo_groups(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (state, mut facts) = fixture();
    facts.relevance_available = true;
    let key = rank_key(&state).unwrap();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            let mut sidebar = FindSidebar::new(
                Rc::new(RefCell::new(state)),
                "tab".into(),
                facts,
                window,
                cx,
            );
            sidebar.relevance.result = Some((
                key,
                vec![
                    "pi:same".into(),
                    "codex:second".into(),
                    "claude:first".into(),
                ],
                true,
            ));
            sidebar
        });
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindSidebar>().unwrap()
    });
    let order = |view: &FindSidebar| {
        let state = view.state.borrow();
        let rank = view.shown_rank(rank_key(&state).as_ref());
        chats(rows_ordered(&state, "tab", &view.facts, &view.folds, rank))
            .into_iter()
            .map(|r| r.id.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        view.read_with(cx, |v, _| order(v)),
        ["first", "same", "second"]
    );
    click("find-relevant", cx);
    assert_eq!(
        view.read_with(cx, |v, _| order(v)),
        ["same", "second", "first"]
    );
    view.update(cx, |v, _| {
        v.relevance.in_flight = true;
        let ids = std::mem::take(&mut v.relevance.result.as_mut().unwrap().0.ids);
        assert_eq!(order(v), ["same", "second", "first"], "same search");
        let key = &mut v.relevance.result.as_mut().unwrap().0;
        let text = std::mem::replace(&mut key.text, "previous text".into());
        assert_eq!(order(v), ["first", "same", "second"], "new text");
        let key = &mut v.relevance.result.as_mut().unwrap().0;
        key.text = text;
        key.ids = ids;
        v.relevance.in_flight = false;
    });
    click("find-relevant", cx);
    assert_eq!(
        view.read_with(cx, |v, _| order(v)),
        ["first", "same", "second"]
    );
    view.update(cx, |v, cx| {
        v.relevance.result.as_mut().unwrap().2 = false;
        cx.notify();
    });
    click("find-relevant", cx);
    assert_eq!(
        view.read_with(cx, |v, _| order(v)),
        ["first", "same", "second"]
    );
}

#[gpui::test]
fn n13_non_targets_are_disabled_and_remote_changed_files_are_text(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (state, mut facts) = fixture();
    facts
        .running_remote
        .push(ChatRef::new(Some("remote"), "missing"));
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(Rc::new(RefCell::new(state)), "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = observe_preview(&view, cx);
    click("find-overview-remote-0", cx);
    let remote = cx.debug_bounds("find-overview-remote-0").unwrap();
    let icon = cx.debug_bounds("find-overview-remote-icon-0").unwrap();
    let title = cx.debug_bounds("find-overview-remote-title-0").unwrap();
    assert_eq!(icon.left(), remote.left() + px(10.));
    assert_eq!(title.left(), icon.right() + px(8.));
    assert!(events.borrow().is_empty());
    view.update(cx, |v, cx| {
        preview_state(
            &mut v.state.borrow_mut(),
            ChatRef::new(Some("remote"), "same"),
            PreviewData {
                tail: ChatPreview::default(),
                summary: Summary {
                    files: vec!["src/lib.rs".into()],
                    ..Summary::default()
                },
            },
        );
        cx.notify();
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("find-summary-file-0").is_none());
}

#[gpui::test]
fn find_ranking_off_shown(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (state, facts) = fixture();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            FindSidebar::new(
                Rc::new(RefCell::new(state)),
                "tab".into(),
                facts,
                window,
                cx,
            )
        });
        gpui_component::Root::new(view, window, cx)
    });
    cx.update(|_, cx| {
        cx.set_global(LocalRanking(pb::FindRankingState {
            present: false,
            state: "key_missing".into(),
        }))
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindSidebar>().unwrap()
    });
    assert_eq!(
        view.read_with(cx, |view, _| view.ranking_status),
        Some("Ranking off: add the ranking key in Settings")
    );
    draw_host(cx);
    assert!(cx.debug_bounds("find-ranking-status").is_some());
}

#[gpui::test]
fn n10_n11_and_n12b_child_controls_emit_exact_notice_labels(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (state, facts) = fixture();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(Rc::new(RefCell::new(state)), "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = observe_preview(&view, cx);
    cx.simulate_resize(gpui::size(px(1000.), px(1400.)));
    for (remote, dead, child, label) in [
        (false, true, false, "Recreate directory & resume"),
        (true, false, false, "Open Chat"),
        (false, false, true, "Resume as Session"),
    ] {
        view.update(cx, |v, cx| {
            let machine = remote.then(|| "remote".to_string());
            let mut item = chat("action", "/fixture", ChatBackend::Claude);
            item.dead_cwd = dead;
            item.root_id = child.then(|| "coordinator".to_string());
            let id = ChatRef::new(machine.as_deref(), "action");
            let mut state = v.state.borrow_mut();
            state.reduce(Intent::SourceChanged(machine.clone()));
            load(&mut state, machine, vec![item]);
            preview_state(&mut state, id.clone(), ChatPreview::default().into());
            v.facts.running_remote = if remote { vec![id] } else { vec![] };
            v.facts.workspaces = vec![WorkspaceFacts {
                id: 1,
                name: "Target".into(),
                chats: vec![],
                open: true,
            }];
            cx.notify();
        });
        click("find-preview-action-0", cx);
        assert_eq!(
            events.borrow().last(),
            Some(&FindOutcome::Unavailable(label.into()))
        );
        if child {
            click("find-workspace-add", cx);
            assert_eq!(
                events.borrow().last(),
                Some(&FindOutcome::Unavailable(
                    "Add its coordinator to workspace…".into()
                ))
            );
        }
    }
}

#[gpui::test]
fn live_find_mounts_unopened_chat_and_work_reuses_it(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let directory = tempfile::tempdir_in("/private/tmp").unwrap();
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][0]["dir"] = serde_json::json!(directory.path());
        file["workspaces"][0]["tabs"][0]["dir"] = serde_json::json!(directory.path());
    });
    let id = format!(
        "unopened-{}",
        root.path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace('.', "")
    );
    cx.update(|window, cx| {
        let services = gitterm_core::preview::service::ServiceContext::production(
            &root.path().join("iced"),
            "find-resume-test",
        )
        .unwrap();
        crate::chat::policy::install_live(services, cx).unwrap();
        shell.update(cx, |shell, cx| {
            load(
                &mut shell.find_state.borrow_mut(),
                None,
                vec![chat(
                    &id,
                    directory.path().to_str().unwrap(),
                    ChatBackend::Claude,
                )],
            );
            let before = shell.active(cx).sessions.len();
            let owner = shell.find_owner(cx);
            shell.find_outcome(
                &owner,
                &FindOutcome::Resume {
                    id: ChatRef::local(&id),
                    mode: ResumeMode::Chat,
                },
                window,
                cx,
            );
            assert_eq!(shell.active(cx).sessions.len(), before + 1);
            let session = shell.active(cx).active_session.unwrap();
            let pane = shell.active(cx).panes[&crate::session_pane_id(session)].read(cx);
            let crate::pane::PaneContent::PreviewChat(view) = &pane.content else {
                panic!("Live pane not mounted")
            };
            assert!(view.read(cx).matches_chat(&id));
            let workspace = shell.active(cx).workspace.id;
            shell.select_work_chat(workspace.token(), &id, window, cx);
            assert_eq!(shell.active(cx).sessions.len(), before + 1);
            assert_eq!(shell.active(cx).active_session, Some(session));
        });
    });
    cx.run_until_parked();
}

#[gpui::test]
fn find_sidebar_remote_resume_keeps_machine_routing_without_local_directory_checks(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][1]["location"] = serde_json::json!({
            "kind":"remote_agent", "remote_id":"placeholder-remote",
            "workspace_id":"placeholder", "root":"/remote/placeholder"
        });
    });
    cx.update(|window, cx| {
        crate::chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                &root.path().join("iced"),
                "remote-find-resume-test",
            )
            .unwrap(),
            cx,
        )
        .unwrap();
        shell.update(cx, |shell, cx| {
            let owner = shell.find_owner(cx);
            for (machine, expected) in [
                (
                    "placeholder-missing",
                    "no config for remote placeholder-missing",
                ),
                (
                    "placeholder-remote",
                    "no config for remote placeholder-remote",
                ),
            ] {
                let id = ChatRef {
                    remote_id: Some(machine.into()),
                    id: "placeholder-chat".into(),
                };
                load(
                    &mut shell.find_state.borrow_mut(),
                    id.remote_id.clone(),
                    vec![chat(
                        &id.id,
                        "/remote/placeholder/absent",
                        ChatBackend::Claude,
                    )],
                );
                shell.find_outcome(
                    &owner,
                    &FindOutcome::Resume {
                        id,
                        mode: ResumeMode::Chat,
                    },
                    window,
                    cx,
                );
                let error = shell.owner.read(cx).error.as_deref().unwrap();
                assert!(error.contains(expected), "{error}");
            }
        });
    });
}

#[gpui::test]
fn find_sidebar_live_resume_buttons_and_owner_emit_actions(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    cx.update(|cx| {
        crate::chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                root.path(),
                "find-controls",
            )
            .unwrap(),
            cx,
        )
        .unwrap()
    });
    let (mut state, mut facts) = fixture();
    facts.workspaces = vec![WorkspaceFacts {
        id: 1,
        name: "Owner".into(),
        chats: vec!["first".into()],
        open: true,
    }];
    preview_state(
        &mut state,
        ChatRef::local("first"),
        ChatPreview::default().into(),
    );
    let (window_root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(Rc::new(RefCell::new(state)), "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = window_root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = observe_preview(&view, cx);
    cx.simulate_resize(gpui::size(px(1000.), px(1400.)));
    click("find-preview-action-0", cx);
    click("find-preview-action-1", cx);
    click("find-workspace-owner", cx);
    view.update(cx, |view, cx| {
        let mut dead = chat("first", "/tmp/deleted", ChatBackend::Claude);
        dead.dead_cwd = true;
        let mut state = view.state.borrow_mut();
        state.reduce(Intent::SourceChanged(None));
        load(&mut state, None, vec![dead]);
        preview_state(
            &mut state,
            ChatRef::local("first"),
            ChatPreview::default().into(),
        );
        cx.notify();
    });
    click("find-preview-action-0", cx);
    assert_eq!(
        *events.borrow(),
        [
            FindOutcome::Resume {
                id: ChatRef::local("first"),
                mode: ResumeMode::Session
            },
            FindOutcome::Resume {
                id: ChatRef::local("first"),
                mode: ResumeMode::Chat
            },
            FindOutcome::GoToChatOwner {
                id: ChatRef::local("first")
            },
            FindOutcome::Resume {
                id: ChatRef::local("first"),
                mode: ResumeMode::RecreateDirectory
            },
        ]
    );
}

#[gpui::test]
fn find_sidebar_preview_refuses_resume_owner_and_index_without_writes(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_catalog(cx, false);
    let before = std::fs::read(root.path().join("iced/workspaces.json")).unwrap();
    shell.update_in(cx, |shell, window, cx| {
        let sessions: usize = shell.workspaces.iter().map(|w| w.sessions.len()).sum();
        let owner = shell.find_owner(cx);
        for action in [
            FindOutcome::Resume {
                id: ChatRef::local("saved-chat"),
                mode: ResumeMode::Session,
            },
            FindOutcome::Resume {
                id: ChatRef::local("saved-chat"),
                mode: ResumeMode::Chat,
            },
            FindOutcome::Resume {
                id: ChatRef::local("saved-chat"),
                mode: ResumeMode::RecreateDirectory,
            },
            FindOutcome::GoToChatOwner {
                id: ChatRef::local("saved-chat"),
            },
            FindOutcome::IndexOlderChats,
        ] {
            shell.find_outcome(&owner, &action, window, cx);
            assert!(
                shell
                    .owner
                    .read(cx)
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("not available in preview")
            );
            assert_eq!(
                shell
                    .workspaces
                    .iter()
                    .map(|w| w.sessions.len())
                    .sum::<usize>(),
                sessions
            );
        }
    });
    assert_eq!(
        std::fs::read(root.path().join("iced/workspaces.json")).unwrap(),
        before
    );
    assert!(!root.path().join("iced/chat-meta").exists());
}

#[gpui::test]
fn find_sidebar_live_index_control_emits_index(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    cx.update(|cx| {
        crate::chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                root.path(),
                "find-index-control",
            )
            .unwrap(),
            cx,
        )
        .unwrap()
    });
    let (state, facts) = fixture();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            FindSidebar::new(
                Rc::new(RefCell::new(state)),
                "tab".into(),
                facts,
                window,
                cx,
            )
        });
        gpui_component::Root::new(view, window, cx)
    });
    let view = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindSidebar>().unwrap()
    });
    let events = Rc::new(RefCell::new(vec![]));
    cx.update(|_, cx| {
        let events = events.clone();
        cx.subscribe(&view, move |_, outcome: &FindOutcome, _| {
            events.borrow_mut().push(outcome.clone())
        })
        .detach();
    });
    click("find-backfill", cx);
    assert_eq!(*events.borrow(), [FindOutcome::IndexOlderChats]);
    view.update_in(cx, |view, window, cx| {
        let mut facts = view.facts.clone();
        facts.indexing_older = true;
        view.refresh(facts, window, cx);
    });
    click("find-backfill", cx);
    assert_eq!(*events.borrow(), [FindOutcome::IndexOlderChats]);
    view.update_in(cx, |view, window, cx| {
        let mut facts = view.facts.clone();
        facts.indexing_older = false;
        facts.indexing_note = Some("Indexed placeholder chats".into());
        view.refresh(facts, window, cx);
    });
    click("find-backfill", cx);
    assert!(cx.debug_bounds("find-backfill-note").is_some());
    assert_eq!(
        *events.borrow(),
        [FindOutcome::IndexOlderChats, FindOutcome::IndexOlderChats]
    );
}

pub(crate) fn load_local_fixture(state: &mut State, id: &str, title: &str) {
    let mut entry = chat(id, "/fixture/folder", ChatBackend::Claude);
    entry.title = title.into();
    load(state, None, vec![entry]);
}

#[gpui::test]
fn remaining_find_workspace_picker_emits_live_make_and_add_coordinator(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    cx.update(|cx| {
        crate::chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                root.path(),
                "remaining-find-controls",
            )
            .unwrap(),
            cx,
        )
        .unwrap()
    });
    let (mut state, mut facts) = fixture();
    facts.workspaces = vec![WorkspaceFacts {
        id: 7,
        name: "Target".into(),
        chats: vec![],
        open: true,
    }];
    preview_state(
        &mut state,
        ChatRef::local("first"),
        ChatPreview::default().into(),
    );
    let (root_view, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| FindPreview::new(Rc::new(RefCell::new(state)), "tab".into(), facts));
        gpui_component::Root::new(view, window, cx)
    });
    let view = root_view.read_with(cx, |root, _| {
        root.view().clone().downcast::<FindPreview>().unwrap()
    });
    let events = observe_preview(&view, cx);
    cx.simulate_resize(gpui::size(px(1000.), px(1400.)));
    click("find-workspace-make", cx);
    assert_eq!(
        events.borrow().last(),
        Some(&FindOutcome::MakeWorkspace {
            id: ChatRef::local("first")
        })
    );
    view.update(cx, |view, cx| {
        let mut entry = chat("child", "/fixture", ChatBackend::Claude);
        entry.root_id = Some("first".into());
        let mut state = view.state.borrow_mut();
        state.reduce(Intent::SourceChanged(None));
        load(&mut state, None, vec![entry]);
        preview_state(
            &mut state,
            ChatRef::local("child"),
            ChatPreview::default().into(),
        );
        cx.notify();
    });
    click("find-workspace-add", cx);
    click("find-workspace-target-7", cx);
    assert_eq!(
        events.borrow().last(),
        Some(&FindOutcome::AddToWorkspace {
            id: ChatRef::local("child"),
            workspace: 7
        })
    );
}

#[gpui::test]
fn remaining_find_add_coordinator_live_saved_json_matches_iced_and_preview_refuses(
    cx: &mut TestAppContext,
) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][0]["workspace_uid"] = "fixture-first".into();
        file["workspaces"][1]["workspace_uid"] = "fixture-second".into();
        file["workspaces"][0]["future_workspace"] = true.into();
        file["workspaces"][1]["tabs"][1]["session_uid"] = "coordinator-tab".into();
        file["workspaces"][1]["tabs"][1]["future_tab"] = "keep".into();
    });
    let path = root.path().join("iced/workspaces.json");
    let before = std::fs::read(&path).unwrap();
    let request = FindOutcome::AddToWorkspace {
        id: ChatRef::local("child"),
        workspace: 1,
    };
    cx.update(|window, cx| {
        shell.update(cx, |s, cx| {
            let mut entry = chat("child", "/fixture/work", ChatBackend::Claude);
            entry.root_id = Some("saved-chat".into());
            load(&mut s.find_state.borrow_mut(), None, vec![entry]);
            let owner = s.find_owner(cx);
            s.find_outcome(&owner, &request, window, cx);
        })
    });
    cx.run_until_parked();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let mut expected: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&before).unwrap();
    gitterm_core::work::summary::assign_chat(
        expected
            .workspaces
            .iter_mut()
            .enumerate()
            .map(|(i, w)| (i == 0, &mut w.chats)),
        "saved-chat",
    );
    let moved = expected.workspaces[1].tabs.remove(1);
    expected.workspaces[0].tabs.push(moved);
    expected.workspaces[0].active_tab = Some(1);
    expected.workspaces[1].active_tab = Some(1);
    expected.active_workspace = 0;
    cx.update(|window, cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(
            gitterm_core::desktop_store::DesktopStore::open(&root.path().join("iced")).unwrap(),
        ));
        crate::chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                &root.path().join("iced"),
                "remaining-add",
            )
            .unwrap(),
            cx,
        )
        .unwrap();
        shell.update(cx, |s, cx| {
            let owner = s.find_owner(cx);
            s.find_outcome(&owner, &request, window, cx);
        });
    });
    cx.run_until_parked();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved, serde_json::to_value(&expected).unwrap());
    cx.read(|cx| {
        let shell = shell.read(cx);
        let target = &shell.workspaces[0];
        assert!(
            target
                .sessions
                .iter()
                .any(|s| shell.find_conversation(target, s, cx)
                    == Some(ChatRef::local("saved-chat")))
        );
        assert!(
            shell.workspaces[1]
                .sessions
                .iter()
                .all(|s| shell.find_conversation(&shell.workspaces[1], s, cx)
                    != Some(ChatRef::local("saved-chat")))
        );
    });
}

#[test]
fn remaining_find_summary_transcript_plan_projection_equals_iced_read_only() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("fixture.jsonl");
    let source=[
        serde_json::json!({"type":"user","message":{"content":"Implement the example"}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"todo","name":"TodoWrite","input":{"todos":[{"content":"Read","status":"completed"},{"content":"Implement","status":"in_progress"},{"content":"Test","status":"pending"}]}}]}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"edit","name":"Write","input":{"file_path":"src/example.rs"}}]}}),
    ].map(|v|v.to_string()).join("\n");
    std::fs::write(&path, &source).unwrap();
    let expected = digest::digest(
        &gitterm_core::chat::history::parse_claude_transcript(&source)
            .into_iter()
            .map(gitterm_core::chat::state::AgentEvent::from)
            .collect::<Vec<_>>(),
    );
    let data = load_preview_data(&path, ChatBackend::Claude).unwrap();
    assert_eq!(data.summary, Summary::from_digest(expected));
    assert_eq!(data.summary.todos.len(), 3);
    assert_eq!(data.summary.todos[1].text, "Implement");
    assert_eq!(std::fs::read_to_string(path).unwrap(), source);
}

#[gpui::test]
fn remaining_find_live_and_preview_project_steps_children_cost_plan_and_waiting_like_iced(
    cx: &mut TestAppContext,
) {
    let _app = crate::test_app::Cleanup::new(cx);
    use gitterm_core::chat::{
        state::AgentEvent,
        types::{HarnessEvent, ItemKind, RuntimeRequestKind, TurnStatus},
    };
    let (root, shell, cx) = crate::h2_tests::fixture_catalog(cx, false);
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.select_workspace_id(crate::WorkspaceId::fixture(2), window, cx)
        })
    });
    cx.run_until_parked();
    let chat_view = cx.read(|cx| {
        let shell = shell.read(cx);
        shell
            .workspaces
            .iter()
            .flat_map(|w| w.panes.values())
            .find_map(|pane| match &pane.read(cx).content {
                crate::pane::PaneContent::PreviewChat(view)
                    if view.read(cx).matches_chat("saved-chat") =>
                {
                    Some(view.clone())
                }
                _ => None,
            })
            .unwrap()
    });
    let events = vec![
        HarnessEvent::TurnCompleted {
            status: TurnStatus::Completed,
            cost_usd: Some(0.25),
            usage: serde_json::Value::Null,
            rate_limit: None,
        },
        HarnessEvent::TurnStarted {
            session_id: Some("saved-chat".into()),
            model: Some("example-model".into()),
        },
        HarnessEvent::ItemStarted {
            id: "todo".into(),
            kind: ItemKind::ToolCall {
                name: "TodoWrite".into(),
                input: serde_json::json!({"todos":[{"content":"Read","status":"completed"},{"content":"Implement","status":"in_progress"}]}),
            },
        },
        HarnessEvent::ItemStarted {
            id: "agent".into(),
            kind: ItemKind::ToolCall {
                name: "Agent".into(),
                input: serde_json::json!({"description":"Check example","prompt":"Inspect the fixture"}),
            },
        },
        HarnessEvent::ItemStarted {
            id: "bash".into(),
            kind: ItemKind::ToolCall {
                name: "Bash".into(),
                input: serde_json::json!({"command":"cargo test example"}),
            },
        },
    ];
    for event in &events {
        chat_view.update(cx, |view, cx| {
            let stamp = view.runtime_source();
            view.receive_runtime_event(
                &stamp,
                gitterm_core::chat::runtime::RuntimeEvent::Harness(event.clone()),
                cx,
            );
        });
    }
    cx.run_until_parked();
    let facts = cx.read(|cx| shell.read(cx).find_facts(cx));
    let projected = facts
        .overview
        .chats
        .iter()
        .find(|c| c.chat.as_ref() == Some(&ChatRef::local("saved-chat")))
        .unwrap();
    let input = events
        .iter()
        .cloned()
        .map(AgentEvent::Harness)
        .collect::<Vec<_>>();
    let iced = overview::conversation_activity(&input, Some(std::path::Path::new("/fixture/work")));
    assert_eq!(projected.step, iced.step);
    assert_eq!(projected.cost_usd, iced.cost_usd);
    assert_eq!(projected.model, iced.model);
    assert_eq!(projected.children.len(), iced.subagents.len());
    assert_eq!(projected.children[0].label, iced.subagents[0].label);
    assert!(projected.turn_started_at.is_some());
    let groups = overview_groups(&facts.overview, std::time::SystemTime::now());
    let working = &groups[1].rows;
    assert!(
        working
            .iter()
            .any(|r| r.title == "Check example" && r.indent)
    );
    let row = working.iter().find(|r| r.title == projected.title).unwrap();
    assert!(row.right.contains("$0.25"));
    assert!(row.right.contains('s'));
    let waiting = HarnessEvent::RuntimeRequest {
        request_id: "permission".into(),
        tool_use_id: "bash".into(),
        kind: RuntimeRequestKind::Permission {
            tool_name: "Bash".into(),
            input: serde_json::json!({"command":"cargo test example"}),
            suggestions: vec![],
            decision_reason: None,
        },
    };
    chat_view.update(cx, |view, cx| {
        let stamp = view.runtime_source();
        view.receive_runtime_event(
            &stamp,
            gitterm_core::chat::runtime::RuntimeEvent::Harness(waiting.clone()),
            cx,
        );
    });
    cx.run_until_parked();
    let preview_facts = cx.read(|cx| shell.read(cx).find_facts(cx));
    let summary = &preview_facts
        .digests
        .iter()
        .find(|(id, _)| id.id == "saved-chat")
        .unwrap()
        .1;
    let mut input = input;
    input.push(AgentEvent::Harness(waiting));
    assert_eq!(summary, &digest::digest(&input));
    assert_eq!(summary.todos.len(), 2);
    assert_eq!(
        summary.waiting,
        [digest::WaitingAsk::Permission {
            tool: "Bash".into(),
            detail: Some("cargo test example".into())
        }]
    );
    let before = settled_tree_snapshot(root.path());
    cx.update(|_, cx| {
        crate::chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                &root.path().join("iced"),
                "remaining-find-reads",
            )
            .unwrap(),
            cx,
        )
        .unwrap()
    });
    let live_facts = cx.read(|cx| shell.read(cx).find_facts(cx));
    assert_eq!(live_facts.overview, preview_facts.overview);
    assert_eq!(live_facts.digests, preview_facts.digests);
    assert_eq!(settled_tree_snapshot(root.path()), before);
}

#[gpui::test]
fn find_sidebar_resume_recorded_acp_without_claude_index(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let directory = tempfile::tempdir_in("/private/tmp").unwrap();
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][1]["tabs"][1]["dir"] = serde_json::json!(directory.path());
        file["workspaces"][1]["tabs"][1]["agent_config"] = serde_json::json!({
            "backend":"acp", "agent":"gemini", "model":"placeholder-retired-model"
        });
        // Live restores background tabs too; keep this unrelated Claude claim
        // distinct from other parallel fixtures that use `missing-chat`.
        file["workspaces"][1]["tabs"][2]["chat_session_id"] =
            serde_json::json!("placeholder-find-acp-background");
    });
    cx.update(|window, cx| {
        let lock = std::sync::Arc::new(
            crate::task_host::HostLock::acquire(&root.path().join("iced")).unwrap(),
        );
        let desktop = crate::workspace_config::live_desktop_store(lock).unwrap();
        cx.set_global(crate::workspace_config::LiveWorkspaces(desktop));
        crate::chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(
                &root.path().join("iced"),
                "find-acp-resume-test",
            )
            .unwrap(),
            cx,
        )
        .unwrap();
        shell.update(cx, |shell, cx| {
            // Keep the recorded DTO while simulating a tab that is not mounted.
            let state = shell
                .workspaces
                .iter_mut()
                .find(|state| state.workspace.id == crate::WorkspaceId::fixture(2))
                .unwrap();
            let session = state.sessions.remove(1);
            state.panes.remove(&crate::session_pane_id(session.id));
            let owner = shell.find_owner(cx);
            shell.find_outcome(
                &owner,
                &FindOutcome::Resume {
                    id: ChatRef::local("saved-chat"),
                    mode: ResumeMode::Chat,
                },
                window,
                cx,
            );
            assert!(
                shell.owner.read(cx).error.is_none(),
                "{:?}",
                shell.owner.read(cx).error
            );
            let state = shell.active(cx);
            assert_eq!(state.workspace.id, crate::WorkspaceId::fixture(2));
            let pane = state.panes[&crate::session_pane_id(state.active_session.unwrap())].read(cx);
            let crate::pane::PaneContent::PreviewChat(chat) = &pane.content else {
                panic!("recorded ACP chat did not reach the native pane")
            };
            assert!(chat.read(cx).matches_chat("saved-chat"));
            assert_eq!(
                chat.read(cx).config().backend(),
                gitterm_core::chat::types::AgentBackend::Acp(
                    gitterm_core::chat::types::AcpAgent::Gemini
                )
            );
        });
    });
    let desktop = cx.read(|cx| {
        cx.global::<crate::workspace_config::LiveWorkspaces>()
            .0
            .clone()
    });
    desktop.drain().wait().unwrap();
    cx.run_until_parked();
    let saved: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(root.path().join("iced/workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(saved.active_workspace, 1);
    assert_eq!(saved.workspaces[1].active_tab, Some(1));
    cx.read(|cx| assert!(shell.read(cx).owner.read(cx).error.is_none()));
}

// Shared by the host-mirror tests so they exercise the actual Find projection and controls.
pub(crate) fn install_running_remote_chat(
    shell: &mut crate::Shell,
    remote: &str,
    running: gitterm_core::remote::client::RunningClaudeChat,
) -> ChatRef {
    let id = ChatRef::new(Some(remote), &running.claude_session_id);
    load(
        &mut shell.find_state.borrow_mut(),
        Some(remote.into()),
        vec![chat(&id.id, &running.cwd, ChatBackend::Claude)],
    );
    let workspace_uid = shell
        .remote
        .mirrors
        .catalogs
        .get(remote)
        .and_then(|catalog| catalog.as_ref().ok())
        .and_then(|rows| {
            rows.iter()
                .find(|workspace| workspace.name == running.workspace)
        })
        .and_then(|workspace| workspace.workspace_uid.clone());
    shell.overview_reads.entries.insert(
        id.clone(),
        gitterm_core::remote::find::Row {
            id: format!("claude:{}", id.id),
            chat: chat(&id.id, &running.cwd, ChatBackend::Claude),
            workspace_uid,
            session_uid: Some(running.session_uid.clone()),
            task_ids: vec![],
        },
    );
    shell
        .overview_reads
        .discovered
        .entry(Some(remote.into()))
        .or_default()
        .insert(
            running.session_uid.clone(),
            pb::FindOverviewEvent {
                session_uid: running.session_uid,
                state: "idle".into(),
                running_chat: Some(pb::ChatEntry {
                    id: id.id.clone(),
                    cwd: running.cwd,
                    backend: "claude".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    id
}

pub(crate) fn shell_preview_actions(
    shell: &crate::Shell,
    id: &ChatRef,
    cx: &gpui::App,
) -> (Vec<(String, FindOutcome)>, String) {
    let state = shell.find_state.borrow();
    let (controls, note) = preview_actions(entry(&state, id).unwrap(), id, &shell.find_facts(cx));
    (
        controls.into_iter().map(|c| (c.label, c.outcome)).collect(),
        note,
    )
}

#[gpui::test]
fn find_hidden_sidebar_no_stream(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |_| {});
    let endpoint = crate::local_agent::agent_under(root.path()).unwrap();
    let mut endpoint = endpoint;
    endpoint.endpoint = "http://127.0.0.1:9".into();
    cx.update(|_, cx| {
        cx.set_global(crate::repo_client::FixtureScope(
            gitterm_core::remote::repo::Scope {
                backend: crate::remote_client::fixture_backend(endpoint),
                workspace_uid: "fixture".into(),
            },
            std::sync::Arc::new(tokio::runtime::Runtime::new().unwrap()),
        ));
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.ensure_find_views(window, cx);
        assert_eq!(shell.find_searches.watch_count(), 0);
        shell.open_find_sidebar(window, cx);
        assert_eq!(shell.find_searches.watch_count(), 1);
        shell.update_regions(|regions| regions.sidebar_collapsed = true, cx);
        shell.ensure_find_views(window, cx);
        assert_eq!(shell.find_searches.watch_count(), 0);
    });
}

#[gpui::test]
fn overview_and_preview_keep_open_chat_metadata_through_empty_search(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][0]["tabs"][0]["chat_session_id"] = serde_json::json!("first-fixture");
    });
    let home = root.path().join("home");
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    for (id, cwd, title) in [
        ("first-fixture", "/fixture/folder", "First overview title"),
        ("saved-chat", "/fixture/work", "Second overview title"),
    ] {
        std::fs::write(
            project.join(format!("{id}.jsonl")),
            serde_json::json!({
                "type": "user", "cwd": cwd, "message": {"role": "user", "content": title}
            })
            .to_string(),
        )
        .unwrap();
    }
    let (_runtime, _find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &home,
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.open_find_sidebar(window, cx);
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::SetScope(ChatScope::Machine),
            window,
            cx,
        );
    });
    answered(&shell, cx, None, 2);
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, _| {
            shell
                .overview_reads
                .entries
                .contains_key(&ChatRef::local("first-fixture"))
                && shell
                    .overview_reads
                    .entries
                    .contains_key(&ChatRef::local("saved-chat"))
        })
    });
    let snapshot = shell.read_with(cx, |shell, cx| shell.find_facts(cx).overview);
    let select = |shell: &mut crate::Shell, window: &mut Window, cx: &mut Context<crate::Shell>| {
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::Select {
                id: ChatRef::local("first-fixture"),
            },
            window,
            cx,
        );
    };
    shell.update_in(cx, select);
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            shell
                .find_state
                .borrow()
                .preview(&shell.find_owner(cx))
                .is_some()
        })
    });
    shell.update_in(cx, |shell, window, cx| {
        let owner = shell.find_owner(cx);
        for query in [
            "First overview title",
            "Second overview title",
            "unmatched final query",
        ] {
            shell.find_outcome(&owner, &FindOutcome::SetQuery(query.into()), window, cx);
        }
        assert_eq!(
            shell.find_state.borrow().filtered_entries().len(),
            2,
            "keep the previous page while the current query is unanswered"
        );
    });
    answered(&shell, cx, None, 0);
    shell.read_with(cx, |shell, cx| {
        let state = shell.find_state.borrow();
        let owner = shell.find_owner(cx);
        assert_eq!(
            state.selected_entry(&owner).unwrap().title,
            "First overview title"
        );
        assert_eq!(
            state.preview(&owner).unwrap().messages[0].text,
            "First overview title"
        );
        assert_eq!(shell.find_facts(cx).overview, snapshot);
    });
}

#[gpui::test]
fn find_keeps_stale_rows_and_recovers_on_agent_access(cx: &mut TestAppContext) {
    use search::ExactAccess;
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h4_tests::fixture(cx);
    let (_runtime, find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &root.path().join("home"),
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        shell.open_find_sidebar(window, cx);
        let owner = shell.find_owner(cx);
        shell.find_outcome(
            &owner,
            &FindOutcome::SetScope(ChatScope::Machine),
            window,
            cx,
        );
    });
    answered(&shell, cx, None, 3);
    shell.update(cx, |_, cx| {
        cx.set_global(ExactAccess(Err(search::UNAVAILABLE.into())))
    });
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, _| {
            let state = shell.find_state.borrow();
            state.filtered_entries().len() == 3
                && state
                    .index(&None)
                    .and_then(|index| index.error.as_ref())
                    .is_some_and(|error| error.starts_with("Find results are stale"))
        })
    });
    shell.update(cx, |_, cx| {
        cx.set_global(ExactAccess(Ok(find.backend.clone())))
    });
    wait_find(cx, |cx| {
        shell.read_with(cx, |shell, _| {
            shell
                .find_state
                .borrow()
                .index(&None)
                .is_some_and(|index| index.error.is_none() && index.entries.len() == 3)
        })
    });
}

#[gpui::test]
fn new_work_recents_use_host_scope_after_agent_returns(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h4_tests::fixture(cx);
    let home = root.path().join("home");
    let project = home.join(".claude/projects/fixture");
    let elsewhere = root.path().join("unlisted-repo");
    git2::Repository::init(&elsewhere).unwrap();
    std::fs::write(
        project.join("another-workspace.jsonl"),
        serde_json::json!({
            "type": "user", "cwd": elsewhere,
            "message": {"role": "user", "content": "Use the unlisted checkout"}
        })
        .to_string(),
    )
    .unwrap();
    let (_runtime, find) = attach_find_fixture(
        cx,
        &root.path().join("find-agent"),
        &home,
        Default::default(),
        true,
    );
    shell.update_in(cx, |shell, window, cx| {
        cx.set_global(search::ExactAccess(Err(search::UNAVAILABLE.into())));
        shell.open_new_work_sheet(window, cx);
    });
    draw_host(cx);
    assert!(cx.debug_bounds("workspace-sheet-recent-0").is_none());
    shell.update(cx, |_, cx| {
        cx.set_global(search::ExactAccess(Ok(find.backend.clone())))
    });
    wait_find(cx, |cx| {
        cx.debug_bounds("workspace-sheet-recent-0").is_some()
    });
}
