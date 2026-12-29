//! Synthetic agent streams exercise Live's actual controller and core supervisor.
use super::*;
use gitterm_core::{
    chat::{
        state::AgentEvent,
        types::{HarnessCommand, RuntimeRequestKind},
    },
    harness::{
        claude::ClaudeSessionConfig,
        remote_chat::{self, RemoteChatTransport},
    },
    remote::{client::*, config::RemoteAgentConfig},
    workspace_config::WorkspaceConfig,
};
use gitterm_gpui_chat::{PermissionDecision, adapter::ReceiptState};
use std::sync::{Mutex, mpsc};
use tokio::sync::mpsc as channel;
use tokio_stream::wrappers::UnboundedReceiverStream;

mod r3a;
mod startup;

struct Call {
    open: ClaudeChatOpen,
    commands: channel::UnboundedReceiver<String>,
    frames: channel::UnboundedSender<Result<ClaudeChatFrame, RemoteAgentClientError>>,
    legacy: Option<channel::UnboundedSender<Result<String, RemoteAgentClientError>>>,
}
struct Fake {
    config: RemoteAgentClientConfig,
    persistent: bool,
    calls: mpsc::Sender<Call>,
    history: Mutex<Vec<AgentEvent>>,
    history_replay: Mutex<Option<gitterm_core::chat::history::HistoryReplay>>,
    attach_error: Mutex<Option<(mpsc::Receiver<()>, RemoteAgentClientError)>>,
    running: Mutex<Option<String>>,
    local_opens: Mutex<Vec<Option<String>>>,
}
struct Transport(Arc<Fake>);
impl std::ops::Deref for Transport {
    type Target = Fake;
    fn deref(&self) -> &Fake {
        &self.0
    }
}
impl RemoteChatTransport for Transport {
    fn config(&self) -> &RemoteAgentClientConfig {
        &self.config
    }
    async fn handshake(&self) -> std::result::Result<RemoteAgentHandshake, RemoteAgentClientError> {
        let mut capabilities = vec!["local_host".into(), "claude_chat".into()];
        if self.persistent {
            capabilities.extend([
                "claude_chat_persistent".into(),
                remote_chat::CLAUDE_DURABLE_OPEN_CAPABILITY.into(),
            ]);
        }
        Ok(RemoteAgentHandshake {
            owns_tasks: false,
            task_host_error: String::new(),
            remote_id: self.config.remote_id.clone(),
            endpoint: self.config.endpoint.clone(),
            agent_name: "Placeholder".into(),
            agent_version: "fixture".into(),
            protocol_version: 1,
            capabilities,
            home_dir: "/remote/home".into(),
        })
    }
    async fn claude_chat_attach(
        &self,
        open: ClaudeChatOpen,
        commands: channel::UnboundedReceiver<String>,
    ) -> std::result::Result<ClaudeChatFrameStream, RemoteAgentClientError> {
        let failure = self.attach_error.lock().unwrap().take();
        if let Some((release, error)) = failure {
            release.recv().unwrap();
            return Err(error);
        }
        let (frames, rx) = channel::unbounded_channel();
        self.calls
            .send(Call {
                open,
                commands,
                frames,
                legacy: None,
            })
            .unwrap();
        Ok(Box::pin(UnboundedReceiverStream::new(rx)))
    }
    async fn claude_chat(
        &self,
        start: String,
        commands: channel::UnboundedReceiver<String>,
    ) -> std::result::Result<ClaudeChatEventStream, RemoteAgentClientError> {
        let (events, rx) = channel::unbounded_channel();
        let (frames, _) = channel::unbounded_channel();
        self.calls
            .send(Call {
                open: ClaudeChatOpen::Start { start_json: start },
                commands,
                frames,
                legacy: Some(events),
            })
            .unwrap();
        Ok(Box::pin(UnboundedReceiverStream::new(rx)))
    }
}
struct Client(Arc<Fake>);
impl crate::remote_client::RemoteClient for Client {
    fn chat_runtime(
        &self,
        _: &RemoteAgentConfig,
        config: ClaudeSessionConfig,
        attach: Option<String>,
    ) -> std::result::Result<(Session, channel::UnboundedReceiver<HarnessEvent>), String> {
        assert!(config.mcp_servers.is_empty());
        assert!(config.snapshot_facts_dir.is_none());
        Ok(match attach {
            Some(id) => remote_chat::attach_remote(Transport(self.0.clone()), config, id),
            None => remote_chat::spawn_remote(Transport(self.0.clone()), config),
        })
    }
    fn local_chat_runtime(
        &self,
        _: &RemoteAgentConfig,
        config: ClaudeSessionConfig,
        start: crate::local_agent::Start,
        attach: Option<String>,
    ) -> std::result::Result<(Session, channel::UnboundedReceiver<HarnessEvent>), String> {
        self.0.local_opens.lock().unwrap().push(attach.clone());
        let mut request = remote_chat::RemoteClaudeChatStart::from_local_config(
            &config,
            start.workspace,
            start.session_uid,
            start.persist,
            start.allowed_tools,
        )?;
        request.workspace_uid = start.workspace_uid;
        Ok(remote_chat::spawn_local(
            Transport(self.0.clone()),
            config,
            request,
            attach,
        ))
    }
    fn chat_history(
        &self,
        _: &RemoteAgentConfig,
        _: &str,
    ) -> std::result::Result<Vec<AgentEvent>, String> {
        Ok(self.0.history.lock().unwrap().clone())
    }
    fn chat_history_replay(
        &self,
        remote: &RemoteAgentConfig,
        id: &str,
        _: &[(String, String)],
    ) -> Result<gitterm_core::chat::history::HistoryReplay, String> {
        match self.0.history_replay.lock().unwrap().clone() {
            Some(replay) => Ok(replay),
            None => self.chat_history(remote, id).map(Into::into),
        }
    }
    fn running_chats(
        &self,
        _: &RemoteAgentConfig,
    ) -> std::result::Result<Vec<(String, String)>, String> {
        Ok(self
            .0
            .running
            .lock()
            .unwrap()
            .clone()
            .map(|chat| ("placeholder-session".into(), chat))
            .into_iter()
            .collect())
    }
    fn overview_running_chats(
        &self,
        _: &RemoteAgentConfig,
    ) -> std::result::Result<Vec<RunningClaudeChat>, String> {
        Ok(self
            .0
            .running
            .lock()
            .unwrap()
            .clone()
            .map(|chat_id| RunningClaudeChat {
                chat_id,
                claude_session_id: "placeholder-session".into(),
                session_uid: "placeholder-caller".into(),
                cwd: "/remote/project".into(),
                workspace: "Placeholder".into(),
                state: RunningClaudeChatState::Idle,
                created_unix_secs: 0,
                last_activity_unix_secs: 0,
                attached_clients: 0,
            })
            .into_iter()
            .collect())
    }
    fn handshake(
        &self,
        _: &RemoteAgentConfig,
    ) -> std::result::Result<RemoteAgentHandshake, String> {
        Ok(RemoteAgentHandshake {
            owns_tasks: false,
            task_host_error: String::new(),
            remote_id: self.0.config.remote_id.clone(),
            endpoint: self.0.config.endpoint.clone(),
            agent_name: "Placeholder".into(),
            agent_version: "fixture".into(),
            protocol_version: 1,
            capabilities: vec!["claude_chat".into(), "claude_chat_persistent".into()],
            home_dir: "/remote/home".into(),
        })
    }
    fn list_dir(
        &self,
        _: &RemoteAgentConfig,
        _: String,
    ) -> gitterm_core::remote::source::SourceDirListing {
        unreachable!("no filesystem lookup")
    }
    fn list_sessions(
        &self,
        _: &gitterm_core::remote::ssh_sessions::RemoteHostConfig,
    ) -> gitterm_core::remote::ssh_sessions::RemoteSessionsSnapshot {
        unreachable!()
    }
    fn list_phones(
        &self,
        _: &RemoteAgentConfig,
    ) -> std::result::Result<Vec<gitterm_core::remote::phone_panel::PairedPhoneInfo>, String> {
        unreachable!()
    }
}
struct Fixture {
    _root: tempfile::TempDir,
    preview: Arc<gitterm_core::preview::Preview>,
    workspace: WorkspaceConfig,
    agent: RemoteAgentConfig,
    fake: Arc<Fake>,
    calls: mpsc::Receiver<Call>,
    shutdown: Arc<RuntimeShutdown>,
    store: gitterm_core::desktop_store::DesktopStore,
}
impl Fixture {
    fn new(cx: &mut gpui::TestAppContext, persistent: bool) -> Self {
        cx.background_executor.allow_parking();
        let (root, preview) = tests::fixture();
        let live = root.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let services =
            gitterm_core::preview::service::ServiceContext::production(&live, "synthetic").unwrap();
        let remote_id = format!(
            "placeholder-{}",
            root.path().file_name().unwrap().to_string_lossy()
        );
        let workspace: WorkspaceConfig = serde_json::from_value(serde_json::json!({"name":"Placeholder","abbrev":"P","color":"blue","dir":"/remote/project","guidelines_off":true,"location":{"kind":"remote_agent","remote_id":remote_id,"workspace_id":"fixture","root":"/remote/project"},"tabs":[]})).unwrap();
        std::fs::write(
            live.join("workspaces.json"),
            serde_json::to_vec(&serde_json::json!({"active_workspace":0,"workspaces":[workspace]}))
                .unwrap(),
        )
        .unwrap();
        let store = gitterm_core::desktop_store::DesktopStore::open(&live).unwrap();
        cx.update(|cx| {
            gpui_component::init(cx);
            policy::install_live(services, cx).unwrap();
            cx.set_global(crate::workspace_config::LiveWorkspaces(store.clone()));
        });
        let mut agent: RemoteAgentConfig = serde_json::from_value(serde_json::json!({"id":"placeholder","name":"Placeholder","endpoint":"http://placeholder.invalid:7777","auth":{"type":"token","token_ref":"env:UNUSED_PLACEHOLDER"}})).unwrap();
        agent.id = remote_id;
        std::fs::write(
            live.join("remote-agents.json"),
            serde_json::to_vec(&serde_json::json!({"remote_agents":[agent]})).unwrap(),
        )
        .unwrap();
        let (calls, rx) = mpsc::channel();
        Self {
            _root: root,
            preview,
            workspace,
            agent: agent.clone(),
            fake: Arc::new(Fake {
                config: agent.into(),
                persistent,
                calls,
                history: Mutex::new(vec![]),
                history_replay: Mutex::new(None),
                attach_error: Mutex::new(None),
                running: Mutex::new(None),
                local_opens: Mutex::new(vec![]),
            }),
            calls: rx,
            shutdown: RuntimeShutdown::new(),
            store,
        }
    }
    fn pane(&self, id: Option<&str>, window: &mut Window, cx: &mut Context<ChatPane>) -> ChatPane {
        let tab = resume::tab(
            PathBuf::from(&self.workspace.dir).as_path(),
            "placeholder-caller".into(),
            id.map(str::to_owned),
        );
        self.saved_pane(tab, window, cx)
    }
    fn saved_pane(
        &self,
        tab: gitterm_core::workspace_config::WorkspaceTabConfig,
        window: &mut Window,
        cx: &mut Context<ChatPane>,
    ) -> ChatPane {
        let agent_local = tab
            .extra
            .get(crate::local_agent::TAB_FLAG)
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let mut pane = ChatPane::resume(
            self.shutdown.clone(),
            self.preview.clone(),
            self.workspace.clone(),
            tab,
            Some(remote::Binding {
                agent_local,
                tools_workspace: None,
                agent: self.agent.clone(),
                client: Arc::new(Client(self.fake.clone())),
                running_chats: Default::default(),
            }),
            window,
            cx,
        )
        .unwrap();
        pane.load_saved_history(cx);
        pane
    }
}
fn wait(
    cx: &mut gpui::VisualTestContext,
    mut predicate: impl FnMut(&mut gpui::VisualTestContext) -> bool,
) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(6);
    loop {
        cx.run_until_parked();
        if predicate(cx) {
            return;
        }
        assert!(
            std::time::Instant::now() < end,
            "synthetic remote stream stalled"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
fn call(f: &Fixture, cx: &mut gpui::VisualTestContext) -> Call {
    let mut value = None;
    wait(cx, |_| {
        value = f.calls.try_recv().ok();
        value.is_some()
    });
    value.unwrap()
}
fn opened(call: &Call, head: u64, gap: bool) {
    call.frames
        .send(Ok(ClaudeChatFrame::Opened(ClaudeChatOpened {
            runtime_generation: None,
            chat_id: "placeholder-chat".into(),
            attached: true,
            claude_session_id: "placeholder-session".into(),
            head_seq: head,
            gap,
            read_only_reason: None,
        })))
        .unwrap();
}
fn event(call: &Call, event: HarnessEvent, seq: u64, redelivered: bool) {
    let json = serde_json::to_string(&event).unwrap();
    if let Some(events) = &call.legacy {
        events.send(Ok(json)).unwrap();
    } else {
        call.frames
            .send(Ok(ClaudeChatFrame::Event {
                json,
                seq,
                redelivered,
            }))
            .unwrap();
    }
}
fn send(pane: &Entity<ChatPane>, cx: &mut gpui::VisualTestContext) {
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| !pane.defaults_loading)
    });
    pane.update(cx, |pane, cx| {
        assert_eq!(
            pane.submit_prompt("synthetic prompt".into(), cx).state,
            ReceiptState::ChannelAccepted
        );
    });
}
fn receive_command(call: &mut Call, cx: &mut gpui::VisualTestContext) -> serde_json::Value {
    let mut value = None;
    wait(cx, |_| {
        value = call.commands.try_recv().ok();
        value.is_some()
    });
    serde_json::from_str(&value.unwrap()).unwrap()
}
fn detach(pane: &Entity<ChatPane>, call: Call, f: &Fixture, cx: &mut gpui::VisualTestContext) {
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
    let mut commands = call.commands;
    wait(cx, |_| match commands.try_recv() {
        Err(channel::error::TryRecvError::Disconnected) => true,
        Err(_) => false,
        Ok(command) => panic!("quit sent {command}"),
    });
    drop(call.frames);
    drop(call.legacy);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn golive20b_remote_start_permission_close_and_legacy(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, false);
    let (pane, cx) = cx.add_window_view(|window, cx| f.pane(None, window, cx));
    send(&pane, cx);
    let mut stream = call(&f, cx);
    let ClaudeChatOpen::Start { start_json } = &stream.open else {
        panic!("start")
    };
    let config: serde_json::Value = serde_json::from_str(start_json).unwrap();
    assert_eq!(config["cwd"], "/remote/project");
    assert!(config["resume"].is_null());
    let prompt = receive_command(&mut stream, cx);
    let message_id = prompt["data"]["id"].as_str().unwrap();
    assert_eq!(
        uuid::Uuid::parse_str(message_id).unwrap().get_version_num(),
        4
    );
    assert_eq!(
        prompt,
        serde_json::to_value(HarnessCommand::SendUserMessage(
            gitterm_core::chat::types::UserPrompt {
                text: "synthetic prompt".into(),
                images: vec![],
                id: Some(message_id.into())
            }
        ))
        .unwrap()
    );
    event(
        &stream,
        HarnessEvent::RuntimeRequest {
            request_id: "permission".into(),
            tool_use_id: "tool".into(),
            kind: RuntimeRequestKind::Permission {
                tool_name: "Write".into(),
                input: serde_json::json!({"file_path":"/remote/project/file"}),
                suggestions: vec![],
                decision_reason: None,
            },
        },
        1,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| {
            pane.controller.adapter.state().has_pending_requests()
        })
    });
    pane.update(cx, |pane, cx| {
        let identity = pane
            .controller
            .adapter
            .state()
            .request_identity(&pane.controller.source, &[], "permission")
            .unwrap();
        assert_eq!(
            pane.dispatch(
                ChatIntent::Answer {
                    identity,
                    answer: Box::new(ChatIntent::Permission {
                        request_id: "permission".into(),
                        decision: PermissionDecision::Deny {
                            reason: "synthetic denial".into()
                        }
                    })
                },
                cx
            )
            .state,
            ReceiptState::ChannelAccepted
        );
    });
    let answer = receive_command(&mut stream, cx);
    assert_eq!(answer["data"]["request_id"], "permission");
    assert!(answer.to_string().contains("synthetic denial"));
    let suggestion = serde_json::json!({"type":"addRules","destination":"localSettings","rules":[{"toolName":"Write","ruleContent":"/remote/project/**"}],"behavior":"allow"});
    event(
        &stream,
        HarnessEvent::RuntimeRequest {
            request_id: "remember".into(),
            tool_use_id: "tool-remember".into(),
            kind: RuntimeRequestKind::Permission {
                tool_name: "Write".into(),
                input: serde_json::json!({}),
                suggestions: vec![suggestion.clone()],
                decision_reason: None,
            },
        },
        2,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| {
            pane.controller
                .adapter
                .state()
                .request_identity(&pane.controller.source, &[], "remember")
                .is_some()
        })
    });
    pane.update(cx, |pane, cx| {
        let identity = pane
            .controller
            .adapter
            .state()
            .request_identity(&pane.controller.source, &[], "remember")
            .unwrap();
        assert_eq!(
            pane.dispatch(
                ChatIntent::Answer {
                    identity,
                    answer: Box::new(ChatIntent::Permission {
                        request_id: "remember".into(),
                        decision: PermissionDecision::AllowAlways {
                            suggestion: suggestion.clone()
                        }
                    })
                },
                cx
            )
            .state,
            ReceiptState::ChannelAccepted
        );
    });
    let answer: HarnessCommand = serde_json::from_value(receive_command(&mut stream, cx)).unwrap();
    assert!(
        matches!(answer, HarnessCommand::Answer { decision: gitterm_core::chat::types::RuntimeDecision::Allow { remember: Some(ref value), .. }, .. } if value == &suggestion)
    );
    pane.update(cx, |pane, cx| pane.close(cx));
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn golive20b_remote_resume_and_quit_detaches(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    *f.fake.history.lock().unwrap() = vec![AgentEvent::user_prompt("saved history")];
    let (pane, cx) =
        cx.add_window_view(|window, cx| f.pane(Some("placeholder-session"), window, cx));
    wait(cx, |cx| pane.read_with(cx, |pane, _| !pane.history_loading));
    assert!(f.calls.try_recv().is_err(), "resume history never launches");
    send(&pane, cx);
    let mut stream = call(&f, cx);
    let ClaudeChatOpen::Start { start_json } = &stream.open else {
        panic!("resume")
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(start_json).unwrap()["resume"],
        "placeholder-session"
    );
    opened(&stream, 0, false);
    receive_command(&mut stream, cx);
    detach(&pane, stream, &f, cx);
}

#[gpui::test]
fn golive20b_remote_restore_attaches_without_launch_and_repairs_gap(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    *f.fake.running.lock().unwrap() = Some("placeholder-chat".into());
    *f.fake.history.lock().unwrap() = vec![AgentEvent::user_prompt("saved history")];
    let (pane, cx) =
        cx.add_window_view(|window, cx| f.pane(Some("placeholder-session"), window, cx));
    let stream = call(&f, cx);
    assert_eq!(
        stream.open,
        ClaudeChatOpen::Chat {
            chat_id: "placeholder-chat".into(),
            after_seq: None
        }
    );
    opened(&stream, 0, false);
    event(&stream, HarnessEvent::TextDelta("once".into()), 1, false);
    event(
        &stream,
        HarnessEvent::TextDelta("duplicate".into()),
        1,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| {
            pane.project_records().iter().any(
                |r| matches!(&r.entry, Entry::Harness(HarnessEvent::TextDelta(s)) if s == "once"),
            )
        })
    });
    assert!(
        pane.read_with(cx, |pane, _| !pane.project_records().iter().any(
            |r| matches!(&r.entry, Entry::Harness(HarnessEvent::TextDelta(s)) if s == "duplicate")
        ))
    );
    drop(stream);
    let reconnect = call(&f, cx);
    assert_eq!(
        reconnect.open,
        ClaudeChatOpen::Chat {
            chat_id: "placeholder-chat".into(),
            after_seq: Some(1)
        }
    );
    opened(&reconnect, 1, false);
    event(
        &reconnect,
        HarnessEvent::TextDelta("reconnect duplicate".into()),
        1,
        false,
    );
    event(
        &reconnect,
        HarnessEvent::TextDelta("after reconnect".into()),
        2,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| pane.project_records().iter().any(|r| matches!(&r.entry, Entry::Harness(HarnessEvent::TextDelta(s)) if s.contains("after reconnect"))))
    });
    assert!(pane.read_with(cx, |pane, _| !pane.project_records().iter().any(|r| matches!(&r.entry, Entry::Harness(HarnessEvent::TextDelta(s)) if s.contains("reconnect duplicate")))));
    drop(reconnect);
    let reconnect = call(&f, cx);
    assert_eq!(
        reconnect.open,
        ClaudeChatOpen::Chat {
            chat_id: "placeholder-chat".into(),
            after_seq: Some(2)
        }
    );
    *f.fake.history.lock().unwrap() = vec![AgentEvent::user_prompt("repaired history")];
    opened(&reconnect, 20, true);
    event(
        &reconnect,
        HarnessEvent::TextDelta("too old".into()),
        10,
        false,
    );
    event(
        &reconnect,
        HarnessEvent::TextDelta("new event".into()),
        21,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| pane.user_prompts() == ["repaired history"] && pane.project_records().iter().any(|r| matches!(&r.entry, Entry::Harness(HarnessEvent::TextDelta(s)) if s == "new event")))
    });
    assert!(pane.read_with(cx, |pane, _| !pane.project_records().iter().any(|r| matches!(&r.entry, Entry::Harness(HarnessEvent::TextDelta(s)) if s == "too old" || s == "once"))));
    // Save actual confirmed Iced DTOs, detach, then reconstruct from disk.
    pane.update(cx, |pane, cx| {
        pane.persist_live_tab(cx).unwrap();
    });
    f.shutdown.drain().unwrap();
    let bytes = std::fs::read(f.store.root().join("workspaces.json")).unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&bytes).unwrap();
    let tab = saved.workspaces[0].tabs[0].clone();
    detach(&pane, reconnect, &f, cx);
    pane.update(cx, |pane, _| pane.live_claim = None);
    pane.update_in(cx, |pane, window, cx| {
        *pane = f.saved_pane(tab, window, cx);
    });
    let stream = call(&f, cx);
    assert_eq!(
        stream.open,
        ClaudeChatOpen::Chat {
            chat_id: "placeholder-chat".into(),
            after_seq: None
        }
    );
    opened(&stream, 0, false);
    detach(&pane, stream, &f, cx);
}

#[gpui::test]
fn golive20b_shell_new_remote_chat_uses_remote_cwd_and_close_stops(cx: &mut gpui::TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    picker_new_remote_chat(cx, false);
}

#[gpui::test]
fn tru150_mirrored_session_picker_new_chat_uses_remote_claude(cx: &mut gpui::TestAppContext) {
    picker_new_remote_chat(cx, true);
}

#[gpui::test]
fn legacy_ssh_claude_opens_through_the_configured_agents_durable_path(
    cx: &mut gpui::TestAppContext,
) {
    let _app = crate::test_app::Cleanup::new(cx);
    let f = Fixture::new(cx, true);
    let host_uid = "39000000-0000-4000-8000-000000000001";
    let agent_id = f.agent.id.clone();
    f.store
        .transact_workspaces(move |file| {
            let row = &mut file.workspaces[0];
            row.location = None;
            row.remote_session = Some(
                serde_json::from_value(serde_json::json!({
                    "label": "Fixture",
                    "host_name": agent_id,
                    "ssh_target": "fixture.invalid",
                    "identity_file": "/tmp/fixture-key",
                    "session_name": "fixture",
                    "remote_dir": "/remote/project"
                }))
                .unwrap(),
            );
            Ok(())
        })
        .wait()
        .unwrap();
    let mut store = crate::preview::tests::guarded_store(f.preview.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, f.store.root());
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let settings = crate::workspace_config::load_iced_settings_from(f.store.root());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        let mut shell = crate::Shell::with_owner_settings(
            Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            &settings,
            window,
            cx,
        )
        .unwrap();
        shell.set_remote_client(Arc::new(Client(f.fake.clone())));
        shell.remote.mirrors.catalogs.insert(
            f.agent.id.clone(),
            Ok(Arc::new(vec![AgentWorkspace {
                name: "fixture".into(),
                dir: "/remote/project".into(),
                repos: vec![],
                color: "blue".into(),
                agent_enabled: false,
                workspace_uid: Some(host_uid.into()),
            }])),
        );
        shell
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.open_remote_session_terminal(
            gitterm_core::remote::launch::SessionKind::Claude,
            window,
            cx,
        );
    });
    let pane = shell.read_with(cx, |shell, cx| {
        let owner = shell.owner.read(cx);
        assert!(owner.error.is_none(), "{:?}", owner.error);
        owner.chats.values().next().unwrap().clone()
    });
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| pane.durable_open_saved)
    });
    assert!(
        f.calls.try_recv().is_err(),
        "mounting a draft must not launch Claude"
    );
    let uid = pane.read_with(cx, |pane, _| pane.target().session_uid);
    let saved = || -> gitterm_core::workspace_config::WorkspaceTabConfig {
        let bytes = std::fs::read(f.store.root().join("workspaces.json")).unwrap();
        let file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&bytes).unwrap();
        file.workspaces[0].tabs[0].clone()
    };
    assert_eq!(saved().session_uid.as_deref(), Some(uid.as_str()));
    send(&pane, cx);
    let mut stream = call(&f, cx);
    let ClaudeChatOpen::Start { start_json } = &stream.open else {
        panic!("Expected durable open");
    };
    let request: remote_chat::RemoteClaudeChatStart = serde_json::from_str(start_json).unwrap();
    assert_eq!(request.session_uid, uid);
    assert_eq!(request.workspace_uid.as_deref(), Some(host_uid));
    assert_eq!(request.cwd, "/remote/project");
    opened(&stream, 0, false);
    receive_command(&mut stream, cx);
    wait(cx, |_| {
        saved()
            .extra
            .get(crate::local_agent::CHAT_ID)
            .and_then(serde_json::Value::as_str)
            == Some("placeholder-chat")
    });
    assert!(f.calls.try_recv().is_err());
    detach(&pane, stream, &f, cx);
}

#[gpui::test]
fn remote_fresh_start_uses_the_queued_desktop_settings(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    let (release, pending) = mpsc::channel();
    let write = f.store.edit_settings(move |settings| {
        pending
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("release the settings update");
        settings.chat.remember_model("sonnet");
        settings.chat.remember_effort(None);
    });
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = ChatPane::new(
            f.shutdown.clone(),
            f.preview.clone(),
            PathBuf::from(&f.workspace.dir),
            window,
            cx,
        );
        pane.bind_remote(
            Some(remote::Binding {
                agent_local: false,
                tools_workspace: None,
                agent: f.agent.clone(),
                client: Arc::new(Client(f.fake.clone())),
                running_chats: Default::default(),
            }),
            cx,
        );
        release.send(()).unwrap();
        pane
    });
    write.wait().unwrap();
    send(&pane, cx);
    let mut stream = call(&f, cx);
    let ClaudeChatOpen::Start { start_json } = &stream.open else {
        panic!("start")
    };
    let config: serde_json::Value = serde_json::from_str(start_json).unwrap();
    assert_eq!(config["model"], "sonnet");
    assert_eq!(config.get("effort"), Some(&serde_json::Value::Null));
    assert_eq!(config["permission_mode"], "default");
    opened(&stream, 0, false);
    receive_command(&mut stream, cx);
    detach(&pane, stream, &f, cx);
}

fn picker_new_remote_chat(cx: &mut gpui::TestAppContext, mirrored: bool) {
    let f = Fixture::new(cx, true);
    if mirrored {
        f.store
            .edit_workspaces(|file| {
                file.workspaces[0].extra.insert(
                    "agent_workspace".into(),
                    serde_json::json!("host-workspace"),
                );
                file.workspaces[0]
                    .extra
                    .insert("agent_enabled".into(), serde_json::json!(false));
                file.workspaces[0].extra.insert(
                    crate::local_agent::HOST_WORKSPACE_UID.into(),
                    "39000000-0000-4000-8000-000000000001".into(),
                );
            })
            .wait()
            .unwrap();
    }
    let mut store = crate::preview::tests::guarded_store(f.preview.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, f.store.root());
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let settings = crate::workspace_config::load_iced_settings_from(f.store.root());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        let mut shell = crate::Shell::with_owner_settings(
            Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            &settings,
            window,
            cx,
        )
        .unwrap();
        shell.set_remote_client(Arc::new(Client(f.fake.clone())));
        shell
    });
    shell.update_in(cx, |shell, window, cx| {
        if mirrored {
            shell.remote.connections.insert(
                f.agent.id.clone(),
                crate::remote_shell::Connection::Connected {
                    capabilities: vec!["remote_tools_start".into()],
                },
            );
        }
        shell.open_session_picker(window, cx);
        assert!(shell.session_picker.is_some());
        assert!(shell.owner.read(cx).chats.is_empty());
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let bounds = cx
        .debug_bounds("session-picker-row-0")
        .expect("New chat row");
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    let pane = shell.read_with(cx, |shell, cx| {
        assert!(shell.session_picker.is_none());
        assert!(
            shell.owner.read(cx).error.is_none(),
            "{:?}",
            shell.owner.read(cx).error
        );
        shell
            .owner
            .read(cx)
            .chats
            .values()
            .next()
            .expect("native chat mounted in remote workspace")
            .clone()
    });
    pane.read_with(cx, |pane, _| {
        assert!(pane.is_remote());
        assert_eq!(pane.cwd(), std::path::Path::new("/remote/project"));
        assert_eq!(
            pane.remote.as_ref().unwrap().tools_workspace.as_deref(),
            mirrored.then_some("host-workspace")
        );
    });
    if mirrored {
        shell.read_with(cx, |shell, cx| {
            assert_eq!(shell.owner.read(cx).chats.len(), 1);
            assert!(
                shell
                    .active(cx)
                    .store
                    .terminals
                    .as_ref()
                    .unwrap()
                    .is_empty()
            );
        });
        wait(cx, |cx| {
            pane.read_with(cx, |pane, _| pane.durable_open_saved)
        });
        send(&pane, cx);
        let mut stream = call(&f, cx);
        let ClaudeChatOpen::Start { start_json } = &stream.open else {
            panic!("Expected a registered mirror open");
        };
        let start: remote_chat::RemoteClaudeChatStart = serde_json::from_str(start_json).unwrap();
        assert_eq!(
            start.workspace_uid.as_deref(),
            Some("39000000-0000-4000-8000-000000000001")
        );
        opened(&stream, 0, false);
        receive_command(&mut stream, cx);
        detach(&pane, stream, &f, cx);
        return;
    }
    send(&pane, cx);
    let mut stream = call(&f, cx);
    assert!(matches!(stream.open, ClaudeChatOpen::Start { .. }));
    opened(&stream, 0, false);
    receive_command(&mut stream, cx);
    let target = pane.read_with(cx, |pane, _| pane.target());
    shell.update_in(cx, |shell, window, cx| {
        shell.close_target(&target, window, cx)
    });
    assert_eq!(cx.pending_prompt().unwrap().0, "Stop and close?");
    assert!(stream.commands.try_recv().is_err());
    cx.simulate_prompt_answer("Stop and close");
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    drop(stream);
    shell.read_with(cx, |shell, cx| {
        shell.owner.read(cx).chat_shutdown.drain().unwrap()
    });
}

#[gpui::test]
fn golive20b_review_f1_last_window_close_detaches(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    let (pane, cx) = cx.add_window_view(|window, cx| f.pane(None, window, cx));
    send(&pane, cx);
    let mut stream = call(&f, cx);
    opened(&stream, 0, false);
    receive_command(&mut stream, cx);
    cx.update(|_, cx| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                crate::lifetime::quit(cx);
            }
        })
        .detach();
    });
    let weak = pane.downgrade();
    drop(pane);
    cx.update(|window, _| window.remove_window());
    wait(cx, |_| match stream.commands.try_recv() {
        Err(channel::error::TryRecvError::Disconnected) => true,
        Err(_) => false,
        Ok(command) => panic!("last-window close sent {command}"),
    });
    assert!(weak.upgrade().is_none());
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn golive20b_review_f2_close_during_history_load_stops(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    *f.fake.running.lock().unwrap() = Some("placeholder-chat".into());
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = f.pane(Some("placeholder-session"), window, cx);
        // Hold the UI history task pending while the saved running chat closes.
        pane._history_load = Some(cx.spawn(async |_, _| std::future::pending::<()>().await));
        pane
    });
    pane.update(cx, |pane, cx| {
        assert!(pane.history_loading);
        assert!(pane.controller.runtime.is_none());
        pane.close(cx);
    });
    drop(pane);
    cx.update(|window, _| window.remove_window());
    let mut stream = call(&f, cx);
    assert!(matches!(stream.open, ClaudeChatOpen::Chat { .. }));
    opened(&stream, 0, false);
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn golive20b_review_f3_park_preserves_unloaded_remote_bottom_terminals(
    cx: &mut gpui::TestAppContext,
) {
    let _app = crate::test_app::Cleanup::new(cx);
    let f = Fixture::new(cx, true);
    let expected = vec![gitterm_core::workspace_config::BottomTerminalConfig {
        extra: Default::default(),
        dir: "/remote/project/subdir".into(),
    }];
    let bottom = expected.clone();
    f.store
        .try_edit_workspaces(move |file| {
            file.workspaces[0].bottom_terminals = bottom;
            Ok(())
        })
        .wait()
        .unwrap();
    let mut store = crate::preview::tests::guarded_store(f.preview.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, f.store.root());
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let settings = crate::workspace_config::load_iced_settings_from(f.store.root());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        let mut shell = crate::Shell::with_owner_settings(
            Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            &settings,
            window,
            cx,
        )
        .unwrap();
        shell.set_remote_client(Arc::new(Client(f.fake.clone())));
        shell
    });
    let bottom_terminals = shell.read_with(cx, |shell, cx| {
        let state = &shell.workspaces[0];
        assert!(crate::bottom_pane_ids(state, cx).is_empty());
        shell.live_workspace_bottom_terminals(state.runtime_uid, cx)
    });
    // Exercise Park's durable write with the actual Shell inventory capture.
    crate::workspace_config::save_live_workspace(
        &f.store,
        crate::workspace_config::LiveWorkspaceAction::Park {
            key: gitterm_core::park::Key {
                name: f.workspace.name.clone(),
                dir: f.workspace.dir.clone(),
            },
            info: gitterm_core::park::Info::new("", "2026-11-27T00:00:00Z".into()),
            done: false,
            active_tab: None,
            tabs: vec![],
            bottom_terminals,
        },
        None,
    )
    .unwrap();
    let saved: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(f.store.root().join("workspaces.json")).unwrap())
            .unwrap();
    assert!(saved.workspaces[0].is_parked());
    assert_eq!(saved.workspaces[0].bottom_terminals, expected);
}

fn park_remote_stop(cx: &mut gpui::TestAppContext, action: &str, restoring: bool, durable: bool) {
    let f = Fixture::new(cx, true);
    let _cleanup = crate::test_app::Cleanup::new(cx);
    f.store
        .transact_workspaces(|file| {
            let mut peer = file.workspaces[0].clone();
            peer.name = "Peer".into();
            peer.dir = "/remote/peer".into();
            file.workspaces.push(peer);
            Ok(())
        })
        .wait()
        .unwrap();
    let mut store = crate::preview::tests::guarded_store(f.preview.root());
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, f.store.root());
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let settings = crate::workspace_config::load_iced_settings_from(f.store.root());
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        let mut shell = crate::Shell::with_owner_settings(
            Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            &settings,
            window,
            cx,
        )
        .unwrap();
        shell.set_remote_client(Arc::new(Client(f.fake.clone())));
        shell
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.new_claude_chat(None, window, cx)
    });
    let pane = shell.read_with(cx, |shell, cx| {
        shell.owner.read(cx).chats.values().next().unwrap().clone()
    });
    let mut stream = if restoring {
        *f.fake.running.lock().unwrap() = Some("placeholder-chat".into());
        pane.update_in(cx, |pane, window, cx| {
            let mut tab = pane.live_tab.as_ref().unwrap().tab.clone();
            tab.chat_session_id = Some("placeholder-session".into());
            *pane = f.saved_pane(tab, window, cx);
            pane._history_load = Some(cx.spawn(async |_, _| std::future::pending::<()>().await));
            assert!(pane.history_loading);
            assert!(pane.controller.runtime.is_none());
        });
        None
    } else {
        send(&pane, cx);
        let mut stream = call(&f, cx);
        opened(&stream, 0, false);
        receive_command(&mut stream, cx);
        Some(stream)
    };
    let shutdown = pane.read_with(cx, |pane, _| pane.shutdown.clone());
    shell.update_in(cx, |shell, window, cx| {
        let target = shell.active(cx).park_target(cx);
        let key = shell.active(cx).park_key(cx);
        let intent = match action {
            "close" => gitterm_core::park::Intent::Close(target.uid),
            "done" => {
                shell.apply_park(
                    gitterm_core::park::Effect::Park {
                        target,
                        mode: gitterm_core::park::Mode::KeepRunning,
                        info: gitterm_core::park::Info::new("", "2026-11-29T00:00:00Z".into()),
                    },
                    window,
                    cx,
                );
                gitterm_core::park::Intent::Done(key)
            }
            _ => gitterm_core::park::Intent::Park {
                uid: target.uid,
                mode: gitterm_core::park::Mode::Stop,
                info: gitterm_core::park::Info::new("", "2026-11-29T00:00:00Z".into()),
            },
        };
        if durable {
            shell.park_intent(None, intent, window, cx);
        } else {
            let effect = shell.park_projection(cx).reduce(intent);
            assert_ne!(effect, gitterm_core::park::Effect::None);
            shell.apply_park(effect, window, cx);
        }
    });
    wait(cx, |cx| {
        shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending)
    });
    shell.read_with(cx, |shell, cx| {
        assert!(
            shell.owner.read(cx).error.is_none(),
            "{:?}",
            shell.owner.read(cx).error
        )
    });
    if restoring {
        let attached = call(&f, cx);
        assert!(matches!(attached.open, ClaudeChatOpen::Chat { .. }));
        opened(&attached, 0, false);
        stream = Some(attached);
    }
    assert_eq!(
        receive_command(stream.as_mut().unwrap(), cx),
        serde_json::to_value(HarnessCommand::Shutdown).unwrap(),
        "{action} must stop remote chat"
    );
    // End the stream only after the app let go of its half. Ending it earlier
    // looks like a lost connection, and the app reconnects to deliver the stop.
    wait(cx, |_| {
        matches!(
            stream.as_mut().unwrap().commands.try_recv(),
            Err(channel::error::TryRecvError::Disconnected)
        )
    });
    drop(stream);
    shutdown.drain().unwrap();
    shell.read_with(cx, |shell, cx| {
        shell.owner.read(cx).writer().unwrap().drain().unwrap()
    });
}

#[gpui::test]
fn rereview_f1_remote_park_stop_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "park_stop", false, false);
}

#[gpui::test]
fn rereview_f1_remote_park_stop_during_restore_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "park_stop", true, false);
}

#[gpui::test]
fn rereview_f1_remote_close_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "close", false, false);
}

#[gpui::test]
fn rereview_f1_remote_close_during_restore_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "close", true, false);
}

#[gpui::test]
fn rereview_f1_remote_done_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "done", false, false);
}

#[gpui::test]
fn rereview_f1_remote_done_during_restore_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "done", true, false);
}

#[gpui::test]
fn rereview_f1_live_remote_park_stop_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "park_stop", false, true);
}

#[gpui::test]
fn rereview_f1_live_remote_close_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "close", false, true);
}

#[gpui::test]
fn rereview_f1_live_remote_done_sends_shutdown(cx: &mut gpui::TestAppContext) {
    park_remote_stop(cx, "done", false, true);
}

#[gpui::test]
fn tru274_w6a_bg64_remote_chat_delivery_facts_are_remote(cx: &mut gpui::TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let f = Fixture::new(cx, true);
    let (pane, cx) = cx.add_window_view(|window, cx| f.pane(None, window, cx));
    let owner = cx.update(|_, cx| {
        cx.new(|cx| {
            crate::WorkspaceOwner::new(
                crate::workspace_status::WorkspaceStatus::default(),
                None,
                cx,
            )
        })
    });
    owner.update(cx, |owner, cx| {
        owner
            .chats
            .insert(pane.read(cx).target().session_uid, pane.clone());
    });
    cx.update(|_, cx| {
        cx.set_global(crate::work_sidebar::IcedWorkSource {
            config: f.store.root().into(),
            workspaces: vec![f.workspace.clone()].into(),
            repos: vec![].into(),
            owner: owner.downgrade(),
        })
    });
    cx.read(|cx| {
        let facts = crate::task_host::test_delivery_chats(cx);
        assert_eq!(facts.len(), 1);
        assert!(facts[0].remote);
    });
}

#[gpui::test]
fn tru274_w6a_bg33_d26_unselected_remote_close_still_stops(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    *f.fake.running.lock().unwrap() = Some("placeholder-chat".into());
    let (pane, cx) = cx.add_window_view(|window, cx| {
        ChatPane::resume(
            f.shutdown.clone(),
            f.preview.clone(),
            f.workspace.clone(),
            resume::tab(
                PathBuf::from(&f.workspace.dir).as_path(),
                "placeholder-caller".into(),
                Some("placeholder-session".into()),
            ),
            Some(remote::Binding {
                agent_local: false,
                tools_workspace: None,
                agent: f.agent.clone(),
                client: Arc::new(Client(f.fake.clone())),
                running_chats: Default::default(),
            }),
            window,
            cx,
        )
        .unwrap()
    });
    pane.update(cx, |pane, cx| {
        assert!(!pane.history_loading);
        assert!(pane.controller.runtime.is_none());
        pane.close(cx);
    });
    drop(pane);
    cx.update(|window, _| window.remove_window());
    let mut stream = call(&f, cx);
    assert!(matches!(stream.open, ClaudeChatOpen::Chat { .. }));
    opened(&stream, 0, false);
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn registered_remote_draft_closes_without_loading_history(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    let mut tab = resume::tab(
        PathBuf::from(&f.workspace.dir).as_path(),
        "caller".into(),
        None,
    );
    tab.extra.insert(
        crate::local_agent::HOST_WORKSPACE_UID.into(),
        "39000000-0000-4000-8000-000000000001".into(),
    );
    tab.extra.insert(
        crate::local_agent::CHAT_ID.into(),
        "placeholder-chat".into(),
    );
    let (pane, cx) = cx.add_window_view(|window, cx| {
        ChatPane::resume(
            f.shutdown.clone(),
            f.preview.clone(),
            f.workspace.clone(),
            tab,
            Some(remote::Binding {
                agent_local: false,
                tools_workspace: None,
                agent: f.agent.clone(),
                client: Arc::new(Client(f.fake.clone())),
                running_chats: Default::default(),
            }),
            window,
            cx,
        )
        .unwrap()
    });
    pane.update(cx, |pane, cx| {
        assert!(pane.deferred_history.is_none());
        assert!(pane.controller.runtime.is_none());
        pane.close(cx);
    });
    let mut stream = call(&f, cx);
    assert_eq!(
        stream.open,
        ClaudeChatOpen::Chat {
            chat_id: "placeholder-chat".into(),
            after_seq: None,
        }
    );
    opened(&stream, 0, false);
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_agent_local_restore_only_attaches_and_close_stops(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    let mut tab = resume::tab(
        PathBuf::from(&f.workspace.dir).as_path(),
        "placeholder-caller".into(),
        Some("placeholder-session".into()),
    );
    tab.extra
        .insert(crate::local_agent::TAB_FLAG.into(), true.into());
    tab.extra.insert(
        crate::local_agent::CHAT_ID.into(),
        "saved-agent-handle".into(),
    );
    let (pane, cx) = cx.add_window_view(|window, cx| f.saved_pane(tab, window, cx));
    let mut stream = call(&f, cx);
    assert!(
        matches!(&stream.open, ClaudeChatOpen::Chat { chat_id, .. } if chat_id == "saved-agent-handle")
    );
    assert!(pane.read_with(cx, |pane, _| pane.is_agent_local() && !pane.is_remote()));
    opened(&stream, 0, false);
    pane.update(cx, |pane, cx| pane.close(cx));
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    assert!(
        stream.commands.try_recv().is_err(),
        "one Shutdown per close"
    );
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_new_live_agent_identity_updates_every_binding(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = ChatPane::new(
            f.shutdown.clone(),
            f.preview.clone(),
            PathBuf::from(&f.workspace.dir),
            window,
            cx,
        );
        // init_live_tab runs before bind_remote on the normal Live creation path.
        let services = pane.deferred_live.as_ref().unwrap().services.clone();
        pane.live_tab = Some(resume::LiveTab::new(
            services,
            &f.workspace,
            resume::tab(&pane.saved.cwd, pane.saved.uid.clone(), None),
        ));
        pane.bind_remote(
            Some(remote::Binding {
                agent_local: true,
                tools_workspace: None,
                agent: f.agent.clone(),
                client: Arc::new(Client(f.fake.clone())),
                running_chats: Default::default(),
            }),
            cx,
        );
        pane
    });
    pane.read_with(cx, |pane, _| {
        let uid = &pane.controller.target.session_uid;
        uuid::Uuid::parse_str(uid).expect("a new Live agent caller must be a UUID");
        assert_eq!(&pane.saved.uid, uid);
        assert_eq!(&pane.deferred_live.as_ref().unwrap().caller, uid);
        assert_eq!(
            pane.live_tab.as_ref().unwrap().tab.session_uid.as_ref(),
            Some(uid)
        );
        assert_eq!(pane.controller.source.target, pane.controller.target);
    });
    pane.update(cx, |pane, cx| pane.close(cx));
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_mirror_close_during_history_load_stops(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    *f.fake.running.lock().unwrap() = Some("placeholder-chat".into());
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = f.pane(Some("placeholder-session"), window, cx);
        pane._history_load = Some(cx.spawn(async |_, _| std::future::pending::<()>().await));
        pane
    });
    pane.update(cx, |pane, cx| {
        assert!(pane.history_loading);
        assert!(pane.controller.runtime.is_none());
        pane.close(cx);
        assert!(pane.deferred_live.is_none());
    });
    drop(pane);
    cx.update(|window, _| window.remove_window());
    let mut stream = call(&f, cx);
    opened(&stream, 0, false);
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_mirror_attaches_before_claude_id_without_changing_registered_uid(
    cx: &mut gpui::TestAppContext,
) {
    let f = Fixture::new(cx, true);
    let uid = "10000000-0000-4000-8000-000000000001";
    let mut tab =
        crate::chat::resume::tab(std::path::Path::new("/remote/project"), uid.into(), None);
    tab.extra.insert(
        crate::local_agent::CHAT_ID.into(),
        "placeholder-chat".into(),
    );
    let (pane, cx) = cx.add_window_view(|window, cx| f.saved_pane(tab, window, cx));
    let mut stream = call(&f, cx);
    assert!(
        matches!(&stream.open,ClaudeChatOpen::Chat {chat_id,..} if chat_id == "placeholder-chat")
    );
    opened(&stream, 0, false);
    wait(cx, |cx| {
        pane.read_with(cx, |p, _| p.controller.runtime.is_some())
    });
    assert_eq!(pane.read_with(cx, |p, _| p.target().session_uid), uid);
    pane.update(cx, |p, cx| p.close(cx));
    assert_eq!(
        receive_command(&mut stream, cx),
        serde_json::to_value(HarnessCommand::CloseTab).unwrap()
    );
    drop(stream);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_pending_close_does_not_stop_resumed_conversation_with_another_uid(
    cx: &mut gpui::TestAppContext,
) {
    let f = Fixture::new(cx, true);
    // The conversation is running again, but the original tab identity is gone.
    *f.fake.running.lock().unwrap() = Some("new-agent-handle".into());
    let tab = resume::tab(
        PathBuf::from(&f.workspace.dir).as_path(),
        "original-caller".into(),
        Some("placeholder-session".into()),
    );
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = f.saved_pane(tab, window, cx);
        pane._history_load = Some(cx.spawn(async |_, _| std::future::pending::<()>().await));
        pane
    });
    pane.update(cx, |pane, cx| pane.close(cx));
    drop(pane);
    f.shutdown.drain().unwrap();
    assert!(
        f.calls.try_recv().is_err(),
        "must not attach or stop the replacement UID"
    );
}

#[gpui::test]
fn remote_history_with_unavailable_worker_list_has_no_stub_cards(cx: &mut gpui::TestAppContext) {
    let f = Fixture::new(cx, true);
    *f.fake.history_replay.lock().unwrap() = Some(gitterm_core::chat::history::history_replay(
        gitterm_core::chat::history::parse_claude_transcript_timed(concat!(
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"request\",\"name\":\"mcp__gitterm_tasks__delegate_task\",\"input\":{}}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"request\",\"content\":\"{\\\"delegation_id\\\":\\\"absent-worker\\\"}\"}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"last prompt\"}}\n"
        )),
        &[],
    ));
    let client = Client(f.fake.clone());
    assert!(
        crate::remote_client::RemoteClient::list_worker_summaries(
            &client,
            &f.agent,
            "Fixture".into()
        )
        .is_err()
    );
    let (pane, cx) =
        cx.add_window_view(|window, cx| f.pane(Some("placeholder-session"), window, cx));
    wait(cx, |cx| pane.read_with(cx, |pane, _| !pane.history_loading));
    crate::workspace_bar::tests::draw(cx);
    pane.read_with(cx, |pane, cx| {
        let model =
            gitterm_gpui_chat::model::ChatModel::from_conversation(pane.conversation_events());
        assert!(
            model
                .rows
                .iter()
                .all(|row| row.kind != gitterm_gpui_chat::model::RowKind::Delegation)
        );
        assert_eq!(
            pane.view.read(cx).scroller().read(cx).item_count(),
            model.rows.len()
        );
        assert!(pane.cards.is_empty());
    });
}

#[gpui::test]
fn agent_hosted_reopen_places_late_roster_without_an_app_task_store(cx: &mut gpui::TestAppContext) {
    use gitterm_core::chat::history::{history_replay, parse_claude_transcript_timed};
    let f = Fixture::new(cx, true);
    let source = [
        serde_json::json!({"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"content":"prompt"}}),
        serde_json::json!({"type":"assistant","timestamp":"2026-01-01T00:00:10Z","message":{"content":[{"type":"tool_use","id":"request","name":"mcp__gitterm_tasks__delegate_task","input":{}}]}}),
        serde_json::json!({"type":"user","timestamp":"2026-01-01T00:00:20Z","message":{"content":[{"type":"tool_result","tool_use_id":"request","content":"{\"delegation_id\":\"worker\"}"}]}}),
        serde_json::json!({"type":"assistant","timestamp":"2026-01-01T00:00:30Z","message":{"content":[{"type":"text","text":"before"}]}}),
        serde_json::json!({"type":"assistant","timestamp":"2026-01-01T00:00:50Z","message":{"content":[{"type":"text","text":"after"}]}}),
        serde_json::json!({"type":"user","timestamp":"2026-01-01T00:01:00Z","message":{"content":"last"}}),
    ].into_iter().map(|line| line.to_string()+"\n").collect::<String>();
    *f.fake.history_replay.lock().unwrap() =
        Some(history_replay(parse_claude_transcript_timed(&source), &[]));
    let mut tab = resume::tab(
        PathBuf::from(&f.workspace.dir).as_path(),
        "late-roster-caller".into(),
        Some("late-roster-session".into()),
    );
    tab.extra
        .insert(crate::local_agent::TAB_FLAG.into(), true.into());
    tab.extra.insert(
        crate::local_agent::CHAT_ID.into(),
        "late-roster-agent-handle".into(),
    );
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = f.saved_pane(tab, window, cx);
        // Initial shell projection is not an owner snapshot.
        pane.set_roster(RosterProjection::default(), cx);
        pane
    });
    let stream = call(&f, cx);
    stream
        .frames
        .send(Ok(ClaudeChatFrame::Opened(ClaudeChatOpened {
            runtime_generation: None,
            chat_id: "late-roster-agent-handle".into(),
            attached: true,
            claude_session_id: "late-roster-session".into(),
            head_seq: 0,
            gap: false,
            read_only_reason: None,
        })))
        .unwrap();
    wait(cx, |cx| pane.read_with(cx, |pane, _| !pane.history_loading));
    crate::workspace_bar::tests::draw(cx);
    pane.read_with(cx, |pane, cx| {
        assert!(pane.is_agent_local());
        assert!(crate::task_panel::host(cx).is_none());
        assert_eq!(pane.view.read(cx).scroller().read(cx).item_count(), 4);
        assert_eq!(
            pane.controller.adapter.state().history_source_times.len(),
            6
        );
    });
    let card = |id: &str, time: &str| {
        serde_json::from_value(serde_json::json!({
        "delegation":{"delegation_id":id,"kind":"review","parent":{"session_uid":"late-roster-caller","workspace":"Fixture","cwd":"/fixture"},"child":{"runner":"task_session","task_id":id,"preset_name":"Codex"},"brief":"Fixture","status":{"state":"running"},"created_at":format!("2026-01-01T00:00:{time}Z"),"updated_at":"2026-01-01T00:01:00Z"}
    })).unwrap()
    };
    pane.update(cx, |pane, cx| {
        pane.set_roster(
            RosterProjection {
                archive_ids: Vec::new(),
                ready: true,
                rows: vec![],
                cards: vec![card("worker", "55"), card("page", "40")],
            },
            cx,
        )
    });
    crate::workspace_bar::tests::draw(cx);
    let (worker_id, page_id) = pane.read_with(cx, |pane, cx| {
        assert_eq!(pane.view.read(cx).scroller().read(cx).item_count(), 7);
        let state = pane.controller.adapter.state();
        let mut model = gitterm_gpui_chat::model::ChatModel::from_timed_conversation(
            &state.conversation,
            &state.history_source_times,
            None,
        );
        model.upsert_delegations(pane.cards.iter().rev().cloned().collect());
        assert_eq!(model.rows[2].roster_id.as_deref(), Some("dlg:worker"));
        assert_eq!(model.rows[3].body, "before");
        assert_eq!(model.rows[4].roster_id.as_deref(), Some("dlg:page"));
        assert_eq!(model.rows[5].body, "after");
        (model.rows[2].id, model.rows[4].id)
    });
    let worker = cx
        .debug_bounds(format!("delegation-fold-{worker_id}").leak())
        .expect("worker card rendered");
    let page = cx
        .debug_bounds(format!("delegation-fold-{page_id}").leak())
        .expect("page card rendered");
    assert!(
        worker.origin.y < page.origin.y,
        "rendered cards keep source order"
    );
    detach(&pane, stream, &f, cx);
}
