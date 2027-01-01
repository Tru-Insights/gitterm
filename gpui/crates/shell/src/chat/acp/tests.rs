use super::*;
use gitterm_core::{
    chat::types::AcpAgent,
    workspace_config::{WorkspaceConfig, WorkspaceTabConfig},
};

#[derive(Default)]
struct CaptureAgent {
    starts: std::sync::Mutex<Vec<RemoteAcpChatStart>>,
    streams: std::sync::Mutex<Vec<tokio::sync::mpsc::UnboundedSender<HarnessEvent>>>,
}

impl crate::remote_client::RemoteClient for CaptureAgent {
    fn handshake(
        &self,
        _: &gitterm_core::remote::config::RemoteAgentConfig,
    ) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
        unreachable!("ACP selects its agent through the live link")
    }
    fn list_dir(
        &self,
        _: &gitterm_core::remote::config::RemoteAgentConfig,
        _: String,
    ) -> gitterm_core::remote::source::SourceDirListing {
        unreachable!("ACP does not discover remote folders in the view")
    }
    fn list_sessions(
        &self,
        _: &gitterm_core::remote::ssh_sessions::RemoteHostConfig,
    ) -> gitterm_core::remote::ssh_sessions::RemoteSessionsSnapshot {
        unreachable!("ACP does not use terminal sessions")
    }
    fn list_phones(
        &self,
        _: &gitterm_core::remote::config::RemoteAgentConfig,
    ) -> Result<Vec<gitterm_core::remote::phone_panel::PairedPhoneInfo>, String> {
        unreachable!("ACP uses the existing agent connection")
    }
    fn acp_chat_runtime(
        &self,
        _: &gitterm_core::remote::config::RemoteAgentConfig,
        mut start: RemoteAcpChatStart,
        persist: Box<dyn FnOnce() -> Result<String, String> + Send>,
        _: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(Session, tokio::sync::mpsc::UnboundedReceiver<HarnessEvent>), String> {
        start.catalog_tab_id = Some(persist()?);
        self.starts.lock().unwrap().push(start);
        let (commands, _) = tokio::sync::mpsc::unbounded_channel();
        let (wire, events) = tokio::sync::mpsc::unbounded_channel();
        self.streams.lock().unwrap().push(wire);
        Ok((Session::from_port(commands, false), events))
    }
}

fn isolated_launch_probe(name: &str) -> Option<PathBuf> {
    if let Some(trace) = std::env::var_os("GITTERM_TEST_ACP_LAUNCH_TRACE") {
        return Some(trace.into());
    }
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let trace = root.path().join("launches");
    for program in ["agy", "opencode"] {
        super::super::tests::script(
            root.path(),
            program,
            "#!/bin/sh\nprintf '%s\n' \"$0\" >> \"$GITTERM_TEST_ACP_LAUNCH_TRACE\"\n",
        );
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("chat::acp::tests::{name}"),
            "--nocapture",
        ])
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", format!("{}:/usr/bin:/bin", root.path().display()))
        .env("TMPDIR", root.path())
        .env("GITTERM_V6_CONFIG_DIR", root.path().join("config"))
        .env("GITTERM_TEST_ACP_LAUNCH_TRACE", &trace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!trace.exists(), "GPUI launched a provider");
    None
}

fn install_capture_agent(
    services: gitterm_core::preview::service::ServiceContext,
    store: gitterm_core::desktop_store::DesktopStore,
    client: &Arc<CaptureAgent>,
    commands: &tokio::sync::mpsc::UnboundedSender<crate::local_agent::Command>,
    cx: &mut gpui::TestAppContext,
) {
    cx.update(|cx| {
        policy::install_live(services, cx).unwrap();
        cx.set_global(crate::workspace_config::LiveWorkspaces(store));
        cx.set_global(crate::local_agent::Access::linked(
            super::super::remote::Binding {
                agent_local: true,
                tools_workspace: None,
                agent: serde_json::from_value(serde_json::json!({
                    "id":"fixture-agent", "name":"Fixture Agent", "endpoint":"http://127.0.0.1:1",
                    "auth":{"type":"token","token_ref":"env:FIXTURE"},
                }))
                .unwrap(),
                client: client.clone(),
                running_chats: Default::default(),
            },
            commands,
        ));
    });
}

#[gpui::test]
fn saved_acp_opens_its_recorded_checkout_through_the_agent(cx: &mut gpui::TestAppContext) {
    let Some(trace) =
        isolated_launch_probe("saved_acp_opens_its_recorded_checkout_through_the_agent")
    else {
        return;
    };
    for program in ["agy", "opencode"] {
        // Positive control for the same PATH resolver and OS process creation.
        let resolved = acp_launch::resolve_program(program).unwrap();
        assert_eq!(resolved, trace.parent().unwrap().join(program));
        assert!(
            std::process::Command::new(resolved)
                .arg("acp")
                .status()
                .unwrap()
                .success()
        );
    }
    assert_eq!(std::fs::read_to_string(&trace).unwrap().lines().count(), 2);
    std::fs::remove_file(&trace).unwrap();
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let (root, preview) = super::super::tests::fixture();
    let state = root.path().join("acp-state");
    std::fs::create_dir(&state).unwrap();
    let services =
        gitterm_core::preview::service::ServiceContext::production(&state, "acp-fixture").unwrap();
    let workspace: WorkspaceConfig = serde_json::from_value(serde_json::json!({
        "name": "Destination", "abbrev": "DS", "color": "blue", "dir": root.path(),
        "workspace_uid": "10000000-0000-4000-8000-000000000001", "tabs": [],
        "run_chats_in_agent": false,
    }))
    .unwrap();
    std::fs::write(
        state.join("workspaces.json"),
        serde_json::to_vec(
            &serde_json::json!({"active_workspace":0,"workspaces":[workspace.clone()]}),
        )
        .unwrap(),
    )
    .unwrap();
    let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
    let client = Arc::new(CaptureAgent::default());
    let (commands, _receiver) = tokio::sync::mpsc::unbounded_channel();
    install_capture_agent(services, store.clone(), &client, &commands, cx);
    let shutdown = RuntimeShutdown::new();
    for (agent, id) in [
        (AcpAgent::Antigravity, "saved-agy"),
        (AcpAgent::OpenCode, "saved-opencode"),
    ] {
        let uid = uuid::Uuid::new_v4().to_string();
        let mut tab = resume::tab(root.path(), uid.clone(), Some(id.into()));
        tab.agent_config = Some(AgentBackendConfig::Acp {
            agent,
            model: "recorded".into(),
            mode: None,
            effort: None,
        });
        let catalog_id = uuid::Uuid::new_v4().to_string();
        tab.extra.insert(
            gitterm_core::remote::catalog::CATALOG_TAB_ID.into(),
            catalog_id.clone().into(),
        );
        if agent == AcpAgent::OpenCode {
            tab.session_uid = None;
        }
        let saved_tab = tab.clone();
        store
            .transact_workspaces(move |file| {
                file.workspaces[0].tabs.push(saved_tab);
                Ok(())
            })
            .wait()
            .unwrap();
        let mut background = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            background = Some(cx.new(|cx| {
                ChatPane::resume(
                    shutdown.clone(),
                    preview.clone(),
                    workspace.clone(),
                    tab,
                    None,
                    window,
                    cx,
                )
                .unwrap()
            }));
            gpui::Empty
        });
        let pane = background.unwrap();
        let uid = pane.read_with(cx, |pane, _| pane.target().session_uid);
        assert!(uuid::Uuid::parse_str(&uid).is_ok());
        // The saved chat is mounted in the background and has never opened a
        // provider stream. The task-host link already knows its persisted UID.
        assert!(client.starts.lock().unwrap().is_empty());
        pane.read_with(cx, |pane, _| {
            assert!(!*pane.acp_visible.borrow());
            assert!(pane.controller.runtime.is_none());
            assert_eq!(pane.notification_attention.test_reason(), None);
        });
        cx.update(|_, cx| host_attention(&uid, true, true, None, cx));
        assert_eq!(
            pane.read_with(cx, |pane, _| pane.notification_attention.test_reason()),
            Some(gitterm_core::attention::AttentionReason::HumanInputRequired),
        );
        cx.update(|_, cx| host_attention(&uid, true, false, None, cx));
        assert_eq!(
            pane.read_with(cx, |pane, _| pane.notification_attention.test_reason()),
            None
        );
        pane.update(cx, |pane, cx| pane.load_acp_history(cx));
        let start = client.starts.lock().unwrap().pop().unwrap();
        assert_eq!(start.session_uid, uid);
        assert_eq!(
            start.workspace_uid,
            workspace.workspace_uid.clone().unwrap()
        );
        assert_eq!(start.resume.as_deref(), Some(id));
        assert_eq!(start.config.backend(), AgentBackend::Acp(agent));
        let file = store.committed_workspaces().wait().unwrap();
        let saved = file.workspaces[0]
            .tabs
            .iter()
            .find(|tab| tab.session_uid.as_deref() == Some(&uid))
            .unwrap();
        assert_eq!(
            saved.extra[gitterm_core::remote::catalog::CATALOG_TAB_ID],
            catalog_id
        );
        assert!(
            !saved.extra.contains_key(OWNER_WORKSPACE_UID),
            "existing ACP session acquired a fabricated origin"
        );
        pane.update(cx, |pane, cx| {
            let note = "Close the old GitTerm (Iced) to continue this chat here";
            assert!(pane.receive_acp_event(
                &RuntimeEvent::Harness(HarnessEvent::ReadOnly {
                    reason: note.into(),
                }),
                cx
            ));
            assert_eq!(pane.acp_read_only.as_deref(), Some(note));
        });
        pane.update(cx, |pane, cx| pane.close(cx));
        cx.update(|_, cx| host_attention(&uid, true, true, None, cx));
        assert_eq!(
            pane.read_with(cx, |pane, _| pane.notification_attention.test_reason()),
            None
        );
    }
    shutdown.drain().unwrap();
    assert!(!trace.exists());
}

#[gpui::test]
fn read_only_acp_retries_on_window_activation_and_pane_click(cx: &mut gpui::TestAppContext) {
    let Some(_) =
        isolated_launch_probe("read_only_acp_retries_on_window_activation_and_pane_click")
    else {
        return;
    };
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let (root, preview) = super::super::tests::fixture();
    let state = root.path().join("acp-state");
    std::fs::create_dir(&state).unwrap();
    let services =
        gitterm_core::preview::service::ServiceContext::production(&state, "acp-fixture").unwrap();
    std::fs::write(
        state.join("workspaces.json"),
        serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{
                "name": "Fixture", "abbrev": "FX", "color": "blue", "dir": root.path(),
                "workspace_uid": uuid::Uuid::new_v4(),
                "tabs": [{
                    "dir": root.path(), "tab_kind": "agent", "session_uid": uuid::Uuid::new_v4(),
                    "chat_session_id": "saved-opencode",
                    "agent_config": {"backend": "acp", "agent": "opencode", "model": ""}
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
    let client = Arc::new(CaptureAgent::default());
    let (commands, _receiver) = tokio::sync::mpsc::unbounded_channel();
    install_capture_agent(services, store, &client, &commands, cx);
    let mut workspace_store = crate::preview::tests::guarded_store(preview.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut workspace_store, &state);
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(workspace_store), cx));
        crate::Shell::with_owner(
            std::rc::Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            preview.root(),
            true,
            window,
            cx,
        )
        .unwrap()
    });
    let pane = shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("expected the saved ACP pane");
        };
        chat.clone()
    });
    let read_only = |cx: &mut gpui::VisualTestContext, attempts: usize, replayed| {
        assert_eq!(client.starts.lock().unwrap().len(), attempts);
        pane.update(cx, |pane, cx| {
            assert!(pane.controller.runtime.is_some());
            let event = HarnessEvent::ReadOnly {
                reason: "Close the old GitTerm".into(),
            };
            let source = pane.controller.source.clone();
            pane.receive_runtime_event(&source, RuntimeEvent::Harness(event), cx);
            if replayed {
                pane.receive_runtime_event(
                    &source,
                    RuntimeEvent::Harness(HarnessEvent::HistoryReplayed { entries: vec![] }),
                    cx,
                );
            }
            pane.receive_runtime_event(
                &source,
                RuntimeEvent::Harness(HarnessEvent::ProcessExited { code: Some(0) }),
                cx,
            );
            assert!(pane.can_reopen_acp_history(cx));
        });
        cx.run_until_parked();
    };
    cx.run_until_parked();
    assert!(shell.read_with(cx, |shell, _| {
        shell.visible_chats.borrow().contains_key(&pane.entity_id())
    }));
    read_only(cx, 1, false);

    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.is_window_active()));
    read_only(cx, 2, true);

    let note = cx
        .debug_bounds("chat-read-only-note")
        .expect("read-only note");
    cx.simulate_click(note.center(), gpui::Modifiers::none());
    assert_eq!(client.starts.lock().unwrap().len(), 3);
    cx.simulate_click(note.center(), gpui::Modifiers::none());
    assert_eq!(client.starts.lock().unwrap().len(), 3);
}

#[gpui::test]
fn saved_chat_keeps_its_provider_identity_when_the_agent_is_unavailable(
    cx: &mut gpui::TestAppContext,
) {
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let (_, preview) = super::super::tests::fixture();
    let state = root.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let services =
        gitterm_core::preview::service::ServiceContext::production(&state, "acp-fixture").unwrap();
    let workspace: WorkspaceConfig = serde_json::from_value(serde_json::json!({
        "name": "Fixture", "abbrev": "FX", "color": "blue", "dir": root.path(),
        "workspace_uid": "10000000-0000-4000-8000-000000000001", "tabs": [],
    }))
    .unwrap();
    cx.update(|cx| policy::install_live(services, cx).unwrap());
    for agent in [AcpAgent::Antigravity, AcpAgent::OpenCode, AcpAgent::Gemini] {
        let tab: WorkspaceTabConfig = serde_json::from_value(serde_json::json!({
            "dir": root.path(), "tab_kind": "agent", "chat_session_id": "fixture-original",
            "session_uid": uuid::Uuid::new_v4().to_string(),
            "agent_config": { "backend": "acp", "agent": agent, "model": "" }
        }))
        .unwrap();
        let (pane, cx) = cx.add_window_view(|window, cx| {
            ChatPane::resume(
                RuntimeShutdown::new(),
                preview.clone(),
                workspace.clone(),
                tab,
                None,
                window,
                cx,
            )
            .unwrap()
        });
        pane.update(cx, |pane, cx| {
            pane.load_acp_history(cx);
            assert_eq!(pane.saved.session_id.as_deref(), Some("fixture-original"));
            assert!(pane.controller.runtime.is_none());
            if agent == AcpAgent::Gemini {
                assert!(pane.controller.config.read_only_note().is_some());
            } else {
                assert_eq!(
                    pane.resume_error.as_deref(),
                    Some("The owning GitTerm agent is unavailable")
                );
            }
        });
    }
}

#[test]
fn acp_replay_restores_requested_worker_anchor() {
    use gitterm_core::chat::types::{ItemKind, TurnStatus};
    use gitterm_core::harness::transcript::TranscriptEntry;
    let mut controller = Controller::new();
    controller.config = AgentBackendConfig::Acp {
        agent: AcpAgent::OpenCode,
        model: "placeholder-model".into(),
        mode: None,
        effort: None,
    };
    controller.adapter = ChatAdapter::default();
    controller.source = controller.adapter.begin_runtime(controller.target.clone());
    controller
        .adapter
        .bind_session(Some("placeholder-chat".into()));
    controller
        .adapter
        .begin_history(controller.target.clone(), controller.config.clone())
        .unwrap();
    let source = controller.source.clone();
    let entries = vec![
        TranscriptEntry::UserPrompt("start worker".into()),
        TranscriptEntry::Harness(HarnessEvent::ItemStarted {
            id: "placeholder-call".into(),
            kind: ItemKind::ToolCall {
                name: "mcp__gitterm_tasks__delegate_task".into(),
                input: serde_json::json!({}),
            },
        }),
        TranscriptEntry::Harness(HarnessEvent::ItemCompleted {
            id: "placeholder-call".into(),
            output: "placeholder-worker".into(),
            is_error: false,
        }),
        TranscriptEntry::Harness(HarnessEvent::TextDelta("after worker".into())),
        TranscriptEntry::Harness(HarnessEvent::TurnCompleted {
            status: TurnStatus::Completed,
            usage: serde_json::Value::Null,
            cost_usd: None,
            rate_limit: None,
        }),
    ];
    assert!(
        controller
            .apply_acp_history(
                &source,
                entries,
                &[("placeholder-worker".into(), "unknown".into())]
            )
            .is_some()
    );
    let mut model = gitterm_gpui_chat::model::ChatModel::from_conversation(
        &controller.adapter.state().conversation,
    );
    assert!(model.rows.iter().all(|row| row.delegation.is_none()));
    model.upsert_delegation(serde_json::from_value(serde_json::json!({
        "delegation":{"delegation_id":"placeholder-worker","kind":"implement","parent":{"session_uid":"placeholder-parent","workspace":"Fixture","cwd":"/fixture"},"child":{"runner":"task_session","task_id":"placeholder-task","preset_name":"Codex"},"brief":"Fixture","status":{"state":"running"},"created_at":"unknown","updated_at":"unknown"}
    })).unwrap());
    let anchor = model
        .rows
        .iter()
        .position(|row| row.roster_id.as_deref() == Some("dlg:placeholder-worker"))
        .unwrap();
    assert_eq!(
        model.rows[anchor - 1]
            .tool
            .as_ref()
            .unwrap()
            .output
            .as_deref(),
        Some("placeholder-worker")
    );
    assert_eq!(model.rows[anchor + 1].body, "after worker");
}
