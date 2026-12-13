//! Native chat phone ingress shares ChatPane::dispatch with the composer and cards.
use super::*;
use crate::phone_host::{HistoryCursor, NativeHost, PhoneAccess};
use gitterm_core::{
    chat::types::{AgentBackend, HarnessCommand, RuntimeDecision},
    remote::phone::claude_chats::Chat,
};

pub(super) struct Binding {
    host: Arc<NativeHost>,
    chat: Arc<Chat>,
    source: RuntimeStamp,
    cursor: usize,
    history_cursor: HistoryCursor,
    history_load: gitterm_core::chat::types::HistoryLoad,
    title: Option<String>,
    answers: HashMap<String, (gitterm_core::chat::state::RequestIdentity, AttemptId)>,
}
impl Drop for Binding {
    fn drop(&mut self) {
        self.host.remove(self.chat.chat_id());
    }
}
impl ChatPane {
    pub(super) fn sync_phone(&mut self, cx: &mut Context<Self>) {
        self.publish_phone(None, cx);
    }
    fn publish_phone(&mut self, raw: Option<&RuntimeEvent>, cx: &mut Context<Self>) {
        if !self.controller.live
            || (self.controller.remote && !self.is_live_acp())
            || self.remote.is_some()
            || self.controller.runtime.is_none()
        {
            self.phone = None;
            return;
        }
        let Some(service) = cx.try_global::<PhoneAccess>() else {
            return;
        };
        let host = service.0.read(cx).host.clone();
        if self
            .phone
            .as_ref()
            .is_some_and(|binding| binding.source != self.controller.source)
        {
            self.phone = None;
        }
        let bootstrap = self.phone.is_none();
        if self.phone.is_none() {
            let (commands, mut receiver) = tokio::sync::mpsc::unbounded_channel();
            // A per-runtime opaque id cannot name a terminal or survive a restart.
            let id = uuid::Uuid::new_v4().to_string();
            let backend = match self.controller.config.backend() {
                AgentBackend::Claude => "claude",
                AgentBackend::Pi => "pi",
                AgentBackend::Acp(_) => "acp",
            }
            .into();
            let chat = host.register(
                &id,
                &self.saved.cwd,
                self.saved.session_id.clone(),
                backend,
                commands,
            );
            let source = self.controller.source.clone();
            self.phone = Some(Binding {
                host: host.clone(),
                chat,
                source: source.clone(),
                cursor: 0,
                history_cursor: HistoryCursor::default(),
                history_load: self.controller.adapter.state().history,
                title: None,
                answers: HashMap::new(),
            });
            cx.spawn(async move |pane, cx| {
                while let Some(command) = receiver.recv().await {
                    if command.reply.is_closed() {
                        continue;
                    }
                    let result = pane
                        .update(cx, |pane, cx| {
                            if pane.controller.source != source
                                || pane.controller.runtime.is_none()
                                || !pane
                                    .phone
                                    .as_ref()
                                    .is_some_and(|binding| binding.chat.chat_id() == id.as_str())
                            {
                                return Err("Native chat is closed".into());
                            }
                            if command.request.as_ref().is_some_and(|identity| {
                                pane.phone.as_ref().is_some_and(|binding| {
                                    binding
                                        .answers
                                        .get(&identity.request_id)
                                        .is_some_and(|(accepted, _)| accepted == identity)
                                }) || !pane
                                    .controller
                                    .adapter
                                    .state()
                                    .accepts_request(identity, &pane.controller.target)
                            }) {
                                return Err("that prompt was already answered".into());
                            }
                            let prompt_id = match &command.command {
                                HarnessCommand::SendUserMessage(prompt) => prompt.id.clone(),
                                _ => None,
                            };
                            let intent = pane.phone_intent(command.command)?;
                            pane.controller.phone_message_id = prompt_id;
                            let receipt = pane.dispatch(intent, cx);
                            pane.controller.phone_message_id = None;
                            match receipt.state {
                                gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
                                | gitterm_gpui_chat::adapter::ReceiptState::Written => Ok(()),
                                state => Err(state.label()),
                            }
                        })
                        .unwrap_or_else(|_| Err("Native chat is closed".into()));
                    _ = command.reply.send(result);
                }
            })
            .detach();
        }
        let Some(binding) = &mut self.phone else {
            return;
        };
        if let Some((workspace, _)) = self.tab_context {
            binding
                .host
                .set_chat_workspace(binding.chat.chat_id(), workspace.token());
        }
        let conversation = &self.controller.adapter.state().conversation;
        let previous_len = binding.cursor;
        if binding.cursor > conversation.len() {
            binding.cursor = 0;
        }
        let mut events = Vec::new();
        for event in conversation[binding.cursor..]
            .iter()
            .filter(|_| raw.is_none())
        {
            match event {
                AgentEvent::Harness(event) if bootstrap => events.push(event.clone()),
                AgentEvent::Other(value) if value["type"] == "user_prompt" => {
                    let text = value["text"].as_str().unwrap_or_default();
                    events.push(HarnessEvent::UserMessageEcho {
                        id: value["id"].as_str().map(str::to_string),
                        text: text.into(),
                        image_count: value["images"].as_array().map_or(0, Vec::len),
                        delivery: gitterm_core::delegations::delivery_card(text),
                    })
                }
                _ => {}
            }
        }
        binding.cursor = conversation.len();
        binding.answers.retain(|_, (identity, id)| {
            self.controller
                .adapter
                .state()
                .accepts_request(identity, &self.controller.target)
                && self
                    .controller
                    .adapter
                    .receipt(*id)
                    .is_some_and(|receipt| !receipt.state.retryable())
        });
        let requests = self
            .controller
            .adapter
            .state()
            .pending_requests
            .iter()
            .filter(|id| !binding.answers.contains_key(*id))
            .filter_map(|id| {
                self.controller
                    .adapter
                    .state()
                    .request_identity(&self.controller.source, &[], id)
                    .map(|identity| (id.clone(), identity))
            })
            .collect();
        let mut reset = false;
        if let Some(RuntimeEvent::Harness(event)) = raw {
            if let HarnessEvent::HistoryReplayed { entries } = event {
                reset = true;
                events.push(HarnessEvent::ConversationReset { trigger: None });
                for entry in entries {
                    match entry {
                        gitterm_core::harness::transcript::TranscriptEntry::Harness(event) => {
                            events.push(event.clone())
                        }
                        gitterm_core::harness::transcript::TranscriptEntry::UserPrompt(text) => {
                            events.push(HarnessEvent::UserMessageEcho {
                                id: None,
                                text: text.clone(),
                                image_count: 0,
                                delivery: gitterm_core::delegations::delivery_card(text),
                            })
                        }
                    }
                }
            } else {
                reset = matches!(event, HarnessEvent::ConversationReset { .. });
                events.push(event.clone());
            }
        }
        let state = self.controller.adapter.state();
        // Loaded history prepends without incrementing the record revision.
        let history_replaced = reset
            || (binding.history_load != state.history
                && state.history == gitterm_core::chat::types::HistoryLoad::Loaded
                && conversation.len() != previous_len);
        binding.history_load = state.history;
        let from =
            binding
                .history_cursor
                .changed_from(conversation, state.revision, history_replaced);
        if from == 0 {
            binding.title = None;
        }
        if binding.title.is_none() {
            binding.title = conversation[from..].iter().find_map(|event| match event {
                AgentEvent::Other(v) if v["type"] == "user_prompt" => {
                    v["text"].as_str().map(|s| s.chars().take(100).collect())
                }
                _ => None,
            });
        }
        binding.host.publish_suffix(
            binding.chat.chat_id(),
            &binding.title,
            (from, &conversation[from..]),
            requests,
            &events,
            reset,
        );
    }
    pub(super) fn ingest_phone_event(&mut self, event: &RuntimeEvent, cx: &mut Context<Self>) {
        self.publish_phone(Some(event), cx);
    }
    pub(super) fn note_phone_answer(
        &mut self,
        identity: Option<gitterm_core::chat::state::RequestIdentity>,
        receipt: &Receipt,
    ) {
        if let Some(identity) = identity
            && matches!(
                receipt.state,
                gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
                    | gitterm_gpui_chat::adapter::ReceiptState::Written
            )
            && let Some(binding) = &mut self.phone
        {
            // The native adapter returns the prior receipt for a repeated click.
            // Protocol 1 instead refuses a second phone answer until a rejected
            // delivery explicitly makes this exact request retryable.
            binding
                .answers
                .insert(identity.request_id.clone(), (identity, receipt.id));
        }
    }
    fn phone_intent(&self, command: HarnessCommand) -> Result<ChatIntent, String> {
        use gitterm_gpui_chat::{PermissionDecision, QuestionAnswer};
        match command {
            HarnessCommand::SendUserMessage(prompt) => Ok(ChatIntent::Send {
                text: prompt.text,
                images: prompt.images,
            }),
            HarnessCommand::Interrupt => Ok(ChatIntent::Stop),
            HarnessCommand::Answer {
                request_id,
                decision,
            } => {
                let identity = self
                    .controller
                    .adapter
                    .state()
                    .request_identity(&self.controller.source, &[], &request_id)
                    .ok_or("that prompt was already answered")?;
                let answer = match decision {
                    RuntimeDecision::Allow {
                        updated_input: Some(_),
                        ..
                    } => {
                        return Err(
                            "Editing tool input is unavailable in the native Allow path".into()
                        );
                    }
                    RuntimeDecision::Allow { remember, .. } => ChatIntent::Permission {
                        request_id,
                        decision: remember
                            .map(|suggestion| PermissionDecision::AllowAlways { suggestion })
                            .unwrap_or(PermissionDecision::Allow),
                    },
                    RuntimeDecision::Deny { message } => {
                        let is_question = self
                            .controller
                            .adapter
                            .state()
                            .conversation
                            .iter()
                            .rev()
                            .find_map(|event| match event {
                                AgentEvent::Harness(HarnessEvent::RuntimeRequest {
                                    request_id: id,
                                    kind,
                                    ..
                                }) if id == &request_id => Some(matches!(
                                    kind,
                                    gitterm_core::chat::types::RuntimeRequestKind::Question { .. }
                                )),
                                _ => None,
                            })
                            .ok_or("No pending request for that decision")?;
                        if is_question {
                            ChatIntent::DismissQuestion { request_id }
                        } else {
                            ChatIntent::Permission {
                                request_id,
                                decision: PermissionDecision::Deny { reason: message },
                            }
                        }
                    }
                    RuntimeDecision::AnswerQuestion { mut answers } => {
                        let questions = self
                            .controller
                            .adapter
                            .state()
                            .conversation
                            .iter()
                            .rev()
                            .find_map(|event| match event {
                                AgentEvent::Harness(HarnessEvent::RuntimeRequest {
                                    request_id: id,
                                    kind:
                                        gitterm_core::chat::types::RuntimeRequestKind::Question {
                                            questions,
                                        },
                                    ..
                                }) if id == &request_id => questions.as_array(),
                                _ => None,
                            })
                            .ok_or("No pending questionnaire for that request")?;
                        let mut ordered = Vec::new();
                        for question in questions {
                            let question = question["question"]
                                .as_str()
                                .ok_or("Invalid offered question")?;
                            let answer = answers
                                .remove(question)
                                .ok_or("Answer every offered question exactly once")?;
                            ordered.push(QuestionAnswer {
                                question: question.into(),
                                selected: vec![],
                                free_text: Some(answer),
                            });
                        }
                        if !answers.is_empty() {
                            return Err("Answer contains a question that was not offered".into());
                        }
                        ChatIntent::AnswerQuestion {
                            request_id,
                            answers: ordered,
                        }
                    }
                };
                Ok(ChatIntent::Answer {
                    identity,
                    answer: Box::new(answer),
                })
            }
            _ => Err("This command is unavailable to phones".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::{
        chat::types::{AcpAgent, AgentBackendConfig, UserPrompt},
        harness::claude::{ClaudeSessionConfig, Launch},
        remote::phone::{CommandFuture, PhoneHost},
    };
    use std::time::{Duration, Instant};

    fn wait(cx: &gpui::VisualTestContext, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if ready() {
                return;
            }
            assert!(Instant::now() < deadline, "fixture made no progress");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn command(
        host: Arc<NativeHost>,
        chat: Arc<Chat>,
        command: HarnessCommand,
        cx: &gpui::VisualTestContext,
    ) -> Result<(), String> {
        complete_command(host.command(chat, command), cx)
    }
    fn complete_command(future: CommandFuture, cx: &gpui::VisualTestContext) -> Result<(), String> {
        let result = Arc::new(std::sync::Mutex::new(None));
        let answer = result.clone();
        cx.spawn(async move |_| {
            *answer.lock().unwrap() = Some(future.await);
        })
        .detach();
        wait(cx, || result.lock().unwrap().is_some());
        result.lock().unwrap().take().unwrap()
    }
    fn trace(root: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(root.join("commands.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[gpui::test]
    fn native_allow_claims_a_request_before_resolution_and_reused_ids_are_fresh(
        cx: &mut gpui::TestAppContext,
    ) {
        use gitterm_core::chat::types::RuntimeRequestKind;
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        cx.update(|cx| crate::phone_host::Service::install(dir.path().join("phone"), cx).unwrap());
        let host = cx.read_global::<PhoneAccess, _>(|service, cx| service.0.read(cx).host.clone());
        let saved = SavedChat {
            uid: "fixture".into(),
            cwd: dir.path().into(),
            provider: preview.provider(),
            session_id: None,
            records: vec![],
        };
        let (pane, visual) = cx.add_window_view(|window, cx| {
            ChatPane::history(RuntimeShutdown::new(), saved, window, cx)
        });
        let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
        let request = || HarnessEvent::RuntimeRequest {
            request_id: "permit".into(),
            tool_use_id: "tool".into(),
            kind: RuntimeRequestKind::Permission {
                tool_name: "Bash".into(),
                input: serde_json::json!({}),
                suggestions: vec![],
                decision_reason: None,
            },
        };
        pane.update(visual, |pane, cx| {
            pane.controller.live = true;
            pane.controller.config = AgentBackendConfig::Acp {
                agent: AcpAgent::Antigravity,
                model: "fixture".into(),
                mode: None,
                effort: None,
            };
            pane.controller.runtime = Some(Session::from_port(sender, true).into());
            pane.controller.ready = true;
            let source = pane.controller.source.clone();
            pane.receive_runtime_event(&source, RuntimeEvent::Harness(request()), cx);
            let allow = pane
                .phone_intent(HarnessCommand::Answer {
                    request_id: "permit".into(),
                    decision: RuntimeDecision::Allow {
                        updated_input: None,
                        remember: None,
                    },
                })
                .unwrap();
            assert_eq!(
                pane.dispatch(allow, cx).state,
                gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
            );
        });
        let chat = pane.read_with(visual, |pane, _| pane.phone.as_ref().unwrap().chat.clone());
        assert!(
            chat.awaits_answer("permit"),
            "transport has not resolved the request yet"
        );
        let deny = || HarnessCommand::Answer {
            request_id: "permit".into(),
            decision: RuntimeDecision::Deny {
                message: "fixture".into(),
            },
        };
        assert_eq!(
            command(host.clone(), chat.clone(), deny(), visual),
            Err("that prompt was already answered".into())
        );
        assert!(matches!(
            commands.try_recv().unwrap(),
            HarnessCommand::Answer {
                decision: RuntimeDecision::Allow { .. },
                ..
            }
        ));
        assert!(commands.try_recv().is_err());
        pane.update(visual, |pane, cx| {
            let source = pane.controller.source.clone();
            pane.receive_runtime_event(
                &source,
                RuntimeEvent::Harness(HarnessEvent::RuntimeRequestResolved {
                    request_id: "permit".into(),
                }),
                cx,
            );
            pane.receive_runtime_event(&source, RuntimeEvent::Harness(request()), cx);
        });
        assert_eq!(command(host.clone(), chat.clone(), deny(), visual), Ok(()));
        assert!(matches!(
            commands.try_recv().unwrap(),
            HarnessCommand::Answer {
                decision: RuntimeDecision::Deny { .. },
                ..
            }
        ));
        let queued = host.command(
            chat,
            HarnessCommand::SendUserMessage(UserPrompt {
                id: Some(uuid::Uuid::new_v4().to_string()),
                text: "must not reach a closed chat".into(),
                images: vec![],
            }),
        );
        pane.update(visual, |pane, _| pane.phone = None);
        assert_eq!(
            complete_command(queued, visual),
            Err("Native chat is closed".into())
        );
        assert!(commands.try_recv().is_err());
    }

    #[gpui::test]
    fn native_phone_commands_use_composer_and_permission_admission(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        cx.update(|cx| crate::phone_host::Service::install(dir.path().join("phone"), cx).unwrap());
        cx.read_global::<PhoneAccess, _>(|service, cx| {
            let service = service.0.read(cx);
            assert!(!service.config.enabled);
            assert!(service.server_is_stopped());
        });
        assert!(!dir.path().join("phone/phone-host.json").exists());
        assert!(!dir.path().join("phone/phones.json").exists());
        let host = cx.read_global::<PhoneAccess, _>(|service, cx| service.0.read(cx).host.clone());
        for (backend, config) in [
            (
                "claude",
                AgentBackendConfig::Claude {
                    model: "haiku".into(),
                    permission_mode: Some("default".into()),
                    effort: None,
                },
            ),
            (
                "acp",
                AgentBackendConfig::Acp {
                    agent: AcpAgent::Antigravity,
                    model: "fixture-model".into(),
                    mode: None,
                    effort: None,
                },
            ),
        ] {
            let root = dir.path().join(backend);
            std::fs::create_dir_all(&root).unwrap();
            let program =
                super::super::tests::script(&root, "native-fake", include_str!("phone_fake.py"));
            let saved = SavedChat {
                uid: uuid::Uuid::new_v4().to_string(),
                cwd: root.clone(),
                provider: preview.provider(),
                session_id: None,
                records: vec![],
            };
            let (pane, visual) = cx.add_window_view(|window, cx| {
                ChatPane::history(RuntimeShutdown::new(), saved, window, cx)
            });
            let cwd = root.clone();
            let (runtime, events) = Session::spawn_runtime(move |_| {
                Ok(Launch {
                    flags: Default::default(),
                    program,
                    temporary_dir: cwd.clone(),
                    environment: vec![
                        ("HOME".into(), cwd.clone().into_os_string()),
                        ("PATH".into(), "/usr/bin:/bin".into()),
                    ],
                    snapshots: Box::new(provider::LiveSnapshots),
                    config: ClaudeSessionConfig {
                        cwd,
                        snapshot_facts_dir: None,
                        model: None,
                        permission_mode: "default".into(),
                        effort: None,
                        resume: None,
                        wire_log_dir: None,
                        mcp_servers: vec![],
                        chrome: false,
                        guidelines_file: None,
                        guidelines_content: None,
                    },
                })
            });
            pane.update_in(visual, |pane, window, cx| {
                pane.controller.live = true;
                pane.facts_home = Some(dir.path().into());
                pane.controller.config = config;
                pane.install_runtime(runtime.into(), events, window, cx);
            });
            wait(visual, || {
                pane.read_with(visual, |pane, _| {
                    pane.controller.ready && pane.phone.is_some()
                })
            });
            let chat = pane.read_with(visual, |pane, _| pane.phone.as_ref().unwrap().chat.clone());
            let id = uuid::Uuid::new_v4().to_string();
            assert_eq!(
                command(
                    host.clone(),
                    chat.clone(),
                    HarnessCommand::SendUserMessage(UserPrompt {
                        id: Some(id.clone()),
                        text: "phone composer prompt".into(),
                        images: vec![]
                    }),
                    visual
                ),
                Ok(())
            );
            wait(visual, || {
                pane.read_with(visual, |pane, _| {
                    pane.conversation_events()
                        .iter()
                        .any(|event| matches!(event, AgentEvent::Other(value) if value["type"] == "user_prompt" && value["id"] == id))
                })
            });
            let full_rebuild: Vec<_> = pane.read_with(visual, |pane, _| {
                pane.conversation_events()
                    .iter()
                    .filter_map(AgentEvent::webview_payload)
                    .collect()
            });
            let published = host.history(chat.chat_id()).unwrap().unwrap();
            assert_eq!(
                serde_json::to_vec(&published).unwrap(),
                serde_json::to_vec(&full_rebuild).unwrap()
            );
            assert_eq!(
                host.list_chats().unwrap().0[0]["title"],
                "phone composer prompt"
            );
            wait(visual, || chat.awaits_answer("permit"));
            let sent = trace(&root);
            assert!(
                sent.iter()
                    .any(|frame| frame["type"] == "user" && frame["uuid"] == id)
            );
            let buffered = chat.events_after(0).unwrap();
            assert!(buffered.iter().any(|event| event.json.contains("first ")));
            assert!(buffered.iter().any(|event| event.json.contains("second")));
            for event in buffered
                .iter()
                .filter(|event| event.json.contains("user_message_echo"))
            {
                assert!(event.json.contains(&id));
            }
            assert_eq!(
                command(
                    host.clone(),
                    chat.clone(),
                    HarnessCommand::Answer {
                        request_id: "permit".into(),
                        decision: RuntimeDecision::Allow {
                            updated_input: None,
                            remember: None
                        }
                    },
                    visual
                ),
                Ok(())
            );
            wait(visual, || {
                trace(&root).iter().any(|frame| {
                    frame["type"] == "control_response"
                        && frame["response"]["request_id"] == "permit"
                })
            });
            wait(visual, || chat.awaits_answer("question"));
            assert_eq!(
                command(
                    host.clone(),
                    chat.clone(),
                    HarnessCommand::Answer {
                        request_id: "question".into(),
                        decision: RuntimeDecision::Deny {
                            message: "dismissed on phone".into(),
                        },
                    },
                    visual
                ),
                Ok(())
            );
            wait(visual, || {
                trace(&root).iter().any(|frame| {
                    frame["type"] == "control_response"
                        && frame["response"]["request_id"] == "question"
                })
            });
            wait(visual, || chat.awaits_answer("deny"));
            assert_eq!(
                command(
                    host.clone(),
                    chat.clone(),
                    HarnessCommand::Answer {
                        request_id: "deny".into(),
                        decision: RuntimeDecision::Deny {
                            message: "fixture denial".into()
                        },
                    },
                    visual
                ),
                Ok(())
            );
            wait(visual, || {
                trace(&root).iter().any(|frame| {
                    frame["type"] == "control_response" && frame["response"]["request_id"] == "deny"
                })
            });
            assert_eq!(
                command(
                    host.clone(),
                    chat.clone(),
                    HarnessCommand::Interrupt,
                    visual
                ),
                Ok(())
            );
            wait(visual, || {
                trace(&root)
                    .iter()
                    .any(|frame| frame["request"]["subtype"] == "interrupt")
            });
            assert!(pane.read_with(visual, |pane, _| pane.conversation_events().iter().any(|event| matches!(event, AgentEvent::Other(value) if value["type"] == "user_prompt" && value["id"] == id))));
        }
        let rows = host.list_chats().unwrap().0;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row["backend"] == "claude"));
        assert!(rows.iter().any(|row| row["backend"] == "acp"));
    }
}
