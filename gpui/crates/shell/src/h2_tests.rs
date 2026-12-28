//! Iced catalog hookups on the headless platform; no real config/harness reads.
use super::*;
use gpui::{TestAppContext, VisualTestContext};

/// Real creation/publication and Work Add repo completion; only the mounted
/// conversation is synthetic. No native app, provider, PTY or remote is started.
#[gpui::test]
fn tru150_add_repo_keeps_new_local_workspace_identity(cx: &mut TestAppContext) {
    const CHILD: &str = "GITTERM_TRU150_ADD_REPO_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "h2_tests::tru150_add_repo_keeps_new_local_workspace_identity",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("GITTERM_V6_CONFIG_DIR", root.path().join("v6"))
            .env("XDG_CONFIG_HOME", root.path().join("xdg"))
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture_with(cx, false, |file| {
        *file = serde_json::json!({"active_workspace":0,"workspaces":[
            {"name":"Existing local","abbrev":"L","dir":"/fixture/local","color":"blue","tabs":[]},
            {"name":"Example host:project","abbrev":"R","dir":"/fixture/remote","color":"green","tabs":[],
             "location":{"kind":"remote_agent","remote_id":"example","workspace_id":"/fixture/remote","root":"/fixture/remote"}},
            {"name":"Parked work","abbrev":"P","dir":"/fixture/parked","color":"pink","active":false,"tabs":[]}
        ]});
    });
    let source = root.path().join("iced");
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&source).unwrap();
    cx.update(|_, cx| cx.set_global(workspace_config::LiveWorkspaces(desktop.clone())));
    // Tear down entities and the desktop writer before deleting their fixture.
    let _cleanup = cleanup;
    shell.update_in(cx, |s, window, cx| {
        // The sheet supplies dirs::home_dir(); pass a fixture home to the same
        // creation action so this test cannot create a real ~/Work directory.
        s.change_live_workspace(
            workspace_config::LiveWorkspaceAction::Create {
                name: "New local work".into(),
                start: Default::default(),
                home: root.path().join("home"),
            },
            sessions::WorkspaceCompletion::Open { created: true },
            window,
            cx,
        );
    });
    let wait = |cx: &mut VisualTestContext, added: bool| {
        for _ in 0..400 {
            cx.run_until_parked();
            if shell.read_with(cx, |s, cx| {
                let owner = s.owner.read(cx);
                !owner.workspace_save_pending
                    && (!added
                        || owner
                            .iced_catalog()
                            .unwrap()
                            .workspaces()
                            .iter()
                            .any(|w| w.name == "New local work" && !w.repos_added.is_empty()))
            }) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("fixture workspace save did not finish");
    };
    wait(cx, false);
    let (workspace, session, pane, chat, home, repositories) =
        shell.update_in(cx, |s, window, cx| {
            // The fixture deliberately refuses the creation action's provider
            // launch; replace only that conversation with read-only history.
            assert_eq!(
                s.owner.read(cx).error.as_deref(),
                Some("Resume chat: Conversation resume not available in preview")
            );
            s.owner.update(cx, |owner, _| owner.error = None);
            let state = s.active(cx);
            let workspace = state.workspace.id;
            assert_eq!(state.workspace.name, "New local work");
            let home =
                std::path::PathBuf::from(&s.owner.read(cx).iced_workspace(workspace).unwrap().dir);
            let session = state.active_session.unwrap();
            let pane = state.panes[&session_pane_id(session)].clone();
            let repositories = state.workspace.repositories.clone();
            let saved = chat::SavedChat {
                uid: "fixture-chat".into(),
                cwd: home.clone(),
                provider: s.owner.read(cx).preview().unwrap().provider(),
                session_id: Some("fixture-conversation".into()),
                records: vec![gitterm_gpui_chat::events::Record {
                    at_ms: None,
                    entry: gitterm_gpui_chat::events::Entry::UserPrompt(
                        "Local conversation".into(),
                    ),
                }],
            };
            let shutdown = s.owner.read(cx).chat_shutdown.clone();
            let chat = cx.new(|cx| chat::ChatPane::history(shutdown, saved, window, cx));
            pane.update(cx, |p, _| {
                p.content = pane::PaneContent::PreviewChat(chat.clone())
            });
            // Keep the picker listing within the fixture, too.
            s.remote
                .homes
                .borrow_mut()
                .insert(None, home.to_string_lossy().into_owned());
            (workspace, session, pane, chat, home, repositories)
        });
    let repo = root.path().join("added-repo");
    git2::Repository::init(&repo).unwrap();
    let repo = repo.canonicalize().unwrap();
    shell.update_in(cx, |s, window, cx| {
        s.repo_outcome(&work_sidebar::WorkSidebarOutcome::AddRepo, window, cx);
        let picker = s.remote.picker.as_ref().unwrap().0.clone();
        picker.update(cx, |_, cx| {
            cx.emit(folder_picker::FolderPickerOutcome::Confirm {
                purpose: workspace_sheet::FolderPickerPurpose::AddRepo(workspace.token()),
                remote_id: None,
                dir: repo.to_string_lossy().into_owned(),
            });
        });
    });
    wait(cx, true);
    draw(cx);
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap()).unwrap();
    assert_eq!(file.workspaces[2].name, "New local work");
    assert_eq!(file.workspaces[2].repos_added, [repo.to_string_lossy()]);
    assert_eq!(
        file.workspaces[2].tabs.len(),
        1,
        "Add repo must not open a tab"
    );
    let labels = shell.read_with(cx, |s, cx| {
        let state = s.active(cx);
        assert!(
            s.owner.read(cx).error.is_none(),
            "{:?}",
            s.owner.read(cx).error
        );
        assert_eq!(s.active_workspace(cx), Some(workspace));
        assert_eq!(state.active_session, Some(session));
        assert_eq!(state.panes[&session_pane_id(session)], pane);
        assert_eq!(state.workspace.repositories, repositories);
        assert!(chat.read(cx).matches_chat("fixture-conversation"));
        assert_eq!(chat.read(cx).cwd(), home);
        // Content above stayed mounted. The title, header and Work lookup must
        // still identify that same local workspace after the real repo save.
        let saved = s.owner.read(cx).iced_workspace(workspace).unwrap();
        assert!(s.active_window_title(cx).contains("New local work"));
        let sidebar = s.work_sidebars[&workspace].read(cx);
        assert_eq!(
            sidebar.workspace_label_and_locality(),
            ("New local work", true)
        );
        (saved.name.clone(), s.strip_input(cx).workspace_name)
    });
    // Exercise the actual desktop writer too. Installing policy starts no
    // services; the history pane stays read-only, and no task host is installed.
    cx.update(|_, cx| {
        chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(&source, "label-test")
                .unwrap(),
            cx,
        )
        .unwrap();
    });
    shell.update_in(cx, |s, _, cx| {
        s.persist_live_selection(workspace, None, cx);
        s.persist_remote_tabs(workspace, cx);
    });
    wait(cx, true);
    desktop.drain().wait().unwrap();
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap()).unwrap();
    let remote_tabs = file.workspaces[1].tabs.len();
    let remote_chat = file.workspaces[1]
        .tabs
        .first()
        .and_then(|tab| tab.chat_session_id.as_deref());
    assert_eq!(
        (
            labels.0.as_str(),
            labels.1.as_str(),
            remote_tabs,
            remote_chat,
            file.active_workspace
        ),
        ("New local work", "New local work", 0, None, 2),
        "Add repo changed catalog/chrome identity while the original chat and repos stayed mounted; a later tab save must not write that chat under the remote identity"
    );

    // Permute both file rows and a remote inventory while panes are still live.
    let (remote, local_token, remote_token) = shell.read_with(cx, |s, cx| {
        let catalog = s.owner.read(cx).iced_catalog().unwrap();
        let remote = catalog
            .open()
            .find(|(_, row)| row.name == "Example host:project")
            .unwrap()
            .0;
        (remote, workspace.token(), remote.token())
    });
    let (order, file) = desktop
        .try_edit_workspaces(|file| {
            let mut remote = file.workspaces.remove(1);
            remote.tabs.push(chat::resume::tab(
                Path::new("/fixture/remote"),
                "remote-caller".into(),
                None,
            ));
            remote.active_tab = Some(0);
            file.workspaces.insert(0, remote);
            let inserted = serde_json::from_value(serde_json::json!({
                "name":"Inserted","abbrev":"I","color":"green","dir":"/fixture/inserted","tabs":[]
            }))
            .unwrap();
            file.workspaces.insert(2, inserted);
            Ok(())
        })
        .wait_ordered()
        .unwrap();
    shell.update_in(cx, |s, window, cx| {
        s.repo_document_saved(&source, (order, file), cx);
        s.mount_remote_folder_browser(remote, window, cx).unwrap();
        let state = s.workspace(remote);
        let id = state.active_session.unwrap();
        state.panes[&session_pane_id(id)].update(cx, |pane, _| {
            let mut target = sessions::fresh_target();
            target.session_uid = "remote-caller".into();
            target.task_id = Some("fixture-task".into());
            target.task_session_id = Some("fixture-task-session".into());
            pane.session = Some(target);
        });
    });
    draw(cx);
    shell.read_with(cx, |s, cx| {
        let owner = s.owner.read(cx);
        assert_eq!(owner.resolve_workspace_token(local_token), Some(workspace));
        assert_eq!(owner.resolve_workspace_token(remote_token), Some(remote));
        assert_eq!(
            s.workspace(workspace).panes[&session_pane_id(session)],
            pane
        );
        assert_eq!(s.active_workspace(cx), Some(workspace));
        assert_eq!(s.strip_input(cx).workspace_name, "New local work");
        assert!(s.active_window_title(cx).contains("New local work"));
        assert_eq!(
            s.work_sidebars[&workspace]
                .read(cx)
                .workspace_label_and_locality(),
            ("New local work", true)
        );
        let roster = s.task_panes(cx);
        let task = roster
            .iter()
            .find(|row| row.task_id == "fixture-task")
            .unwrap();
        assert_eq!(task.session.workspace, "Example host:project");
    });
    shell.update_in(cx, |s, _, cx| {
        s.save_live_session_edit(
            workspace,
            gitterm_core::workspace_config::DesktopSessionEdit::OpenTabs(vec![chat::resume::tab(
                &home,
                "new-local-caller".into(),
                None,
            )]),
            None,
            cx,
        );
    });
    wait(cx, true);
    shell.update_in(cx, |s, _, cx| {
        s.persist_remote_tabs(remote, cx);
    });
    wait(cx, true);
    shell.update_in(cx, |s, _, cx| {
        s.persist_live_selection(workspace, Some(session), cx)
    });
    desktop.drain().wait().unwrap();
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap()).unwrap();
    let remote_row = file
        .workspaces
        .iter()
        .find(|row| row.name == "Example host:project")
        .unwrap();
    assert_eq!(remote_row.tabs.len(), 1);
    assert_eq!(
        remote_row.tabs[0].session_uid.as_deref(),
        Some("remote-caller")
    );
    assert_eq!(remote_row.tabs[0].task_id.as_deref(), Some("fixture-task"));
    let selected = file
        .workspaces
        .iter()
        .filter(|row| row.active)
        .nth(file.active_workspace)
        .unwrap();
    assert_eq!(selected.name, "New local work");
    assert_eq!(selected.active_tab, Some(0));
    assert!(
        selected
            .tabs
            .iter()
            .any(|tab| tab.session_uid.as_deref() == Some("new-local-caller"))
    );

    shell.update_in(cx, |s, window, cx| {
        s.repo_outcome(
            &work_sidebar::WorkSidebarOutcome::Rename {
                workspace: local_token,
                name: "Renamed local work".into(),
            },
            window,
            cx,
        );
    });
    wait(cx, false);
    draw(cx);
    shell.read_with(cx, |s, cx| {
        let owner = s.owner.read(cx);
        assert_eq!(owner.resolve_workspace_token(local_token), Some(workspace));
        assert_eq!(
            owner.iced_workspace(workspace).unwrap().name,
            "Renamed local work"
        );
        assert_eq!(
            s.workspace(workspace).panes[&session_pane_id(session)],
            pane
        );
        assert_eq!(s.strip_input(cx).workspace_name, "Renamed local work");
    });
}

pub(crate) fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}
pub(crate) fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    draw(cx);
}
fn fixture(cx: &mut TestAppContext) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
    fixture_catalog(cx, false)
}
pub(crate) fn fixture_catalog(
    cx: &mut TestAppContext,
    counts: bool,
) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
    fixture_with(cx, counts, |_| {})
}
/// `edit` changes the fixture's `workspaces.json` document before it is loaded.
pub(crate) fn fixture_with(
    cx: &mut TestAppContext,
    counts: bool,
    edit: impl FnOnce(&mut serde_json::Value),
) -> (tempfile::TempDir, Entity<Shell>, &mut VisualTestContext) {
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    cx.update(|cx| cx.set_global(crate::content::client::FixtureFolders(root.path().into())));
    let source = root.path().join("iced");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("workspaces.json"), r#"{"active_workspace":0,"workspaces":[
        {"name":"Folder","abbrev":"F","dir":"/fixture/folder","color":"blue","tabs":[{"dir":"/fixture/folder","startup_command":"MUST NOT RUN"}]},
        {"name":"Named work","abbrev":"N","dir":"/fixture/work","color":"green","chats":["saved-chat"],"active_tab":1,"tabs":[{"dir":"/fixture/work","startup_command":"MUST NOT RUN"},{"dir":"/fixture/work","tab_kind":"agent","agent_config":{"backend":"claude","model":"default"},"chat_session_id":"saved-chat"},{"dir":"/fixture/work","tab_kind":"agent","agent_config":{"backend":"claude","model":"default"},"chat_session_id":"missing-chat"}]}
    ]}"#).unwrap();
    if counts {
        use gitterm_core::{merge_plan::*, prs::*, tasks::*};
        let path = source.join("workspaces.json");
        let mut file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        file["remote_agents"] = serde_json::json!([{"id":"fixture-mac","name":"Fixture Mac","endpoint":"http://127.0.0.1:1","auth":{"type":"token","token_ref":"fixture"}}]);
        file["workspaces"][0]["tabs"] = serde_json::Value::Array(
            (0..7)
                .map(|n| {
                    serde_json::json!({
                        "dir":"/fixture/folder", "task_id":format!("attention-{n}")
                    })
                })
                .collect(),
        );
        for n in 0..16 {
            file["workspaces"].as_array_mut().unwrap().push(serde_json::json!({
                "name":format!("Parked {n}"),"abbrev":"P","dir":"/fixture/parked","color":"blue","tabs":[],"active":false,
                "chats": if n == 0 {vec!["parked-chat"]} else {vec![]}
            }));
        }
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let mut tasks = TaskStoreDocument::default();
        for n in 0..7 {
            let mut task =
                crate::tasks::fixture_task(&format!("attention-{n}"), "Needs input", "task/input");
            task.workspace.location = WorkspaceLocationIdentity::Local {
                directory: "/fixture/folder".into(),
            };
            task.attention = TaskAttention::raised(
                TaskAttentionReason::RequiresInput,
                &TaskAttention::default(),
                "2026-01-01T00:00:00Z",
            );
            tasks.tasks.push(task);
        }
        std::fs::write(
            source.join("tasks.json"),
            serde_json::to_vec(&tasks).unwrap(),
        )
        .unwrap();
        for (root, number) in [("saved-chat", 1), ("parked-chat", 2)] {
            let plan: MergePlan = serde_json::from_value(serde_json::json!({
                "root_chat_id":root, "entries":[{"repo":"fixture/repo","number":number,"step":1}]
            }))
            .unwrap();
            write_plan(&plans_dir(&source), &plan).unwrap();
        }
        let mut watch = WatchFile::default();
        for number in 1..=2 {
            let mut pr = WatchedPr::new(PrKey::new("fixture/repo", number));
            pr.snapshot.core = Some(PullCore {
                state: Some(PrState::Open),
                ..Default::default()
            });
            pr.news.push(NewsItem {
                key: format!("news-{number}"),
                kind: NewsKind::RequiredChecksPassed,
                text: "checks passed".into(),
                at: "2026-01-01T00:00:00Z".into(),
                dismissed: false,
                told: false,
                approvals_only: false,
            });
            watch.prs.insert(pr.key.id(), pr);
        }
        watch.save(&WatchFile::path_in(&source)).unwrap();
    }
    {
        let path = source.join("workspaces.json");
        let mut file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        edit(&mut file);
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    }
    let mut store = preview::tests::guarded_store(&root.path().join("preview"));
    let model = workspace_config::load_iced_workspaces_from(&mut store, &source);
    let layout = store.guard.as_ref().unwrap().preview().layout();
    store.chats.push(chat::SavedChat {
        uid: "read-only-source".into(),
        cwd: "/fixture/work".into(),
        provider: store.guard.as_ref().unwrap().preview().provider(),
        session_id: Some("saved-chat".into()),
        records: vec![gitterm_gpui_chat::events::Record {
            at_ms: None,
            entry: gitterm_gpui_chat::events::Entry::UserPrompt("Recorded conversation".into()),
        }],
    });
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
        Shell::with_owner(
            Rc::new(data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            window,
            cx,
        )
        .unwrap()
    });
    draw(cx);
    (root, shell, cx)
}

#[gpui::test]
fn chrome_uses_catalog_order_and_workspace_selection_opens_its_active_history(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let before = std::fs::read(root.path().join("iced/workspaces.json")).unwrap();
    cx.read(|cx| {
        let s = shell.read(cx);
        let input = s.bar_input(cx);
        assert_eq!(
            input.workspaces.iter().map(|w| w.id).collect::<Vec<_>>(),
            [WorkspaceId::fixture(1), WorkspaceId::fixture(2)]
        );
        assert_eq!(
            gitterm_core::workspace::visible_order(&input.layout()),
            [1, 0]
        );
        assert_eq!(s.visible_workspace_indices(cx), [1, 0]);
        assert_eq!(
            s.spine_input(cx)
                .dots(workspace_bar::Colors::new(true))
                .iter()
                .map(|d| d.workspace)
                .collect::<Vec<_>>(),
            [WorkspaceId::fixture(2), WorkspaceId::fixture(1)]
        );
        assert_eq!(s.strip_input(cx).workspace_name, "Folder");
    });
    for selector in [
        "pstrip-session-strip",
        "pstrip-workspace-bar",
        "pstrip-spine",
    ] {
        assert!(cx.debug_bounds(selector).is_some());
    }
    let work = cx.debug_bounds("pstrip-workspace-2").unwrap();
    let folder = cx.debug_bounds("pstrip-workspace-1").unwrap();
    assert!(work.origin.x < folder.origin.x);
    assert!(
        cx.debug_bounds("pstrip-dot-2").unwrap().origin.y
            < cx.debug_bounds("pstrip-dot-1").unwrap().origin.y
    );
    click(cx, "pstrip-workspace-2");
    cx.read(|cx| {
        let s = shell.read(cx);
        let input = s.strip_input(cx);
        assert_eq!(input.workspace, Some(WorkspaceId::fixture(2)));
        assert_eq!(input.sessions.iter().map(|t| t.display_title.as_str()).collect::<Vec<_>>(), ["work", "work", "work"]);
        assert!(input.sessions[1..].iter().all(|session| session.chat_title.is_none()));
        assert_eq!(input.active, Some(input.sessions[1].id));
        let state = s.active(cx);
        let pane = state.panes[&session_pane_id(state.sessions[1].id)].read(cx);
        assert!(matches!(&pane.content, pane::PaneContent::PreviewChat(view) if view.read(cx).matches_chat("saved-chat")));
        assert!(pane.session.is_none());
        assert!(pane_id_visible(state, &session_pane_id(state.sessions[1].id), cx));
        for w in &s.workspaces {
            assert!(w.store.terminals.as_ref().unwrap().is_empty());
            assert!(w.panes.values().all(|p| !matches!(p.read(cx).content, pane::PaneContent::Terminal(_))));
        }
        assert!(s.owner.read(cx).chats.is_empty());
    });
    let missing_id = cx.read(|cx| shell.read(cx).active(cx).sessions[2].id);
    let missing_selector =
        Box::leak(format!("pstrip-session-{}", missing_id.token()).into_boxed_str());
    click(cx, missing_selector);
    cx.read(|cx| {
        let s = shell.read(cx);
        assert_eq!(s.active(cx).active_session, Some(missing_id));
        assert!(matches!(&s.active(cx).panes[&session_pane_id(missing_id)].read(cx).content, pane::PaneContent::IcedSession(text) if text.contains("missing-chat") && text.contains("history unavailable in preview")));
    });
    // The spine and keyboard-index path select without adding any sessions.
    click(cx, "pstrip-dot-1");
    cx.update(|window, cx| shell.update(cx, |s, cx| s.select_workspace(0, window, cx)));
    draw(cx);
    cx.read(|cx| {
        let s = shell.read(cx);
        assert_eq!(s.active_workspace(cx), Some(WorkspaceId::fixture(2)));
        assert_eq!(s.active(cx).sessions.len(), 3);
    });
    assert_eq!(
        std::fs::read(root.path().join("iced/workspaces.json")).unwrap(),
        before
    );
}

#[gpui::test]
fn strip_titles_resolve_inactive_facts_tabs_and_preserve_saved_titles(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let facts_dir = root.path().join("iced/chat-meta");
    std::fs::create_dir(&facts_dir).unwrap();
    let source = r#"{"children":[{"session_id":"missing-chat","kind":"worker","title":"Recorded child title"}]}"#;
    let facts_path = facts_dir.join("claude-saved-chat.json");
    std::fs::write(&facts_path, source).unwrap();
    // Iced request_chat_index (src/main.rs:16225–16246) attaches these facts
    // to transcript entries; resolve_tree does not create an entry for a child.
    let home = root.path().join("home");
    let projects = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(
        projects.join("saved-chat.jsonl"),
        r#"{"type":"user","cwd":"/fixture/work","message":{"content":"Synthetic parent title"}}"#,
    )
    .unwrap();
    let mut index = gitterm_core::find::build_local_index(&home);
    gitterm_core::chat_facts::attach_facts(&mut index, &facts_dir);
    gitterm_core::chat_facts::resolve_tree(&mut index, &[]);
    let parent = index.iter().find(|entry| entry.id == "saved-chat").unwrap();
    assert_eq!(
        parent.facts.as_ref().unwrap().children[0].title.as_deref(),
        Some("Recorded child title")
    );
    assert!(!index.iter().any(|entry| entry.id == "missing-chat"));
    shell.update_in(cx, |shell, window, cx| {
        let state = &mut shell.workspaces[1];
        let session = &mut state.sessions[1];
        session.title = "Previously saved title".into();
        state.panes[&session_pane_id(session.id)].update(cx, |pane, _| {
            pane.title = "Previously saved title".into();
        });
        shell.load_active_iced_history(false, window, cx);
    });
    draw(cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        // Neither chat has been selected or imported into a history view.
        assert_eq!(shell.active_workspace(cx), Some(WorkspaceId::fixture(1)));
        let state = &shell.workspaces[1];
        assert_eq!(state.sessions[1].title, "Previously saved title");
        // Iced chat_tab_title (src/main.rs:10474–10478) uses
        // `self.find_chat_entry(...).map(|entry| entry.title.as_str())`.
        // Without its own index entry, a child retains the tab's fallback.
        // The recorded child title is displayed in Chats (43335–43364), not
        // in the session strip (37970–37978).
        assert_eq!(state.sessions[2].title, "work");
        assert!(
            state
                .panes
                .values()
                .all(|pane| !matches!(pane.read(cx).content, pane::PaneContent::PreviewChat(_)))
        );
    });
    assert_eq!(std::fs::read_to_string(facts_path).unwrap(), source);
}

#[gpui::test]
fn bottom_plus_opens_sheet_create_keeps_draft_and_existing_work_selects(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = fixture(cx);
    click(cx, "pstrip-new-work");
    assert!(cx.debug_bounds("workspace-sheet-card").is_some());
    cx.simulate_input("Cloud migration");
    draw(cx);
    click(cx, "workspace-sheet-create");
    cx.read(|cx| {
        let s = shell.read(cx);
        let sheet = s.new_work_sheet.as_ref().unwrap().read(cx);
        assert_eq!(sheet.draft().name, "Cloud migration");
        assert_eq!(
            sheet.draft().error.as_deref(),
            Some("Creating work isn't available in the preview")
        );
        assert!(s.content.read(cx).picker);
        assert_eq!(s.workspaces.len(), 2);
    });
    click(cx, "workspace-sheet-cancel");
    click(cx, "pstrip-new-work");
    click(cx, "workspace-sheet-switch-mode");
    click(cx, "workspace-sheet-existing-1");
    cx.read(|cx| {
        let s = shell.read(cx);
        assert_eq!(s.active_workspace(cx), Some(WorkspaceId::fixture(2)));
        assert!(s.new_work_sheet.is_none());
        assert!(!s.content.read(cx).picker);
    });
}

#[gpui::test]
fn a12b_workspace_menu_entries_open_the_labeled_modes(cx: &mut TestAppContext) {
    use crate::workspace_sheet::Mode;
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = fixture(cx);
    for (selector, expected) in [
        ("pstrip-repo-action-0-0", Mode::New),
        ("pstrip-repo-action-0-1", Mode::Open),
        ("pstrip-new-work", Mode::New),
    ] {
        if selector != "pstrip-new-work" {
            click(cx, "pstrip-all-workspaces");
        }
        click(cx, selector);
        cx.update(|window, cx| {
            let s = shell.read(cx);
            let sheet = s.new_work_sheet.as_ref().unwrap().read(cx);
            assert_eq!(sheet.mode, expected);
            assert!(gpui::Focusable::focus_handle(sheet, cx).is_focused(window));
            assert_eq!(s.owner.read(cx).error, None, "no preview notice");
        });
        assert!(cx.debug_bounds("workspace-sheet-card").is_some());
        click(cx, "workspace-sheet-cancel");
        cx.read(|cx| assert!(shell.read(cx).new_work_sheet.is_none()));
    }
}

#[gpui::test]
fn sheet_folder_picker_returns_selection_and_cancel_without_creating_work(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let repo = root.path().join("picked-repo");
    std::fs::create_dir(&repo).unwrap();
    let repo = repo.canonicalize().unwrap();
    click(cx, "pstrip-new-work");
    cx.simulate_input("Draft work");
    draw(cx);
    // Other folder… opens the in-app picker (D24); its macOS dialog is the OS picker.
    click(cx, "workspace-sheet-add-repo");
    assert!(cx.debug_bounds("folder-picker").is_some());
    click(cx, "folder-picker-native");
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec![repo.clone()])
    });
    draw(cx);
    cx.read(|cx| {
        let s = shell.read(cx);
        let sheet = s.new_work_sheet.as_ref().unwrap().read(cx);
        assert_eq!(sheet.draft().name, "Draft work");
        assert_eq!(sheet.draft().repos.as_slice(), std::slice::from_ref(&repo));
        assert!(s.content.read(cx).picker);
        assert_eq!(s.workspaces.len(), 2);
    });
    click(cx, "workspace-sheet-add-repo");
    click(cx, "folder-picker-cancel");
    cx.read(|cx| {
        let s = shell.read(cx);
        let sheet = s.new_work_sheet.as_ref().unwrap().read(cx);
        assert_eq!(sheet.draft().name, "Draft work");
        assert_eq!(sheet.draft().repos, [repo]);
    });
    click(cx, "workspace-sheet-cancel");
    cx.read(|cx| assert!(!shell.read(cx).content.read(cx).picker));
}

#[gpui::test]
fn missing_host_controls_keep_iced_controls_and_report_unavailable(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = fixture(cx);
    // Iced labels; the preview reports them (I6, interaction map A02/A14).
    let selector = "pstrip-browser";
    click(cx, selector);
    cx.read(|cx| {
        let error = shell
            .read(cx)
            .owner
            .read(cx)
            .error
            .clone()
            .unwrap_or_default();
        assert!(
            error.ends_with(" · not available in preview"),
            "{selector}: {error}"
        )
    });
    // The gear now opens the settings sheet (A02); it closes with Escape.
    click(cx, "pstrip-settings");
    cx.read(|cx| assert!(shell.read(cx).settings_sheet.is_some()));
    cx.simulate_keystrokes("escape");
    draw(cx);
    cx.read(|cx| assert!(shell.read(cx).settings_sheet.is_none()));
    click(cx, "pstrip-usage");
    cx.read(|cx| assert!(shell.read(cx).usage_open));
    click(cx, "pstrip-usage");
    cx.read(|cx| assert!(!shell.read(cx).usage_open));
    assert!(cx.debug_bounds("pstrip-ready").is_none());
    assert!(cx.debug_bounds("pstrip-parked").is_none());
}

#[gpui::test]
fn review_consult_shell_shortcuts_reject_in_preview_and_keep_the_draft(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    use gitterm_gpui_chat::review::{ReviewKind, ReviewOutcome};
    cx.update(install_app_menus);
    let (root, shell, cx) = fixture(cx);
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    let source = root.path().join("iced");
    std::fs::write(source.join("settings.json"), r#"{"review":{"default_reviewer":"codex","subagent_model":"fable","codex_model":"gpt-6.1-sol"}}"#).unwrap();
    let before = ["workspaces.json", "settings.json", "tasks.json"]
        .map(|file| std::fs::read(source.join(file)).ok());
    shell.update_in(cx, |shell, window, cx| {
        shell.select_workspace_id(WorkspaceId::fixture(2), window, cx)
    });
    draw(cx);
    workspace_navigation::settle_slide(cx, 1);
    let chat = cx.read(|cx| {
        let shell = shell.read(cx);
        let state = shell.active(cx);
        let pane = state.panes[&session_pane_id(state.active_session.unwrap())].read(cx);
        let pane::PaneContent::PreviewChat(chat) = &pane.content else {
            panic!("preview chat");
        };
        chat.read(cx).test_view()
    });
    let outcomes = Rc::new(RefCell::new(vec![]));
    let captured = outcomes.clone();
    cx.update(|_, cx| {
        cx.subscribe(&chat, move |_, outcome: &ReviewOutcome, _| {
            if matches!(outcome, ReviewOutcome::Submit { .. }) {
                captured.borrow_mut().push(outcome.clone());
            }
        })
        .detach();
    });
    click(cx, "composer-review");
    // The context load is read-only and runs on the background executor.
    for _ in 0..100 {
        if cx.debug_bounds("review-submit").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        draw(cx);
    }
    assert!(cx.debug_bounds("review-submit").is_some());
    click(cx, "review-kind-consult");
    cx.simulate_input("Explain the lifecycle");
    draw(cx);
    cx.simulate_keystrokes("cmd-enter");
    draw(cx);
    assert!(
        cx.debug_bounds("review-error").is_some(),
        "preview rejection is visible"
    );
    assert!(
        cx.debug_bounds("review-composer").is_some(),
        "failed submission retains the form"
    );
    cx.simulate_keystrokes("ctrl-enter");
    draw(cx);
    click(cx, "review-submit");
    assert_eq!(
        outcomes.borrow().len(),
        3,
        "both shortcuts and the button submit once"
    );
    let first = outcomes.borrow()[0].clone();
    assert!(
        matches!(&first, ReviewOutcome::Submit { kind: ReviewKind::Consult, scope, note }
        if note == "Explain the lifecycle" && scope.target.is_none()
        && scope.reviewer == gitterm_core::settings::ReviewerKind::Codex && scope.model == "gpt-6.1-sol")
    );
    assert!(
        outcomes.borrow().iter().all(|outcome| outcome == &first),
        "preview rejection keeps the exact draft"
    );
    cx.update(|window, cx| chat.focus_handle(cx).focus(window, cx));
    draw(cx);
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("review-composer").is_none());
    let after = ["workspaces.json", "settings.json", "tasks.json"]
        .map(|file| std::fs::read(source.join(file)).ok());
    assert_eq!(before, after, "review preview never writes Iced's stores");
}

#[gpui::test]
fn preview_catalog_bar_shows_parked_counts_and_pr_state_unavailable(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture_catalog(cx, true);
    cx.simulate_resize(size(px(1600.), px(800.)));
    draw(cx);
    let source = root.path().join("iced");
    let before = ["workspaces.json", "tasks.json", "pr-watch.json"]
        .map(|name| std::fs::read(source.join(name)).unwrap());
    cx.read(|cx| {
        let input = shell.read(cx).bar_input(cx);
        assert_eq!(
            input.items(),
            [
                workspace_bar::Item::Workspace(1),
                workspace_bar::Item::Workspace(0),
                workspace_bar::Item::NewWork
            ]
        );
        assert_eq!(
            (
                input.ready_count,
                input.ready_news_count,
                input.parked_count
            ),
            (0, 0, 16)
        );
        assert_eq!(input.workspaces[0].attention().unwrap().count, 7);
        assert!(input.workspaces[1].pr_news.is_none());
        assert!(
            input
                .facts_error
                .unwrap()
                .label
                .contains(crate::workspace_config::PREVIEW_AGENT_UNAVAILABLE)
        );
        assert_eq!(input.repo_machines.len(), 1);
        assert_eq!(input.repo_machines[0].name, "Fixture Mac");
    });
    let selectors = [
        "pstrip-workspace-2",
        "pstrip-workspace-1",
        "pstrip-new-work",
        "pstrip-all-workspaces",
        "pstrip-parked",
        "pstrip-terminal",
        "pstrip-browser",
    ];
    let bounds: Vec<_> = selectors
        .iter()
        .map(|selector| cx.debug_bounds(selector).unwrap())
        .collect();
    assert!(
        bounds
            .windows(2)
            .all(|pair| pair[0].right() <= pair[1].left())
    );
    assert!(cx.debug_bounds("pstrip-attention-1").is_some());
    // Iced's ⋯ more menu (A18) is rendered.
    assert!(cx.debug_bounds("pstrip-more").is_some());
    click(cx, "pstrip-all-workspaces");
    assert!(cx.debug_bounds("pstrip-all-workspaces-list").is_some());
    click(cx, "pstrip-repo-1");
    cx.read(|cx| {
        assert_eq!(
            shell.read(cx).active_workspace(cx),
            Some(WorkspaceId::fixture(1))
        )
    });
    for (name, bytes) in ["workspaces.json", "tasks.json", "pr-watch.json"]
        .into_iter()
        .zip(before)
    {
        assert_eq!(std::fs::read(source.join(name)).unwrap(), bytes);
    }
}

/// Iced `tab_display_title`: indexed chat, stripped terminal topic, repo fallback.
#[gpui::test]
fn tru274_item1_tab_titles_follow_iced_for_every_tab_kind(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = fixture_with(cx, false, |file| {
        file["workspaces"] = serde_json::json!([{
            "name":"Smoke", "abbrev":"S", "dir":"/fixture/repo", "color":"blue", "tabs":[
                {"dir":"/fixture/repo", "tab_kind":"agent", "agent_config":{"backend":"claude","model":"default"}},
                {"dir":"/fixture/repo", "tab_kind":"agent", "agent_config":{"backend":"claude","model":"default"}, "chat_session_id":"fixture-chat"},
                {"dir":"/fixture/repo"},
                {"dir":"/fixture/repo", "tab_kind":"terminal"}
            ]
        }]);
    });
    cx.read(|cx| {
        let input = shell.read(cx).strip_input(cx);
        assert_eq!(
            input
                .sessions
                .iter()
                .map(|s| s.label(false))
                .collect::<Vec<_>>(),
            ["repo"; 4]
        );
    });
    shell.update(cx, |shell, cx| {
        let state = &mut shell.workspaces[0];
        state.sessions[1].title = "Indexed chat".into();
        state.panes[&session_pane_id(state.sessions[1].id)]
            .update(cx, |pane, _| pane.title = "Indexed chat".into());
        state.panes[&session_pane_id(state.sessions[2].id)].update(cx, |pane, _| {
            pane.terminal_title = Some("✳ Terminal topic".into())
        });
        state.panes[&session_pane_id(state.sessions[3].id)]
            .update(cx, |pane, _| pane.terminal_title = Some("✳  ".into()));
    });
    cx.read(|cx| {
        let input = shell.read(cx).strip_input(cx);
        assert_eq!(
            input
                .sessions
                .iter()
                .map(|s| s.label(false))
                .collect::<Vec<_>>(),
            ["repo", "Indexed chat", "Terminal topic", "repo"]
        );
    });
}

#[gpui::test]
fn tru150_bottom_close_matches_directory_and_occurrence(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let config = root.path().join("desktop");
    std::fs::create_dir(&config).unwrap();
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_value(serde_json::json!({
            "active_workspace":0, "workspaces":[
                {"name":"Home","abbrev":"H","dir":"/fixture/home","color":"blue","tabs":[],
                 "bottom_terminals":[{"dir":"/fixture/elsewhere","marker":"other"},
                                     {"dir":"/fixture/home","marker":"first"},
                                     {"dir":"/fixture/home","marker":"second"}]}
            ]
        }))
        .unwrap();
    let path = config.join("workspaces.json");
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&config).unwrap();
    let catalog = workspace_config::IcedCatalog::from_document(&config, file);
    let workspace = catalog.active.unwrap();
    let model = WorkspaceStatus::from_iced(&catalog);
    let mut store = workspace_config::WorkspaceStore::new(root.path());
    store.iced = Some(catalog);
    let owner = cx.update(|cx| {
        cx.set_global(workspace_config::LiveWorkspaces(desktop.clone()));
        cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx))
    });
    let mut layout = LayoutStore::new(root.path().join("layout.json"));
    let first = SessionId::allocate();
    let second = SessionId::allocate();
    layout.bind_bottom_source(first, "/fixture/home".into());
    layout.bind_bottom_source(second, "/fixture/home".into());
    let close = |cx: &mut TestAppContext, session, (dir, occurrence)| {
        let receipt = cx.read(|cx| {
            owner
                .read(cx)
                .close_live_tab(
                    workspace,
                    session,
                    &sessions::fresh_target(),
                    Some(crate::owner::BottomTabTarget::LegacyPath(dir, occurrence)),
                    cx,
                )
                .unwrap()
                .unwrap()
        });
        workspace_config::LiveWorkspaceSaved::wait_close(receipt)
            .unwrap()
            .unwrap()
    };
    let saved = close(cx, second, layout.bottom_source(second).unwrap());
    let markers: Vec<_> = saved
        .workspace
        .bottom_terminals
        .iter()
        .map(|terminal| &terminal.extra["marker"])
        .collect();
    assert_eq!(
        markers,
        [&serde_json::json!("other"), &serde_json::json!("first")]
    );
    let before = std::fs::read(&path).unwrap();
    close(cx, second, layout.bottom_source(second).unwrap());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "a missing bottom descriptor still permits close"
    );
}

fn identity_twins(file: &mut serde_json::Value) {
    *file = serde_json::json!({"active_workspace":1,"workspaces":[
        {"name":"Twin","abbrev":"T","dir":"/fixture/twin","color":"blue","tabs":[]},
        {"name":"Twin","abbrev":"T","dir":"/fixture/twin","color":"green",
         "tabs":[{"dir":"/fixture/twin","session_uid":"witness"}]}
    ]});
}

#[gpui::test]
fn tru150_close_skips_save_without_a_workspace_address(cx: &mut TestAppContext) {
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture_with(cx, false, identity_twins);
    let _cleanup = cleanup;
    let source = root.path().join("iced");
    let path = source.join("workspaces.json");
    let before = std::fs::read(&path).unwrap();
    let (ambiguous, removed) = shell.read_with(cx, |s, _| {
        (s.workspaces[0].workspace.id, s.workspaces[1].workspace.id)
    });
    let close = |id, cx: &mut VisualTestContext| {
        shell.read_with(cx, |s, cx| {
            let session = s.workspace(id).active_session.unwrap();
            let result = s.owner.read(cx).close_live_tab(
                id,
                session,
                &sessions::fresh_target(),
                Some(crate::owner::BottomTabTarget::LegacyPath(
                    "/fixture/twin".into(),
                    0,
                )),
                cx,
            );
            assert!(result.unwrap().is_none());
        });
    };
    close(ambiguous, cx);
    assert_eq!(std::fs::read(&path).unwrap(), before);

    // The owner can still have a row while the writer has already removed it.
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&source).unwrap();
    cx.update(|_, cx| cx.set_global(workspace_config::LiveWorkspaces(desktop.clone())));
    desktop
        .try_edit_workspaces(|file| {
            file.workspaces.clear();
            Ok(())
        })
        .wait()
        .unwrap();
    let after_removal = std::fs::read(&path).unwrap();
    shell.read_with(cx, |s, cx| {
        let session = s.workspace(removed).active_session.unwrap();
        s.owner
            .read(cx)
            .close_live_tab(
                removed,
                session,
                &sessions::fresh_target(),
                Some(crate::owner::BottomTabTarget::LegacyPath(
                    "/fixture/twin".into(),
                    0,
                )),
                cx,
            )
            .unwrap()
            .unwrap()
            .wait()
            .unwrap();
    });
    assert_eq!(std::fs::read(&path).unwrap(), after_removal);

    shell.update(cx, |s, cx| {
        s.owner.update(cx, |owner, cx| {
            owner.apply_desktop_document(&source, Default::default(), cx)
        });
    });
    close(removed, cx);
    assert_eq!(std::fs::read(path).unwrap(), after_removal);
}

#[gpui::test]
fn tru150_ambiguous_workspace_can_be_selected_without_persisting(cx: &mut TestAppContext) {
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture_with(cx, false, identity_twins);
    let _cleanup = cleanup;
    let source = root.path().join("iced");
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&source).unwrap();
    cx.update(|_, cx| {
        cx.set_global(workspace_config::LiveWorkspaces(desktop.clone()));
        chat::policy::install_live(
            gitterm_core::preview::service::ServiceContext::production(&source, "identity-test")
                .unwrap(),
            cx,
        )
        .unwrap();
    });
    shell.update_in(cx, |s, window, cx| {
        let empty = s.workspaces[0].workspace.id;
        let witnessed = s.workspaces[1].workspace.id;
        assert!(s.owner.read(cx).iced_catalog().unwrap().is_ambiguous(empty));
        for id in [empty, witnessed, empty] {
            s.pick_workspace_id(id, window, cx);
            assert_eq!(s.active_workspace(cx), Some(id));
        }
    });
    desktop.drain().wait().unwrap();
    draw(cx);
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap()).unwrap();
    assert_eq!(file.active_workspace, 1);
    assert!(file.workspaces[0].tabs.is_empty());
    assert_eq!(
        file.workspaces[1].tabs[0].session_uid.as_deref(),
        Some("witness")
    );
    shell.read_with(cx, |s, cx| assert!(s.owner.read(cx).error.is_none()));
}

#[gpui::test]
fn tru150_rename_survives_a_later_full_ack_delivered_first(cx: &mut TestAppContext) {
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let _cleanup = cleanup;
    let source = root.path().join("iced");
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&source).unwrap();
    cx.update(|_, cx| cx.set_global(workspace_config::LiveWorkspaces(desktop.clone())));
    let (id, session, pane) = shell.update_in(cx, |s, window, cx| {
        let state = s.active(cx);
        let id = state.workspace.id;
        let session = state.active_session.unwrap();
        let pane = state.panes[&session_pane_id(session)].clone();
        s.repo_outcome(
            &work_sidebar::WorkSidebarOutcome::Rename {
                workspace: id.token(),
                name: "Renamed".into(),
            },
            window,
            cx,
        );
        (id, session, pane)
    });

    // Hold the foreground turn until the desktop writer commits the rename.
    // The later acknowledgement is then delivered before its waiter can run.
    let path = source.join("workspaces.json");
    let mut later = None;
    for _ in 0..400 {
        let file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if file.workspaces[0].name == "Renamed" {
            later = Some(
                desktop
                    .try_edit_workspaces(|file| {
                        file.workspaces[0].chats.push("new-claim".into());
                        Ok(())
                    })
                    .wait_ordered()
                    .unwrap(),
            );
            break;
        }
        // A single scheduler step lets the writer finish without draining
        // the newly runnable foreground acknowledgement.
        if !cx.background_executor.tick() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    let later = later.expect("desktop writer did not commit the rename");
    shell.update(cx, |s, cx| {
        assert!(
            s.owner.read(cx).workspace_save_pending,
            "rename already acknowledged"
        );
        s.repo_document_saved(&source, later, cx);
    });
    let assert_renamed = |cx: &mut VisualTestContext| {
        shell.read_with(cx, |s, cx| {
            let owner = s.owner.read(cx);
            assert_eq!(s.workspaces.len(), 2);
            let saved = owner
                .iced_workspace(id)
                .expect("original dock lost its saved row");
            assert_eq!(saved.name, "Renamed");
            assert_eq!(saved.chats, ["new-claim"]);
            assert_eq!(s.workspace(id).workspace.name, "Renamed");
            assert_eq!(s.workspace(id).panes[&session_pane_id(session)], pane);
        });
    };
    assert_renamed(cx);
    for _ in 0..400 {
        draw(cx);
        if shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending) {
            assert_renamed(cx);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("rename acknowledgement did not finish");
}

#[gpui::test]
fn tru150_rename_receipt_binds_after_chat_claims_change(cx: &mut TestAppContext) {
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let _cleanup = cleanup;
    let source = root.path().join("iced");
    let mut file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap()).unwrap();
    shell.update(cx, |s, cx| {
        let state = s.active(cx);
        let id = state.workspace.id;
        let session = state.active_session.unwrap();
        file.workspaces[0].name = "Renamed".into();
        let receipt = file.workspaces[0].clone();
        file.workspaces[0].chats.push("new-claim".into());
        s.owner.update(cx, |owner, cx| {
            owner.apply_desktop_document_with_receipt(&source, file, Some((id, &receipt)), cx);
            assert_eq!(owner.iced_workspace(id).unwrap().name, "Renamed");
            assert_eq!(owner.iced_catalog().unwrap().tab_ids(id), [session]);
        });
    });
    draw(cx);
    shell.read_with(cx, |s, _| assert_eq!(s.workspaces.len(), 2));
}

#[gpui::test]
fn tru150_stale_incremental_creation_mounts_from_the_writer(cx: &mut TestAppContext) {
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = fixture(cx);
    let _cleanup = cleanup;
    let source = root.path().join("iced");
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&source).unwrap();
    cx.update(|_, cx| cx.set_global(workspace_config::LiveWorkspaces(desktop.clone())));
    let created =
        workspace_config::LiveWorkspaceSaved::wait(desktop.transact_workspaces_with(
            |file| {
                file.workspaces.push(serde_json::from_value(serde_json::json!({
                "name":"Created","abbrev":"C","dir":"/fixture/created","color":"blue","tabs":[]
            })).unwrap());
                Ok(file.workspaces.len() - 1)
            },
            workspace_config::LiveWorkspaceSaved::from_document,
        ))
        .unwrap();
    let unrelated = workspace_config::LiveWorkspaceSaved::wait(desktop.transact_workspaces_with(
        |file| {
            file.workspaces[1].chats.push("new-claim".into());
            Ok(1)
        },
        workspace_config::LiveWorkspaceSaved::from_document,
    ))
    .unwrap();
    shell.update(cx, |s, cx| {
        s.owner.update(cx, |owner, cx| {
            owner.publish_workspace(unrelated, false, cx).unwrap();
            owner.publish_workspace(created, true, cx);
        });
    });
    for _ in 0..400 {
        draw(cx);
        if shell.read_with(cx, |s, _| {
            s.workspaces.iter().any(|w| w.workspace.name == "Created")
        }) {
            shell.read_with(cx, |s, cx| {
                assert_eq!(s.workspaces.len(), 3);
                assert!(
                    s.owner.read(cx).iced_catalog().unwrap().workspaces()[1]
                        .chats
                        .contains(&"new-claim".into())
                );
            });
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("acknowledged creation never mounted");
}

fn tru309_open_create_sheet(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    Entity<Shell>,
    gitterm_core::desktop_store::DesktopStore,
    &mut VisualTestContext,
) {
    let (root, shell, cx) = fixture(cx);
    let desktop =
        gitterm_core::desktop_store::DesktopStore::open(&root.path().join("iced")).unwrap();
    cx.update(|_, cx| cx.set_global(workspace_config::LiveWorkspaces(desktop.clone())));
    shell.update_in(cx, |shell, window, cx| {
        shell.open_new_work_sheet(window, cx)
    });
    (root, shell, desktop, cx)
}

fn tru309_create(shell: &Entity<Shell>, home: std::path::PathBuf, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        shell.change_live_workspace(
            workspace_config::LiveWorkspaceAction::Create {
                name: "Created work".into(),
                start: Default::default(),
                home,
            },
            sessions::WorkspaceCompletion::Open { created: true },
            window,
            cx,
        );
    });
}

#[gpui::test]
fn tru309_notice_before_create_reply_opens_the_acknowledged_workspace(cx: &mut TestAppContext) {
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, desktop, cx) = tru309_open_create_sheet(cx);
    let _cleanup = cleanup;
    tru309_create(&shell, root.path().join("home"), cx);

    // Let the writer finish while the window is still waiting to handle the reply.
    let executor = cx.executor();
    let dispatcher = executor.dispatcher().as_test().unwrap();
    while dispatcher.tick(true) {}
    let ack = desktop
        .try_edit_workspaces(|file| {
            let row = file
                .workspaces
                .iter_mut()
                .find(|row| row.name == "Created work")
                .unwrap();
            row.chats.push("newer-chat-claim".into());
            Ok(())
        })
        .wait_ordered()
        .unwrap();
    let created = ack
        .1
        .workspaces
        .iter()
        .find(|row| row.name == "Created work")
        .unwrap();
    let folder = created.dir.clone();
    shell.update(cx, |shell, cx| {
        assert!(shell.owner.read(cx).workspace_save_pending);
        shell.owner.update(cx, |owner, cx| {
            assert!(owner.apply_desktop_ack(desktop.root(), ack, cx));
        });
    });
    draw(cx);
    shell.read_with(cx, |shell, cx| {
        assert!(!shell.owner.read(cx).workspace_save_pending);
        assert!(
            shell.new_work_sheet.is_none(),
            "successful create left the sheet open"
        );
        assert_eq!(shell.active(cx).workspace.name, "Created work");
        let id = shell.active_workspace(cx).unwrap();
        assert_eq!(
            shell.owner.read(cx).iced_workspace(id).unwrap().chats,
            ["newer-chat-claim"]
        );
        assert!(
            shell
                .owner
                .read(cx)
                .iced_catalog()
                .unwrap()
                .claims
                .contains(&id)
        );
        assert_eq!(shell.session_working_directory(id, cx), Some(folder.into()));
    });

    shell.update_in(cx, |shell, window, cx| {
        shell.open_new_work_sheet(window, cx)
    });
    tru309_create(&shell, root.path().join("home"), cx);
    draw(cx);
    let saved = desktop.committed_workspaces().wait().unwrap();
    assert_eq!(
        saved
            .workspaces
            .iter()
            .filter(|row| row.name == "Created work")
            .count(),
        2
    );
}

#[gpui::test]
fn tru309_create_failure_stays_in_the_sheet_and_allows_retry(cx: &mut TestAppContext) {
    let cleanup = crate::test_app::Cleanup::new(cx);
    let (root, shell, desktop, cx) = tru309_open_create_sheet(cx);
    let _cleanup = cleanup;
    let home = root.path().join("home");
    std::fs::write(&home, "").unwrap();
    tru309_create(&shell, home.clone(), cx);
    draw(cx);
    shell.read_with(cx, |shell, cx| {
        let sheet = shell.new_work_sheet.as_ref().unwrap().read(cx);
        assert!(
            sheet
                .draft()
                .error
                .as_deref()
                .unwrap()
                .contains("cannot create a folder")
        );
        assert!(!shell.owner.read(cx).workspace_save_pending);
        assert!(
            shell.owner.read(cx).error.is_none(),
            "create error belongs in the sheet"
        );
    });

    std::fs::remove_file(&home).unwrap();
    tru309_create(&shell, home, cx);
    draw(cx);
    shell.read_with(cx, |shell, cx| {
        assert!(shell.new_work_sheet.is_none());
        assert_eq!(shell.active(cx).workspace.name, "Created work");
    });
    assert_eq!(
        desktop
            .committed_workspaces()
            .wait()
            .unwrap()
            .workspaces
            .len(),
        3
    );
}
