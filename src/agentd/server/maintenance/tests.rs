use super::*;
use std::path::Path;

fn git(root: &Path, args: &[&str], date: Option<&str>) -> String {
    let mut process = crate::agentd::git::git_command();
    process.current_dir(root).args([
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
    ]);
    if let Some(date) = date {
        process
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = process.args(args).output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn wait_for_removed(store: &Path, reference: &str) {
    time::timeout(Duration::from_secs(15), async {
        loop {
            if git(
                store,
                &["for-each-ref", "--format=%(refname)", reference],
                None,
            )
            .is_empty()
            {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{reference} was not removed"));
    // Its cleanup still prunes objects under the store's lock. Adding objects
    // or moving the clock before that ends would race it.
    let lock = std::fs::File::open(store.join("gitterm.lock")).unwrap();
    tokio::task::spawn_blocking(move || lock.lock())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn turn_snapshots_maintained_without_clients() {
    for age in [None, Some(STARTUP_MAX_AGE_SECS + 60), Some(60)] {
        check_maintenance(age).await;
    }
}

async fn check_maintenance(age: Option<i64>) {
    let temp = tempfile::tempdir().unwrap();
    let fixture = temp.path().canonicalize().unwrap();
    let desktop = fixture.join("desktop");
    let agent = fixture.join("agent");
    let checkout = fixture.join("checkout");
    std::fs::create_dir(&desktop).unwrap();
    std::fs::create_dir(&agent).unwrap();
    std::fs::create_dir(&checkout).unwrap();
    git(&checkout, &["init", "-q"], None);
    git(
        &checkout,
        &["commit", "-qm", "baseline", "--allow-empty"],
        None,
    );
    let roots = SnapshotRoots::new(desktop.join("turn-snapshots"), std::env::temp_dir()).unwrap();
    let store = turn_snapshots::store_path(&roots, &checkout).await.unwrap();
    std::fs::create_dir_all(&store).unwrap();
    git(&store, &["init", "-q", "--bare"], None);
    let tree = git(&store, &["mktree"], None);
    let old = git(
        &store,
        &["commit-tree", &tree, "-m", "old"],
        Some("2001-01-01T00:00:00Z"),
    );
    let fresh = git(&store, &["commit-tree", &tree, "-m", "fresh"], None);
    let old_ref = "refs/gitterm/turns/expired/1/start";
    let close_ref = "refs/gitterm/turns/close-me/1/start";
    let other_ref = "refs/gitterm/turns/other/1/start";
    for reference in [close_ref, other_ref] {
        git(&store, &["update-ref", reference, &fresh], None);
    }
    git(&store, &["update-ref", old_ref, &old], None);
    let live = turn_snapshots::snapshot(&roots, &checkout)
        .await
        .unwrap()
        .unwrap();

    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(desktop.clone())
        .with_health(&agent);
    let stamp = agent.join(SWEEP_STAMP);
    let previous = age.map(|age| (chrono::Utc::now().timestamp() - age).to_string());
    if let Some(previous) = &previous {
        std::fs::write(&stamp, previous).unwrap();
    }
    let stopping = CancellationToken::new();
    let (send, closed) = mpsc::unbounded_channel();
    let job = tokio::spawn(run(
        service,
        desktop,
        #[cfg(target_os = "macos")]
        None,
        stopping.clone(),
        closed,
    ));
    send.send(ClosedChat {
        id: "close-me".into(),
        checkout,
    })
    .unwrap();
    wait_for_removed(&store, close_ref).await;
    let before_tick = std::fs::read_to_string(&stamp).unwrap();
    if age == Some(60) {
        assert_eq!(&before_tick, previous.as_ref().unwrap());
        assert_eq!(git(&store, &["rev-parse", old_ref], None), old);
    } else {
        assert_ne!(Some(&before_tick), previous.as_ref());
        assert!(git(&store, &["for-each-ref", old_ref], None).is_empty());
        let tree = git(&store, &["mktree"], None);
        let old = git(
            &store,
            &["commit-tree", &tree, "-m", "expired before the hourly tick"],
            Some("2001-01-01T00:00:00Z"),
        );
        git(&store, &["update-ref", old_ref, &old], None);
    }
    assert_eq!(git(&store, &["rev-parse", other_ref], None), fresh);
    git(&store, &["cat-file", "-e", live.as_str()], None);
    time::pause();
    time::advance(PERIOD).await;
    time::resume();
    wait_for_removed(&store, old_ref).await;
    assert_eq!(git(&store, &["rev-parse", other_ref], None), fresh);
    git(&store, &["cat-file", "-e", live.as_str()], None);
    stopping.cancel();
    job.await.unwrap();
    assert!(!startup_sweep_due(&stamp, chrono::Utc::now().timestamp()).unwrap());
}

#[tokio::test]
async fn failed_sweep_does_not_record_completion() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let stamp = root.join(SWEEP_STAMP);
    let desktop = root.join("desktop");
    let store = desktop.join("turn-snapshots");
    std::fs::create_dir_all(store.join("a".repeat(64))).unwrap();
    let roots = SnapshotRoots::new(store, root.clone()).unwrap();
    let service =
        GitTermAgentService::new("fixture".into()).with_workspace_config_root(desktop.clone());
    sweep_and_record(
        &service,
        &desktop,
        &roots,
        Some(&stamp),
        &CancellationToken::new(),
    )
    .await;
    assert!(!stamp.exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn hourly_maintenance_continues_while_an_archive_reply_is_late() {
    use crate::agentd::task_panel::archive_tests::{end_worker_round, stopped_task};
    use gitterm_core::tasks::TaskLifecycle;

    let fixture = tempfile::tempdir().unwrap();
    let desktop = fixture.path().canonicalize().unwrap();
    let agent = tempfile::tempdir().unwrap();
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(desktop.clone())
        .with_health(agent.path())
        .with_local_host(agent.path(), "owner-token".into())
        .unwrap();
    service
        .local
        .as_ref()
        .unwrap()
        .0
        .install_catalog_fixture(&desktop, agent.path());
    let service = service.with_task_host(agent.path()).unwrap();
    let owner = service.task_host().unwrap();
    let activity = service.health_activity().clone();
    let mut updates = owner.work_task_updates();
    let task = stopped_task(0, &desktop);
    let (committed, mut archive_commit) = tokio::sync::watch::channel(false);
    let (release, stalled) = std::sync::mpsc::channel();
    let stalled = std::sync::Mutex::new(stalled);
    let revision = owner
        .update_test_task_store(|store| {
            store.insert(task.clone()).unwrap();
            end_worker_round(store, &task, "2026-01-02T00:00:00Z");
            store.add_commit_observer(move |_, _, _| {
                committed.send_replace(true);
                let _ = stalled.lock().unwrap().recv();
            });
            store.revision()
        })
        .await;
    let stamp = agent.path().join(SWEEP_STAMP);
    let before = (chrono::Utc::now().timestamp() - 60).to_string();
    fs::write(&stamp, &before).unwrap();

    let stopping = CancellationToken::new();
    let (_send, closed) = mpsc::unbounded_channel();
    time::pause();
    let job = tokio::spawn(run(service, desktop, None, stopping.clone(), closed));
    tokio::task::yield_now().await;
    assert_eq!(
        owner
            .update_test_task_store(|store| store.get(&task.task_id).unwrap().lifecycle)
            .await,
        TaskLifecycle::Stopped
    );
    time::advance(PERIOD).await;
    time::timeout(
        Duration::from_secs(5),
        archive_commit.wait_for(|committed| *committed),
    )
    .await
    .unwrap()
    .unwrap();
    time::advance(ARCHIVE_WAIT - Duration::from_secs(1)).await;
    assert_eq!(fs::read_to_string(&stamp).unwrap(), before);
    time::advance(Duration::from_secs(1)).await;
    time::resume();
    time::timeout(Duration::from_secs(5), async {
        while fs::read_to_string(&stamp).unwrap() == before {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("snapshot sweep must finish before the task loop resumes");
    assert_eq!(activity.task_work_count(), 1);
    release.send(()).unwrap();
    time::timeout(
        Duration::from_secs(5),
        updates.wait_for(|event| event.store_revision > revision),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        owner
            .update_test_task_store(|store| store.get(&task.task_id).unwrap().lifecycle)
            .await,
        TaskLifecycle::Archived
    );
    stopping.cancel();
    job.await.unwrap();
    owner.shutdown().await.unwrap();
}
