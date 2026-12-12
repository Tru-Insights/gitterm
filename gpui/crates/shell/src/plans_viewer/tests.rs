use super::{DocumentSource, Request, SURFACE, content, plans};
use crate::WorkspaceId;
use gpui::TestAppContext;
use std::path::Path;

fn data(document: &content::Document) -> serde_json::Value {
    let text = document
        .html()
        .split("type=\"application/json\">")
        .nth(1)
        .unwrap()
        .split("</script>")
        .next()
        .unwrap();
    serde_json::from_str(text).unwrap()
}

fn request(home: &Path) -> Request {
    Request {
        workspace: WorkspaceId::fixture(1),
        session: None,
        home: home.into(),
        source: DocumentSource::Plans,
        name: Some("guide.md".into()),
        dark: true,
    }
}

#[::core::prelude::v1::test]
fn plans_viewer_same_documents_list_as_iced_placeholder_workspace() {
    let temp = tempfile::tempdir().unwrap();
    for dir in [
        ".plans/nested",
        ".plans/.hidden",
        ".plans/_archive",
        "docs",
        "Work/docs",
    ] {
        std::fs::create_dir_all(temp.path().join(dir)).unwrap();
    }
    for (path, text) in [
        (".plans/guide.md", "# Zebra"),
        (".plans/nested/second.md", "# Alpha"),
        (".plans/_archive/old.md", "# Old"),
        (".plans/.hidden/private.md", "# Hidden"),
        (".plans/.secret.md", "# Secret"),
        (".plans/no.MD", "# Upper"),
        (".plans/no.txt", "# Text"),
        ("docs/guide.md", "# Docs"),
        ("Work/docs/extra.md", "# Outside Iced routes"),
    ] {
        std::fs::write(temp.path().join(path), text).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        temp.path().join("docs/guide.md"),
        temp.path().join(".plans/link.md"),
    )
    .unwrap();
    let mut req = request(temp.path());
    let payload = data(&req.document());
    assert_eq!(
        payload["plans"],
        serde_json::json!([
            {"name":"nested/second.md", "title":"Alpha"}, {"name":"guide.md", "title":"Zebra"}
        ])
    );
    let iced = plans::list_documents(&req.root());
    assert_eq!(payload["plans"], serde_json::to_value(iced.plans).unwrap());
    assert_eq!(payload["markdown"], "# Zebra");
    req.source = DocumentSource::Docs;
    let payload = data(&req.document());
    assert_eq!(
        payload["plans"],
        serde_json::json!([{"name":"guide.md", "title":"Docs"}])
    );
    assert_eq!(payload["markdown"], "# Docs");
    assert_eq!(payload["route"], "/docs");
}

#[::core::prelude::v1::test]
fn plans_viewer_shared_asset_keeps_controls_and_inert_document_data() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".plans")).unwrap();
    let markdown = "# Fixture\n## Section\n</script><script>throw 'must stay data'</script>";
    std::fs::write(temp.path().join(".plans/guide.md"), markdown).unwrap();
    let document = request(temp.path()).document();
    assert_eq!(data(&document)["markdown"], markdown);
    assert!(!document.html().contains("</script><script>throw"));
    for shared in [
        "function renderMarkdown",
        "function wrapH2Sections",
        "function setupCollapsing",
        "function setupTOCLinks",
        "function setupDrop",
        "reader.readAsText(file)",
        "nav=hide",
    ] {
        assert!(document.html().contains(shared), "{shared}");
    }
    assert!(
        !document
            .html()
            .contains(gitterm_core::content::bar_hint::BAR_HINT_SLOT)
    );
    assert!(document.page_url().is_none());
    std::fs::write(temp.path().join(".plans/guide.md"), b"\xef\xbb\xbf# \xff").unwrap();
    assert_eq!(
        data(&request(temp.path()).document())["markdown"],
        "# \u{fffd}"
    );
}

#[::core::prelude::v1::test]
fn plans_viewer_read_rejects_traversal_and_symlink_escape() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join(".plans")).unwrap();
    std::fs::write(temp.path().join("outside.md"), "outside fixture").unwrap();
    let mut req = request(temp.path());
    for name in [
        "../outside.md",
        "_archive/old.md",
        ".hidden.md",
        "missing.md",
    ] {
        req.name = Some(name.into());
        let payload = data(&req.document());
        assert!(payload["markdown"].is_null());
        assert!(payload["error"].is_string());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            temp.path().join("outside.md"),
            temp.path().join(".plans/escape.md"),
        )
        .unwrap();
        req.name = Some("escape.md".into());
        let payload = data(&req.document());
        assert!(payload["markdown"].is_null());
        assert_eq!(payload["error"], "invalid document path");
    }
}

fn wait_for_document(shell: &gpui::Entity<crate::Shell>, cx: &mut gpui::VisualTestContext) {
    // The production coordinator drains navigation completions on its 30ms
    // clock. Advance the test clock instead of sleeping or bypassing that path.
    for _ in 0..10 {
        cx.run_until_parked();
        if cx.read(|cx| {
            shell
                .read(cx)
                .plans_content
                .read(cx)
                .document(SURFACE)
                .is_some()
        }) {
            return;
        }
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(30));
    }
    panic!("dedicated viewer did not complete navigation");
}

#[gpui::test]
fn live_catalog_exposes_iced_plans_menu_and_shortcut_without_a_session_tab(
    cx: &mut TestAppContext,
) {
    use gpui::{AppContext as _, Focusable as _};

    let _app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    cx.update(crate::install_app_menus);
    let fixture = tempfile::tempdir().unwrap();
    let config = fixture.path().join("config");
    let home = fixture.path().join("example-work");
    std::fs::create_dir(&config).unwrap();
    std::fs::create_dir_all(home.join(".plans")).unwrap();
    std::fs::write(home.join(".plans/guide.md"), "# Placeholder plan").unwrap();
    std::fs::write(
        config.join("workspaces.json"),
        serde_json::json!({
            "active_workspace":0,
            "workspaces":[{"name":"Example work","abbrev":"EW","color":"blue",
                "dir":home,"repos":[home],"chats":["placeholder-chat"],"tabs":[]}]
        })
        .to_string(),
    )
    .unwrap();
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&config).unwrap();
    let catalog = crate::workspace_config::IcedCatalog::read(&config).unwrap();
    let model = crate::workspace_status::WorkspaceStatus::from_iced(&catalog);
    let mut store = crate::workspace_config::WorkspaceStore::new(&fixture.path().join("layout"));
    store.iced = Some(catalog);
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop)));
    let (root, cx) = cx.add_window_view(|window, cx| {
        let shell = cx.new(|cx| {
            let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
            crate::Shell::with_owner_settings(
                std::rc::Rc::new(crate::data::LocalData(owner.clone())),
                owner,
                &fixture.path().join("layout"),
                true,
                &Default::default(),
                window,
                cx,
            )
            .unwrap()
        });
        shell.read(cx).focus_handle(cx).focus(window, cx);
        gpui_component::Root::new(shell, window, cx)
    });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let shell = root.read_with(cx, |root, _| {
        root.view().clone().downcast::<crate::Shell>().unwrap()
    });
    let sessions = shell.read_with(cx, |shell, cx| {
        shell
            .active(cx)
            .sessions
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>()
    });
    let view = crate::app_menus::menus()
        .into_iter()
        .find(|menu| menu.name == "View")
        .unwrap();
    assert!(view.items.iter().any(|item| matches!(item,
        gpui::MenuItem::Action { name, action, .. }
            if name == "Plans Viewer" && action.partial_eq(&crate::app_menus::OpenPlansViewer)
    )));
    cx.simulate_keystrokes("cmd-shift-p");
    wait_for_document(&shell, cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("plans-viewer").is_some());
    shell.read_with(cx, |shell, cx| {
        assert!(shell.plans_open);
        assert_eq!(
            shell
                .active(cx)
                .sessions
                .iter()
                .map(|session| session.id)
                .collect::<Vec<_>>(),
            sessions,
            "Plans is a viewer, not a session tab"
        );
        let payload = data(shell.plans_content.read(cx).document(SURFACE).unwrap());
        assert_eq!(
            payload["plans"],
            serde_json::json!([
                {"name":"guide.md", "title":"Placeholder plan"}
            ])
        );
    });
    // The native menu dispatches the same action and toggles it back off.
    cx.update(|window, cx| window.dispatch_action(Box::new(crate::app_menus::OpenPlansViewer), cx));
    cx.run_until_parked();
    assert!(!shell.read_with(cx, |shell, _| shell.plans_open));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if shell.read_with(cx, |shell, _| {
            shell
                .work_state
                .borrow()
                .documents(1)
                .and_then(|state| state.result.as_ref())
                .is_some_and(|result| {
                    result
                        .documents
                        .iter()
                        .any(|doc| doc.title == "Placeholder plan")
                })
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Work must discover the same .plans document"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let sidebar = shell.read_with(cx, |shell, _| {
        shell.work_sidebars[&WorkspaceId::fixture(1)].clone()
    });
    sidebar.update(cx, |_, cx| {
        cx.emit(crate::work_sidebar::WorkSidebarOutcome::OpenDocument {
            workspace: 1,
            path: home.join(".plans/guide.md"),
        })
    });
    wait_for_document(&shell, cx);
    shell.read_with(cx, |shell, cx| {
        let payload = data(shell.plans_content.read(cx).document(SURFACE).unwrap());
        assert_eq!(payload["name"], "guide.md");
        assert_eq!(payload["markdown"], "# Placeholder plan");
    });
    drop(_app);
}

#[gpui::test]
fn plans_viewer_work_document_stays_dedicated_and_returns_to_same_pane(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h7_tests::fixture(cx);
    let plans = root.path().join("work/.plans");
    std::fs::create_dir(&plans).unwrap();
    std::fs::write(
        plans.join("guide.md"),
        "# Placeholder\n## Overview\nText\n### Details\nMore",
    )
    .unwrap();
    let before = cx.read(|cx| shell.read(cx).active(cx).panes.len());
    let sidebar = cx.read(|cx| shell.read(cx).work_sidebars[&WorkspaceId::fixture(1)].clone());
    sidebar.update(cx, |_, cx| {
        cx.emit(crate::work_sidebar::WorkSidebarOutcome::OpenDocument {
            workspace: 1,
            path: plans.join("guide.md"),
        })
    });
    wait_for_document(&shell, cx);
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    let plans_bounds = cx.debug_bounds("plans-viewer").unwrap();
    let main_bounds = cx.debug_bounds("workspace-main-1").unwrap();
    assert_eq!(plans_bounds, main_bounds);
    cx.read(|cx| {
        let shell = shell.read(cx);
        assert!(shell.plans_open);
        assert_eq!(shell.active(cx).panes.len(), before);
        assert!(shell.selected_files.is_empty());
        let doc = shell.plans_content.read(cx).document(SURFACE).unwrap();
        assert_eq!(data(doc)["name"], "guide.md");
        assert!(
            data(doc)["markdown"]
                .as_str()
                .unwrap()
                .contains("## Overview")
        );
        assert!(shell.content.read(cx).covered());
    });
    let content = cx.read(|cx| shell.read(cx).plans_content.clone());
    content.update(cx, |content, cx| {
        content.close_requested = true; // WebKit's Escape bridge completion.
        cx.notify();
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let shell = shell.read(cx);
        assert!(!shell.plans_open);
        assert!(shell.plans_content.read(cx).selected.is_none());
        assert_eq!(shell.active(cx).panes.len(), before);
    });
}

#[gpui::test]
fn plans_viewer_workspace_switch_uses_iced_home_not_session_checkout(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (root, shell, cx) = crate::h7_tests::fixture(cx);
    for home in ["work", "second"] {
        let dir = root.path().join(home).join(".plans");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("guide.md"), format!("# {home}")).unwrap();
    }
    cx.update(|window, cx| shell.update(cx, |shell, cx| shell.toggle_plans(window, cx)));
    cx.run_until_parked();
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.pick_workspace_id(WorkspaceId::fixture(2), window, cx);
            shell.sync_plans_viewer(window, cx);
            assert!(
                !shell.plans_open,
                "Iced dismisses Plans on workspace selection"
            );
            shell.toggle_plans(window, cx);
        })
    });
    wait_for_document(&shell, cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        let req = shell.plans_request.as_ref().unwrap();
        assert_eq!(req.home, root.path().join("second"));
        let payload = data(shell.plans_content.read(cx).document(SURFACE).unwrap());
        assert_eq!(
            payload["plans"],
            serde_json::json!([{"name":"guide.md", "title":"second"}])
        );
        assert!(payload["name"].is_null());
    });
}

#[gpui::test]
fn plans_viewer_tab_change_dismisses_as_iced_does(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let (_root, shell, cx) = crate::h7_tests::fixture(cx);
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.toggle_plans(window, cx);
            assert!(shell.plans_open);
            shell.new_terminal(window, cx);
            shell.sync_plans_viewer(window, cx);
            assert!(!shell.plans_open);
            assert!(shell.plans_content.read(cx).selected.is_none());
        })
    });
}

#[path = "page_tests.rs"]
mod page_tests;
