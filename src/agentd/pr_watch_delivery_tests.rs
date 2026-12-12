#[tokio::test]
async fn pr_auto_tell_uses_agent_chat_and_deliver_to_pane_once_and_holds_closed_app() {
    use super::super::{pr_watch::tests::{live, seed_news}, task_host::AgentDeliverySink};
    use gitterm_core::work::pr_watch_delivery::AutoTell;
    let root = tempfile::tempdir().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let state = Arc::new(Mutex::new(Spawned::default()));
    let chats = registry(&state);
    let host = LocalHost::new(&chats, agent.path(), "fixture".into()).unwrap();
    chats.add_watcher(host.clone());
    let _chat = host.start(start(root.path()), None, true).unwrap();
    event(&state, HarnessEvent::Ready { session_id: Some("coordinator".into()), permission_mode: None, models: vec![], modes: vec![], commands: vec![] });
    settle().await;
    let live = live(root.path(), "coordinator");
    seed_news(&live);
    let sink = AgentDeliverySink(Arc::downgrade(&host));
    let routes = HashMap::from([("coordinator".into(), "10000000-0000-4000-8000-000000000001".into())]);
    let mut tell = AutoTell::load(root.path()).unwrap();
    tell.tick(&live, &sink, &routes, true).await.unwrap();
    settle().await;
    tell.tick(&live, &sink, &routes, true).await.unwrap();
    tell.tick(&live, &sink, &routes, true).await.unwrap();
    assert_eq!(state.lock().unwrap().commands.iter().filter(|c| matches!(c, HarnessCommand::SendUserMessage(_))).count(), 1);
    assert!(live.snapshot().watch.prs["owner/repo#53"].news[0].told);

    let pane_root = tempfile::tempdir().unwrap();
    let pane_live = super::super::pr_watch::tests::live(pane_root.path(), "pane-coordinator");
    seed_news(&pane_live);
    let (send, mut events) = mpsc::unbounded_channel();
    let guard = host.register(hello(), send).unwrap();
    host.snapshot();
    host.ready().unwrap();
    let pane_uid = uuid::Uuid::new_v4().to_string();
    host.set_pane_chats(super::super::protocol::v6::PaneChats { chats: vec![super::super::protocol::v6::PaneChat { session_uid: pane_uid.clone(), chat_session_id: Some("pane-coordinator".into()), ..Default::default() }] }).unwrap();
    let routes = HashMap::from([("pane-coordinator".into(), pane_uid)]);
    let mut tell = AutoTell::load(pane_root.path()).unwrap();
    tell.tick(&pane_live, &sink, &routes, true).await.unwrap();
    let mut requests = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some(task_host_event::Message::DeliverToPane(request)) = event.unwrap().message { requests.push(request); }
    }
    assert_eq!(requests.len(), 1);
    let id = requests[0].id.clone();
    tell.tick(&pane_live, &sink, &routes, true).await.unwrap();
    assert!(events.try_recv().is_err(), "inflight UUID must not submit again");
    drop(guard);
    // No app: retain the durable request and reuse it after reconnect.
    tell.tick(&pane_live, &sink, &HashMap::new(), true).await.unwrap();
    assert!(!pane_live.snapshot().watch.prs["owner/repo#53"].news[0].told);
    let (send, mut events) = mpsc::unbounded_channel();
    let _guard = host.register(hello(), send).unwrap();
    host.snapshot(); host.ready().unwrap();
    host.set_pane_chats(super::super::protocol::v6::PaneChats { chats: vec![super::super::protocol::v6::PaneChat { session_uid: routes["pane-coordinator"].clone(), chat_session_id: Some("pane-coordinator".into()), ..Default::default() }] }).unwrap();
    tell.tick(&pane_live, &sink, &routes, true).await.unwrap();
    let mut replay = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some(task_host_event::Message::DeliverToPane(request)) = event.unwrap().message { replay.push(request); }
    }
    assert_eq!(replay.len(), 1); assert_eq!(replay[0].id, id);
    host.pane_delivery_result(super::super::protocol::v6::PaneDeliveryResult { id, status: "delivered".into(), detail: String::new() }).unwrap();
    tell.tick(&pane_live, &sink, &routes, true).await.unwrap();
    tell.tick(&pane_live, &sink, &routes, true).await.unwrap();
    assert!(pane_live.snapshot().watch.prs["owner/repo#53"].news[0].told);
    assert!(events.try_recv().is_err());
}
