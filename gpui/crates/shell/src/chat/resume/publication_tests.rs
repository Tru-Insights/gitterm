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
            .iced_workspace(crate::WorkspaceId::fixture(1))
            .unwrap()
            .clone();
        let session = s.workspaces[0].sessions[1].id;
        s.mount_live_chat(
            crate::WorkspaceId::fixture(1),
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
        for saved in catalog.workspaces() {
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
    // Provider claims are process-wide even when each fixture has its own
    // workspace store. Parallel tests must confirm distinct conversations.
    pane.update(cx, |pane, cx| {
        pane.confirm_provider_id("confirmed-nonempty-chat", cx)
            .unwrap()
    });
    settle(&shell, cx);
    let file = document(root.path());
    assert_eq!(
        file.workspaces[0].chats,
        ["earlier-chat", "confirmed-nonempty-chat"]
    );
    assert_eq!(
        file.workspaces[0].tabs[1].chat_session_id.as_deref(),
        Some("confirmed-nonempty-chat")
    );
    assert_catalog(&shell, &file, cx);
}

#[gpui::test]
fn owner_tru274_ordinary_single_workspace_publication_flows(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, pane, cx) = fixture(cx, repo.path());
    pane.update(cx, |pane, cx| {
        pane.confirm_provider_id("confirmed-publication-chat", cx)
            .unwrap()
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
fn owner_tru274_remote_open_folder_duplicate_lookup_falls_back_to_first_match(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, _, cx) = fixture(cx, repo.path());
    shell.update_in(cx, |s, window, cx| {
        s.set_remote_client(Arc::new(crate::remote_shell_tests::FakeRemote::default()));
        let (remote, first, second) = s
            .owner
            .read(cx)
            .iced_catalog()
            .map(|catalog| {
                let mut first = catalog.workspaces()[0].clone();
                first.chats.clear();
                for (index, tab) in first.tabs.iter_mut().enumerate() {
                    tab.session_uid = Some(format!("placeholder-local-first-{index}"));
                }
                let mut second = first.clone();
                second.chats.push("placeholder-existing-chat".into());
                for (index, tab) in second.tabs.iter_mut().enumerate() {
                    tab.session_uid = Some(format!("placeholder-local-second-{index}"));
                }
                let mut remote = first.clone();
                remote.name = "Remote:Placeholder".into();
                remote.dir = "/srv/placeholder".into();
                remote.tabs.clear();
                remote.active_tab = None;
                remote.remote_session = Some(
                    serde_json::from_value(serde_json::json!({
                        "label":"Placeholder", "host_name":"placeholder", "ssh_target":"user@remote.example",
                        "identity_file":"/tmp/placeholder-key", "session_name":"placeholder-session",
                        "remote_dir":"/srv/placeholder", "shell_command":"/bin/sh"
                    }))
                    .unwrap(),
                );
                (remote, first, second)
            })
            .unwrap();
        let desktop = cx.try_global::<LiveWorkspaces>().unwrap().0.clone();
        let committed = desktop
            .try_edit_workspaces(move |file| {
                file.workspaces = vec![first, second, remote];
                file.active_workspace = 2;
                Ok(())
            })
            .wait()
            .unwrap();
        s.owner.update(cx, |owner, _cx| {
            owner.set_iced_workspaces_for_test(committed.workspaces, committed.active_workspace);
        });
        let remote = s.owner.read(cx).model.active().expect("remote selection");
        s.mount_workspace(remote, window, cx).unwrap();
        s.use_local_folder(
            crate::workspace_sheet::FolderPickerPurpose::OpenFolder,
            repo.path().to_owned(),
            window,
            cx,
        );
    });
    settle(&shell, cx);
    let file = document(root.path());
    assert!(file.workspaces[0].chats.is_empty());
    assert_eq!(file.workspaces[0].tabs.len(), 3);
    assert_eq!(file.workspaces[1].chats, ["placeholder-existing-chat"]);
    shell.read_with(cx, |s, cx| {
        let catalog = s.owner.read(cx).iced_catalog().unwrap();
        assert_eq!(
            serde_json::to_value(catalog.workspaces()).unwrap(),
            serde_json::to_value(&file.workspaces).unwrap()
        );
    });
}

#[gpui::test]
fn owner_tru274_queued_close_then_chat_setting(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, pane, cx) = fixture(cx, repo.path());
    pane.update(cx, |pane, cx| {
        pane.confirm_provider_id("confirmed-setting-chat", cx)
            .unwrap()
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
                crate::WorkspaceId::fixture(1),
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
    let saved = crate::workspace_config::LiveWorkspaceSaved::wait_close(close)
        .unwrap()
        .unwrap();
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

#[gpui::test]
fn acp_ready_confirmation_preserves_reserved_id_and_adopted_handle_after_move(
    cx: &mut TestAppContext,
) {
    use gitterm_core::{chat::types::AcpAgent, remote::catalog::CATALOG_TAB_ID};
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, pane, cx) = fixture(cx, repo.path());
    let store = cx.read(|cx| cx.global::<LiveWorkspaces>().0.clone());
    let origin = uuid::Uuid::new_v4().to_string();
    let destination = uuid::Uuid::new_v4().to_string();
    let caller = "draft";
    let config = AgentBackendConfig::Acp {
        agent: AcpAgent::Codex,
        model: "fixture".into(),
        mode: None,
        effort: None,
    };
    let workspace = store
        .transact_workspaces({
            let origin = origin.clone();
            move |file| {
                let source = &mut file.workspaces[0];
                source.workspace_uid = Some(origin);
                source
                    .tabs
                    .retain(|tab| tab.session_uid.as_deref() != Some(caller));
                Ok(source.clone())
            }
        })
        .wait()
        .unwrap();
    let tab_id = pane.update(cx, |pane, cx| {
        let services = pane.live_tab.as_ref().unwrap().services.clone();
        let mut draft = tab(repo.path(), caller.into(), None);
        draft.agent_config = Some(config.clone());
        draft.extra.insert(
            super::super::acp::OWNER_WORKSPACE_UID.into(),
            origin.clone().into(),
        );
        let mut live = LiveTab::new(services, &workspace, draft);
        let reservation = live.submit_acp_open(&store).wait().unwrap().unwrap();
        let tab_id = reservation.id.clone();
        live.acp_reservation = Some(Arc::new(std::sync::OnceLock::from(reservation)));
        pane.live_tab = Some(live);
        pane.configure_acp(config, cx);
        assert!(pane.live_claim.is_some());
        tab_id
    });
    let handle = format!("acp-{caller}");
    let alias = root.path().join("moved-checkout-alias");
    std::os::unix::fs::symlink(repo.path(), &alias).unwrap();
    store
        .transact_workspaces({
            let destination = destination.clone();
            let handle = handle.clone();
            let tab_id = tab_id.clone();
            move |file| {
                let source = &mut file.workspaces[0];
                let mut tab = source.tabs.pop().unwrap();
                assert_eq!(tab.extra[CATALOG_TAB_ID], tab_id);
                tab.dir = alias.to_str().unwrap().into();
                tab.repo_dir = Some(tab.dir.clone());
                tab.extra
                    .insert(crate::local_agent::CHAT_ID.into(), handle.into());
                tab.chat_session_id = Some("moved-ready-provider".into());
                let mut target = source.clone();
                target.name = "Destination".into();
                target.workspace_uid = Some(destination);
                target.chats = vec!["moved-ready-provider".into()];
                target.tabs = vec![tab];
                file.workspaces.push(target);
                Ok(())
            }
        })
        .wait()
        .unwrap();
    pane.update(cx, |pane, cx| {
        assert_eq!(
            pane.live_tab
                .as_ref()
                .unwrap()
                .acp_reservation
                .as_ref()
                .unwrap()
                .get()
                .map(|reservation| &reservation.id),
            Some(&tab_id),
        );
        let stamp = pane.controller.source.clone();
        pane.receive_runtime_event(
            &stamp,
            RuntimeEvent::Harness(HarnessEvent::Ready {
                session_id: Some("moved-ready-provider".into()),
                permission_mode: None,
                models: vec![],
                modes: vec![],
                commands: vec![],
            }),
            cx,
        );
        pane.shutdown.drain().unwrap();
    });
    store.drain().wait().unwrap();
    let disk = document(root.path());
    assert!(
        !disk.workspaces[0]
            .tabs
            .iter()
            .any(|tab| tab.session_uid.as_deref() == Some(caller))
    );
    let saved = &disk.workspaces[1].tabs[0];
    assert_eq!(saved.extra[CATALOG_TAB_ID], tab_id);
    assert_eq!(saved.extra[crate::local_agent::CHAT_ID], handle);
    assert_eq!(saved.extra[super::super::acp::OWNER_WORKSPACE_UID], origin);
    assert_eq!(
        saved.chat_session_id.as_deref(),
        Some("moved-ready-provider")
    );
    assert_eq!(
        disk.workspaces[1].workspace_uid.as_deref(),
        Some(destination.as_str())
    );
    assert_eq!(disk.workspaces[1].chats, ["moved-ready-provider"]);
    assert!(shell.read_with(cx, |shell, cx| shell.owner.read(cx).error.is_none()));
}

#[gpui::test]
fn acp_move_ack_after_confirmation_row_recovers_full_catalog(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let (root, shell, _pane, cx) = fixture(cx, repo.path());
    let store = cx.read(|cx| cx.global::<LiveWorkspaces>().0.clone());
    let uid = "draft";
    let origin = uuid::Uuid::new_v4().to_string();
    let destination = uuid::Uuid::new_v4().to_string();
    let (_, seeded) = store
        .transact_workspaces(move |file| {
            let source = &mut file.workspaces[0];
            source.workspace_uid = Some(origin);
            let tab = &mut source.tabs[1];
            tab.agent_config = Some(AgentBackendConfig::Acp {
                agent: gitterm_core::chat::types::AcpAgent::Codex,
                model: "fixture".into(),
                mode: None,
                effort: None,
            });
            tab.extra
                .insert(crate::local_agent::CHAT_ID.into(), "acp-draft".into());
            let mut target = source.clone();
            target.name = "Destination".into();
            target.workspace_uid = Some(destination);
            target.tabs.clear();
            file.workspaces.push(target);
            Ok(file.clone())
        })
        .wait_ordered()
        .unwrap();
    shell.update_in(cx, |shell, _, cx| {
        shell.owner.update(cx, |owner, cx| {
            owner.apply_desktop_document(store.root(), seeded, cx)
        });
    });
    let moved = store
        .transact_workspaces(|file| {
            let tab = file.workspaces[0].tabs.remove(1);
            file.workspaces[1].tabs.push(tab);
            Ok(file.clone())
        })
        .wait_ordered()
        .unwrap();
    let saved = LiveWorkspaceSaved::wait(store.transact_workspaces_with(
        |file| {
            file.workspaces[1].tabs[0].chat_session_id = Some("moved-provider".into());
            Ok(1)
        },
        LiveWorkspaceSaved::from_document,
    ))
    .unwrap();
    let (done, result) = std::sync::mpsc::channel();
    shell.update_in(cx, |shell, window, cx| {
        shell.owner.update(cx, |owner, cx| {
            owner
                .publish_workspace(saved, false, cx)
                .expect("publish later confirmation");
        });
        let source = cx.global::<crate::work_sidebar::IcedWorkSource>();
        assert!(
            crate::remote_workspaces::saved_acp_tab(
                &source.workspaces,
                uid,
                "acp-draft",
                Some("moved-provider"),
            )
            .is_err()
        );
        let owner = shell.owner.downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let recovered =
                crate::owner::WorkspaceOwner::reconcile_chat_move(&owner, &store, moved, cx).await;
            done.send(recovered).unwrap();
        })
        .detach();
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        if let Ok(recovered) = result.try_recv() {
            recovered.unwrap();
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "move reconciliation did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    cx.read(|cx| {
        let source = cx.global::<crate::work_sidebar::IcedWorkSource>();
        let (row, _) = crate::remote_workspaces::saved_acp_tab(
            &source.workspaces,
            uid,
            "acp-draft",
            Some("moved-provider"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(source.workspaces[row].name, "Destination");
    });
    assert_catalog(&shell, &document(root.path()), cx);
}
