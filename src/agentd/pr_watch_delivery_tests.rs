#[tokio::test]
async fn stage6_pr_auto_tell_reaches_agent_chat_once_with_no_app() {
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

}
