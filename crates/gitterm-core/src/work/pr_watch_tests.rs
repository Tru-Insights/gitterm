use super::*;
use crate::{
    merge_plan::{MergePlan, PrKey, PrState},
    prs::{Fetched, PrSnapshot, PullCore},
    work::pr_actions::RunPrAction,
};

#[derive(Clone)]
pub(crate) struct FakeGh;
impl Github for FakeGh {
    type Credential = String;
    fn identity(&mut self, _: Option<&str>) -> Result<(String, String), String> {
        Ok(("fixture".into(), "reviewer".into()))
    }
    fn fetch(
        &mut self,
        _: &PrKey,
        _: &PrSnapshot,
        _: &BTreeMap<String, String>,
        _: &String,
    ) -> Result<Fetched, String> {
        Ok(Fetched {
            snapshot: PrSnapshot {
                core: Some(PullCore {
                    title: "Example".into(),
                    head_sha: "head-one".into(),
                    state: Some(PrState::Open),
                    mergeable: Some(false),
                    mergeable_state: "dirty".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            etags: Default::default(),
        })
    }
    fn run(&mut self, _: &RunPrAction, _: &str, _: &String) -> Result<String, String> {
        panic!("poll must never write GitHub")
    }
}
pub(crate) fn fixture() -> (tempfile::TempDir, LivePrs) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Example","dir":root,"abbrev":"E","color":"blue","tabs":[],"chats":["root"]}]}).to_string()).unwrap();
    let plan: MergePlan = serde_json::from_value(serde_json::json!({"root_chat_id":"root","entries":[{"repo":"owner/repo","number":53,"step":1}]})).unwrap();
    merge_plan::write_plan(&merge_plan::plans_dir(root), &plan).unwrap();
    let catalog_path = root.join("workspaces.json");
    let live = LivePrs::new(
        root.into(),
        crate::tasks::TaskStore::path_for_config_root(root),
        Arc::new(
            crate::preview::service::ServiceContext::production(root, "pr-watch-test").unwrap(),
        ),
        None,
        Arc::new(|| Ok(Box::new(FakeGh))),
    )
    .with_catalog_source(move || read_fixture_catalog(&catalog_path));
    (dir, live)
}
pub(crate) fn news(live: &LivePrs, key: &str) {
    let mut snapshot = live.snapshot.lock().unwrap();
    let watched = snapshot.watch.prs.get_mut("owner/repo#53").unwrap();
    watched.news.push(prs::NewsItem {
        key: key.into(),
        kind: prs::NewsKind::Conflicting,
        text: "conflicts".into(),
        at: chrono::Utc::now().to_rfc3339(),
        dismissed: false,
        told: false,
        approvals_only: false,
    });
    snapshot
        .save_watch(&prs::WatchFile::path_in(&live.root))
        .unwrap();
}
#[test]
fn agent_indexes_older_claude_chats_without_rescanning_hosted_chats() {
    use crate::chats::ChatBackend;
    let (dir, mut live) = fixture();
    let home = dir.path().join("home");
    let projects = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&projects).unwrap();
    live.home = Some(home);
    let line = serde_json::json!({
        "type": "user", "cwd": dir.path(), "timestamp": "2026-01-01T00:00:00Z",
        "message": {"content": "Implement TRU-150 fixture"}
    });
    for id in ["older", "hosted"] {
        std::fs::write(projects.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
    }
    let hosted = HashSet::from(["hosted".to_owned()]);
    let report = live.index_older_chats(hosted.clone()).unwrap();
    assert_eq!(report.summary(), "Indexed 1 older chats");
    assert_eq!(report.hosted, 1);
    let facts_dir = chat_facts::facts_dir(dir.path());
    let saved = chat_facts::load_facts(
        &chat_facts::facts_path(&facts_dir, ChatBackend::Claude, "older").unwrap(),
    )
    .unwrap()
    .unwrap();
    assert!(saved.backfilled && saved.documents_backfilled);
    assert_eq!(saved.issue_keys, ["TRU-150"]);
    assert!(
        !chat_facts::facts_path(&facts_dir, ChatBackend::Claude, "hosted")
            .unwrap()
            .exists()
    );
    let next = live.index_older_chats(hosted).unwrap();
    assert_eq!((next.scanned, next.already, next.hosted), (0, 1, 1));
}

#[test]
fn agent_pr_watch_polls_saves_live_overlay_and_stream_roundtrips() {
    let (dir, live) = fixture();
    live.refresh().unwrap();
    let saved = prs::WatchFile::load(&prs::WatchFile::path_in(dir.path()));
    assert_eq!(
        saved.prs["owner/repo#53"]
            .snapshot
            .core
            .as_ref()
            .unwrap()
            .head_sha,
        "head-one"
    );
    let value = live.merge_plan("root", &[]);
    assert_eq!(value["entries"][0]["live"]["title"], "Example");
    assert_eq!(value["entries"][0]["live"]["conflicting"], true);
    let snapshot = live.snapshot();
    assert_eq!(snapshot.groups.values().flatten().count(), 1);
    let encoded = serde_json::to_string(&snapshot).unwrap();
    let decoded: Snapshot = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.watch, snapshot.watch);
    assert_eq!(decoded.logins[&None], "reviewer");
    assert_eq!(live.delay(), Duration::from_secs(5));
    live.row_opened("owner/repo#53".into(), Instant::now());
    live.refresh().unwrap();
    live.request_refresh();
    live.refresh().unwrap();
    assert_eq!(
        std::fs::read(prs::WatchFile::path_in(dir.path())).unwrap(),
        serde_json::to_vec_pretty(&live.snapshot().watch).unwrap()
    );
}
#[tokio::test]
async fn agent_pr_watch_delivery_holds_reuses_uuid_and_marks_each_event_once() {
    use crate::task_host::exec::*;
    use crate::work::pr_watch_delivery::AutoTell;
    #[derive(Default)]
    struct Sink {
        available: AtomicBool,
        accepted: AtomicBool,
        fail: AtomicBool,
        requests: Mutex<Vec<DeliveryRequest>>,
    }
    impl DeliverySink for Sink {
        fn chat_state(&self, _: &str) -> Result<Option<DeliveryChatState>, String> {
            Ok(self
                .available
                .load(Ordering::SeqCst)
                .then_some(DeliveryChatState { busy: false }))
        }
        fn receipt(&self, _: &str) -> Result<Option<DeliveryStatus>, String> {
            Ok(self
                .accepted
                .load(Ordering::SeqCst)
                .then_some(DeliveryStatus::Delivered))
        }
        fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
            self.requests.lock().unwrap().push(request);
            let fail = self.fail.swap(false, Ordering::SeqCst);
            Box::pin(async move {
                Ok(if fail {
                    DeliveryStatus::Failed {
                        detail: "fixture rejected before submission".into(),
                    }
                } else {
                    DeliveryStatus::Held
                })
            })
        }
    }
    let (dir, live) = fixture();
    live.refresh().unwrap();
    // Ignore baseline news: this test pins one explicit event.
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .news
        .clear();
    news(&live, "conflicting:head-one");
    let sink = Sink::default();
    let recipients = HashMap::from([("root".into(), "pane-uid".into())]);
    let mut tell = AutoTell::load(dir.path()).unwrap();
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    assert!(sink.requests.lock().unwrap().is_empty());
    assert!(!live.snapshot().watch.prs["owner/repo#53"].news[0].told);
    sink.available.store(true, Ordering::SeqCst);
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    let id = sink.requests.lock().unwrap()[0].id.clone();
    // Recreate the outbox and lose all current pane routes, like app closure.
    let mut tell = AutoTell::load(dir.path()).unwrap();
    sink.available.store(false, Ordering::SeqCst);
    tell.tick(&live, &sink, &HashMap::new(), true)
        .await
        .unwrap();
    assert_eq!(sink.requests.lock().unwrap().len(), 1);
    sink.available.store(true, Ordering::SeqCst);
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .snapshot
        .core
        .as_mut()
        .unwrap()
        .mergeable = Some(true);
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .snapshot
        .core
        .as_mut()
        .unwrap()
        .mergeable_state = "clean".into();
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    assert_eq!(
        sink.requests.lock().unwrap().len(),
        1,
        "resolved conflict must not be sent late"
    );
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .snapshot
        .core
        .as_mut()
        .unwrap()
        .mergeable = Some(false);
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .snapshot
        .core
        .as_mut()
        .unwrap()
        .mergeable_state = "dirty".into();
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    assert_eq!(sink.requests.lock().unwrap()[1].id, id);
    sink.accepted.store(true, Ordering::SeqCst);
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    assert!(live.snapshot().watch.prs["owner/repo#53"].news[0].told);
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    assert_eq!(sink.requests.lock().unwrap().len(), 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pr-deliveries.json")).unwrap(),
        "[]"
    );
    {
        let mut snapshot = live.snapshot.lock().unwrap();
        let watched = snapshot.watch.prs.get_mut("owner/repo#53").unwrap();
        let mut item = watched.news[0].clone();
        item.key = "review-two".into();
        item.kind = prs::NewsKind::NewActivity;
        item.told = false;
        watched.news.push(item);
        snapshot
            .save_watch(&prs::WatchFile::path_in(dir.path()))
            .unwrap();
    }
    sink.accepted.store(false, Ordering::SeqCst);
    sink.fail.store(true, Ordering::SeqCst);
    assert!(tell.tick(&live, &sink, &recipients, true).await.is_err());
    assert!(!live.snapshot().watch.prs["owner/repo#53"].news[1].told);
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    {
        let requests = sink.requests.lock().unwrap();
        assert_ne!(requests[2].id, requests[3].id);
    }
    sink.accepted.store(true, Ordering::SeqCst);
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    tell.tick(&live, &sink, &recipients, true).await.unwrap();
    assert_eq!(sink.requests.lock().unwrap().len(), 4);
    assert!(live.snapshot().watch.prs["owner/repo#53"].news[1].told);
}

#[test]
fn agent_pr_watch_completion_discovery_survives_unreadable_catalog() {
    use crate::tasks::*;
    let (dir, live) = fixture();
    let path = dir.path().join("workspaces.json");
    let catalog = std::fs::read(&path).unwrap();
    let mut store = TaskStore::load(dir.path().join("tasks.json")).unwrap();
    let delegation = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Review,
            parent: DelegationParent {
                session_uid: "coordinator".into(),
                chat_session_id: Some("root".into()),
                workspace: "Example".into(),
                cwd: dir.path().into(),
            },
            child: DelegationChild::CodexReview {
                thread_id: None,
                model: None,
            },
            brief: "Review fixture".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        chrono::Utc::now().to_rfc3339(),
    );
    let id = delegation.delegation_id.clone();
    store.insert_delegation(delegation).unwrap();
    std::fs::write(&path, "malformed catalog").unwrap();
    live.task_finished(&store, &id);
    assert!(live
        .snapshot()
        .error
        .unwrap()
        .contains("Read PR attribution workspaces"));
    assert!(live.refresh_requested.load(Ordering::SeqCst));
    std::fs::write(&path, catalog).unwrap();
    live.refresh().unwrap();
    assert!(!live.refresh_requested.load(Ordering::SeqCst));
    assert!(live.snapshot().error.is_none());
}

#[test]
fn serialized_confirmation_replays_recorded_result_after_agent_restart() {
    use crate::work::pr_actions::ActionKind;
    struct Writer(Arc<std::sync::atomic::AtomicUsize>);
    impl Github for Writer {
        type Credential = String;
        fn identity(&mut self, account: Option<&str>) -> Result<(String, String), String> {
            FakeGh.identity(account)
        }
        fn fetch(
            &mut self,
            key: &PrKey,
            previous: &PrSnapshot,
            etags: &BTreeMap<String, String>,
            credential: &String,
        ) -> Result<Fetched, String> {
            FakeGh.fetch(key, previous, etags, credential)
        }
        fn run(&mut self, _: &RunPrAction, _: &str, _: &String) -> Result<String, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("approved".into())
        }
    }
    let (_dir, mut live) = fixture();
    live.refresh().unwrap();
    let key = PrKey::new("owner/repo", 53);
    let guard = Guard::capture(live.snapshot().watch.prs.get(&key.id()), Some("reviewer")).unwrap();
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = writes.clone();
    let client: ClientFactory = Arc::new(move || Ok(Box::new(Writer(counter.clone()))));
    live.client = client.clone();
    let confirm = crate::work::pr_actions::PrActionConfirm::open(
        key,
        ActionKind::Approve,
        [],
        &BTreeMap::new(),
    );
    let json = serde_json::to_string(&Command::Confirm {
        guard: Box::new(guard),
        confirm,
    })
    .unwrap();
    let first = live.command(serde_json::from_str(&json).unwrap()).unwrap();
    assert_eq!(first, "approved");
    assert_eq!(
        live.command(serde_json::from_str(&json).unwrap()).unwrap(),
        first
    );
    let root = live.root.clone();
    let task_store_path = live.task_store_path.clone();
    let services = live.services.clone();
    drop(live);
    let restarted = LivePrs::new(root, task_store_path, services, None, client);
    assert_eq!(
        restarted
            .command(serde_json::from_str(&json).unwrap())
            .unwrap(),
        first
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    let Command::Confirm { guard, mut confirm } = serde_json::from_str(&json).unwrap() else {
        unreachable!()
    };
    confirm.kind = ActionKind::Ready;
    assert!(restarted
        .command(Command::Confirm { guard, confirm })
        .unwrap_err()
        .contains("different confirmation"));
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    // An interrupted reservation must also survive restart without resubmitting.
    let path = restarted.root.join("pr-actions.json");
    let mut receipts: BTreeMap<String, ActionReceipt> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for receipt in receipts.values_mut() {
        receipt.result = None;
    }
    std::fs::write(path, serde_json::to_vec(&receipts).unwrap()).unwrap();
    assert!(restarted
        .command(serde_json::from_str(&json).unwrap())
        .unwrap_err()
        .contains("unknown"));
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn held_pr_events_retry_independently_when_one_is_dismissed() {
    use crate::{task_host::exec::*, work::pr_watch_delivery::AutoTell};
    #[derive(Default)]
    struct Sink {
        delivered: AtomicBool,
        requests: Mutex<Vec<DeliveryRequest>>,
    }
    impl DeliverySink for Sink {
        fn chat_state(&self, _: &str) -> Result<Option<DeliveryChatState>, String> {
            Ok(Some(DeliveryChatState { busy: false }))
        }
        fn receipt(&self, _: &str) -> Result<Option<DeliveryStatus>, String> {
            Ok(None)
        }
        fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
            self.requests.lock().unwrap().push(request);
            Box::pin(async {
                Ok(if self.delivered.load(Ordering::SeqCst) {
                    DeliveryStatus::Delivered
                } else {
                    DeliveryStatus::Held
                })
            })
        }
    }
    let (dir, live) = fixture();
    live.refresh().unwrap();
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .news
        .clear();
    news(&live, "conflicting:head-one");
    news(&live, "activity:second");
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .news[1]
        .kind = prs::NewsKind::NewActivity;
    let sink = Sink::default();
    let routes = HashMap::from([("root".into(), "pane".into())]);
    let mut outbox = AutoTell::load(dir.path()).unwrap();
    outbox.tick(&live, &sink, &routes, true).await.unwrap();
    assert_eq!(sink.requests.lock().unwrap().len(), 2);
    let ids: Vec<_> = sink
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r.id.clone(), r.prompt.clone()))
        .collect();
    live.snapshot
        .lock()
        .unwrap()
        .watch
        .prs
        .get_mut("owner/repo#53")
        .unwrap()
        .news[0]
        .dismissed = true;
    sink.delivered.store(true, Ordering::SeqCst);
    let mut outbox = AutoTell::load(dir.path()).unwrap();
    outbox.tick(&live, &sink, &routes, true).await.unwrap();
    let requests = sink.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        ids.contains(&(requests[2].id.clone(), requests[2].prompt.clone())),
        "retry keeps immutable contents"
    );
    assert!(live.snapshot().watch.prs["owner/repo#53"].news[1].told);
    assert!(!live.snapshot().watch.prs["owner/repo#53"].news[0].told);
}

#[test]
fn slow_github_refresh_does_not_block_commands_or_snapshot_and_keeps_local_edits() {
    let (_dir, mut live) = fixture();
    live.refresh().unwrap();
    news(&live, "local-news");
    let (entered, started) = std::sync::mpsc::channel();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let gate = release.clone();
    live.client = Arc::new(move || {
        entered.send(()).unwrap();
        let (mutex, ready) = &*gate;
        let _done = ready
            .wait_while(mutex.lock().unwrap(), |done| !*done)
            .unwrap();
        Ok(Box::new(FakeGh))
    });
    live.request_refresh();
    let refreshing = live.clone();
    let refresh = std::thread::spawn(move || refreshing.refresh());
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let commands = live.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let ingress = std::thread::spawn(move || {
        let snapshot = commands.snapshot();
        assert!(snapshot.watch.prs.contains_key("owner/repo#53"));
        commands.command(Command::WindowFocused).unwrap();
        commands
            .command(Command::FlushFacts {
                chat: "other-chat".into(),
                pending: Box::default(),
                children: vec![],
                transcript: None,
                home: None,
                repos: vec![],
            })
            .unwrap();
        commands
            .mark_told(&[("owner/repo#53".into(), "local-news".into())])
            .unwrap();
        commands
            .command(Command::Control(
                crate::work::pr_actions::LocalControl::DismissNews {
                    pr: "owner/repo#53".into(),
                    news: "local-news".into(),
                },
            ))
            .unwrap();
        send.send(()).unwrap();
    });
    let responsive = receive.recv_timeout(Duration::from_millis(500));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    refresh.join().unwrap().unwrap();
    ingress.join().unwrap();
    responsive.expect("command/snapshot waited behind GitHub");
    let snapshot = live.snapshot();
    let item = snapshot.watch.prs["owner/repo#53"]
        .news
        .iter()
        .find(|n| n.key == "local-news")
        .unwrap();
    assert!(
        item.told && item.dismissed,
        "refresh lost local acknowledgements"
    );
    assert_eq!(
        prs::WatchFile::load(&prs::WatchFile::path_in(&live.root)),
        snapshot.watch
    );
}

#[test]
fn fast_passes_reuse_discovery_and_facts_refresh_invalidates_it() {
    let (_dir, live) = fixture();
    live.refresh().unwrap();
    let path = live.root.join("workspaces.json");
    let catalog = std::fs::read(&path).unwrap();
    std::fs::write(&path, "invalid catalog").unwrap();
    live.refresh().expect("fast pass should reuse discovery");
    live.command(Command::Wake).unwrap();
    assert!(live.refresh().unwrap_err().contains("PR workspaces"));
    std::fs::write(&path, &catalog).unwrap();
    live.refresh().unwrap();
    std::fs::write(&path, "invalid catalog").unwrap();
    live.command(Command::FlushFacts {
        chat: "other-chat".into(),
        pending: Box::default(),
        children: vec![],
        transcript: None,
        home: None,
        repos: vec![],
    })
    .unwrap();
    assert!(live.refresh().unwrap_err().contains("PR workspaces"));
    std::fs::write(&path, catalog).unwrap();
    live.refresh().unwrap();
    std::fs::write(&path, "invalid catalog").unwrap();
    live.catalog_changed();
    assert!(live.refresh().unwrap_err().contains("PR workspaces"));
}

#[test]
fn slow_confirmation_does_not_block_another_action_or_lose_its_receipt() {
    use crate::work::pr_actions::{ActionKind, PrActionConfirm};
    struct Writer {
        entered: Option<std::sync::mpsc::Sender<()>>,
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }
    impl Github for Writer {
        type Credential = String;
        fn identity(&mut self, a: Option<&str>) -> Result<(String, String), String> {
            FakeGh.identity(a)
        }
        fn fetch(
            &mut self,
            k: &PrKey,
            p: &PrSnapshot,
            e: &BTreeMap<String, String>,
            c: &String,
        ) -> Result<Fetched, String> {
            FakeGh.fetch(k, p, e, c)
        }
        fn run(&mut self, _: &RunPrAction, _: &str, _: &String) -> Result<String, String> {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
                let (mutex, ready) = &*self.release;
                let _done = ready
                    .wait_while(mutex.lock().unwrap(), |done| !*done)
                    .unwrap();
            }
            Ok("approved".into())
        }
    }
    let (_dir, live) = fixture();
    live.refresh().unwrap();
    let watched = live.snapshot().watch.prs["owner/repo#53"].clone();
    let mut other = watched.clone();
    other.key.number = 54;
    let guard = Guard::capture(Some(&watched), Some("reviewer")).unwrap();
    let other_guard = Guard::capture(Some(&other), Some("reviewer")).unwrap();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let (entered, started) = std::sync::mpsc::channel();
    let slow_live = live.clone();
    let gate = release.clone();
    let slow = std::thread::spawn(move || {
        slow_live.execute(
            &guard,
            &mut PrActionConfirm::open(watched.key, ActionKind::Approve, [], &BTreeMap::new()),
            &mut Writer {
                entered: Some(entered),
                release: gate,
            },
        )
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let (completed, done) = std::sync::mpsc::channel();
    let fast_live = live.clone();
    let gate = release.clone();
    let fast = std::thread::spawn(move || {
        completed
            .send(fast_live.execute(
                &other_guard,
                &mut PrActionConfirm::open(other.key, ActionKind::Approve, [], &BTreeMap::new()),
                &mut Writer {
                    entered: None,
                    release: gate,
                },
            ))
            .unwrap();
    });
    let responsive = done.recv_timeout(Duration::from_millis(500));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    slow.join().unwrap().unwrap();
    fast.join().unwrap();
    responsive
        .expect("second confirmation waited behind GitHub")
        .unwrap();
    let receipts: BTreeMap<String, ActionReceipt> =
        serde_json::from_slice(&std::fs::read(live.root.join("pr-actions.json")).unwrap()).unwrap();
    assert_eq!(receipts.len(), 2);
    assert!(receipts
        .values()
        .all(|r| r.result == Some(Ok("approved".into()))));
}

#[cfg(unix)]
#[test]
fn failed_local_save_retains_dirty_acknowledgement_until_refresh_can_retry() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, live) = fixture();
    live.refresh().unwrap();
    news(&live, "unsaved-news");
    let original = std::fs::metadata(dir.path()).unwrap().permissions();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = live.mark_told(&[("owner/repo#53".into(), "unsaved-news".into())]);
    std::fs::set_permissions(dir.path(), original).unwrap();
    assert!(failed.is_err(), "fixture did not reject the save");
    assert!(live.snapshot().watch_dirty);
    assert!(live.snapshot().watch.prs["owner/repo#53"]
        .news
        .iter()
        .any(|n| n.key == "unsaved-news" && n.told));
    live.refresh().unwrap();
    assert!(!live.snapshot().watch_dirty);
    assert!(
        prs::WatchFile::load(&prs::WatchFile::path_in(dir.path())).prs["owner/repo#53"]
            .news
            .iter()
            .any(|n| n.key == "unsaved-news" && n.told)
    );
}

#[test]
fn tru150_discovery_reuses_unchanged_inputs_and_shared_tasks_reparse_changes() {
    let (dir, live) = fixture();
    let path = dir.path().join("tasks.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&crate::tasks::TaskStoreDocument::default()).unwrap(),
    )
    .unwrap();
    live.refresh().unwrap();
    let first = live
        .read_cache
        .scope(|| crate::tasks::TaskStore::load_shared(&path))
        .unwrap();
    let discovery_rows = live
        .discovery
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .workspaces
        .as_ptr();
    let generation = live
        .discovery_inputs
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .generation;
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    live.refresh().unwrap();
    live.poll_worker_jobs().unwrap();
    let second = live
        .read_cache
        .scope(|| crate::tasks::TaskStore::load_shared(&path))
        .unwrap();
    assert!(
        Arc::ptr_eq(&first, &second),
        "no whole-document clone on a hit"
    );
    assert_eq!(live.read_cache.counts()[&path].parses, 1);
    assert_eq!(
        live.discovery
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .workspaces
            .as_ptr(),
        discovery_rows,
        "unchanged inputs reuse Discovery"
    );
    assert_eq!(
        live.discovery_inputs
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .generation,
        generation
    );
    // A changed file must replace the shared value. The task-store regression
    // separately verifies that a committed new task is visible.
    let mut document = serde_json::to_value(crate::tasks::TaskStoreDocument::default()).unwrap();
    document["fixture_change"] = serde_json::json!(true);
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    live.refresh().unwrap();
    let changed = live
        .read_cache
        .scope(|| crate::tasks::TaskStore::load_shared(&path))
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &changed));
    assert_eq!(live.read_cache.counts()[&path].parses, 2);
    assert_eq!(
        changed.tasks(),
        crate::tasks::TaskStore::load(&path).unwrap().tasks()
    );
    // Every discovery input has an independent stamp, including directory membership.
    for path in [
        dir.path().join("github-accounts.json"),
        chat_facts::facts_dir(dir.path()).join("fixture.json"),
        merge_plan::plans_dir(dir.path()).join("fixture.json"),
    ] {
        let inputs =
            DiscoveryInputs::read(dir.path(), &live.task_store_path, generation, &[]).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}").unwrap();
        assert!(
            DiscoveryInputs::read(dir.path(), &live.task_store_path, generation, &[]).unwrap()
                != inputs
        );
    }
}

#[test]
#[ignore = "60-second idle budget; run explicitly on a blocking test worker"]
fn tru150_agent_idle_sixty_second_budget() {
    let (dir, mut live) = fixture();
    let home = dir.path().join("home");
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    for i in 0..1700 {
        std::fs::write(project.join(format!("chat-{i}.jsonl")), serde_json::json!({"type":"user","cwd":dir.path(),"message":{"role":"user","content":"Budget fixture"}}).to_string()).unwrap();
    }
    let tasks_path = dir.path().join("tasks.json");
    std::fs::write(
        &tasks_path,
        serde_json::to_vec(&crate::tasks::TaskStoreDocument::default()).unwrap(),
    )
    .unwrap();
    live.home = Some(home.clone());
    prs::WatchFile::default()
        .save(&prs::WatchFile::path_in(dir.path()))
        .unwrap();
    live.register_background().unwrap();
    live.refresh_background().unwrap();
    live.poll_worker_jobs().unwrap();
    // Catch-up can write facts on its first pass; establish that final stamp.
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    live.refresh().unwrap();
    let initial_store = live
        .read_cache
        .scope(|| crate::tasks::TaskStore::load_shared(&tasks_path))
        .unwrap();
    let counts = live.read_cache.counts()[&tasks_path];
    let mut blocking = Duration::ZERO;
    let interval = crate::find::watch::INPUT_SAFETY_INTERVAL;
    let floor = crate::find::watch::INPUT_FLOOR;
    let ticks = interval.as_nanos().div_ceil(floor.as_nanos());
    for _ in 0..ticks {
        std::thread::sleep(floor);
        let owner = crate::find::shared_local_index(&home);
        let passes = owner.passes_started();
        let start = Instant::now();
        live.refresh_background().unwrap();
        live.poll_worker_jobs().unwrap();
        blocking += start.elapsed();
        if owner.passes_started() != passes {
            assert_eq!(owner.counts(), Default::default());
        }
        assert_eq!(
            live.read_cache.counts()[&tasks_path],
            counts,
            "no tasks parse on idle"
        );
        let store = live
            .read_cache
            .scope(|| crate::tasks::TaskStore::load_shared(&tasks_path))
            .unwrap();
        assert!(
            Arc::ptr_eq(&initial_store, &store),
            "no whole-document clone on idle"
        );
    }
    eprintln!("TRU150 idle 60s / 1700 transcripts: parses=0 git=0 tasks_parses=0 document_clones=0 blocking_ms={:.3} per_5s_ms={:.3}", blocking.as_secs_f64()*1000., blocking.as_secs_f64()*1000./ticks as f64);
    assert!(
        blocking < Duration::from_millis(1500),
        "idle blocking ceiling 1500 ms/interval: {blocking:?}"
    );
    live.finish().unwrap();
}

#[test]
fn tru150_discovery_expires_task_attribution_without_file_changes() {
    use crate::work::pr_discovery::{Discovery, TaskBranch, TaskPrOrigin};
    let mut discovery = Discovery {
        at: Instant::now() - Duration::from_secs(5),
        derived_at: chrono::Utc::now() - chrono::Duration::seconds(5),
        branches: vec![],
        workspaces: vec![],
    };
    assert!(!discovery_expired(&discovery, &[], chrono::Utc::now()));
    discovery.branches.push((
        TaskPrOrigin {
            chat: "fixture".into(),
            started_at: chrono::Utc::now()
                - chrono::Duration::days(14)
                - chrono::Duration::seconds(1),
            before: None,
        },
        TaskBranch {
            repo: "example/fixture".into(),
            branch: "fixture".into(),
        },
    ));
    assert!(discovery_expired(&discovery, &[], chrono::Utc::now()));
    discovery.derived_at = chrono::Utc::now();
    assert!(
        !discovery_expired(&discovery, &[], chrono::Utc::now()),
        "an already-expired branch does not force every later pass"
    );
}

#[test]
fn tru150_subagent_only_append_invalidates_discovery() {
    use std::io::Write;
    let (dir, mut live) = fixture();
    let home = dir.path().join("home");
    let project = home.join(".claude/projects/fixture");
    let subagents = project.join("root/subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    let parent = project.join("root.jsonl");
    std::fs::write(&parent, serde_json::json!({"type":"user","cwd":dir.path(),"message":{"role":"user","content":"Running coordinator"}}).to_string()).unwrap();
    let child = subagents.join("agent-fixture.jsonl");
    std::fs::write(&child, "{}\n").unwrap();
    live.home = Some(home.clone());
    live.refresh().unwrap();
    // Settle any facts created by the first discovery without changing inputs.
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    live.refresh().unwrap();
    let generation = crate::find::shared_local_index(&home)
        .refresh()
        .unwrap()
        .generation;
    let parent_stamp = crate::file_read_cache::stamp(&parent).unwrap();
    let numbers = || {
        live.snapshot()
            .found
            .values()
            .flatten()
            .map(|pr| pr.number)
            .collect::<Vec<_>>()
    };
    assert!(!numbers().contains(&82));
    let lines = [
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"create","name":"Bash","input":{"command":"gh pr create --fill"}}]}}),
        serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"create","content":"https://github.com/owner/repo/pull/82"}]}}),
    ];
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&child)
        .unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(1))
        .unwrap();
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    live.refresh().unwrap();
    assert_eq!(
        crate::file_read_cache::stamp(&parent).unwrap(),
        parent_stamp
    );
    assert_eq!(
        crate::find::shared_local_index(&home)
            .refresh()
            .unwrap()
            .generation,
        generation
    );
    assert!(
        numbers().contains(&82),
        "next pass must discover a PR added only by a subagent"
    );
}

#[test]
fn tru150_discovery_expires_across_system_sleep() {
    use crate::work::pr_discovery::{Discovery, TaskBranch, TaskPrOrigin};
    let now = chrono::Utc::now();
    let discovery = Discovery {
        // A day of wall time can pass while macOS's Instant barely advances.
        at: Instant::now() - Duration::from_millis(100),
        derived_at: now - chrono::Duration::days(1),
        branches: vec![(
            TaskPrOrigin {
                chat: "fixture".into(),
                started_at: now - chrono::Duration::days(14) - chrono::Duration::hours(1),
                before: None,
            },
            TaskBranch {
                repo: "owner/repo".into(),
                branch: "fixture".into(),
            },
        )],
        workspaces: vec![],
    };
    assert!(
        discovery_expired(&discovery, &[], now),
        "wall-clock expiry must survive system sleep"
    );
}

#[test]
fn tru150_next_pass_applies_recency_expiry_after_sleep() {
    let (dir, mut live) = fixture();
    let home = dir.path().join("home");
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    let now = chrono::Utc::now();
    let last_message = now - chrono::Duration::days(7) + chrono::Duration::hours(1);
    std::fs::write(project.join("root.jsonl"), serde_json::json!({"type":"user","cwd":dir.path(),"timestamp":last_message.to_rfc3339(),"message":{"role":"user","content":"Recent root"}}).to_string()).unwrap();
    std::fs::write(dir.path().join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Example","dir":dir.path(),"abbrev":"E","color":"blue","tabs":[],"chats":[]}]}).to_string()).unwrap();
    live.home = Some(home);
    let refresh = |at| live.read_cache.scope(|| live.refresh_cached(at)).unwrap();
    refresh(now);
    let roots = || {
        live.discovery.lock().unwrap().as_ref().unwrap().workspaces[0]
            .roots
            .iter()
            .map(|root| root.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(roots(), vec!["root"]);
    let generation = live
        .discovery_inputs
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .generation;
    let first_derived_at = live.discovery.lock().unwrap().as_ref().unwrap().derived_at;
    assert_eq!(first_derived_at, now);
    // Reusing a discovery updates only the monotonic polling deadline; its
    // wall-clock derivation must stay at the original instant.
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    refresh(now + chrono::Duration::minutes(1));
    assert_eq!(
        live.discovery.lock().unwrap().as_ref().unwrap().derived_at,
        now
    );
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    let after_sleep = now + chrono::Duration::days(1);
    refresh(after_sleep);
    assert!(
        roots().is_empty(),
        "next pass expires roots with unchanged files"
    );
    assert_eq!(
        live.discovery.lock().unwrap().as_ref().unwrap().derived_at,
        after_sleep
    );
    assert_eq!(
        live.discovery_inputs
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .generation,
        generation
    );
    // A wall-clock rollback also recomputes the projection.
    live.discovery.lock().unwrap().as_mut().unwrap().at -= Duration::from_secs(5);
    refresh(now);
    assert_eq!(roots(), vec!["root"]);
}

fn background_fixture() -> (tempfile::TempDir, LivePrs) {
    let (root, mut live) = fixture();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
    std::fs::create_dir_all(home.join(".codex/sessions")).unwrap();
    std::fs::create_dir_all(home.join(".pi/agent/sessions")).unwrap();
    std::fs::write(
        root.path().join("tasks.json"),
        serde_json::to_vec(&crate::tasks::TaskStoreDocument::default()).unwrap(),
    )
    .unwrap();
    live.home = Some(home);
    live.register_background().unwrap();
    live.refresh_background().unwrap();
    live.refresh_background().unwrap(); // One pr-watch save feedback validation.
    live.poll_worker_jobs().unwrap();
    (root, live)
}
#[test]
fn registered_agent_clean_pr_and_worker_pulls_do_no_input_reads_or_index_walks() {
    let (_root, live) = background_fixture();
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    let passes = owner.passes_started();
    let before = {
        let gates = live.input_gates.lock().unwrap();
        (gates.validation_reads, gates.worker_reads)
    };
    let reads = live.read_cache.counts();
    let copies = live.snapshot_copies.load(Ordering::SeqCst);
    for _ in 0..70 {
        live.refresh_background().unwrap();
        live.poll_worker_jobs().unwrap();
    }
    let gates = live.input_gates.lock().unwrap();
    assert_eq!((gates.validation_reads, gates.worker_reads), before);
    assert_eq!(owner.passes_started(), passes);
    assert_eq!(live.read_cache.counts(), reads);
    assert_eq!(
        live.snapshot_copies.load(Ordering::SeqCst),
        copies,
        "no bulk snapshot cloning on clean pulls"
    );
    drop(gates);
    live.finish().unwrap();
}
#[test]
fn local_task_commit_inside_native_index_floor_does_not_start_bulk_walk() {
    use crate::find::watch::Domain;
    let (root, live) = background_fixture();
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    let passes = owner.passes_started();
    let reads = live.input_gates.lock().unwrap().validation_reads;
    owner.inputs.dirty(Domain::Index, false);
    let tasks = root.path().join("tasks.json");
    crate::atomic_file::write_atomically(&tasks, &std::fs::read(&tasks).unwrap()).unwrap();
    live.refresh_background().unwrap();
    assert_eq!(live.input_gates.lock().unwrap().validation_reads, reads + 1);
    assert_eq!(owner.passes_started(), passes);
    assert!(
        owner.pending(),
        "native input must remain pending until its floor"
    );
    owner.age_for_test(crate::find::watch::INPUT_FLOOR);
    live.input_gates
        .lock()
        .unwrap()
        .discovery
        .age_for_test(crate::find::watch::INPUT_FLOOR);
    live.refresh_background().unwrap();
    assert_eq!(owner.passes_started(), passes + 1);
    live.finish().unwrap();
}

#[test]
fn controller_timeout_keeps_successful_pr_poll_free_of_visible_error() {
    let (root, live) = background_fixture();
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    owner.inputs.simulate_controller_timeout();
    let tasks = root.path().join("tasks.json");
    crate::atomic_file::write_atomically(&tasks, &std::fs::read(&tasks).unwrap()).unwrap();
    live.refresh_background().unwrap();
    assert!(live.snapshot().error.is_none());
    assert!(
        live.finish().is_err(),
        "teardown must still report the timeout"
    );
}

#[test]
fn atomic_config_and_fact_plan_writes_bypass_floor_without_unrelated_index_walk() {
    let (root, live) = background_fixture();
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    let passes = owner.passes_started();
    let before = live.input_gates.lock().unwrap().validation_reads;
    for n in 0..5 {
        let path = root.path().join("workspaces.json");
        let mut file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        file["workspaces"][0]["name"] = serde_json::json!(format!("Example {n}"));
        crate::atomic_file::write_atomically(&path, &serde_json::to_vec(&file).unwrap()).unwrap();
        live.catalog_changed();
        live.refresh_background().unwrap();
        live.poll_worker_jobs().unwrap();
        assert_eq!(owner.passes_started(), passes);
    }
    assert_eq!(
        live.input_gates.lock().unwrap().validation_reads,
        before + 5
    );
    let dir = chat_facts::facts_dir(root.path());
    chat_facts::write_facts(
        &chat_facts::facts_path(&dir, crate::chats::ChatBackend::Claude, "extra").unwrap(),
        &chat_facts::ChatFacts::default(),
    )
    .unwrap();
    live.refresh_background().unwrap();
    let mut plan = live.snapshot().plans["root"].clone();
    plan.entries.clear();
    merge_plan::write_plan(&merge_plan::plans_dir(root.path()), &plan).unwrap();
    live.refresh_background().unwrap();
    assert!(live.snapshot().plans["root"].entries.is_empty());
    assert_eq!(owner.passes_started(), passes);
    let before = live.input_gates.lock().unwrap().validation_reads;
    prs::WatchFile::default()
        .save(&prs::WatchFile::path_in(root.path()))
        .unwrap();
    live.refresh_background().unwrap();
    assert_eq!(
        live.input_gates.lock().unwrap().validation_reads,
        before,
        "watch-file writes do not dirty discovery"
    );
    live.finish().unwrap();
}
#[test]
fn failed_catalog_input_keeps_error_and_token_until_the_next_publication() {
    let (root, live) = background_fixture();
    let path = root.path().join("workspaces.json");
    let valid = std::fs::read(&path).unwrap();
    crate::atomic_file::write_atomically(&path, b"{bad").unwrap();
    live.catalog_changed();
    assert!(live.refresh_background().is_err());
    let reads = live.input_gates.lock().unwrap().validation_reads;
    for _ in 0..70 {
        assert!(live.refresh_background().is_err());
    }
    assert_eq!(live.input_gates.lock().unwrap().validation_reads, reads);
    crate::atomic_file::write_atomically(&path, &valid).unwrap();
    live.catalog_changed();
    live.refresh_background().unwrap();
    assert_eq!(live.input_gates.lock().unwrap().validation_reads, reads + 1);
    live.finish().unwrap();
    assert!(live.refresh_background().is_err());
    assert!(live.poll_worker_jobs().is_err());
    assert!(live.register_background().is_err());
}

#[test]
fn worker_safety_and_equal_native_metadata_do_not_load_or_iterate_store_but_completion_does() {
    use crate::find::watch::{Domain, INPUT_FLOOR, INPUT_SAFETY_INTERVAL};
    let (_root, live) = background_fixture();
    let before = live.input_gates.lock().unwrap().worker_reads;
    live.input_gates
        .lock()
        .unwrap()
        .workers
        .age_for_test(INPUT_SAFETY_INTERVAL);
    live.poll_worker_jobs().unwrap();
    assert_eq!(live.input_gates.lock().unwrap().worker_reads, before);
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    owner.inputs.dirty(Domain::Workers, false);
    live.input_gates
        .lock()
        .unwrap()
        .workers
        .age_for_test(INPUT_FLOOR);
    live.poll_worker_jobs().unwrap();
    assert_eq!(live.input_gates.lock().unwrap().worker_reads, before);
    live.worker_requested.store(true, Ordering::SeqCst);
    live.poll_worker_jobs().unwrap();
    assert_eq!(live.input_gates.lock().unwrap().worker_reads, before + 1);
    live.finish().unwrap();
}

#[test]
fn publication_failure_retries_after_floor_or_new_local_ingress_without_acknowledging_inputs() {
    let (root, mut live) = background_fixture();
    let fail = Arc::new(AtomicBool::new(true));
    let flag = fail.clone();
    live.client = Arc::new(move || {
        if flag.load(Ordering::SeqCst) {
            Err("injected publication client failure".into())
        } else {
            Ok(Box::new(FakeGh))
        }
    });
    live.request_refresh();
    assert!(live.refresh_background().is_err());
    let reads = live.input_gates.lock().unwrap().validation_reads;
    assert!(live.refresh_background().is_err());
    assert_eq!(live.input_gates.lock().unwrap().validation_reads, reads);
    fail.store(false, Ordering::SeqCst);
    let path = root.path().join("workspaces.json");
    crate::atomic_file::write_atomically(&path, &std::fs::read(&path).unwrap()).unwrap();
    live.catalog_changed();
    live.refresh_background().unwrap();
    assert_eq!(live.input_gates.lock().unwrap().validation_reads, reads + 1);
    live.finish().unwrap();
}

#[test]
fn source_safety_is_not_postponed_by_recent_config_validation() {
    use crate::find::watch::INPUT_SAFETY_INTERVAL;
    let (_root, live) = background_fixture();
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    let project = live.home.as_ref().unwrap().join(".claude/projects/missed");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("missed.jsonl"), serde_json::json!({"type":"user","cwd":project,"message":{"role":"user","content":"Missed event"}}).to_string()).unwrap();
    // Discovery and worker clocks were just validated; only source safety is due.
    owner.age_for_test(INPUT_SAFETY_INTERVAL);
    let passes = owner.passes_started();
    let inputs = live.input_gates.lock().unwrap().validation_reads;
    live.refresh_background().unwrap();
    assert_eq!(owner.passes_started(), passes + 1);
    assert_eq!(
        live.input_gates.lock().unwrap().validation_reads,
        inputs + 1
    );
    assert!(live
        .snapshot()
        .index
        .iter()
        .any(|entry| entry.id == "missed"));
    live.finish().unwrap();
}

#[test]
fn stage6_parked_and_cli_catch_up_runs_in_agent_discovery() {
    use crate::chats::ChatBackend;
    let (root, mut live) = fixture();
    let home = root.path().join("home");
    let project = home.join(".claude/projects/closed");
    std::fs::create_dir_all(&project).unwrap();
    let lines = [
        serde_json::json!({"type":"user","cwd":root.path(),"message":{"role":"user","content":"Closed workspace"}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"create","name":"Bash","input":{"command":"gh pr create --fill"}}]}}),
        serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"create","content":"https://github.com/owner/repo/pull/82"}]}}),
    ];
    let transcript = lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    for id in ["closed", "cli", "unowned"] {
        std::fs::write(project.join(format!("{id}.jsonl")), &transcript).unwrap();
    }
    crate::atomic_file::write_atomically(
        &root.path().join("workspaces.json"),
        serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Closed","dir":root.path(),
            "active":false,"abbrev":"C","color":"blue","tabs":[],"chats":["closed"]},
            {"name":"Open","dir":root.path(),"active":true,"abbrev":"O","color":"blue",
            "tabs":[],"chats":["cli"]}]})
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    live.home = Some(home);
    live.register_background().unwrap();
    live.refresh_background().unwrap();
    let dir = chat_facts::facts_dir(root.path());
    for id in ["closed", "cli"] {
        let path = chat_facts::facts_path(&dir, ChatBackend::Claude, id).unwrap();
        let facts = chat_facts::load_facts(&path).unwrap().unwrap();
        assert_eq!(facts.prs[0].number, 82);
        assert_eq!(
            std::fs::metadata(path).unwrap().modified().unwrap(),
            std::time::UNIX_EPOCH
        );
    }
    assert!(
        !chat_facts::facts_path(&dir, ChatBackend::Claude, "unowned")
            .unwrap()
            .exists()
    );
    live.finish().unwrap();
}

#[test]
fn tru274_rereview_f1_worker_pr_keeps_coordinator_transcript_stale() {
    use crate::tasks::*;
    let (dir, live) = fixture();
    let home = dir.path().join("home");
    let transcript = home.join(".claude/projects/example/worker-chat.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, concat!(
        "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"id\":\"create\",\"input\":{\"command\":\"gh pr create\"}}]}}\n",
        "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"create\",\"content\":\"https://github.com/example/docs/pull/20\"}]}}\n"
    )).unwrap();
    let facts = chat_facts::facts_path(
        &chat_facts::facts_dir(dir.path()),
        crate::chats::ChatBackend::Claude,
        "parent-chat",
    )
    .unwrap();
    let coordinator = transcript.with_file_name("parent-chat.jsonl");
    let checkout = dir.path().join("example-checkout");
    let plan = checkout.join("notes/plan.md");
    std::fs::create_dir_all(&checkout).unwrap();
    assert!(crate::git_status::git_command()
        .args(["init", "--quiet"])
        .current_dir(&checkout)
        .status()
        .unwrap()
        .success());
    let lines = [
        serde_json::json!({"type":"user","message":{"content":"Implement TEST-42"}}),
        serde_json::json!({"type":"assistant","timestamp":"2026-11-29T09:00:00Z",
            "message":{"content":[{"type":"tool_use","id":"write-plan","name":"Write",
                "input":{"file_path":plan}}]}}),
    ];
    std::fs::write(
        &coordinator,
        lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    // Ensure the fixture transcript predates the PR-only facts write.
    std::fs::File::options()
        .write(true)
        .open(&coordinator)
        .unwrap()
        .set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
        )
        .unwrap();
    let at = "2026-11-29T10:00:00Z";
    let mut worker = Delegation::new_requested(
        NewDelegation {
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: "example-tab".into(),
                chat_session_id: Some("parent-chat".into()),
                workspace: "Example".into(),
                cwd: dir.path().into(),
            },
            child: DelegationChild::TaskSession {
                task_id: "example-task".into(),
                task_session_id: None,
                conversation: Some(HarnessConversationRef {
                    backend: HarnessConversationBackend::Claude,
                    session_id: "worker-chat".into(),
                }),
                preset_name: None,
                model: None,
                role: None,
            },
            brief: "Example worker".into(),
            target: None,
            previous: None,
            options: Default::default(),
        },
        at,
    );
    worker.status = DelegationStatus::Completed;
    worker.result = Some(DelegationResult {
        handoff: Some(TaskHandoff {
            summary: "Example result".into(),
            decisions: vec![],
            next_steps: vec![],
            blockers: vec![],
            updated_by_session_id: None,
            updated_at: at.into(),
        }),
        ..Default::default()
    });
    let document = TaskStoreDocument {
        delegations: vec![worker.clone()],
        ..Default::default()
    };
    let tasks = dir.path().join("tasks.json");
    std::fs::write(&tasks, serde_json::to_vec(&document).unwrap()).unwrap();
    let store = TaskStore::load(tasks).unwrap();
    live.scan_workers(&store, &[], &home, at.parse().unwrap());
    let recorded = chat_facts::load_facts(&facts).unwrap().unwrap();
    assert_eq!(recorded.prs[0].key().id(), "example/docs#20");
    assert!(dir
        .path()
        .join("worker-pr-scans")
        .join(&worker.delegation_id)
        .is_file());
    std::fs::write(transcript, b"invalid transcript").unwrap();
    live.scan_workers(&store, &[], &home, at.parse().unwrap());
    assert_eq!(chat_facts::load_facts(&facts).unwrap().unwrap(), recorded);
    chat_facts::runtime::flush_live(
        facts.parent().unwrap(),
        crate::chats::ChatBackend::Claude,
        "parent-chat",
        chat_facts::runtime::RawFacts::default(),
        vec![],
        Some(&coordinator),
        chat_facts::runtime::FactPaths {
            home: Some(&home),
            repos: &[],
        },
    )
    .unwrap();
    let caught = chat_facts::load_facts(&facts).unwrap().unwrap();
    assert_eq!(caught.issue_keys, ["TEST-42"]);
    assert_eq!(caught.documents, [plan]);
    assert_eq!(caught.checkouts.len(), 1);
    assert_eq!(caught.checkouts[0].dir, checkout.canonicalize().unwrap());
    assert_eq!(caught.checkouts[0].edits, 1);
    assert!(caught.backfilled && caught.documents_backfilled);
    assert_eq!(caught.prs, recorded.prs);
    assert_eq!(caught.live_created_prs, recorded.live_created_prs);
    live.finish().unwrap();
}

#[test]
fn corrupt_facts_and_empty_plan_do_not_block_healthy_pr_discovery() {
    let (root, live) = background_fixture();
    let home = live.home.as_ref().unwrap();
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    let facts = chat_facts::facts_dir(root.path());
    for id in ["partial", "corrupt", "root"] {
        let mut lines = vec![
            serde_json::json!({"type":"user","cwd":root.path(),"message":{"role":"user","content":"Fixture"}}).to_string(),
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"create","name":"Bash","input":{"command":"gh pr create --fill"}}]}}).to_string(),
            serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"create","content":"https://github.com/owner/repo/pull/82"}]}}).to_string(),
        ];
        if id == "partial" {
            lines.push("\n{truncated".into());
        }
        std::fs::write(project.join(format!("{id}.jsonl")), lines.join("\n")).unwrap();
    }
    std::fs::create_dir_all(&facts).unwrap();
    crate::atomic_file::write_atomically(
        &chat_facts::facts_path(&facts, crate::chats::ChatBackend::Claude, "corrupt").unwrap(),
        b"{broken",
    )
    .unwrap();
    crate::atomic_file::write_atomically(&root.path().join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Example","dir":root.path(),"abbrev":"E","color":"blue","tabs":[],"chats":["root","partial","corrupt"]}]}).to_string().as_bytes()).unwrap();
    crate::atomic_file::write_atomically(
        &merge_plan::plans_dir(root.path()).join("empty.json"),
        br#"{"root_chat_id":"","entries":[]}"#,
    )
    .unwrap();
    live.request_refresh();
    live.refresh_background().unwrap();
    assert!(live
        .snapshot()
        .found
        .values()
        .flatten()
        .any(|pr| pr.number == 82));
    let inputs = live.discovery_inputs.lock().unwrap();
    let inputs = inputs.as_ref().unwrap();
    assert_eq!(
        inputs.files[&chat_facts::facts_path(&facts, crate::chats::ChatBackend::Claude, "corrupt")
            .unwrap()],
        None
    );
    assert_eq!(
        inputs.files[&merge_plan::plans_dir(root.path()).join("empty.json")],
        None
    );
    live.finish().unwrap();
}

#[cfg(unix)]
#[test]
fn watch_save_failure_retains_discovery_without_completing_input_gate() {
    use std::os::unix::fs::PermissionsExt;
    let (root, live) = background_fixture();
    live.request_refresh();
    let original = std::fs::metadata(root.path()).unwrap().permissions();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let result = live.refresh_background();
    std::fs::set_permissions(root.path(), original).unwrap();
    assert!(result.is_err(), "fixture must fail watch persistence");
    let derived_at = live.discovery.lock().unwrap().as_ref().unwrap().derived_at;
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    assert!(live
        .input_gates
        .lock()
        .unwrap()
        .discovery
        .pending(owner.inputs.token(crate::find::watch::Domain::Discovery)));
    live.input_gates
        .lock()
        .unwrap()
        .discovery
        .age_for_test(crate::find::watch::INPUT_FLOOR);
    live.input_gates
        .lock()
        .unwrap()
        .watch
        .age_for_test(crate::find::watch::INPUT_FLOOR);
    live.refresh_background().unwrap();
    assert_eq!(
        live.discovery.lock().unwrap().as_ref().unwrap().derived_at,
        derived_at,
        "publication retry must reuse local discovery"
    );
    live.finish().unwrap();
}

#[test]
fn watcher_timeout_does_not_skip_pr_finish_barriers() {
    let (_root, live) = background_fixture();
    let owner = crate::find::shared_local_index(live.home.as_deref().unwrap());
    owner.inputs.simulate_controller_timeout();
    let held = live.refresh_serial.lock().unwrap();
    let finishing = live.clone();
    let (send, receive) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        send.send(finishing.finish()).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !live.stopped.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(
        receive.recv_timeout(Duration::from_millis(50)).is_err(),
        "must wait for refresh barrier before reporting watcher error"
    );
    drop(held);
    assert!(receive
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap_err()
        .contains("teardown incomplete"));
    thread.join().unwrap();
}

#[test]
fn discovery_and_worker_admission_stamp_the_agent_task_store() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let desktop = root.path().join("desktop");
    let agent = root.path().join("agent");
    for directory in [&home, &desktop, &agent] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let path = agent.join("tasks.json");
    std::fs::write(&path, b"{}").unwrap();
    let live = LivePrs::new(
        desktop.clone(),
        path.clone(),
        Arc::new(crate::preview::service::ServiceContext::production(&desktop, "stamps").unwrap()),
        Some(home),
        Arc::new(|| Ok(Box::new(FakeGh))),
    );
    live.register_background().unwrap();
    let (_, before) = live.admit_workers().unwrap();
    let before = before.unwrap();
    assert_eq!(before.input, crate::file_read_cache::stamp(&path).unwrap());
    let discovery = DiscoveryInputs::read(&desktop, &path, 0, &[]).unwrap();
    assert!(discovery.files.contains_key(&path));
    assert!(!discovery.files.contains_key(&desktop.join("tasks.json")));
    live.finish().unwrap();
}

fn read_fixture_catalog(
    path: &std::path::Path,
) -> Result<Arc<crate::workspace_config::WorkspacesFile>, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let mut file: crate::workspace_config::WorkspacesFile =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    file.normalize_repos();
    Ok(Arc::new(file))
}

mod stage6_incremental {
    use super::*;
    use crate::tasks::*;
    use std::path::PathBuf;

    include!("../../../../src/tasks/test_support.rs");

    fn committed_fixture() -> (tempfile::TempDir, LivePrs, TaskStore) {
        let (root, mut live) = fixture();
        let home = root.path().join("home");
        for directory in [".claude/projects", ".codex/sessions", ".pi/agent/sessions"] {
            std::fs::create_dir_all(home.join(directory)).unwrap();
        }
        live.home = Some(home);
        let mut store = TaskStore::load(&live.task_store_path).unwrap();
        live.use_committed_tasks(&mut store);
        live.register_background().unwrap();
        live.refresh_background().unwrap();
        live.refresh_background().unwrap();
        live.poll_worker_jobs().unwrap();
        (root, live, store)
    }

    #[test]
    fn stage6_pr_owner_reads_no_task_file() {
        let (_root, live, mut store) = committed_fixture();
        let path = store.path().to_path_buf();
        let mut task = sample_task("incremental");
        store.insert(task.clone()).unwrap();
        for commit in 0..100 {
            task.title = format!("Task progress {commit}");
            store.replace(task.clone()).unwrap();
            live.poll_worker_jobs().unwrap();
        }
        let (_, current) = live.committed_tasks().unwrap();
        assert_eq!(current.revision(), store.revision());
        assert_eq!(
            current.get("incremental").unwrap().title,
            "Task progress 99"
        );

        // Force discovery and admission with an owner-size disk image, then
        // with unreadable bytes to catch fallback even through a read cache.
        let mut disk = TaskStoreDocument {
            tasks: (0..824)
                .map(|n| sample_task(&format!("fixture-{n}")))
                .collect(),
            ..Default::default()
        };
        disk.extra
            .insert("fixture_padding".into(), "x".repeat(23_400_000).into());
        serde_json::to_writer(std::fs::File::create(&path).unwrap(), &disk).unwrap();
        let verify = || {
            live.catalog_changed();
            live.poll_worker_jobs().unwrap();
            live.refresh_background().unwrap();
            assert!(!live.read_cache.counts().contains_key(&path));
            assert_eq!(live.input_gates.lock().unwrap().worker_reads, 0);
        };
        verify();
        std::fs::write(&path, "invalid task file").unwrap();
        verify();
        live.finish().unwrap();
    }

    #[test]
    fn stage6_idle_pr_owner_no_listing() {
        use crate::find::watch::INPUT_SAFETY_INTERVAL;
        let (_root, live, _store) = committed_fixture();
        let index = crate::find::shared_local_index(live.home.as_deref().unwrap());
        let initial = live.input_gates.lock().unwrap().directory_listings;
        for _ in 0..10 {
            index.age_for_test(INPUT_SAFETY_INTERVAL);
            live.refresh_background().unwrap();
            live.poll_worker_jobs().unwrap();
        }
        assert_eq!(live.input_gates.lock().unwrap().directory_listings, initial);
        live.finish().unwrap();
    }

    #[test]
    fn stage6_one_watch_write_per_round() {
        let (root, live) = fixture();
        let plan: MergePlan = serde_json::from_value(serde_json::json!({
            "root_chat_id": "root",
            "entries": (1..=20).map(|number| serde_json::json!({
                "repo": "owner/repo", "number": number, "step": number,
            })).collect::<Vec<_>>(),
        }))
        .unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(root.path()), &plan).unwrap();
        live.refresh().unwrap();
        assert_eq!(live.poll_saves.load(Ordering::Relaxed), 1);
        let watch = prs::WatchFile::load(&prs::WatchFile::path_in(root.path()));
        assert_eq!(watch.prs.len(), 20);
        assert!(watch.prs.values().all(|pr| pr.snapshot.core.is_some()));
    }
}

#[cfg(unix)]
#[test]
fn stage6_pr_backlog_matches_v6_process_budget() {
    use crate::work::pr_live::{poll_reads, Gh};
    use std::{os::unix::fs::PermissionsExt as _, process::Command};

    const LOG: &str = "GITTERM_STAGE6_GH_LOG";
    if let Some(log) = std::env::var_os(LOG) {
        assert_eq!(prs::OPEN_INTERVAL, Duration::from_secs(120));
        assert_eq!(prs::PARKED_INTERVAL, Duration::from_secs(600));
        assert_eq!(prs::PENDING_INTERVAL, Duration::from_secs(30));
        assert_eq!(prs::POLL_DEADLINE, Duration::from_secs(90));
        let accounts = (1..=3)
            .map(|n| (format!("example-{n}"), format!("fixture-{n}")))
            .collect();
        let wanted: Vec<_> = (1..=150)
            .map(|n| {
                (
                    PrKey::new(&format!("example-{}/repo", 1 + n % 3), n),
                    prs::OPEN_INTERVAL,
                )
            })
            .collect();
        let mut watch = prs::WatchFile::default();
        let mut gh = Gh::new().unwrap();
        for round in 1..=7 {
            let before = std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .count();
            let start = Instant::now();
            let (logins, changed) =
                poll_reads(&mut watch, wanted.clone(), &accounts, &mut gh).unwrap();
            assert!(changed);
            assert_eq!(logins.len(), 3);
            let log = std::fs::read_to_string(&log).unwrap();
            let calls: Vec<_> = log.lines().skip(before).collect();
            let reads = calls.iter().filter(|line| line.starts_with("api ")).count();
            assert_eq!(reads, 25 * 8);
            assert_eq!(calls.len(), reads + 3 + usize::from(round == 1));
            let checked = watch
                .prs
                .values()
                .filter(|pr| {
                    assert!(pr.error.is_none(), "{:?}", pr.error);
                    pr.checked_at.is_some()
                })
                .count();
            assert_eq!(checked, 150.min(25 * round));
            if round == 6 {
                // Make the drained backlog due again without sleeping through
                // the open-workspace interval. The next round exercises 304s.
                for pr in watch.prs.values_mut() {
                    pr.checked_at = Some("2000-01-01T00:00:00Z".into());
                }
            }
            if round == 7 {
                assert_eq!(
                    calls
                        .iter()
                        .filter(|line| line.contains("If-None-Match: fixture"))
                        .count(),
                    reads
                );
            }
            let deferred = if round == 7 { 125 } else { 150 - checked };
            eprintln!(
                "Stage 6 backlog round {round}: {} gh processes, {deferred} deferred, {:.3}s",
                calls.len(),
                start.elapsed().as_secs_f64()
            );
        }
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let gh = root.path().join("gh");
    std::fs::write(&gh, include_str!("../../../../tests/fixtures/stage6-gh.sh")).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(
                module_path!(),
                "::stage6_pr_backlog_matches_v6_process_budget"
            )
            .split_once("::")
            .unwrap()
            .1,
            "--nocapture",
        ])
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", root.path())
        .env(LOG, root.path().join("gh.log"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.contains("Stage 6 backlog round 7"),
        "{stdout}\n{stderr}"
    );
    eprintln!("{stderr}");
}

#[cfg(unix)]
#[test]
fn stopping_never_waits_for_github_reads() {
    use crate::work::pr_live::Gh;
    use std::{os::unix::fs::PermissionsExt as _, process::Command};

    const LOG: &str = "GITTERM_SLOW_GH_LOG";
    if let Some(log) = std::env::var_os(LOG) {
        let (root, mut live) = fixture();
        live.client = Arc::new(|| Ok(Box::new(Gh::new()?)));
        let plan: MergePlan = serde_json::from_value(serde_json::json!({
            "root_chat_id": "root",
            "entries": [{"repo": "owner/repo", "number": 1, "step": 1}],
        }))
        .unwrap();
        merge_plan::write_plan(&merge_plan::plans_dir(root.path()), &plan).unwrap();
        let refreshing = live.clone();
        let refresh = std::thread::spawn(move || refreshing.refresh());
        let started = Instant::now();
        while !std::path::Path::new(&log).exists() {
            assert!(started.elapsed() < Duration::from_secs(10), "no read began");
            std::thread::sleep(Duration::from_millis(10));
        }
        let stopping = Instant::now();
        live.finish().unwrap();
        assert!(stopping.elapsed() < Duration::from_secs(5));
        refresh.join().unwrap().unwrap();
        let watch = prs::WatchFile::load(&prs::WatchFile::path_in(root.path()));
        assert!(watch.prs.values().all(|pr| pr.error.is_none()));
        eprintln!("stopped early");
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let gh = root.path().join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n: > \"${LOG}\"\nexec /bin/sleep 15\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(module_path!(), "::stopping_never_waits_for_github_reads")
                .split_once("::")
                .unwrap()
                .1,
            "--nocapture",
        ])
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", root.path())
        .env(LOG, root.path().join("gh.log"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.contains("stopped early"),
        "{}\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
}

// Inject epochs directly so a missed event and a burst are deterministic
// across the native watcher implementations, without another watcher.
fn find_scheduler_fixture() -> (
    tempfile::TempDir,
    LivePrs,
    Arc<crate::find::SharedLocalIndex>,
) {
    let (root, mut live) = fixture();
    let home = root.path().join("home");
    for leaf in [
        ".claude/projects/fixture",
        ".codex/sessions",
        ".pi/agent/sessions",
    ] {
        std::fs::create_dir_all(home.join(leaf)).unwrap();
    }
    live.home = Some(home.clone());
    let owner = crate::find::shared_local_index(&home);
    owner.retain_background().unwrap();
    *live.background_owner.lock().unwrap() = Some(owner.clone());
    live.refresh_background().unwrap();
    live.refresh_background().unwrap();
    (root, live, owner)
}

fn find_write_transcript(live: &LivePrs, id: &str, title: &str) {
    std::fs::write(
        live.home
            .as_ref()
            .unwrap()
            .join(".claude/projects/fixture")
            .join(format!("{id}.jsonl")),
        serde_json::json!({
            "type": "user", "cwd": live.root,
            "message": {"role": "user", "content": title},
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn find_missed_watch_event_recovered_by_safety_walk() {
    use crate::find::watch::INPUT_SAFETY_INTERVAL;
    let (_root, live, owner) = find_scheduler_fixture();
    let source = live.find_publication();
    let mut changes = source.subscribe();
    let before = changes.borrow_and_update().seq;
    let walks = owner.passes_started();
    find_write_transcript(&live, "missed", "Missed transcript event");
    live.refresh_background().unwrap();
    assert_eq!(owner.passes_started(), walks);
    assert!(!changes.has_changed().unwrap());
    owner.age_for_test(INPUT_SAFETY_INTERVAL);
    live.refresh_background().unwrap();
    assert_eq!(owner.passes_started(), walks + 1);
    assert!(changes.has_changed().unwrap());
    let after = changes.borrow_and_update();
    assert_eq!(after.seq, before + 1);
    assert_eq!(after.changes.len(), 1);
    assert_eq!(after.changes[0].id, "claude:missed");
    live.finish().unwrap();
    assert!(owner.refresh().is_err());
}

#[test]
fn find_burst_coalesced() {
    use crate::find::watch::{Domain, INPUT_FLOOR};
    let (_root, live, owner) = find_scheduler_fixture();
    let source = live.find_publication();
    let mut changes = source.subscribe();
    let before = changes.borrow_and_update().seq;
    let walks = owner.passes_started();
    for n in 0..100 {
        find_write_transcript(&live, "burst", &format!("burst event {n}"));
        owner.inputs.dirty(Domain::Index, false);
        owner.inputs.dirty(Domain::Discovery, false);
        live.refresh_background().unwrap();
        assert_eq!(owner.passes_started(), walks);
        assert!(!changes.has_changed().unwrap());
    }
    owner.age_for_test(INPUT_FLOOR);
    live.input_gates
        .lock()
        .unwrap()
        .discovery
        .age_for_test(INPUT_FLOOR);
    live.refresh_background().unwrap();
    assert_eq!(owner.passes_started(), walks + 1);
    assert!(changes.has_changed().unwrap());
    let after = changes.borrow_and_update().clone();
    assert_eq!(after.seq, before + 1);
    assert_eq!(after.changes.len(), 1);
    assert_eq!(after.changes[0].id, "claude:burst");
    live.refresh_background().unwrap();
    assert!(!changes.has_changed().unwrap());
    live.finish().unwrap();
}
