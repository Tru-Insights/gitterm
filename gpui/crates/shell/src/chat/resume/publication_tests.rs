use super::*;
use crate::workspace_config::LiveWorkspaces;
use gpui::{TestAppContext, VisualTestContext};

fn fixture<'a>(
    cx: &'a mut TestAppContext,
    repo: &std::path::Path,
) -> (
    tempfile::TempDir,
    Entity<crate::Shell>,
    Entity<ChatPane>,
    &'a mut VisualTestContext,
) {
    let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"] = serde_json::json!([{
            "name":"Ordinary", "abbrev":"O", "color":"blue", "dir":repo, "repos":[repo], "home":repo,
            "chats":["earlier-chat"], "active_tab":0, "tabs":[
                {"dir":repo, "session_uid":"terminal"},
                {"dir":repo, "repo_dir":repo, "session_uid":"draft", "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"default"}}
            ]
        }]);
    });
    let state = root.path().join("iced");
    let services = ServiceContext::production(&state, "publication-test")
        .unwrap()
        .for_gpui_live();
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
    cx.update(|_, cx| {
        cx.set_global(LiveWorkspaces(desktop));
        policy::install_live(services, cx).unwrap();
    });
    let pane = shell.update_in(cx, |s, window, cx| {
        let workspace = s
            .owner
            .read(cx)
            .iced_workspace(crate::WorkspaceId(1))
            .unwrap()
            .clone();
        let session = s.workspaces[0].sessions[1].id;
        s.mount_live_chat(
            crate::WorkspaceId(1),
            workspace.tabs[1].clone(),
            Some(session),
            false,
            window,
            cx,
        )
        .unwrap();
        s.owner.read(cx).chats["draft"].clone()
    });
    (root, shell, pane, cx)
}

fn settle(shell: &Entity<crate::Shell>, cx: &mut VisualTestContext) {
    let desktop = cx.read(|cx| cx.global::<LiveWorkspaces>().0.clone());
    desktop.drain().wait().unwrap();
    cx.run_until_parked();
    shell.read_with(cx, |s, cx| {
        assert!(
            s.owner.read(cx).error.is_none(),
            "{:?}",
            s.owner.read(cx).error
        )
    });
}

fn document(root: &std::path::Path) -> gitterm_core::workspace_config::WorkspacesFile {
    serde_json::from_slice(&std::fs::read(root.join("iced/workspaces.json")).unwrap()).unwrap()
}

fn assert_catalog(
    shell: &Entity<crate::Shell>,
    file: &gitterm_core::workspace_config::WorkspacesFile,
    cx: &mut VisualTestContext,
) {
    shell.read_with(cx, |s, cx| {
        let catalog = s.owner.read(cx).iced_catalog().unwrap();
        for saved in &catalog.workspaces {
            let disk = file
                .workspaces
                .iter()
                .find(|w| w.name == saved.name && w.dir == saved.dir)
                .unwrap();
            assert_eq!(
                serde_json::to_value(saved).unwrap(),
                serde_json::to_value(disk).unwrap()
            );
        }
    });
}

#[gpui::test]
fn owner_tru274_f1_confirm_new_chat_in_nonempty_workspace(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, pane, cx) = fixture(cx, repo.path());
    pane.update(cx, |pane, cx| {
        pane.confirm_provider_id("confirmed-chat", cx).unwrap()
    });
    settle(&shell, cx);
    let file = document(root.path());
    assert_eq!(file.workspaces[0].chats, ["earlier-chat", "confirmed-chat"]);
    assert_eq!(
        file.workspaces[0].tabs[1].chat_session_id.as_deref(),
        Some("confirmed-chat")
    );
    assert_catalog(&shell, &file, cx);
}

#[gpui::test]
fn owner_tru274_ordinary_single_workspace_publication_flows(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, pane, cx) = fixture(cx, repo.path());
    pane.update(cx, |pane, cx| {
        pane.confirm_provider_id("confirmed-chat", cx).unwrap()
    });
    settle(&shell, cx);
    assert_catalog(&shell, &document(root.path()), cx);
    shell.update_in(cx, |s, window, cx| {
        let target = gitterm_core::session::Target {
            session_uid: "terminal".into(),
            ..crate::sessions::fresh_target()
        };
        s.workspaces[0].panes[&crate::session_pane_id(s.workspaces[0].sessions[0].id)]
            .update(cx, |pane, _| pane.session = Some(target.clone()));
        s.close_target_with(&target, true, window, cx);
    });
    settle(&shell, cx);
    assert_eq!(document(root.path()).workspaces[0].tabs.len(), 1);
    assert_catalog(&shell, &document(root.path()), cx);
    std::fs::write(root.path().join("iced/remote-agents.json"), serde_json::json!({"remote_agents":[{
        "id":"placeholder", "name":"Placeholder", "endpoint":"http://127.0.0.1:9", "auth":{"type":"token", "token_ref":"env:PLACEHOLDER_UNUSED_TOKEN"}
    }]}).to_string()).unwrap();
    shell.update_in(cx, |s, window, cx| {
        s.set_remote_client(Arc::new(crate::remote_shell_tests::FakeRemote::default()));
        s.set_local_home(root.path());
        s.open_folder_picker(
            crate::workspace_sheet::FolderPickerPurpose::OpenFolder,
            Some("placeholder".into()),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let picker = shell.read_with(cx, |s, _| s.folder_picker().unwrap().clone());
    cx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.select_machine(Some("placeholder".into()), window, cx)
        })
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        picker.update(cx, |p, cx| {
            p.navigate(
                gitterm_core::remote::source::SourcePath::Remote("/srv/placeholder".into()),
                window,
                cx,
            )
        })
    });
    cx.run_until_parked();
    picker.update(cx, |p, cx| p.confirm(cx));
    settle(&shell, cx);
    let file = document(root.path());
    assert!(
        file.workspaces
            .iter()
            .any(|w| w.active && w.dir == "/srv/placeholder")
    );
    assert_catalog(&shell, &file, cx);
    // Iced protects the last bar workspace; the remote folder supplies its sibling.
    let key = shell.update_in(cx, |s, window, cx| {
        let target = s.workspaces[0].park_target(cx);
        let key = s.workspaces[0].park_key(cx);
        s.park_workspace(&target, gitterm_core::park::Mode::KeepRunning, window, cx);
        key
    });
    settle(&shell, cx);
    assert!(
        document(root.path())
            .workspaces
            .iter()
            .find(|w| w.name == "Ordinary")
            .unwrap()
            .is_parked()
    );
    shell.update_in(cx, |s, window, cx| {
        s.park_intent(None, gitterm_core::park::Intent::Done(key), window, cx)
    });
    settle(&shell, cx);
    assert!(
        document(root.path())
            .workspaces
            .iter()
            .find(|w| w.name == "Ordinary")
            .unwrap()
            .done_at
            .is_some()
    );
    assert_catalog(&shell, &document(root.path()), cx);
}

#[gpui::test]
fn owner_tru274_queued_close_then_chat_setting(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, pane, cx) = fixture(cx, repo.path());
    pane.update(cx, |pane, cx| {
        pane.confirm_provider_id("confirmed-chat", cx).unwrap()
    });
    settle(&shell, cx);
    // Keep the close receipt unpublished while the chat setting queues its save.
    let close = shell.read_with(cx, |s, cx| {
        let target = gitterm_core::session::Target {
            session_uid: "terminal".into(),
            ..crate::sessions::fresh_target()
        };
        s.owner
            .read(cx)
            .close_live_tab(
                crate::WorkspaceId(1),
                s.workspaces[0].sessions[0].id,
                &target,
                None,
                cx,
            )
            .unwrap()
            .unwrap()
    });
    pane.update(cx, |pane, cx| {
        let AgentBackendConfig::Claude { model, .. } = &mut pane.controller.config else {
            panic!("fixture uses Claude config")
        };
        *model = "placeholder-model".into();
        pane.persist_live_tab(cx).unwrap();
    });
    let saved = close.wait().unwrap();
    shell.update(cx, |s, cx| {
        s.owner.update(cx, |owner, cx| {
            owner.publish_workspace(saved, false, cx);
        });
    });
    settle(&shell, cx);
    let file = document(root.path());
    assert_eq!(file.workspaces[0].tabs.len(), 1);
    assert_eq!(
        file.workspaces[0].tabs[0].session_uid.as_deref(),
        Some("draft")
    );
    assert_eq!(
        file.workspaces[0].tabs[0]
            .agent_config
            .as_ref()
            .unwrap()
            .chat_model(),
        Some("placeholder-model")
    );
    assert_catalog(&shell, &file, cx);
}
