//! Chat and workspace lifecycle persistence must share the same authority.
use super::*;
use crate::workspace_config::{LiveWorkspaceAction, save_live_workspace};
use gitterm_core::{desktop_store::DesktopStore, park};
use std::{sync::mpsc, time::Duration};

fn fixture() -> (tempfile::TempDir, LiveTab, WorkspaceConfig) {
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let workspace: WorkspaceConfig = serde_json::from_value(serde_json::json!({
        "name":"Synthetic", "abbrev":"S", "color":"blue", "dir":root.path(),
        "future_workspace":42, "chats":["earlier-id"], "tabs":[
            {"dir":root.path(), "session_uid":"caller", "tab_kind":"agent", "future_tab":true},
            {"dir":"/other", "startup_command":"do not run", "future_other_tab":true}
        ]
    }))
    .unwrap();
    std::fs::write(
        root.path().join("workspaces.json"),
        serde_json::to_vec(&serde_json::json!({
            "future_document":{"keep":true}, "active_workspace":0, "workspaces":[workspace.clone()]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.path().join("settings.json"),
        br#"{"theme":"dark","future_setting":true}"#,
    )
    .unwrap();
    let services = ServiceContext::production(root.path(), "chat-store-test").unwrap();
    let mut confirmed = tab(
        &root.path().join("provider-cwd"),
        "caller".into(),
        Some("confirmed-id".into()),
    );
    confirmed.agent_config = Some(AgentBackendConfig::Claude {
        model: "opus".into(),
        permission_mode: Some("plan".into()),
        effort: Some("max".into()),
    });
    let live = LiveTab::new(services, &workspace, confirmed);
    (root, live, workspace)
}

fn park(store: &DesktopStore, workspace: WorkspaceConfig) {
    save_live_workspace(
        store,
        LiveWorkspaceAction::Park {
            key: park::Key {
                name: workspace.name,
                dir: workspace.dir,
            },
            info: park::Info {
                note: "come back".into(),
                parked_at: "2026-11-27T00:00:00Z".into(),
            },
            bottom_terminals: workspace.bottom_terminals,
            tabs: workspace.tabs,
            active_tab: Some(0),
            done: false,
        },
        None,
    )
    .unwrap();
}

#[test]
fn chat_confirmation_and_captured_park_both_land_through_the_live_owner() {
    for chat_first in [true, false] {
        let (root, live, captured) = fixture();
        let settings = std::fs::read(root.path().join("settings.json")).unwrap();
        // Both producers start with this same loaded document. A raw chat
        // replacement would be absent from the lifecycle owner's next save.
        let store = DesktopStore::open(root.path()).unwrap();
        if chat_first {
            live.persist(&store).unwrap();
            park(&store, captured);
        } else {
            park(&store, captured);
            live.persist(&store).unwrap();
        }
        store.drain().wait().unwrap();
        let file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(root.path().join("workspaces.json")).unwrap())
                .unwrap();
        let workspace = &file.workspaces[0];
        assert_eq!(
            std::fs::read(root.path().join("settings.json")).unwrap(),
            settings
        );
        assert!(!workspace.active);
        assert_eq!(workspace.parked.as_ref().unwrap().note, "come back");
        assert_eq!(file.extra["future_document"]["keep"], true);
        assert_eq!(workspace.extra["future_workspace"], 42);
        assert_eq!(workspace.chats, ["earlier-id", "confirmed-id"]);
        assert_eq!(workspace.tabs.len(), 2);
        let saved = &workspace.tabs[0];
        assert_eq!(saved.chat_session_id, live.tab.chat_session_id);
        assert_eq!(saved.repo_dir, live.tab.repo_dir);
        assert_eq!(
            serde_json::to_value(&saved.agent_config).unwrap(),
            serde_json::to_value(&live.tab.agent_config).unwrap()
        );
        assert_eq!(saved.extra["future_tab"], true);
        assert_eq!(workspace.tabs[1].dir, "/other");
        assert_eq!(
            workspace.tabs[1].startup_command.as_deref(),
            Some("do not run")
        );
        assert_eq!(workspace.tabs[1].extra["future_other_tab"], true);
    }
}

#[test]
fn chat_write_owner_failure_reaches_caller_and_drain_without_changing_file() {
    let (root, live, _) = fixture();
    let path = root.path().join("workspaces.json");
    let original = std::fs::read(&path).unwrap();
    // A refused owner cannot be bypassed by a chat-side read/modify/write,
    // even if an external repair makes the document readable again.
    std::fs::write(&path, b"{partial").unwrap();
    let store = DesktopStore::open(root.path()).unwrap();
    std::fs::write(&path, &original).unwrap();
    let shutdown = RuntimeShutdown::new();
    let (reply, saved) = std::sync::mpsc::channel();
    shutdown
        .sender
        .send(ShutdownCommand::Persist(live.submit(&store), reply))
        .unwrap();
    let error = saved.recv().unwrap().unwrap_err();
    assert!(error.contains("Save confirmed Claude session"), "{error}");
    assert!(
        error.contains("parse") && error.contains("workspaces.json"),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(
        shutdown
            .drain()
            .unwrap_err()
            .to_string()
            .contains("workspaces.json")
    );
}

#[test]
fn quit_drain_waits_for_pending_chat_write_on_the_live_owner() {
    let (root, live, _) = fixture();
    let store = DesktopStore::open(root.path()).unwrap();
    let (entered, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let blocked = store.transact_workspaces(move |_| {
        entered.send(()).unwrap();
        gate.recv().unwrap();
        Ok(())
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let shutdown = RuntimeShutdown::new();
    let (reply, saved) = std::sync::mpsc::channel();
    shutdown
        .sender
        .send(ShutdownCommand::Persist(live.submit(&store), reply))
        .unwrap();
    // This is the same queue drain registered with the app's quit barrier.
    let (drained, completion) = mpsc::channel();
    let quitting = std::thread::spawn(move || {
        let result = shutdown.drain().map_err(|error| error.to_string());
        drained.send(result).unwrap();
    });
    let early = completion.recv_timeout(Duration::from_millis(150));
    let finished_early = early.is_ok();
    release.send(()).unwrap();
    blocked.wait().unwrap();
    let result = match early {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            completion.recv_timeout(Duration::from_secs(5)).unwrap()
        }
        Err(error) => panic!("quit drain disconnected: {error}"),
    };
    result.unwrap();
    saved.recv().unwrap().unwrap();
    quitting.join().unwrap();
    let gitterm_core::desktop_store::LoadState::Valid(document) =
        store.snapshot().wait().unwrap().workspaces.loaded
    else {
        panic!("valid owner document");
    };
    assert_eq!(
        document.workspaces[0].tabs[0].chat_session_id.as_deref(),
        Some("confirmed-id")
    );
    assert!(
        !finished_early,
        "quit finished before the pending chat write"
    );
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(
        saved["workspaces"][0]["tabs"][0]["chat_session_id"],
        "confirmed-id"
    );
}

#[test]
fn chat_refuses_duplicate_legacy_workspace_identity_before_writing() {
    let (root, live, _) = fixture();
    let store = DesktopStore::open(root.path()).unwrap();
    store
        .transact_workspaces(|file| {
            file.workspaces.push(file.workspaces[0].clone());
            Ok(())
        })
        .wait()
        .unwrap();
    let path = root.path().join("workspaces.json");
    let before = std::fs::read(&path).unwrap();
    assert!(
        live.persist(&store)
            .unwrap_err()
            .to_string()
            .contains("Workspace identity is ambiguous")
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn failed_chat_atomic_save_keeps_file_and_owner_snapshot_intact() {
    use gitterm_core::{state_lock::StateLock, workspace_document::LOCK_FILE};
    use std::os::unix::fs::PermissionsExt;
    let (root, live, _) = fixture();
    let path = root.path().join("workspaces.json");
    let original = std::fs::read(&path).unwrap();
    let store = DesktopStore::open(root.path()).unwrap();
    // Leave the existing lock openable so the failure occurs creating the
    // atomic replacement's temporary file.
    drop(StateLock::acquire_named(root.path(), LOCK_FILE).unwrap());
    let permissions = std::fs::metadata(root.path()).unwrap().permissions();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let shutdown = RuntimeShutdown::new();
    let (reply, saved) = std::sync::mpsc::channel();
    shutdown
        .sender
        .send(ShutdownCommand::Persist(live.submit(&store), reply))
        .unwrap();
    let result = saved.recv().unwrap();
    std::fs::set_permissions(root.path(), permissions).unwrap();
    let error = result.unwrap_err();
    assert!(
        error.contains("cannot write") && error.contains("workspaces.json"),
        "{error}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let gitterm_core::desktop_store::LoadState::Valid(document) =
        store.snapshot().wait().unwrap().workspaces.loaded
    else {
        panic!("valid owner document");
    };
    assert!(document.workspaces[0].tabs[0].chat_session_id.is_none());
    assert!(shutdown.drain().is_err());
    store.drain().wait().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn acknowledged_settings_survive_a_park_captured_for_an_already_confirmed_chat() {
    let (root, live, mut captured) = fixture();
    captured.tabs[0].chat_session_id = live.tab.chat_session_id.clone();
    captured.tabs[0].agent_config = Some(default_config());
    captured.tabs[0].repo_dir = Some(captured.dir.clone());
    let store = DesktopStore::open(root.path()).unwrap();
    let prior = captured.clone();
    store
        .transact_workspaces(move |file| {
            file.workspaces[0] = prior;
            Ok(())
        })
        .wait()
        .unwrap();
    // The provider acknowledges new settings after Park captured the old ones,
    // and its save reaches the owner ahead of the background park operation.
    live.persist(&store).unwrap();
    park(&store, captured);
    let gitterm_core::desktop_store::LoadState::Valid(file) =
        store.snapshot().wait().unwrap().workspaces.loaded
    else {
        panic!("valid owner document");
    };
    let saved = &file.workspaces[0].tabs[0];
    assert_eq!(
        serde_json::to_value(&saved.agent_config).unwrap(),
        serde_json::to_value(&live.tab.agent_config).unwrap()
    );
    assert_eq!(saved.repo_dir, live.tab.repo_dir);
}

#[test]
fn review_regression_f1_chat_confirmation_then_repo_edit_keeps_tab() {
    use gitterm_core::workspace_config::{RepoEdit, WorkspaceTarget};
    let (root, live, _captured) = fixture();
    let store = DesktopStore::open(root.path()).unwrap();
    live.persist(&store).unwrap();
    let snapshot = store.snapshot().wait().unwrap();
    let gitterm_core::desktop_store::LoadState::Valid(file) = snapshot.workspaces.loaded else {
        panic!("valid")
    };
    let target = WorkspaceTarget::of(&file.workspaces[0]);
    store
        .try_edit_workspaces(move |file| {
            file.edit_repo(
                &target,
                RepoEdit::Add {
                    dir: PathBuf::from("/fixture/extra"),
                    detected_command: None,
                },
            )
        })
        .wait()
        .unwrap();
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(root.path().join("workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(
        file.workspaces[0].tabs[0].chat_session_id.as_deref(),
        Some("confirmed-id")
    );
    assert_eq!(file.workspaces[0].tabs.len(), 2);
    assert!(file.workspaces[0].repos.contains(&"/fixture/extra".into()));
}

#[test]
fn review_regression_f4_queued_chat_write_resolves_renamed_workspace_by_caller() {
    use gitterm_core::workspace_config::{RepoEdit, WorkspaceTarget};
    let (root, mut live, _captured) = fixture();
    let store = DesktopStore::open(root.path()).unwrap();
    live.persist(&store).unwrap();
    let snapshot = store.snapshot().wait().unwrap();
    let gitterm_core::desktop_store::LoadState::Valid(file) = snapshot.workspaces.loaded else {
        panic!("valid")
    };
    let target = WorkspaceTarget::of(&file.workspaces[0]);
    store
        .try_edit_workspaces(move |file| {
            file.edit_repo(&target, RepoEdit::Rename("Renamed".into()))
        })
        .wait()
        .unwrap();
    // This queued clone still carries the old display name.
    live.tab.startup_command = Some("placeholder resume".into());
    live.persist(&store).unwrap();
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(root.path().join("workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(file.workspaces[0].name, "Renamed");
    assert_eq!(
        file.workspaces[0].tabs[0].startup_command,
        live.tab.startup_command
    );
}

#[test]
fn live_unsent_save_is_not_reordered_after_close_by_a_blocked_shutdown_queue() {
    let (root, mut live, _) = fixture();
    live.tab.chat_session_id = None;
    let store = DesktopStore::open(root.path()).unwrap();
    let shutdown = RuntimeShutdown::new();
    let (release, gate) = std::sync::mpsc::channel();
    shutdown.sender.send(ShutdownCommand::Wait(gate)).unwrap();
    let (reply, _saved) = std::sync::mpsc::channel();
    shutdown
        .sender
        .send(ShutdownCommand::Persist(live.submit(&store), reply))
        .unwrap();
    store
        .transact_workspaces(|file| {
            file.workspaces[0]
                .tabs
                .retain(|tab| tab.session_uid.as_deref() != Some("caller"));
            Ok(())
        })
        .wait()
        .unwrap();
    release.send(()).unwrap();
    shutdown.drain().unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("workspaces.json")).unwrap())
            .unwrap();
    assert!(
        saved["workspaces"][0]["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tab| tab["session_uid"] != "caller")
    );
}

#[test]
fn tru274_w6a_bg20_confirmed_chat_keeps_its_other_workspace_owner() {
    let (root, live, _) = fixture();
    let path = root.path().join("workspaces.json");
    let mut file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut other = file.workspaces[0].clone();
    other.name = "Other placeholder".into();
    other.dir = root.path().join("other").display().to_string();
    other.tabs.clear();
    other.chats = vec!["confirmed-id".into()];
    file.workspaces.push(other);
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    let store = DesktopStore::open(root.path()).unwrap();
    live.persist(&store).unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(saved.workspaces[0].chats, ["earlier-id"]);
    assert_eq!(saved.workspaces[1].chats, ["confirmed-id"]);
}

#[test]
fn ended_host_observation_fences_a_delayed_attach_handle_save() {
    let (root, mut live, _) = fixture();
    let store = DesktopStore::open(root.path()).unwrap();
    live.tab
        .extra
        .insert(crate::local_agent::CHAT_ID.into(), "obsolete-handle".into());
    store
        .transact_workspaces(|file| {
            file.workspaces[0].tabs[0]
                .extra
                .insert("agent_chat_ended".into(), true.into());
            Ok(())
        })
        .wait()
        .unwrap();
    live.persist(&store).unwrap();
    let gitterm_core::desktop_store::LoadState::Valid(file) =
        store.snapshot().wait().unwrap().workspaces.loaded
    else {
        panic!("saved workspace missing");
    };
    assert!(
        !file.workspaces[0].tabs[0]
            .extra
            .contains_key(crate::local_agent::CHAT_ID)
    );
    assert_eq!(file.workspaces[0].tabs[0].extra["agent_chat_ended"], true);
}

#[test]
fn delayed_acp_save_follows_the_exact_tab_through_two_moves() {
    use gitterm_core::{chat::types::AcpAgent, remote::catalog::CATALOG_TAB_ID};
    let root = tempfile::tempdir().unwrap();
    let mut file = serde_json::from_value::<gitterm_core::workspace_config::WorkspacesFile>(
        serde_json::json!({"active_workspace":0,"workspaces":(0..3).map(|index| serde_json::json!({
            "name":"Same name","abbrev":"A","color":"blue","dir":root.path(),
            "workspace_uid":format!("10000000-0000-4000-8000-00000000000{index}"),"tabs":[]
        })).collect::<Vec<_>>()}),
    )
    .unwrap();
    let mut saved = tab(
        root.path(),
        "fixture-caller".into(),
        Some("fixture-provider".into()),
    );
    saved.agent_config = Some(AgentBackendConfig::Acp {
        agent: AcpAgent::Codex,
        model: "fixture".into(),
        mode: None,
        effort: None,
    });
    let origin = file.workspaces[0].workspace_uid.clone().unwrap();
    saved
        .extra
        .insert(CATALOG_TAB_ID.into(), "fixture-tab".into());
    saved.extra.insert(
        super::super::acp::OWNER_WORKSPACE_UID.into(),
        origin.clone().into(),
    );
    let mut delayed = LiveTab::new(
        ServiceContext::production(root.path(), "moved-acp-save-test").unwrap(),
        &file.workspaces[0],
        saved.clone(),
    );
    delayed.tab.extra.insert(
        super::super::acp::OWNER_WORKSPACE_UID.into(),
        "stale owner".into(),
    );
    delayed.tab.startup_command = Some("saved settings".into());
    file.workspaces[0].tabs.push(saved);
    for source in 0..2 {
        let tab = file.workspaces[source].tabs.remove(0);
        file.workspaces[source + 1].tabs.push(tab);
        assert_eq!(
            delayed.update_document(&mut file, true, false).unwrap(),
            source + 1
        );
        let tab = &file.workspaces[source + 1].tabs[0];
        assert_eq!(tab.extra[super::super::acp::OWNER_WORKSPACE_UID], origin);
        assert_eq!(tab.startup_command.as_deref(), Some("saved settings"));
        assert!(file.workspaces[source].tabs.is_empty());
    }
    let tab = file.workspaces[2].tabs.remove(0);
    assert!(delayed.update_document(&mut file, true, false).is_err());
    assert!(file.workspaces.iter().all(|row| row.tabs.is_empty()));
    file.workspaces[2].tabs.push(tab);
    file.workspaces[2].tabs[0]
        .extra
        .insert(CATALOG_TAB_ID.into(), "new-tab".into());
    assert!(delayed.update_document(&mut file, true, false).is_err());
}

#[test]
fn acp_history_open_assigns_the_first_uid_to_the_verified_tab() {
    use gitterm_core::{chat::types::AcpAgent, remote::catalog::CATALOG_TAB_ID};
    let root = tempfile::tempdir().unwrap();
    let mut file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[{
            "name":"Fixture","abbrev":"F","color":"blue","dir":root.path(),
            "workspace_uid":"10000000-0000-4000-8000-000000000001","tabs":[]
        }]}))
        .unwrap();
    let mut incoming = tab(
        root.path(),
        "first-caller".into(),
        Some("legacy-provider".into()),
    );
    incoming.agent_config = Some(AgentBackendConfig::Acp {
        agent: AcpAgent::Codex,
        model: "fixture".into(),
        mode: None,
        effort: None,
    });
    incoming.extra.insert(
        CATALOG_TAB_ID.into(),
        "10000000-0000-4000-8000-000000000002".into(),
    );
    let mut old = incoming.clone();
    old.session_uid = None;
    file.workspaces[0].tabs.push(old.clone());
    let live = LiveTab::new(
        ServiceContext::production(root.path(), "acp-history-open").unwrap(),
        &file.workspaces[0],
        incoming,
    );
    file.workspaces[0].tabs.push(old);
    assert!(live.update_document(&mut file, true, true).is_err());
    file.workspaces[0].tabs.pop();
    live.update_document(&mut file, true, true).unwrap();
    let saved = &mut file.workspaces[0].tabs[0];
    assert_eq!(saved.session_uid.as_deref(), Some("first-caller"));
    assert_eq!(saved.extra[CATALOG_TAB_ID], live.tab.extra[CATALOG_TAB_ID]);
    saved.session_uid = Some("conflicting-caller".into());
    assert!(live.update_document(&mut file, true, true).is_err());
}

#[test]
fn a_confirmed_acp_chat_saves_settings_after_its_checkout_is_deleted() {
    use gitterm_core::chat::types::AcpAgent;
    let root = tempfile::tempdir().unwrap();
    let checkout = root.path().join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_value(serde_json::json!({"workspaces":[{
            "name":"A","abbrev":"A","color":"blue","dir":root.path(),
            "workspace_uid":"00000000-0000-4000-8000-000000000001","tabs":[]
        }],"active_workspace":0}))
        .unwrap();
    let config = |model: &str| {
        Some(AgentBackendConfig::Acp {
            agent: AcpAgent::Codex,
            model: model.into(),
            mode: None,
            effort: None,
        })
    };
    let mut draft = tab(&checkout, "fresh-uid".into(), None);
    draft.agent_config = config("first");
    let mut live = LiveTab::new(
        ServiceContext::production(root.path(), "deleted-checkout-fixture").unwrap(),
        &file.workspaces[0],
        draft,
    );
    std::fs::write(
        root.path().join("workspaces.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();
    let store = DesktopStore::open(root.path()).unwrap();
    let reservation = live.submit_acp_open(&store).wait().unwrap().unwrap();
    live.acp_reservation = Some(Arc::new(std::sync::OnceLock::from(reservation)));
    live.tab.chat_session_id = Some("fresh-provider".into());
    live.submit(&store).wait().unwrap();
    std::fs::remove_dir(&checkout).unwrap();
    live.tab.agent_config = config("second");
    live.submit(&store).wait().unwrap();
    assert_eq!(
        store.committed_workspaces().wait().unwrap().workspaces[0].tabs[0].agent_config,
        config("second")
    );
}

#[test]
fn acp_confirmation_rejects_a_replaced_fresh_reservation() {
    use gitterm_core::{chat::types::AcpAgent, remote::catalog::CATALOG_TAB_ID};
    let root = tempfile::tempdir().unwrap();
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_value(serde_json::json!({"workspaces":[{
            "name":"A","abbrev":"A","color":"blue","dir":root.path(),
            "workspace_uid":"00000000-0000-4000-8000-000000000001","tabs":[]
        }],"active_workspace":0}))
        .unwrap();
    let mut draft = tab(root.path(), "fresh-uid".into(), None);
    draft.agent_config = Some(AgentBackendConfig::Acp {
        agent: AcpAgent::Codex,
        model: "fixture".into(),
        mode: None,
        effort: None,
    });
    let mut live = LiveTab::new(
        ServiceContext::production(root.path(), "fresh-reservation-fixture").unwrap(),
        &file.workspaces[0],
        draft,
    );
    std::fs::write(
        root.path().join("workspaces.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();
    let store = DesktopStore::open(root.path()).unwrap();
    let reservation = live.submit_acp_open(&store).wait().unwrap().unwrap();
    let reserved = reservation.id.clone();
    assert_eq!(
        store.committed_workspaces().wait().unwrap().workspaces[0].tabs[0].extra[CATALOG_TAB_ID],
        reserved,
    );
    live.acp_reservation = Some(Arc::new(std::sync::OnceLock::from(reservation)));
    live.tab.chat_session_id = Some("fresh-provider".into());
    let original = store.committed_workspaces().wait().unwrap().workspaces[0].tabs[0].clone();
    let outside = root.path().parent().unwrap().display().to_string();
    for (field, value, reason) in [
        (
            super::super::acp::OWNER_WORKSPACE_UID,
            "00000000-0000-4000-8000-000000000099".to_owned(),
            "origin changed",
        ),
        ("tab_kind", "terminal".into(), "identity changed"),
        ("dir", outside.clone(), "checkout changed"),
        ("repo_dir", outside, "checkout changed"),
    ] {
        let mut replaced = serde_json::to_value(&original).unwrap();
        replaced[field] = value.into();
        let replaced: WorkspaceTabConfig = serde_json::from_value(replaced).unwrap();
        store
            .transact_workspaces({
                let replaced = replaced.clone();
                move |file| {
                    file.workspaces[0].tabs[0] = replaced;
                    Ok(())
                }
            })
            .wait()
            .unwrap();
        let error = live.submit(&store).wait().unwrap_err();
        assert!(error.contains(reason), "{field}: {error}");
        assert_eq!(
            store.committed_workspaces().wait().unwrap().workspaces[0].tabs[0],
            replaced
        );
    }
    store
        .transact_workspaces({
            let original = original.clone();
            move |file| {
                file.workspaces[0].tabs[0] = original;
                Ok(())
            }
        })
        .wait()
        .unwrap();
    live.submit(&store).wait().unwrap();
    let confirmed = store.committed_workspaces().wait().unwrap();
    let confirmed = &confirmed.workspaces[0].tabs[0];
    assert_eq!(confirmed.chat_session_id.as_deref(), Some("fresh-provider"));
    assert!(
        !confirmed
            .extra
            .contains_key(super::super::acp::OWNER_WORKSPACE_UID)
    );
    let replacement = uuid::Uuid::new_v4().to_string();
    store
        .transact_workspaces({
            let replacement = replacement.clone();
            move |file| {
                let mut tab = original;
                tab.extra.insert(CATALOG_TAB_ID.into(), replacement.into());
                file.workspaces[0].tabs[0] = tab;
                Ok(())
            }
        })
        .wait()
        .unwrap();
    assert!(
        live.submit(&store)
            .wait()
            .unwrap_err()
            .contains("identity changed")
    );
    use gitterm_core::remote::task_host_link::{AcpChatBinding, CheckoutBinding};
    let fence = Arc::new(());
    let adoption = crate::remote_workspaces::adopt_acp_batch(
        &store,
        vec![(
            crate::remote_workspaces::AcpRegistration {
                recipient: gitterm_core::tasks::AgentDeliveryRecipient {
                    session_uid: "fresh-uid".into(),
                    agent_chat_id: "acp-fresh-uid".into(),
                    workspace: "A".into(),
                    cwd: root.path().to_path_buf(),
                    claude_session_id: Some("fresh-provider".into()),
                },
                binding: Some(AcpChatBinding {
                    origin_workspace_uid: "00000000-0000-4000-8000-000000000001".into(),
                    agent: "codex".into(),
                    checkout_binding: Some(CheckoutBinding::CatalogTabId(reserved.clone())),
                }),
            },
            Arc::downgrade(&fence),
        )],
        false,
    )
    .wait()
    .unwrap();
    assert!(matches!(
        adoption.checks.as_slice(),
        [crate::remote_workspaces::AcpRegistrationCheck::Conflict(_)]
    ));
    assert!(adoption.changed_tabs.is_empty());

    let file = store.committed_workspaces().wait().unwrap();
    assert_eq!(
        file.workspaces[0].tabs[0].extra[CATALOG_TAB_ID],
        replacement
    );
    assert!(file.workspaces[0].tabs[0].chat_session_id.is_none());
    assert!(
        !file.workspaces[0].tabs[0]
            .extra
            .contains_key(crate::local_agent::CHAT_ID)
    );

    store
        .transact_workspaces(move |file| {
            let workspace = &mut file.workspaces[0];
            workspace.tabs[0]
                .extra
                .insert(CATALOG_TAB_ID.into(), reserved.into());
            workspace.bottom_terminals.push(
                serde_json::from_value(serde_json::json!({
                    "dir":workspace.dir, "chat_session_id":"fresh-provider",
                    "agent_config":{"backend":"acp", "agent":"codex", "model":{"malformed":true}}
                }))
                .unwrap(),
            );
            Ok(())
        })
        .wait()
        .unwrap();
    assert!(
        live.submit(&store)
            .wait()
            .unwrap_err()
            .contains("bottom terminal")
    );
}
