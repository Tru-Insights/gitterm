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
    let services = Arc::new(
        crate::preview::service::ServiceContext::production(root, "pr-watch-test").unwrap(),
    );
    let live = LivePrs::new(services, None, Arc::new(|| Ok(Box::new(FakeGh))));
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
