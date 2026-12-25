use super::*;
use crate::agentd::{
    claude_chats::ClaudeChatRegistry,
    server::list_chats_under,
    stage4::{floor::SessionStores, writer::QUEUE_DEPTH},
    state_handoff::source_identity,
};
use gitterm_core::turn_snapshots::{turns, Recorder, SnapshotRoots};
use std::{fs, sync::mpsc as thread_channel};
use tokio::{sync::oneshot, time::timeout};

const DEADLINE: Duration = Duration::from_secs(15);

struct Fixture {
    _tmp: tempfile::TempDir,
    source: DesktopSource,
    stage4: Arc<Stage4Host>,
    local: Arc<LocalHost>,
    owner: Arc<AgentTaskHost>,
}

impl Fixture {
    fn new(home: Option<PathBuf>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let desktop = root.join("desktop");
        let agent = root.join("agent");
        fs::create_dir(&desktop).unwrap();
        fs::create_dir(&agent).unwrap();
        let source = DesktopSource {
            identity: source_identity(&desktop).unwrap(),
            root: desktop,
        };
        let chats = ClaudeChatRegistry::new(Default::default());
        let local = LocalHost::new(&chats, &agent, "transfer test".into()).unwrap();
        local.install_catalog_fixture(&source.root, &agent);
        let stage4 = Stage4Host::open(
            &agent,
            Arc::new(crate::agentd::stage4::floor::Stage4Floor::load(&agent)),
        )
        .unwrap();
        let owner = AgentTaskHost::start_with_roots(
            &source.root,
            &agent,
            (&source.root, &source.root),
            Arc::new(SessionManager::default()),
            &local,
            None,
            home,
        )
        .unwrap();
        Self {
            _tmp: tmp,
            source,
            stage4,
            local,
            owner,
        }
    }

    async fn move_work(&self) -> Result<HandoffReceipt, HandoffError> {
        self.owner
            .activate_work(self.stage4.clone(), self.source.clone())
            .await
    }

    fn hold_pr_stop(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, stopping) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        // Hold the join after stop_prs has removed and cancelled the real runtime.
        let mut slot = self.owner.pr_runtime.lock().unwrap();
        let PrRuntime { cancel, job, find } = slot.take().unwrap();
        let stop = cancel.clone();
        let job = tokio::spawn(async move {
            stop.cancelled().await;
            let _ = arrived.send(());
            let _ = wait.await;
            job.await.unwrap()
        });
        *slot = Some(PrRuntime { cancel, job, find });
        (stopping, release)
    }

    async fn assert_pr_and_chat_list(&self, root: &Path, home: &Path) {
        let live = self.owner.prs();
        assert_eq!(live.root, root);
        // The test client deliberately refuses network access. This error
        // means the background loop registered, refreshed and reached polling.
        timeout(DEADLINE, async {
            loop {
                let error = live.read(|snapshot| snapshot.error.clone());
                match error.as_deref() {
                    Some("PR client not supplied by test") => break,
                    Some(other) => panic!("PR watcher at {}: {other}", root.display()),
                    None => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("PR watcher did not poll");
        let chats = list_chats_under(home.to_path_buf())
            .await
            .unwrap()
            .into_inner();
        assert!(chats.chats.iter().any(|entry| entry.id == "transfer-chat"));
    }
}

#[tokio::test]
async fn stage6_pr_watch_and_chat_list_survive_move_and_writer_refusal() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join(".claude/projects/fixture");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("transfer-chat.jsonl"),
        serde_json::json!({
            "type": "user",
            "cwd": home.path(),
            "message": {"role": "user", "content": "stage 6 fixture"}
        })
        .to_string(),
    )
    .unwrap();
    let f = Fixture::new(Some(home.path().to_path_buf()));
    f.assert_pr_and_chat_list(&f.source.root, home.path()).await;
    let original = f.owner.prs();

    let (stopping, release_stop) = f.hold_pr_stop();
    let mut caller = Box::pin(f.move_work());
    tokio::select! {
        result = &mut caller => panic!("Work move finished before stopping PRs: {result:?}"),
        event = timeout(DEADLINE, stopping) => event.unwrap().unwrap(),
    }

    // Fill the real writer queue after pre-copy. Activation and an attempted
    // receipt lookup through that same queue would both be refused.
    let writer = f.stage4.jobs().clone();
    let (started, running) = oneshot::channel();
    let (unblock, blocked) = thread_channel::channel();
    let blocker = tokio::spawn(async move {
        writer
            .run(move || {
                started.send(()).unwrap();
                let _ = blocked.recv();
            })
            .await
            .unwrap();
    });
    timeout(DEADLINE, running).await.unwrap().unwrap();
    for _ in 0..QUEUE_DEPTH {
        assert!(futures_util::poll!(std::pin::pin!(f.stage4.jobs().run(|| ()))).is_pending());
    }

    release_stop.send(()).unwrap();
    let result = timeout(DEADLINE, caller).await;
    unblock.send(()).unwrap();
    blocker.await.unwrap();
    assert!(result
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("queue is full"));
    assert!(!Arc::ptr_eq(&original, &f.owner.prs()));
    assert!(f.owner.pr_runtime.lock().unwrap().is_some());
    f.assert_pr_and_chat_list(&f.source.root, home.path()).await;

    f.move_work().await.unwrap();
    f.assert_pr_and_chat_list(f.stage4.root(), home.path())
        .await;
    f.owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn stage6_work_survives_caller_drop_during_pr_stop() {
    let f = Fixture::new(None);
    let (stopping, release) = f.hold_pr_stop();
    let mut caller = Box::pin(f.move_work());
    tokio::select! {
        result = &mut caller => panic!("Work move finished before stopping PRs: {result:?}"),
        event = timeout(DEADLINE, stopping) => event.unwrap().unwrap(),
    }
    drop(caller);

    // A retry waits behind the detached move. Verify the independently
    // finishing operation before relying on the retry's result.
    assert!(f.owner.transfer.try_lock().is_err());
    release.send(()).unwrap();
    let guard = timeout(DEADLINE, f.owner.transfer.lock()).await.unwrap();
    assert_eq!(f.owner.chat_facts_dir(), f.stage4.root().join("chat-meta"));
    assert!(f.owner.pr_runtime.lock().unwrap().is_some());
    let installed = work::active(f.stage4.root(), "rfl", &f.source)
        .unwrap()
        .unwrap();
    drop(guard);
    assert_eq!(f.move_work().await.unwrap().id, installed.id);
    f.owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn stage6_browser_survives_caller_drop_during_activation() {
    let f = Fixture::new(None);
    let mut caller = Box::pin(f.owner.activate_browser(f.stage4.clone(), f.source.clone()));
    let floor_raised = f
        .stage4
        .floor()
        .session_end(Arc::new(SessionStores::default()));
    // The writer raises the floor before delivering its activation result.
    // Prefer the floor signal if both the reply and the signal are ready.
    tokio::select! {
        biased;
        raised = timeout(DEADLINE, floor_raised) => raised.unwrap(),
        result = &mut caller => panic!("Browser move replied before raising the floor: {result:?}"),
    }
    drop(caller);
    let guard = timeout(DEADLINE, f.owner.transfer.lock()).await.unwrap();
    assert_eq!(f.owner.recordings_dir(), f.stage4.root().join("recordings"));
    let browser = f.owner.browser_connection().unwrap();
    assert_eq!(
        browser.browser().profile_dir().await,
        f.stage4.root().join("browser-profile")
    );
    let installed = work::active(f.stage4.root(), "b", &f.source)
        .unwrap()
        .unwrap();
    drop(guard);
    let retry = f
        .owner
        .activate_browser(f.stage4.clone(), f.source.clone())
        .await
        .unwrap();
    assert_eq!(retry.id, installed.id);
    f.owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn stage6_live_snapshot_recorder_reads_checkout_facts_after_move() {
    use gitterm_core::{
        chat_facts::{facts_path, ChatFacts, CheckoutTouch},
        chats::ChatBackend,
    };

    let f = Fixture::new(None);
    let root = f.source.root.parent().unwrap();
    let checkout = |name| {
        let dir = root.join(name);
        let repo = git2::Repository::init(&dir).unwrap();
        fs::write(dir.join("file.txt"), name).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("file.txt")).unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let author = git2::Signature::now("Fixture", "fixture@example.test").unwrap();
        repo.commit(Some("HEAD"), &author, &author, "fixture", &tree, &[])
            .unwrap();
        dir
    };
    let first = checkout("first");
    let second = checkout("second");
    let roots = SnapshotRoots::new(root.join("snapshots"), root.to_path_buf()).unwrap();
    let chat = "live-chat";
    let mut recorder = Recorder::new(roots.clone(), first.clone(), Some(chat.into()), None, None)
        .with_facts_directory(Some(f.local.snapshot_facts_dir(&f.source.root)))
        .with_checkout_grants(Some([first.clone(), second.clone()].into()));
    recorder.begin().await;
    recorder.end().await;
    assert_eq!(turns(&roots, &first, chat).await.unwrap().len(), 1);
    assert!(turns(&roots, &second, chat).await.unwrap().is_empty());

    f.move_work().await.unwrap();
    let facts = ChatFacts {
        checkouts: vec![CheckoutTouch {
            dir: second.clone(),
            repo: second.clone(),
            branch: None,
            edits: 1,
            last: String::new(),
            extra: Default::default(),
        }],
        ..Default::default()
    };
    let dir = f.owner.chat_facts_dir();
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        facts_path(&dir, ChatBackend::Claude, chat).unwrap(),
        serde_json::to_vec(&facts).unwrap(),
    )
    .unwrap();

    // A recorder that retained the desktop path sees only its first checkout.
    recorder.begin().await;
    recorder.end().await;
    let added = turns(&roots, &second, chat).await.unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].number, 2);
    f.owner.shutdown().await.unwrap();
}
