use super::*;
use gitterm_core::chat::types::{ImageAttachment, MessageState, UserPrompt};
use gitterm_core::harness::{
    acp::{run_session_harness, AcpAgent},
    acp_launch::{local_launch, AcpSessionConfig},
};
use gitterm_core::remote::protocol::v6::ClaudeChatOpened;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpListener,
    },
};

const UNCONFIRMED_NOTICE: &str =
    "The agent did not confirm this message. Check its answer and send it again if needed.";

struct Chat {
    host: tokio::process::Child,
    fixture: Fixture,
    channel: Channel,
    opened: ClaudeChatOpened,
    commands: mpsc::UnboundedSender<ClaudeChatClientMessage>,
    stream: Streaming<ClaudeChatServerMessage>,
    peer: ProviderPeer,
}

struct ProviderPeer {
    from_provider: Lines<BufReader<OwnedReadHalf>>,
    to_provider: OwnedWriteHalf,
}

impl ProviderPeer {
    async fn listen(fixture: &Fixture) -> TcpListener {
        fs::write(
            &fixture.provider,
            include_str!("../fixtures/acp/steering_provider.py"),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        fs::write(
            fixture.checkout.join("steering-port"),
            listener.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        listener
    }

    async fn accept(listener: TcpListener) -> Self {
        let (peer, _) = tokio::time::timeout(TIMEOUT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        let (read, write) = peer.into_split();
        Self {
            from_provider: BufReader::new(read).lines(),
            to_provider: write,
        }
    }

    async fn request(&mut self, method: &str) -> Value {
        let line = tokio::time::timeout(TIMEOUT, self.from_provider.next_line())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {method}"))
            .unwrap()
            .expect("ACP fixture closed the socket");
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["method"], method, "{frame}");
        frame
    }

    async fn emit(&mut self, mut frame: Value) {
        frame["jsonrpc"] = json!("2.0");
        self.to_provider
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        self.emit(json!({"id": request["id"], "result": result}))
            .await;
    }

    async fn emit_marker(&mut self) {
        self.emit(json!({
            "method": "session/update",
            "params": {"sessionId": PROVIDER_ID, "update": {
                "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "marker"}
            }},
        }))
        .await;
    }
}

impl Chat {
    async fn opening(advertise_steering: bool) -> (Self, Value) {
        let fixture = Fixture::new("opencode");
        let listener = ProviderPeer::listen(&fixture).await;
        let mut host = fixture.launch();
        let channel = wait_for_host(&mut host, fixture.address, &fixture.token).await;
        let (commands, mut stream) = open(
            channel.clone(),
            &fixture.token,
            fixture.start("opencode", SESSION, None).to_string(),
        )
        .await;
        let opened = next(&mut stream).await.opened.unwrap();
        // A fresh hosted chat starts its process on the first prompt.
        send_command(&commands, message("initial"));
        let peer = ProviderPeer::accept(listener).await;
        let mut chat = Self {
            host,
            fixture,
            channel,
            opened,
            commands,
            stream,
            peer,
        };
        let initialize = chat.request("initialize").await;
        let mut caps = json!({"protocolVersion": 1, "agentCapabilities": {
            "promptCapabilities": {"image": true}
        }});
        if advertise_steering {
            caps["_meta"] = json!({"steering": {"supported": true}});
        } else {
            caps["agentCapabilities"]["_meta"] = json!({"steering": {"supported": true}});
        }
        chat.reply(&initialize, caps).await;
        let new = chat.request("session/new").await;
        (chat, new)
    }

    async fn finish_opening(&mut self, new: &Value) -> Value {
        self.reply(
            new,
            json!({
                "sessionId": PROVIDER_ID,
                "configOptions": [{
                    "id": "model", "category": "model", "type": "select",
                    "currentValue": "fixture", "options": [{"value":"fixture", "name":"Fixture"}],
                }],
            }),
        )
        .await;
        wait_for_event(&mut self.stream, |ev| {
            matches!(ev, HarnessEvent::Ready { .. })
        })
        .await;
        self.prompt("initial").await
    }

    async fn start(advertise_steering: bool) -> (Self, Value) {
        let (mut chat, new) = Self::opening(advertise_steering).await;
        let initial = chat.finish_opening(&new).await;
        (chat, initial)
    }

    fn send(&self, command: HarnessCommand) {
        send_command(&self.commands, command);
    }

    async fn request(&mut self, method: &str) -> Value {
        self.peer.request(method).await
    }

    async fn emit(&mut self, frame: Value) {
        self.peer.emit(frame).await;
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        self.peer.reply(request, result).await;
    }

    async fn complete(&mut self, prompt: &Value, reason: &str) {
        self.reply(prompt, json!({"stopReason": reason})).await;
    }

    async fn prompt(&mut self, text: &str) -> Value {
        let frame = self.request("session/prompt").await;
        assert_eq!(
            frame["params"]["prompt"],
            json!([{"type": "text", "text": text}])
        );
        frame
    }

    async fn steer(&mut self, blocks: Value) -> Value {
        let frame = self.request("_session/steering").await;
        assert_eq!(
            frame["params"],
            json!({
                "sessionId": PROVIDER_ID, "prompt": blocks,
                "_meta": {"steering": {"idleBehavior": "promptRequired"}},
            })
        );
        frame
    }

    async fn lifecycle(&mut self, id: &str, state: MessageState) {
        wait_for_event(&mut self.stream, |ev| {
            ev == HarnessEvent::MessageLifecycle {
                id: id.into(),
                state,
            }
        })
        .await;
    }

    async fn barrier(&mut self) {
        // Any incorrect extra prompt/steer arrives before this command.
        self.send(HarnessCommand::SetModel("fixture".into()));
        let marker = self.request("session/set_config_option").await;
        self.reply(&marker, json!({})).await;
    }

    async fn provider_marker(&mut self) {
        self.peer.emit_marker().await;
        wait_for_event(&mut self.stream, |ev| {
            ev == HarnessEvent::TextDelta("marker".into())
        })
        .await;
    }

    async fn stop(mut self) {
        self.send(HarnessCommand::Shutdown);
        wait_for_event(&mut self.stream, |ev| {
            matches!(ev, HarnessEvent::ProcessExited { .. })
        })
        .await;
        self.host.kill().await.unwrap();
    }
}

fn text_block(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

fn message(text: &str) -> HarnessCommand {
    HarnessCommand::SendUserMessage(UserPrompt {
        id: Some(text.into()),
        text: text.into(),
        images: Vec::new(),
    })
}

#[tokio::test]
async fn steering_preserves_order_and_replays_the_echo_once() {
    let (mut chat, initial) = Chat::start(true).await;
    let image = ImageAttachment {
        media_type: "image/png".into(),
        data: "QQ==".into(),
    };
    chat.send(HarnessCommand::SendUserMessage(UserPrompt {
        id: Some("first".into()),
        text: "first".into(),
        images: vec![image],
    }));
    chat.send(message("second"));
    chat.lifecycle("first", MessageState::Queued).await;
    let first = chat
        .steer(json!([
            {"type": "image", "mimeType": "image/png", "data": "QQ=="},
            {"type": "text", "text": "first"},
        ]))
        .await;
    chat.lifecycle("second", MessageState::Queued).await;
    chat.barrier().await;
    chat.reply(&first, json!({"outcome": "injected"})).await;
    chat.lifecycle("first", MessageState::Started).await;
    let second = chat.steer(text_block("second")).await;
    chat.reply(&second, json!({"outcome": "injected"})).await;
    chat.lifecycle("second", MessageState::Started).await;
    chat.complete(&initial, "end_turn").await;
    chat.lifecycle("first", MessageState::Completed).await;
    chat.lifecycle("second", MessageState::Completed).await;
    chat.provider_marker().await;
    chat.barrier().await;

    let (_commands, mut replay) = connect(
        chat.channel.clone(),
        &chat.fixture.token,
        chat.opened.chat_id.clone(),
        0,
        chat.opened.runtime_generation.clone(),
        String::new(),
    )
    .await
    .unwrap();
    let opened = next(&mut replay).await.opened.unwrap();
    assert!(!opened.gap);
    let mut echoes = Vec::new();
    loop {
        let frame = next(&mut replay).await;
        if let Ok(HarnessEvent::UserMessageEcho {
            id,
            text,
            image_count,
            ..
        }) = serde_json::from_str(&frame.event_json)
        {
            echoes.push((id, text, image_count));
        }
        if frame.seq == opened.head_seq {
            break;
        }
    }
    assert_eq!(
        echoes,
        [
            (Some("initial".into()), "initial".into(), 0),
            (Some("first".into()), "first".into(), 1),
            (Some("second".into()), "second".into(), 0),
        ]
    );
    let (mut phone, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/api/ws", chat.fixture.phone_address))
            .await
            .unwrap();
    phone_send(
        &mut phone,
        json!({"type": "hello", "token": chat.fixture.phone.token, "chat_id": opened.chat_id}),
    )
    .await;
    let history = phone_frame(&mut phone, |frame| frame["type"] == "history").await;
    let phone_echoes: Vec<_> = history["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(
            |entry| match serde_json::from_value(entry["event"].clone()) {
                Ok(HarnessEvent::UserMessageEcho {
                    id,
                    text,
                    image_count,
                    ..
                }) => Some((id, text, image_count)),
                _ => None,
            },
        )
        .collect();
    assert_eq!(phone_echoes, echoes);
    chat.stop().await;
}

#[tokio::test]
async fn steering_requires_the_top_level_capability() {
    let (mut chat, initial) = Chat::start(false).await;
    chat.send(message("queued"));
    chat.lifecycle("queued", MessageState::Queued).await;
    chat.barrier().await;
    chat.complete(&initial, "end_turn").await;
    chat.prompt("queued").await;
    chat.stop().await;
}

#[tokio::test]
async fn steering_leaves_startup_messages_and_slash_commands_in_the_queue() {
    let (mut chat, new) = Chat::opening(true).await;
    chat.send(message("during startup"));
    chat.lifecycle("during startup", MessageState::Queued).await;
    let initial = chat.finish_opening(&new).await;
    chat.send(message("/compact"));
    chat.send(message("after slash"));
    chat.lifecycle("after slash", MessageState::Queued).await;
    chat.barrier().await;
    chat.complete(&initial, "end_turn").await;
    let startup = chat.prompt("during startup").await;
    chat.barrier().await;
    chat.complete(&startup, "end_turn").await;
    let slash = chat.prompt("/compact").await;
    chat.send(message("during slash"));
    chat.lifecycle("during slash", MessageState::Queued).await;
    chat.barrier().await;
    chat.complete(&slash, "end_turn").await;
    let next = chat.prompt("after slash").await;
    chat.complete(&next, "end_turn").await;
    chat.prompt("during slash").await;
    chat.stop().await;
}

#[tokio::test]
async fn steering_leaves_a_pasted_slash_command_for_its_own_turn() {
    let (mut chat, initial) = Chat::start(true).await;
    chat.send(message("  /compact"));
    chat.lifecycle("  /compact", MessageState::Queued).await;
    chat.barrier().await;
    chat.complete(&initial, "end_turn").await;
    chat.prompt("  /compact").await;
    chat.stop().await;
}

#[tokio::test]
async fn steering_fallback_retries_once_as_a_normal_prompt() {
    for answer in [
        json!({"result": {"outcome": "promptRequired"}}),
        json!({"result": {"outcome": "failed"}}),
        json!({"error": {"code": -32603, "message": "steer failed"}}),
    ] {
        let (mut chat, initial) = Chat::start(true).await;
        chat.send(message("fallback"));
        let steer = chat.steer(text_block("fallback")).await;
        let mut response = answer;
        response["id"] = steer["id"].clone();
        chat.emit(response).await;
        chat.provider_marker().await;
        chat.send(message("later"));
        chat.lifecycle("later", MessageState::Queued).await;
        chat.barrier().await;
        chat.complete(&initial, "end_turn").await;
        let fallback = chat.prompt("fallback").await;
        chat.lifecycle("fallback", MessageState::Started).await;
        chat.complete(&fallback, "end_turn").await;
        let later = chat.prompt("later").await;
        chat.complete(&later, "end_turn").await;
        chat.provider_marker().await;
        chat.barrier().await;
        chat.stop().await;
    }
}

#[tokio::test]
async fn steering_waits_for_the_reply_when_the_turn_ends_first() {
    let (mut chat, initial) = Chat::start(true).await;
    chat.send(message("steer"));
    let steer = chat.steer(text_block("steer")).await;
    chat.send(message("later"));
    chat.lifecycle("later", MessageState::Queued).await;
    chat.complete(&initial, "end_turn").await;
    chat.provider_marker().await;
    chat.barrier().await;
    chat.reply(&steer, json!({"outcome": "injected"})).await;
    chat.lifecycle("steer", MessageState::Started).await;
    chat.prompt("later").await;
    chat.stop().await;
}

#[tokio::test]
async fn steering_waits_for_the_reply_after_stop() {
    let (mut chat, initial) = Chat::start(true).await;
    chat.send(message("steer"));
    let steer = chat.steer(text_block("steer")).await;
    chat.send(HarnessCommand::Interrupt);
    let cancel = chat.request("session/cancel").await;
    assert_eq!(cancel["params"]["sessionId"], PROVIDER_ID);
    chat.complete(&initial, "cancelled").await;
    chat.provider_marker().await;
    chat.barrier().await;
    chat.reply(&steer, json!({"outcome": "promptRequired"}))
        .await;
    wait_for_event(&mut chat.stream, |ev| {
        matches!(
            ev,
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                ..
            }
        )
    })
    .await;
    let fallback = chat.prompt("steer").await;
    chat.complete(&fallback, "end_turn").await;
    chat.provider_marker().await;
    chat.barrier().await;
    chat.stop().await;
}

#[tokio::test]
async fn unanswered_steer_expires_only_after_the_turn_reply() {
    let fixture = Fixture::new("opencode");
    let listener = ProviderPeer::listen(&fixture).await;
    let config = AcpSessionConfig {
        agent: AcpAgent::OpenCode,
        cwd: fixture.checkout.clone(),
        resume: None,
        model: None,
        mode: None,
        effort: None,
        mcp_servers: Vec::new(),
        env: vec![("HOME".into(), fixture.root.path().display().to_string())],
        env_remove: Vec::new(),
        add_dirs: Vec::new(),
        dangerously_skip_permissions: false,
        wire_log_dir: None,
        guidelines: None,
        snapshot_facts_dir: None,
    };
    let launch = local_launch(
        "test",
        config,
        fixture.provider.clone(),
        Box::new(gitterm::turn_snapshots::Recorder::default()),
    );
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (events, mut event_rx) = mpsc::unbounded_channel();
    // Run the same session loop in-process so the test owns its clock.
    let task = tokio::spawn(run_session_harness(launch, command_rx, events));
    let mut peer = ProviderPeer::accept(listener).await;
    let initialize = peer.request("initialize").await;
    peer.reply(
        &initialize,
        json!({"protocolVersion": 1, "_meta": {"steering": {"supported": true}}}),
    )
    .await;
    let new = peer.request("session/new").await;
    peer.reply(&new, json!({"sessionId": PROVIDER_ID})).await;
    commands.send(message("initial")).unwrap();
    let initial = peer.request("session/prompt").await;
    commands.send(message("unanswered")).unwrap();
    peer.request("_session/steering").await;
    commands.send(message("later")).unwrap();
    loop {
        let event = tokio::time::timeout(TIMEOUT, event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event, HarnessEvent::MessageLifecycle { id, state: MessageState::Queued } if id == "later")
        {
            break;
        }
    }

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(event_rx.try_recv().is_err());
    tokio::time::resume();
    peer.reply(&initial, json!({"stopReason": "end_turn"}))
        .await;
    peer.emit_marker().await;
    assert_eq!(
        tokio::time::timeout(TIMEOUT, event_rx.recv())
            .await
            .unwrap(),
        Some(HarnessEvent::TextDelta("marker".into()))
    );

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(event_rx.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(2)).await;
    let completed = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .unwrap();
    assert!(matches!(
        completed,
        Some(HarnessEvent::TurnCompleted {
            status: TurnStatus::Completed,
            ..
        })
    ));
    assert_eq!(
        event_rx.try_recv().unwrap(),
        HarnessEvent::MessageLifecycle {
            id: "initial".into(),
            state: MessageState::Completed
        }
    );
    assert_eq!(
        event_rx.try_recv().unwrap(),
        HarnessEvent::MessageLifecycle {
            id: "unanswered".into(),
            state: MessageState::Completed
        }
    );
    assert_eq!(
        event_rx.try_recv().unwrap(),
        HarnessEvent::Error(UNCONFIRMED_NOTICE.into())
    );
    tokio::time::resume();

    let later = peer.request("session/prompt").await;
    assert_eq!(later["params"]["prompt"], text_block("later"));
    peer.reply(&later, json!({"stopReason": "end_turn"})).await;
    peer.emit_marker().await;
    loop {
        let event = tokio::time::timeout(TIMEOUT, event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!matches!(event, HarnessEvent::Error(_)), "{event:?}");
        if event == HarnessEvent::TextDelta("marker".into()) {
            break;
        }
    }
    commands.send(HarnessCommand::Shutdown).unwrap();
    tokio::time::timeout(TIMEOUT, task).await.unwrap().unwrap();
    assert!(
        tokio::time::timeout(TIMEOUT, peer.from_provider.next_line())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
}

async fn stop_after_turn_replies(chat: &mut Chat, initial: &Value) -> Value {
    chat.send(message("unanswered"));
    let steer = chat.steer(text_block("unanswered")).await;
    chat.send(message("later"));
    chat.lifecycle("later", MessageState::Queued).await;
    chat.complete(initial, "cancelled").await;
    chat.provider_marker().await;
    chat.send(HarnessCommand::Interrupt);
    chat.send(HarnessCommand::SetModel("fixture".into()));
    steer
}

#[tokio::test]
async fn stop_settles_an_unanswered_steer_after_the_turn_reply() {
    let (mut chat, initial) = Chat::start(true).await;
    stop_after_turn_replies(&mut chat, &initial).await;
    // The following config request would arrive first if Stop waited for the timer.
    let later = chat.prompt("later").await;
    let config = chat.request("session/set_config_option").await;
    chat.reply(&config, json!({})).await;
    wait_for_event(&mut chat.stream, |ev| {
        matches!(
            ev,
            HarnessEvent::TurnCompleted {
                status: TurnStatus::Interrupted,
                ..
            }
        )
    })
    .await;
    chat.lifecycle("unanswered", MessageState::Completed).await;
    wait_for_event(&mut chat.stream, |ev| {
        ev == HarnessEvent::Error(UNCONFIRMED_NOTICE.into())
    })
    .await;
    chat.complete(&later, "end_turn").await;
    chat.provider_marker().await;
    chat.barrier().await;
    chat.stop().await;
}

#[tokio::test]
async fn late_steer_reply_cannot_settle_a_newer_steer() {
    let (mut chat, initial) = Chat::start(true).await;
    let abandoned = stop_after_turn_replies(&mut chat, &initial).await;
    let later = chat.prompt("later").await;
    let config = chat.request("session/set_config_option").await;
    chat.reply(&config, json!({})).await;
    wait_for_event(&mut chat.stream, |ev| {
        ev == HarnessEvent::Error(UNCONFIRMED_NOTICE.into())
    })
    .await;

    chat.send(message("new steer"));
    let current = chat.steer(text_block("new steer")).await;
    chat.emit(json!({"id": abandoned["id"], "error": {"code": -32603, "message": "unanswered"}}))
        .await;
    chat.peer.emit_marker().await;
    wait_for_event(&mut chat.stream, |ev| match &ev {
        HarnessEvent::Error(_) => panic!("late steer raised an error: {ev:?}"),
        HarnessEvent::MessageLifecycle { id, state }
            if (id == "new steer" && *state != MessageState::Queued) || id == "unanswered" =>
        {
            panic!("late steer changed message lifecycle: {ev:?}")
        }
        _ => ev == HarnessEvent::TextDelta("marker".into()),
    })
    .await;
    chat.reply(&current, json!({"outcome": "injected"})).await;
    chat.lifecycle("new steer", MessageState::Started).await;
    chat.complete(&later, "end_turn").await;
    chat.lifecycle("new steer", MessageState::Completed).await;
    chat.barrier().await;
    chat.stop().await;
}

#[tokio::test]
async fn steering_refuses_withdrawal_only_after_the_request_is_sent() {
    let (mut chat, initial) = Chat::start(true).await;
    chat.send(message("steer"));
    let steer = chat.steer(text_block("steer")).await;
    chat.send(message("withdraw"));
    chat.lifecycle("withdraw", MessageState::Queued).await;
    chat.send(HarnessCommand::WithdrawQueuedMessage("withdraw".into()));
    chat.lifecycle("withdraw", MessageState::Cancelled).await;
    chat.send(HarnessCommand::WithdrawQueuedMessage("steer".into()));
    wait_for_event(
        &mut chat.stream,
        |ev| matches!(ev, HarnessEvent::MessageWithdrawRefused { id, .. } if id == "steer"),
    )
    .await;
    chat.reply(&steer, json!({"outcome": "injected"})).await;
    chat.lifecycle("steer", MessageState::Started).await;
    chat.complete(&initial, "end_turn").await;
    chat.provider_marker().await;
    chat.barrier().await;
    chat.stop().await;
}

#[tokio::test]
async fn steering_exit_leaves_in_flight_and_waiting_messages_unstarted() {
    let (mut chat, _) = Chat::start(true).await;
    chat.send(message("steer"));
    chat.lifecycle("steer", MessageState::Queued).await;
    chat.steer(text_block("steer")).await;
    chat.send(message("waiting"));
    chat.lifecycle("waiting", MessageState::Queued).await;
    chat.peer.to_provider.shutdown().await.unwrap();
    loop {
        let frame = next(&mut chat.stream).await;
        match serde_json::from_str::<HarnessEvent>(&frame.event_json).unwrap() {
            HarnessEvent::MessageLifecycle { id, state } if id == "steer" || id == "waiting" => {
                panic!("queued prompt {id} moved to {state:?} on exit");
            }
            HarnessEvent::ProcessExited { code } => {
                assert_eq!(code, Some(0));
                break;
            }
            _ => {}
        }
    }
    chat.host.kill().await.unwrap();
}
